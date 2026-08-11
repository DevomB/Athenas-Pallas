//! Order intents and strategy controls applied by synchronous dispatch.

use crate::engine::risk::RiskEngine;
use crate::events::Result;
use crate::events::{
    AccountEvent, ControlEvent, OrderIntent, OrderIntentSource, RejectionKind, RejectionRecord,
};
use crate::events::{ClientOrderId, OrderId, OrderType, Side, TradingState};
use crate::execution::{AccountEvents, SyncExecutionGateway};
use crate::instrument::InstrumentId;
use crate::state::{GlobalState, InstrumentIndex};
use crate::strategy::StrategyControl;
use rust_decimal::Decimal;
use time::OffsetDateTime;
use tracing::{error, warn};

/// Apply the multi-leg policy to one submitted batch: legs of a failing `leg_group` are
/// all removed with one risk-rejection record per leg sharing the group (the
/// `all_or_none_net_debit` contract). Runs at submission time so groups are judged whole,
/// before the latency queue splits legs across their instruments' bars.
pub(super) fn reject_failed_leg_groups(
    state: &mut GlobalState,
    risk: &RiskEngine,
    intents: &mut Vec<OrderIntent>,
) {
    let failures = risk.failed_leg_groups(state, intents);
    if failures.is_empty() {
        return;
    }
    let mut rejected: Vec<(OrderIntent, String)> = Vec::new();
    intents.retain(|intent| {
        let failure = intent.leg_group.as_deref().and_then(|group| {
            failures
                .iter()
                .find(|(failed, _)| failed == group)
                .map(|(_, reason)| reason.clone())
        });
        match failure {
            Some(reason) => {
                rejected.push((intent.clone(), reason));
                false
            }
            None => true,
        }
    });
    for (intent, reason) in rejected {
        warn!(target: "athenas_pallas::engine", "multi-leg: {reason}");
        record_rejection(state, RejectionKind::Risk, &intent, reason);
    }
}

pub(super) fn process_intents_sync(
    state: &mut GlobalState,
    risk: &RiskEngine,
    exec: &impl SyncExecutionGateway,
    intents: &mut Vec<OrderIntent>,
) {
    for intent in intents.drain(..) {
        if let Err(error) = risk.validate(state, &intent) {
            warn!(target: "athenas_pallas::engine", "risk: {error}");
            record_rejection(state, RejectionKind::Risk, &intent, error.to_string());
            continue;
        }
        match dispatch_intent_sync(exec, state, &intent) {
            Ok(events) => apply_account_events(state, events),
            Err(error) => {
                error!(target: "athenas_pallas::engine", "execution: {error}");
                record_rejection(state, RejectionKind::Execution, &intent, error.to_string());
            }
        }
    }
}

pub(super) fn process_controls_sync(
    state: &mut GlobalState,
    exec: &impl SyncExecutionGateway,
    risk: &RiskEngine,
    controls: &mut Vec<StrategyControl>,
) -> Result<()> {
    for control in controls.drain(..) {
        match control {
            StrategyControl::CancelOrder(order_id) => cancel_order_sync(state, exec, order_id)?,
            StrategyControl::ReplaceOrder(order_id, intent) => {
                replace_order_sync(state, risk, exec, order_id, &intent)
            }
            StrategyControl::CancelClientOrder(client_id) => {
                cancel_client_orders(state, exec, &client_id)?
            }
            StrategyControl::CancelAll => {
                apply_control_sync(state, exec, risk, &ControlEvent::CancelAll)?
            }
            StrategyControl::Flatten => {
                apply_control_sync(state, exec, risk, &ControlEvent::Flatten)?
            }
            StrategyControl::Exercise(instrument, qty) => {
                let now = state.last_event_ts.unwrap_or(OffsetDateTime::UNIX_EPOCH);
                crate::state::options::exercise_option(state, now, &instrument, qty)?
            }
        }
    }
    Ok(())
}

fn cancel_client_orders(
    state: &mut GlobalState,
    exec: &impl SyncExecutionGateway,
    client_id: &ClientOrderId,
) -> Result<()> {
    let order_ids: Vec<_> = state
        .open_orders
        .values()
        .filter(|order| order.client_order_id.as_ref() == Some(client_id))
        .map(|order| order.id.clone())
        .collect();
    if order_ids.is_empty() {
        return Err(crate::Error::Invalid(format!(
            "unknown client order id {}",
            client_id.0
        )));
    }
    for order_id in order_ids {
        cancel_order_sync(state, exec, order_id)?;
    }
    Ok(())
}

