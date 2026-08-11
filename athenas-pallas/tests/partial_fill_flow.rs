//! Genuine partial fills: participation caps, time-in-force, OCO policy, cancel/replace.

use std::collections::HashMap;

use athenas_pallas::events::{
    AccountEvent, MarketEvent, OrderId, OrderIntent, OrderStatus, OrderType, Side, TimeInForce,
};
use athenas_pallas::execution::{
    OcoTrigger, PaperConfig, PaperExecution, ParticipationModel, SyncExecutionGateway,
};
use athenas_pallas::instrument::{Asset, InstrumentId, InstrumentRegistry};
use athenas_pallas::state::{GlobalState, InstrumentMeta};
use rust_decimal::Decimal;
use time::OffsetDateTime;

fn setup_l1(bid: u64, ask: u64) -> (GlobalState, InstrumentId) {
    let inst = InstrumentId::new("test", "BTCUSDT");
    let mut instruments = HashMap::new();
    instruments.insert(
        inst.clone(),
        InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
    );
    let mut balances = HashMap::new();
    balances.insert(Asset("USDT".into()), Decimal::from(1_000_000u64));
    balances.insert(Asset("BTC".into()), Decimal::from(1_000u64));
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.apply_market(&MarketEvent::BookL1 {
        instrument: inst.clone(),
        ts: OffsetDateTime::UNIX_EPOCH,
        bid: Decimal::from(bid),
        ask: Decimal::from(ask),
        provenance: None,
    });
    (state, inst)
}

fn bar(inst: &InstrumentId, low: u64, high: u64, volume: u64) -> MarketEvent {
    MarketEvent::Bar {
        instrument: inst.clone(),
        ts: OffsetDateTime::UNIX_EPOCH,
        open: Decimal::from(high),
        high: Decimal::from(high),
        low: Decimal::from(low),
        close: Decimal::from(high),
        volume: Decimal::from(volume),
    }
}

fn capped_execution(oco_trigger: OcoTrigger) -> PaperExecution {
    PaperExecution::new(PaperConfig {
        fee_bps: Decimal::ZERO,
        market_slippage_bps: Decimal::ZERO,
        participation: ParticipationModel::max_bar(Decimal::new(1, 1)).unwrap(),
        oco_trigger,
        ..PaperConfig::default()
    })
}

fn intent(inst: &InstrumentId, order_type: OrderType, price: Option<u64>, qty: u64) -> OrderIntent {
    OrderIntent {
        instrument: inst.clone(),
        side: Side::Buy,
        order_type,
        price: price.map(Decimal::from),
        stop_price: None,
        qty: Decimal::from(qty),
        client_order_id: None,
        oco_group: None,
        source: athenas_pallas::events::OrderIntentSource::User,
        strategy_id: None,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        leg_group: None,
        net_limit: None,
    }
}

fn apply(state: &mut GlobalState, events: athenas_pallas::execution::AccountEvents) {
    for event in events {
        state.apply_account(&event);
    }
}

fn fill_qtys(events: &[AccountEvent]) -> Vec<Decimal> {
    events
        .iter()
        .filter_map(|event| match event {
            AccountEvent::Fill { qty, .. } => Some(*qty),
            _ => None,
        })
        .collect()
}

#[test]
fn participation_cap_preserves_remainder_exactly() {
    let (mut state, inst) = setup_l1(100, 101);
    let exec = capped_execution(OcoTrigger::FullFill);
    // Resting buy limit at 95 for 25; every touched bar has volume 100 -> 10 per fill.
    let placed = exec
        .place_limit(&state, &intent(&inst, OrderType::Limit, Some(95), 25))
        .unwrap();
    apply(&mut state, placed);
    let order_id = state.open_orders.keys().next().cloned().unwrap();

    let mut filled = Vec::new();
    for _ in 0..3 {
        state.apply_market(&bar(&inst, 94, 100, 100));
        let events = exec.poll_after_market_instrument(&state, &inst).unwrap();
        filled.extend(fill_qtys(&events));
        let remainder_before = state
            .open_orders
            .get(&order_id)
            .map(|order| order.remaining_qty);
        apply(&mut state, events);
        // Every partial leaves the order resting with the exact reduced remainder.
        if let (Some(before), Some(order)) = (remainder_before, state.open_orders.get(&order_id)) {
            assert_eq!(
                order.remaining_qty,
                before - filled.last().copied().unwrap()
            );
            assert_eq!(order.status, OrderStatus::PartiallyFilled);
        }
    }

    assert_eq!(
        filled,
        vec![
            Decimal::from(10u64),
            Decimal::from(10u64),
            Decimal::from(5u64)
        ]
    );
    let final_remainder = state
        .open_orders
        .get(&order_id)
        .map_or(Decimal::ZERO, |order| order.remaining_qty);
    // Sum of child fills plus the final remainder reproduces the original quantity exactly.
    assert_eq!(
        filled.iter().copied().sum::<Decimal>() + final_remainder,
        Decimal::from(25u64)
    );
    assert!(state.open_orders.is_empty(), "fully filled order evicts");
}

