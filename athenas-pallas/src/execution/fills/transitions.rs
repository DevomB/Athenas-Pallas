//! Order state changes and their account events: every state change emits
//! exactly one `OrderUpdate`; a fill emits Fill + OCO cancels + balance events
//! in fixed order.

use super::settlement::{FillCheck, FillSettlement};
use super::FillEngine;
use crate::events::{AccountEvent, OrderIntent, RejectionKind, RejectionRecord};
use crate::events::{Error, Result};
use crate::events::{OpenOrder, OrderId, OrderStatus, OrderType};
use crate::execution::{AccountEvents, LiquidityRole};
use crate::state::{GlobalState, InstrumentMeta};
use rust_decimal::Decimal;
use smallvec::smallvec;

impl FillEngine {
    pub(super) fn build_open(
        id: OrderId,
        intent: &OrderIntent,
        qty: Decimal,
        price: Option<Decimal>,
        stop_price: Option<Decimal>,
        ot: OrderType,
        placed_at: time::OffsetDateTime,
    ) -> OpenOrder {
        OpenOrder {
            id,
            instrument: intent.instrument.clone(),
            side: intent.side,
            order_type: ot,
            price,
            stop_price,
            remaining_qty: qty,
            original_qty: qty,
            status: OrderStatus::Open,
            client_order_id: intent.client_order_id.clone(),
            oco_group: intent.oco_group.clone(),
            strategy_id: intent.strategy_id.clone(),
            time_in_force: intent.time_in_force,
            reduce_only: intent.reduce_only,
            replaces: None,
            leg_group: intent.leg_group.clone(),
            placed_at,
        }
    }

    /// Placement timestamp for new working orders (replay time of the last applied event).
    pub(super) fn placement_ts(state: &GlobalState) -> time::OffsetDateTime {
        state
            .last_event_ts
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
    }

    pub(super) fn emit_order_update(o: &OpenOrder) -> AccountEvent {
        AccountEvent::OrderUpdate {
            id: o.id.clone(),
            instrument: o.instrument.clone(),
            side: o.side,
            order_type: o.order_type,
            price: o.price,
            stop_price: o.stop_price,
            remaining_qty: o.remaining_qty,
            original_qty: o.original_qty,
            status: o.status,
            client_order_id: o.client_order_id.clone(),
            oco_group: o.oco_group.clone(),
            strategy_id: o.strategy_id.clone(),
            time_in_force: o.time_in_force,
            reduce_only: o.reduce_only,
            replaces: o.replaces.clone(),
            leg_group: o.leg_group.clone(),
            placed_at: o.placed_at,
        }
    }

    pub(super) fn emit_fill_events(
        &self,
        state: &GlobalState,
        order: &OpenOrder,
        meta: &InstrumentMeta,
        px: Decimal,
        qty: Decimal,
        role: LiquidityRole,
    ) -> Result<AccountEvents> {
        self.emit_fill_events_with_model(state, order, meta, px, qty, (None, role))
    }

    pub(super) fn emit_fill_events_with_model(
        &self,
        state: &GlobalState,
        order: &OpenOrder,
        meta: &InstrumentMeta,
        px: Decimal,
        qty: Decimal,
        execution: (Option<&str>, LiquidityRole),
    ) -> Result<AccountEvents> {
        let (simulation_model, role) = execution;
        let qty = self.apply_participation(state, &order.instrument, meta, qty)?;
        let fee = self.fee_schedule.fee(Self::notional(meta, px, qty), role);
        let settlement = FillSettlement::of(state, meta, &order.instrument, order.side, px, qty);
        self.check_balance_for_fill(
            &FillCheck {
                state,
                meta,
                instrument: &order.instrument,
                side: order.side,
                px,
                qty,
                fee,
            },
            &settlement,
        )?;
        // Participation may cap the executed quantity below the working remainder: the order
        // update then carries the true remainder as `PartiallyFilled`, so resting orders keep
        // working and immediate paths can cancel the remainder explicitly.
        let remaining = order.remaining_qty - qty;
        let mut filled = order.clone();
        filled.remaining_qty = remaining;
        filled.status = if remaining.is_zero() {
            OrderStatus::Filled
        } else {
            OrderStatus::PartiallyFilled
        };
        let mut evs: AccountEvents = smallvec![Self::emit_order_update(&filled)];
        evs.push(AccountEvent::Fill {
            order_id: filled.id.clone(),
            instrument: filled.instrument.clone(),
            side: filled.side,
            price: px,
            qty,
            fee,
            fee_asset: meta.quote.clone(),
            client_order_id: filled.client_order_id.clone(),
            oco_group: filled.oco_group.clone(),
            strategy_id: filled.strategy_id.clone(),
            simulation_model: simulation_model.map(str::to_owned),
            fee_schedule: Some(self.fee_schedule.name().to_owned()),
            participation_model: Some(self.cfg.participation.name().to_owned()),
            leg_group: filled.leg_group.clone(),
        });
        if self.oco_cancellation_due(filled.status) {
            self.push_oco_cancellations(state, &filled, &mut evs);
        }
        Self::push_balance_updates_after_fill(state, meta, &settlement, fee, &mut evs);
        Ok(evs)
    }

