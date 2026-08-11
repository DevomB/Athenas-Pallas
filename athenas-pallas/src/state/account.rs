use super::{GlobalState, InstrumentIndex};
use crate::events::{AccountEvent, FillRecord, RejectionKind, RejectionRecord};
use crate::events::{OpenOrder, Side};
use rust_decimal::prelude::Signed;
use rust_decimal::Decimal;

impl GlobalState {
    /// Apply account event (balances, orders, fills).
    pub fn apply_account(&mut self, event: &AccountEvent) {
        match event {
            AccountEvent::Balance { asset, free } => {
                self.balances.insert(asset.clone(), *free);
            }
            AccountEvent::BalanceDelta { asset, delta } => {
                self.apply_balance_delta(asset, *delta);
            }
            AccountEvent::OrderUpdate { .. } => self.apply_order_update(event),
            AccountEvent::Fill { .. } => self.apply_fill(event),
            AccountEvent::Rejection(rejection) => self.apply_rejection(rejection),
        }
    }

    fn apply_order_update(&mut self, event: &AccountEvent) {
        let AccountEvent::OrderUpdate {
            id,
            instrument,
            side,
            order_type,
            price,
            stop_price,
            remaining_qty,
            original_qty,
            status,
            client_order_id,
            oco_group,
            strategy_id,
            time_in_force,
            reduce_only,
            replaces,
            leg_group,
            placed_at,
        } = event
        else {
            return;
        };
        self.open_orders.apply_order_update(OpenOrder {
            id: id.clone(),
            instrument: instrument.clone(),
            side: *side,
            order_type: *order_type,
            price: *price,
            stop_price: *stop_price,
            remaining_qty: *remaining_qty,
            original_qty: *original_qty,
            status: *status,
            client_order_id: client_order_id.clone(),
            oco_group: oco_group.clone(),
            strategy_id: strategy_id.clone(),
            time_in_force: *time_in_force,
            reduce_only: *reduce_only,
            replaces: replaces.clone(),
            leg_group: leg_group.clone(),
            placed_at: *placed_at,
        });
    }

    fn apply_fill(&mut self, event: &AccountEvent) {
        let AccountEvent::Fill {
            instrument,
            side,
            price,
            qty,
            strategy_id,
            simulation_model,
            ..
        } = event
        else {
            return;
        };
        let Some(ix) = self.ix_of(instrument) else {
            return;
        };
        let delta = if *side == Side::Buy { *qty } else { -*qty };
        let current = self.positions[ix];
        let meta = self.registry.meta(InstrumentIndex(ix));
        let asset_class = meta.map(|meta| meta.asset_class);
        if matches!(
            asset_class,
            Some(crate::instrument::AssetClass::Future | crate::instrument::AssetClass::Perpetual)
        ) {
            // A margin-regime fill without a configured initial rate settles through the
            // legacy no-margin branch of the fill engine's margin check; name it in the
            // run's economic-model record (strict economics rejects the row up front).
            if meta.is_some_and(|meta| meta.margin_initial_rate.is_none()) {
                self.record_economic_model("margin_check", "no_margin_rate_legacy");
            }
            self.average_entry_price[ix] =
                next_average_entry(current, self.average_entry_price[ix], delta, *price);
        }
        if asset_class == Some(crate::instrument::AssetClass::Equity) && self.short.is_active() {
            let ts = self
                .last_event_ts
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
            self.short
                .apply_fill_delta(ts, instrument, ix, current, delta, *price);
        }
        self.positions[ix] += delta;
        if let Some(strategy_id) = strategy_id {
            *self
                .strategy_positions
                .entry((ix, strategy_id.clone()))
                .or_insert(Decimal::ZERO) += delta;
        }
        self.fill_count += 1;
        if simulation_model.as_deref() == Some("l2") {
            self.consume_displayed_l2(ix, *side, *qty);
        }
        if simulation_model.as_deref() == Some(crate::book::VOID_POSITION_SIMULATION_MODEL) {
            self.consume_displayed_l3(ix, *side, *qty);
        }
        self.push_fill_record(ix, event);
    }

    /// Append the blotter row for one fill event (skipped before the first market event).
    fn push_fill_record(&mut self, ix: usize, event: &AccountEvent) {
        let (
            AccountEvent::Fill {
                order_id,
                instrument,
                side,
                price,
                qty,
                fee,
                client_order_id,
                oco_group,
                strategy_id,
                simulation_model,
                fee_schedule,
                participation_model,
                leg_group,
                ..
            },
            Some(ts),
        ) = (event, self.last_event_ts)
        else {
            return;
        };
        let contract_multiplier = self
            .registry
            .meta(InstrumentIndex(ix))
            .and_then(|meta| meta.contract_multiplier)
            .map(|value| value.to_string());
        self.fill_log.push(FillRecord {
            ts,
            order_id: order_id.clone(),
            instrument: instrument.clone(),
            side: *side,
            qty: qty.to_string(),
            price: price.to_string(),
            fee: fee.to_string(),
            contract_multiplier,
            simulation_model: simulation_model.clone(),
            fee_schedule: fee_schedule.clone(),
            participation_model: participation_model.clone(),
            client_order_id: client_order_id.clone(),
            oco_group: oco_group.clone(),
            strategy_id: strategy_id.clone(),
            leg_group: leg_group.clone(),
        });
    }