#[test]
fn market_remainder_cancels_with_explicit_event() {
    let (mut state, inst) = setup_l1(100, 100);
    state.apply_market(&bar(&inst, 99, 101, 100));
    let exec = capped_execution(OcoTrigger::FullFill);

    let events = exec
        .place_market(&state, &intent(&inst, OrderType::Market, None, 50))
        .unwrap();

    assert_eq!(fill_qtys(&events), vec![Decimal::from(10u64)]);
    let cancel_remainder = events
        .iter()
        .find_map(|event| match event {
            AccountEvent::OrderUpdate {
                status: OrderStatus::Canceled,
                remaining_qty,
                ..
            } => Some(*remaining_qty),
            _ => None,
        })
        .expect("capped market order cancels its remainder explicitly");
    assert_eq!(cancel_remainder, Decimal::from(40u64));
    apply(&mut state, events);
    assert!(state.open_orders.is_empty(), "market orders never rest");
}

#[test]
fn fok_rejects_when_cap_below_qty() {
    let (mut state, inst) = setup_l1(100, 100);
    state.apply_market(&bar(&inst, 99, 101, 100));
    let exec = capped_execution(OcoTrigger::FullFill);
    let mut fok = intent(&inst, OrderType::Market, None, 50);
    fok.time_in_force = TimeInForce::Fok;

    let events = exec.place_market(&state, &fok).unwrap();

    assert!(fill_qtys(&events).is_empty(), "no partial execution");
    assert!(events.iter().any(|event| matches!(
        event,
        AccountEvent::OrderUpdate {
            status: OrderStatus::Rejected,
            ..
        }
    )));
    assert!(events
        .iter()
        .any(|event| matches!(event, AccountEvent::Rejection(_))));
    apply(&mut state, events);
    assert_eq!(state.execution_rejection_count, 1);
    assert!(state.open_orders.is_empty());
}

#[test]
fn ioc_fills_and_cancels_remainder() {
    let (mut state, inst) = setup_l1(100, 101);
    state.apply_market(&bar(&inst, 99, 102, 100));
    // Re-assert the touch: the bar refreshed synthetic L1 from its close.
    state.apply_market(&MarketEvent::BookL1 {
        instrument: inst.clone(),
        ts: OffsetDateTime::UNIX_EPOCH,
        bid: Decimal::from(100u64),
        ask: Decimal::from(101u64),
        provenance: None,
    });
    let exec = capped_execution(OcoTrigger::FullFill);

    // Crossing IOC limit: fills the capped quantity, cancels the rest.
    let mut crossing = intent(&inst, OrderType::Limit, Some(101), 50);
    crossing.time_in_force = TimeInForce::Ioc;
    let events = exec.place_limit(&state, &crossing).unwrap();
    assert_eq!(fill_qtys(&events), vec![Decimal::from(10u64)]);
    let cancel_remainder = events
        .iter()
        .find_map(|event| match event {
            AccountEvent::OrderUpdate {
                status: OrderStatus::Canceled,
                remaining_qty,
                ..
            } => Some(*remaining_qty),
            _ => None,
        })
        .expect("ioc cancels its remainder");
    assert_eq!(cancel_remainder, Decimal::from(40u64));
    apply(&mut state, events);
    assert!(state.open_orders.is_empty(), "ioc never rests");

    // Non-crossing IOC limit: cancels outright instead of resting.
    let mut resting = intent(&inst, OrderType::Limit, Some(90), 50);
    resting.time_in_force = TimeInForce::Ioc;
    let events = exec.place_limit(&state, &resting).unwrap();
    assert!(fill_qtys(&events).is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AccountEvent::OrderUpdate {
            status: OrderStatus::Canceled,
            ..
        }
    )));
    apply(&mut state, events);
    assert!(state.open_orders.is_empty());
}

