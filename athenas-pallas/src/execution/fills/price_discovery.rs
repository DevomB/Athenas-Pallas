//! At what price an order transacts against the current book, per depth level
//! (L3 order-by-order, L2 displayed depth, L1 touch, bar/last fallback).

use super::FillEngine;
use crate::events::Side;
use crate::events::{Error, Result};
use crate::execution::FillModel;
use crate::state::GlobalState;
use rust_decimal::Decimal;

impl FillEngine {
    pub(super) fn stop_triggered(side: Side, stop: Decimal, high: Decimal, low: Decimal) -> bool {
        match side {
            Side::Buy => high >= stop,
            Side::Sell => low <= stop,
        }
    }

    pub(super) fn crossing_limit(
        fill_model: &dyn FillModel,
        side: Side,
        limit: Decimal,
        bid: Decimal,
        ask: Decimal,
    ) -> Option<Decimal> {
        if fill_model.limit_would_fill(side, limit, bid, ask) {
            Some(match side {
                Side::Buy => ask,
                Side::Sell => bid,
            })
        } else {
            None
        }
    }

    pub(super) fn market_reference(
        state: &GlobalState,
        inst: &crate::instrument::InstrumentId,
        side: Side,
    ) -> Option<Decimal> {
        Self::l1_bid_ask(state, inst)
            .map(|(bid, ask)| match side {
                Side::Buy => ask,
                Side::Sell => bid,
            })
            .or_else(|| state.mid_or_last(inst))
    }

    pub(super) fn l2_market_reference(
        state: &GlobalState,
        inst: &crate::instrument::InstrumentId,
        side: Side,
        qty: Decimal,
    ) -> Result<Option<Decimal>> {
        let Some(ix) = state.registry.index_of(inst).map(|index| index.0) else {
            return Ok(None);
        };
        let Some(snapshot) = state.l2.get(ix).and_then(Option::as_ref) else {
            return Ok(None);
        };
        let levels = match side {
            Side::Buy => &snapshot.asks,
            Side::Sell => &snapshot.bids,
        };
        let mut remaining = qty;
        let mut notional = Decimal::ZERO;
        for (price, available) in levels {
            let filled = remaining.min(*available);
            notional += *price * filled;
            remaining -= filled;
            if remaining.is_zero() {
                return Ok(Some(notional / qty));
            }
        }
        Err(Error::ExecutionRejected(format!(
            "insufficient displayed L2 liquidity: requested {qty}, available {}",
            qty - remaining
        )))
    }