pub(super) fn apply_control_sync(
    state: &mut GlobalState,
    exec: &impl SyncExecutionGateway,
    risk: &RiskEngine,
    control: &ControlEvent,
) -> Result<()> {
    match control {
        ControlEvent::Pause => state.paused = true,
        ControlEvent::Resume => state.paused = false,
        ControlEvent::DisableTrading => state.trading_state = TradingState::Disabled,
        ControlEvent::EnableTrading => state.trading_state = TradingState::Enabled,
        ControlEvent::CancelAll => cancel_all_sync(state, exec)?,
        ControlEvent::Flatten => {
            cancel_all_sync(state, exec)?;
            flatten_positions(state, exec, risk);
        }
    }
    Ok(())
}

fn flatten_positions(state: &mut GlobalState, exec: &impl SyncExecutionGateway, risk: &RiskEngine) {
    let instruments: Vec<_> = state
        .positions
        .iter()
        .enumerate()
        .filter(|(_, position)| !position.is_zero())
        .filter_map(|(index, _)| state.registry.id(InstrumentIndex(index)).cloned())
        .collect();
    for instrument in instruments {
        close_position_with_flatten_source_sync(state, exec, risk, instrument);
    }
}

fn close_position_with_flatten_source_sync(
    state: &mut GlobalState,
    exec: &impl SyncExecutionGateway,
    risk: &RiskEngine,
    instrument: InstrumentId,
) {
    let snapshot = state.snapshot();
    let position = snapshot.position_qty(&instrument);
    if position.is_zero() {
        return;
    }
    let intent = OrderIntent {
        instrument,
        side: if position > Decimal::ZERO {
            Side::Sell
        } else {
            Side::Buy
        },
        order_type: OrderType::Market,
        price: None,
        stop_price: None,
        qty: position.abs(),
        client_order_id: None,
        oco_group: None,
        source: OrderIntentSource::Flatten,
        time_in_force: crate::events::TimeInForce::Gtc,
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    };
    if let Err(error) = risk.validate(&snapshot, &intent) {
        warn!(target: "athenas_pallas::engine", "flatten risk: {error}");
        record_rejection(state, RejectionKind::Risk, &intent, error.to_string());
        return;
    }
    match dispatch_intent_sync(exec, &snapshot, &intent) {
        Ok(events) => apply_account_events(state, events),
        Err(error) => {
            error!(target: "athenas_pallas::engine", "flatten execution: {error}");
            record_rejection(state, RejectionKind::Execution, &intent, error.to_string());
        }
    }
}

pub(super) fn record_rejection(
    state: &mut GlobalState,
    kind: RejectionKind,
    intent: &OrderIntent,
    reason: String,
) {
    state.apply_account(&AccountEvent::Rejection(RejectionRecord {
        ts: state.last_event_ts.unwrap_or(OffsetDateTime::UNIX_EPOCH),
        kind,
        instrument: intent.instrument.clone(),
        client_order_id: intent.client_order_id.clone(),
        reason,
    }));
}

pub(super) fn apply_account_events(state: &mut GlobalState, events: AccountEvents) {
    for event in events {
        state.apply_account(&event);
    }
}

fn cancel_order_sync(
    state: &mut GlobalState,
    exec: &impl SyncExecutionGateway,
    order_id: OrderId,
) -> Result<()> {
    let events = exec.cancel(state, order_id)?;
    apply_account_events(state, events);
    Ok(())
}

/// Cancel `order_id` and place `intent` as its successor, mirroring the intent path's
/// risk-then-execute flow: failures become recorded rejections instead of aborting replay.
fn replace_order_sync(
    state: &mut GlobalState,
    risk: &RiskEngine,
    exec: &impl SyncExecutionGateway,
    order_id: OrderId,
    intent: &OrderIntent,
) {
    if let Err(error) = risk.validate(state, intent) {
        warn!(target: "athenas_pallas::engine", "replace risk: {error}");
        record_rejection(state, RejectionKind::Risk, intent, error.to_string());
        return;
    }
    match exec.replace(state, order_id, intent) {
        Ok(events) => apply_account_events(state, events),
        Err(error) => {
            error!(target: "athenas_pallas::engine", "replace execution: {error}");
            record_rejection(state, RejectionKind::Execution, intent, error.to_string());
        }
    }
}

fn cancel_all_sync(state: &mut GlobalState, exec: &impl SyncExecutionGateway) -> Result<()> {
    let events = exec.cancel_all(&state.snapshot())?;
    apply_account_events(state, events);
    Ok(())
}

fn dispatch_intent_sync(
    exec: &impl SyncExecutionGateway,
    state: &GlobalState,
    intent: &OrderIntent,
) -> Result<AccountEvents> {
    match intent.order_type {
        OrderType::Limit => exec.place_limit(state, intent),
        OrderType::Market => exec.place_market(state, intent),
        OrderType::StopMarket => exec.place_stop_market(state, intent),
        OrderType::StopLimit => exec.place_stop_limit(state, intent),
    }
}