    /// Subtract filled size from the resting MBP-10/L2 snapshot until the next book event.
    ///
    /// Buy fills consume asks; sell fills consume bids. Empty levels are dropped and L1 is
    /// refreshed from residual tops when both sides remain.
    fn consume_displayed_l2(&mut self, ix: usize, side: Side, qty: Decimal) {
        let Some(book) = self.l2.get_mut(ix).and_then(Option::as_mut) else {
            return;
        };
        let levels = match side {
            Side::Buy => &mut book.asks,
            Side::Sell => &mut book.bids,
        };
        let mut remaining = qty;
        let mut i = 0;
        while !remaining.is_zero() && i < levels.len() {
            let take = remaining.min(levels[i].1);
            levels[i].1 -= take;
            remaining -= take;
            if levels[i].1.is_zero() {
                levels.remove(i);
            } else {
                i += 1;
            }
        }
        if let (Some((bid, _)), Some((ask, _))) = (book.bids.first(), book.asks.first()) {
            let ts = self
                .l1
                .get(ix)
                .and_then(|cell| cell.map(|(ts, _, _)| ts))
                .or(self.last_event_ts)
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
            self.l1[ix] = Some((ts, *bid, *ask));
        }
    }

    /// Consume reconstructed L3 resting size after a `void_position` fill.
    fn consume_displayed_l3(&mut self, ix: usize, side: Side, qty: Decimal) {
        let Some(book) = self.l3.get_mut(ix).and_then(Option::as_mut) else {
            return;
        };
        let book_side = crate::book::BookSide::taken_by(side);
        book.consume(book_side, qty);
        if let Some((bid, ask)) = book.best_bid_ask() {
            let ts = self
                .l1
                .get(ix)
                .and_then(|cell| cell.map(|(ts, _, _)| ts))
                .or(self.last_event_ts)
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
            self.l1[ix] = Some((ts, bid, ask));
        }
    }

    fn apply_rejection(&mut self, rejection: &RejectionRecord) {
        match rejection.kind {
            RejectionKind::Risk => self.risk_rejection_count += 1,
            RejectionKind::Execution => self.execution_rejection_count += 1,
        }
        self.rejection_log.push(rejection.clone());
    }
}

fn next_average_entry(
    current: Decimal,
    average: Option<Decimal>,
    delta: Decimal,
    fill_price: Decimal,
) -> Option<Decimal> {
    let next = current + delta;
    if next.is_zero() {
        return None;
    }
    if current.is_zero() || current.signum() != next.signum() {
        return Some(fill_price);
    }
    if current.signum() != delta.signum() {
        return average;
    }
    let average = average.unwrap_or(fill_price);
    Some((average * current.abs() + fill_price * delta.abs()) / next.abs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{OrderId, StrategyId};
    use crate::instrument::{Asset, InstrumentId};
    use crate::instrument::{InstrumentMeta, InstrumentRegistry};
    use std::collections::HashMap;

    #[test]
    fn strategy_positions_from_tagged_fills() {
        let instrument = InstrumentId::new("test", "BTCUSDT");
        let instruments = HashMap::from([(
            instrument.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        )]);
        let balances = HashMap::from([(Asset("USDT".into()), Decimal::from(1000u64))]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, balances);
        let strategy_a = StrategyId::new("momentum");
        let strategy_b = StrategyId::new("mean_rev");
        state.apply_account(&AccountEvent::Fill {
            order_id: OrderId::new_v4(),
            instrument: instrument.clone(),
            side: Side::Buy,
            price: Decimal::from(50u64),
            qty: Decimal::new(1, 1),
            fee: Decimal::ZERO,
            fee_asset: Asset("USDT".into()),
            client_order_id: None,
            oco_group: None,
            strategy_id: Some(strategy_a.clone()),
            simulation_model: None,
            fee_schedule: None,
            participation_model: None,
            leg_group: None,
        });
        state.apply_account(&AccountEvent::Fill {
            order_id: OrderId::new_v4(),
            instrument: instrument.clone(),
            side: Side::Sell,
            price: Decimal::from(50u64),
            qty: Decimal::new(5, 2),
            fee: Decimal::ZERO,
            fee_asset: Asset("USDT".into()),
            client_order_id: None,
            oco_group: None,
            strategy_id: Some(strategy_b.clone()),
            simulation_model: None,
            fee_schedule: None,
            participation_model: None,
            leg_group: None,
        });

        assert_eq!(state.position_qty(&instrument), Decimal::new(5, 2));
        assert_eq!(
            state.strategy_position_qty(&instrument, &strategy_a),
            Decimal::new(1, 1)
        );
        assert_eq!(
            state.strategy_position_qty(&instrument, &strategy_b),
            -Decimal::new(5, 2)
        );
    }
}