    pub(super) fn l3_market_reference(
        state: &GlobalState,
        inst: &crate::instrument::InstrumentId,
        side: Side,
        qty: Decimal,
    ) -> Result<Option<(Decimal, &'static str)>> {
        let Some(ix) = state.registry.index_of(inst).map(|index| index.0) else {
            return Ok(None);
        };
        let Some(book) = state.l3.get(ix).and_then(Option::as_ref) else {
            return Ok(None);
        };
        if !book.is_valid() {
            return Ok(None);
        }
        let book_side = crate::book::BookSide::taken_by(side);
        let (vwap, model) = book.aggressive_vwap(book_side, qty)?;
        Ok(Some((vwap, model)))
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;
    use time::OffsetDateTime;

    use super::super::test_util::setup_l1;
    use crate::events::{AccountEvent, MarketEvent, OrderIntent};
    use crate::events::{OrderType, Side};
    use crate::execution::{FillEngine, PaperConfig};

    #[test]
    fn buy_limit_at_ask_fills() {
        let (state, inst) = setup_l1(Decimal::new(100, 0), Decimal::new(101, 0));
        let gw = FillEngine::new(PaperConfig::default());
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Limit,
            price: Some(Decimal::new(101, 0)),
            stop_price: None,
            qty: Decimal::new(1, 2),
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let evs = gw.place_limit_sync(&state, &intent).unwrap();
        assert!(evs.iter().any(|e| matches!(e, AccountEvent::Fill { .. })));
    }

    #[test]
    fn buy_limit_below_bid_does_not_fill() {
        let (state, inst) = setup_l1(Decimal::new(100, 0), Decimal::new(101, 0));
        let gw = FillEngine::new(PaperConfig::default());
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Limit,
            price: Some(Decimal::new(99, 0)),
            stop_price: None,
            qty: Decimal::new(1, 2),
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let evs = gw.place_limit_sync(&state, &intent).unwrap();
        assert!(!evs.iter().any(|e| matches!(e, AccountEvent::Fill { .. })));
    }

    #[test]
    fn slippage_moves_fill_price() {
        let (state, inst) = setup_l1(Decimal::new(100, 0), Decimal::new(100, 0));
        let low = FillEngine::new(PaperConfig {
            market_slippage_bps: Decimal::ZERO,
            ..PaperConfig::default()
        });
        let high = FillEngine::new(PaperConfig {
            market_slippage_bps: Decimal::from(100u64),
            ..PaperConfig::default()
        });
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let low_fill = low
            .place_market_sync(&state, &intent)
            .unwrap()
            .into_iter()
            .find_map(|e| match e {
                AccountEvent::Fill { price, .. } => Some(price),
                _ => None,
            })
            .unwrap();
        let high_fill = high
            .place_market_sync(&state, &intent)
            .unwrap()
            .into_iter()
            .find_map(|e| match e {
                AccountEvent::Fill { price, .. } => Some(price),
                _ => None,
            })
            .unwrap();
        assert!(high_fill > low_fill);
    }

    #[test]
    fn l2_market_order_uses_vwap_and_rejects_excess_size() {
        let (mut state, inst) = setup_l1(Decimal::from(100), Decimal::from(101));
        state.apply_market(&MarketEvent::BookL2Snapshot(
            crate::events::BookL2Snapshot {
                instrument: inst.clone(),
                ts: OffsetDateTime::now_utc(),
                bids: vec![(Decimal::from(100), Decimal::from(3))],
                asks: vec![
                    (Decimal::from(101), Decimal::ONE),
                    (Decimal::from(102), Decimal::from(2)),
                ],
                provenance: None,
            },
        ));
        let gateway = FillEngine::new(PaperConfig {
            market_slippage_bps: Decimal::ZERO,
            ..PaperConfig::default()
        });
        let intent = |qty| OrderIntent {
            instrument: inst.clone(),
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty,
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };

        let fill = gateway
            .place_market_sync(&state, &intent(Decimal::from(2)))
            .unwrap()
            .into_iter()
            .find_map(|event| match event {
                AccountEvent::Fill {
                    price,
                    simulation_model,
                    ..
                } => Some((price, simulation_model)),
                _ => None,
            })
            .unwrap();
        assert_eq!(fill.0, Decimal::new(10_150, 2));
        assert_eq!(fill.1.as_deref(), Some("l2"));

        let error = gateway
            .place_market_sync(&state, &intent(Decimal::from(4)))
            .unwrap_err();
        assert!(error.to_string().contains("displayed L2 liquidity"));
    }

    #[test]
    fn l2_liquidity_persists_across_market_orders() {
        let (mut state, inst) = setup_l1(Decimal::from(100), Decimal::from(101));
        state.apply_market(&MarketEvent::BookL2Snapshot(
            crate::events::BookL2Snapshot {
                instrument: inst.clone(),
                ts: OffsetDateTime::now_utc(),
                bids: vec![(Decimal::from(100), Decimal::from(3))],
                asks: vec![
                    (Decimal::from(101), Decimal::ONE),
                    (Decimal::from(102), Decimal::from(2)),
                ],
                provenance: None,
            },
        ));
        let gateway = FillEngine::new(PaperConfig {
            fee_bps: Decimal::ZERO,
            market_slippage_bps: Decimal::ZERO,
            ..PaperConfig::default()
        });
        let intent = |qty| OrderIntent {
            instrument: inst.clone(),
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty,
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };

        for event in gateway
            .place_market_sync(&state, &intent(Decimal::from(2)))
            .unwrap()
        {
            state.apply_account(&event);
        }
        let residual_asks = state.l2[0].as_ref().unwrap().asks.clone();
        assert_eq!(residual_asks, vec![(Decimal::from(102), Decimal::ONE)]);

        let oversize = gateway
            .place_market_sync(&state, &intent(Decimal::from(2)))
            .unwrap_err();
        assert!(oversize.to_string().contains("displayed L2 liquidity"));

        for event in gateway
            .place_market_sync(&state, &intent(Decimal::ONE))
            .unwrap()
        {
            state.apply_account(&event);
        }
        assert!(state.l2[0].as_ref().unwrap().asks.is_empty());

        let rejected = gateway
            .place_market_sync(&state, &intent(Decimal::ONE))
            .unwrap_err();
        assert!(rejected.to_string().contains("displayed L2 liquidity"));
    }

    #[test]
    fn l3_market_order_stamps_void_position() {
        let (mut state, inst) = setup_l1(Decimal::from(100), Decimal::from(101));
        let ts = OffsetDateTime::UNIX_EPOCH;
        state.apply_market(&MarketEvent::BookMbo(crate::book::MboEvent {
            instrument: inst.clone(),
            ts,
            order_id: 0,
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            action: crate::book::MboAction::Clear,
            side: None,
            sequence: Some(1),
            flags: crate::book::MboFlags::default(),
        }));
        state.apply_market(&MarketEvent::BookMbo(crate::book::MboEvent {
            instrument: inst.clone(),
            ts: ts + time::Duration::seconds(1),
            order_id: 10,
            price: Decimal::from(101),
            size: Decimal::from(3),
            action: crate::book::MboAction::Add,
            side: Some(crate::book::BookSide::Ask),
            sequence: Some(2),
            flags: crate::book::MboFlags::default(),
        }));
        let gateway = FillEngine::new(PaperConfig {
            fee_bps: Decimal::ZERO,
            market_slippage_bps: Decimal::ZERO,
            ..PaperConfig::default()
        });
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::from(2),
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let fill = gateway
            .place_market_sync(&state, &intent)
            .unwrap()
            .into_iter()
            .find_map(|event| match event {
                AccountEvent::Fill {
                    price,
                    simulation_model,
                    ..
                } => Some((price, simulation_model)),
                _ => None,
            })
            .unwrap();
        assert_eq!(fill.0, Decimal::from(101));
        assert_eq!(
            fill.1.as_deref(),
            Some(crate::book::VOID_POSITION_SIMULATION_MODEL)
        );
    }
}
