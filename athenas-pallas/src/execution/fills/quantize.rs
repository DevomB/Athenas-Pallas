//! Tick/lot quantization and participation capping: executed qty is quantized
//! and participation-capped before any money math.

use super::FillEngine;
use crate::events::{Error, Result};
use crate::state::{GlobalState, InstrumentMeta};
use rust_decimal::Decimal;

impl FillEngine {
    fn bar_volume(state: &GlobalState, inst: &crate::instrument::InstrumentId) -> Option<Decimal> {
        state
            .registry
            .index_of(inst)
            .and_then(|ix| state.bar_volume.get(ix.0).copied().flatten())
    }

    pub(super) fn apply_participation(
        &self,
        state: &GlobalState,
        inst: &crate::instrument::InstrumentId,
        meta: &InstrumentMeta,
        qty: Decimal,
    ) -> Result<Decimal> {
        let capped = self
            .cfg
            .participation
            .capped_qty(qty, Self::bar_volume(state, inst))?;
        let rounded = meta
            .lot_size
            .map(|lot| Self::round_qty_to_lot(capped, lot))
            .unwrap_or(capped);
        if rounded <= Decimal::ZERO {
            return Err(Error::ExecutionRejected(
                "participation cap reduced fill qty to zero".into(),
            ));
        }
        Ok(rounded)
    }

    fn round_qty_to_lot(qty: Decimal, lot: Decimal) -> Decimal {
        if lot.is_zero() {
            return qty;
        }
        (qty / lot).floor() * lot
    }

    fn round_price_to_tick(price: Decimal, tick: Decimal) -> Decimal {
        if tick.is_zero() {
            return price;
        }
        (price / tick).round() * tick
    }

    pub(super) fn normalize_order(
        meta: &InstrumentMeta,
        qty: Decimal,
        price: Option<Decimal>,
        stop_price: Option<Decimal>,
    ) -> Result<(Decimal, Option<Decimal>, Option<Decimal>)> {
        let qty = meta
            .lot_size
            .map(|lot| Self::round_qty_to_lot(qty, lot))
            .unwrap_or(qty);
        if qty.is_zero() {
            return Err(Error::Invalid("quantity below lot_size".into()));
        }
        let price = price.map(|p| {
            meta.tick_size
                .map(|tick| Self::round_price_to_tick(p, tick))
                .unwrap_or(p)
        });
        let stop_price = stop_price.map(|p| {
            meta.tick_size
                .map(|tick| Self::round_price_to_tick(p, tick))
                .unwrap_or(p)
        });
        Ok((qty, price, stop_price))
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;
    use time::OffsetDateTime;

    use super::super::test_util::setup_l1;
    use crate::events::{AccountEvent, MarketEvent, OrderIntent};
    use crate::events::{OrderType, Side};
    use crate::execution::{FillEngine, PaperConfig, ParticipationModel};

    #[test]
    fn participation_cap_reduces_qty_and_is_reported() {
        let (mut state, inst) = setup_l1(Decimal::new(100, 0), Decimal::new(100, 0));
        state.apply_market(&MarketEvent::Bar {
            instrument: inst.clone(),
            ts: OffsetDateTime::now_utc(),
            open: Decimal::from(100),
            high: Decimal::from(101),
            low: Decimal::from(99),
            close: Decimal::from(100),
            volume: Decimal::from(100u64),
        });
        let gw = FillEngine::new(PaperConfig {
            fee_bps: Decimal::ZERO,
            market_slippage_bps: Decimal::ZERO,
            participation: ParticipationModel::max_bar(Decimal::new(1, 1)).unwrap(),
            ..PaperConfig::default()
        });
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::from(50u64),
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let events = gw.place_market_sync(&state, &intent).unwrap();
        let fill = events
            .iter()
            .find_map(|event| match event {
                AccountEvent::Fill {
                    qty,
                    fee_schedule,
                    participation_model,
                    ..
                } => Some((*qty, fee_schedule.clone(), participation_model.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(fill.0, Decimal::from(10u64));
        assert_eq!(fill.1.as_deref(), Some("flat_bps"));
        assert_eq!(fill.2.as_deref(), Some("max_bar_participation"));
        // `cancel_market_carry_resting`: the capped market order's remainder cancels with an
        // explicit update carrying the true unfilled quantity.
        let cancel = events
            .iter()
            .find_map(|event| match event {
                AccountEvent::OrderUpdate {
                    status: crate::events::OrderStatus::Canceled,
                    remaining_qty,
                    ..
                } => Some(*remaining_qty),
                _ => None,
            })
            .unwrap();
        assert_eq!(cancel, Decimal::from(40u64));
    }
}