fn place_oco_pair(state: &mut GlobalState, inst: &InstrumentId, exec: &PaperExecution) {
    for (price, qty) in [(95u64, 20u64), (90, 20)] {
        let mut order = intent(inst, OrderType::Limit, Some(price), qty);
        order.oco_group = Some("bracket".into());
        let events = exec.place_limit(state, &order).unwrap();
        apply(state, events);
    }
    assert_eq!(state.open_orders.len(), 2);
}

#[test]
fn oco_sibling_survives_partial_until_full_fill() {
    let (mut state, inst) = setup_l1(100, 101);
    let exec = capped_execution(OcoTrigger::FullFill);
    place_oco_pair(&mut state, &inst, &exec);

    // First touched bar partially fills the 95 leg only; the sibling must survive.
    state.apply_market(&bar(&inst, 94, 100, 100));
    let events = exec.poll_after_market_instrument(&state, &inst).unwrap();
    assert_eq!(fill_qtys(&events), vec![Decimal::from(10u64)]);
    apply(&mut state, events);
    assert_eq!(
        state.open_orders.len(),
        2,
        "partial fill must not cancel the OCO sibling under full_fill"
    );

    // The next touched bar completes the leg; only then does the sibling cancel.
    state.apply_market(&bar(&inst, 94, 100, 100));
    let events = exec.poll_after_market_instrument(&state, &inst).unwrap();
    assert_eq!(fill_qtys(&events), vec![Decimal::from(10u64)]);
    apply(&mut state, events);
    assert!(
        state.open_orders.is_empty(),
        "full fill cancels the sibling"
    );
}

#[test]
fn oco_first_fill_policy_cancels_sibling_on_partial() {
    let (mut state, inst) = setup_l1(100, 101);
    let exec = capped_execution(OcoTrigger::FirstFill);
    place_oco_pair(&mut state, &inst, &exec);

    state.apply_market(&bar(&inst, 94, 100, 100));
    let events = exec.poll_after_market_instrument(&state, &inst).unwrap();
    assert_eq!(fill_qtys(&events), vec![Decimal::from(10u64)]);
    apply(&mut state, events);

    // The partially filled leg keeps working; the untouched sibling is gone.
    assert_eq!(state.open_orders.len(), 1);
    let survivor = state.open_orders.values().next().unwrap();
    assert_eq!(survivor.status, OrderStatus::PartiallyFilled);
    assert_eq!(survivor.remaining_qty, Decimal::from(10u64));
    assert_eq!(survivor.price, Some(Decimal::from(95u64)));
}

#[test]
fn cancel_replace_preserves_lineage_and_determinism() {
    let (mut state, inst) = setup_l1(100, 101);
    let exec = PaperExecution::new(PaperConfig {
        fee_bps: Decimal::ZERO,
        market_slippage_bps: Decimal::ZERO,
        ..PaperConfig::default()
    });

    let placed = exec
        .place_limit(&state, &intent(&inst, OrderType::Limit, Some(95), 5))
        .unwrap();
    apply(&mut state, placed);
    let predecessor = OrderId::from_venue_u64(1);
    assert!(state.open_orders.contains_key(&predecessor));

    let events = exec
        .replace(
            &state,
            predecessor.clone(),
            &intent(&inst, OrderType::Limit, Some(96), 7),
        )
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        event,
        AccountEvent::OrderUpdate {
            id,
            status: OrderStatus::Canceled,
            ..
        } if *id == predecessor
    )));
    apply(&mut state, events);

    // The successor takes the next deterministic sequence id and records lineage.
    let successor = OrderId::from_venue_u64(2);
    assert_eq!(state.open_orders.len(), 1);
    let order = state.open_orders.get(&successor).expect("successor rests");
    assert_eq!(order.replaces, Some(predecessor));
    assert_eq!(order.price, Some(Decimal::from(96u64)));
    assert_eq!(order.remaining_qty, Decimal::from(7u64));
}