    /// Whether this fill's status triggers OCO sibling cancellation under the configured
    /// [`crate::execution::OcoTrigger`] policy.
    pub(super) fn oco_cancellation_due(&self, status: OrderStatus) -> bool {
        match self.cfg.oco_trigger {
            crate::execution::OcoTrigger::FullFill => status == OrderStatus::Filled,
            crate::execution::OcoTrigger::FirstFill => true,
        }
    }

    /// Append an explicit cancel for any remainder left by an immediate execution, so the
    /// order never rests (market participation remainder, immediate-or-cancel).
    ///
    /// The cancel update carries the true unfilled remainder (`remaining_qty > 0`), unlike a
    /// user cancel which zeroes it.
    pub(super) fn cancel_immediate_remainder(evs: &mut AccountEvents) {
        // Placement results always lead with the placed order's own update.
        let Some(AccountEvent::OrderUpdate {
            status: OrderStatus::PartiallyFilled,
            ..
        }) = evs.first()
        else {
            return;
        };
        let mut cancel = evs[0].clone();
        if let AccountEvent::OrderUpdate { status, .. } = &mut cancel {
            *status = OrderStatus::Canceled;
        }
        evs.push(cancel);
    }

    fn push_oco_cancellations(
        &self,
        state: &GlobalState,
        filled: &OpenOrder,
        evs: &mut AccountEvents,
    ) {
        let Some(group) = filled.oco_group.as_deref() else {
            return;
        };
        for sibling in state
            .open_orders
            .values()
            .filter(|order| order.id != filled.id && order.oco_group.as_deref() == Some(group))
        {
            let mut canceled = sibling.clone();
            canceled.status = OrderStatus::Canceled;
            canceled.remaining_qty = Decimal::ZERO;
            evs.push(Self::emit_order_update(&canceled));
        }
    }

    pub(super) fn reject_resting_order(
        state: &GlobalState,
        order: &OpenOrder,
        error: &Error,
        out: &mut AccountEvents,
    ) {
        let mut rejected = order.clone();
        rejected.status = OrderStatus::Rejected;
        rejected.remaining_qty = Decimal::ZERO;
        out.push(Self::emit_order_update(&rejected));
        out.push(AccountEvent::Rejection(RejectionRecord {
            ts: state
                .last_event_ts
                .unwrap_or(time::OffsetDateTime::UNIX_EPOCH),
            kind: RejectionKind::Execution,
            instrument: order.instrument.clone(),
            client_order_id: order.client_order_id.clone(),
            reason: error.to_string(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;
    use time::OffsetDateTime;

    use super::super::test_util::setup_l1;
    use crate::events::{AccountEvent, MarketEvent, OrderIntent};
    use crate::events::{OrderStatus, OrderType, Side};
    use crate::execution::{FeeSchedule, FillEngine, PaperConfig};

    #[test]
    fn oco_fill_cancels_sibling_and_prevents_double_fill() {
        let (mut state, inst) = setup_l1(Decimal::new(100, 0), Decimal::new(101, 0));
        let gateway = FillEngine::new(PaperConfig {
            fee_bps: Decimal::ZERO,
            market_slippage_bps: Decimal::ZERO,
            ..PaperConfig::default()
        });
        for client_id in ["take-profit-a", "take-profit-b"] {
            let intent = OrderIntent {
                instrument: inst.clone(),
                side: Side::Buy,
                order_type: OrderType::Limit,
                price: Some(Decimal::from(99u64)),
                stop_price: None,
                qty: Decimal::ONE,
                client_order_id: Some(crate::events::ClientOrderId(client_id.into())),
                oco_group: Some("bracket-1".into()),
                source: crate::events::OrderIntentSource::User,
                time_in_force: Default::default(),
                reduce_only: false,
                strategy_id: None,
                leg_group: None,
                net_limit: None,
            };
            for event in gateway.place_limit_sync(&state, &intent).unwrap() {
                state.apply_account(&event);
            }
        }
        state.apply_market(&MarketEvent::BookL1 {
            instrument: inst.clone(),
            ts: OffsetDateTime::now_utc(),
            bid: Decimal::from(98u64),
            ask: Decimal::from(99u64),
            provenance: None,
        });

        let events = gateway
            .poll_after_market_instrument_sync(&state, &inst)
            .unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AccountEvent::Fill { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AccountEvent::OrderUpdate {
                status: OrderStatus::Canceled,
                ..
            }
        )));
    }

    #[test]
    fn maker_taker_fee_schedule_reported_on_fill() {
        let (state, inst) = setup_l1(Decimal::new(100, 0), Decimal::new(101, 0));
        let gw = FillEngine::new(PaperConfig {
            fee_bps: Decimal::ZERO,
            market_slippage_bps: Decimal::ZERO,
            fee_schedule: Some(FeeSchedule::maker_taker_bps(
                Decimal::from(5u64),
                Decimal::from(25u64),
            )),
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
        let fill = gw
            .place_market_sync(&state, &intent)
            .unwrap()
            .into_iter()
            .find_map(|event| match event {
                AccountEvent::Fill {
                    fee,
                    fee_schedule,
                    participation_model,
                    ..
                } => Some((fee, fee_schedule, participation_model)),
                _ => None,
            })
            .unwrap();
        // taker 25 bps on ~101 notional
        assert_eq!(fill.0, Decimal::new(2525, 4));
        assert_eq!(fill.1.as_deref(), Some("maker_taker_bps"));
        assert_eq!(fill.2.as_deref(), Some("unlimited"));
    }
}
