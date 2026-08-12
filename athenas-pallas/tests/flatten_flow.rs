//! Flatten control path cancels then submits reduce-only market intents.

use athenas_pallas::dispatch_event_sync;
use athenas_pallas::events::{AccountEvent, ControlEvent, Event, MarketEvent, OrderIntent};
use athenas_pallas::events::{OrderId, OrderStatus, OrderType, Side};
use athenas_pallas::execution::{PaperConfig, PaperExecution};
use athenas_pallas::instrument::{Asset, InstrumentId};
use athenas_pallas::risk::{PauseCheck, RiskEngine};
use athenas_pallas::state::{GlobalState, InstrumentMeta, InstrumentRegistry};
use athenas_pallas::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use std::collections::HashMap;
use time::OffsetDateTime;

struct Quiet;

impl Strategy for Quiet {
    fn on_event(&mut self, _ctx: &StrategyContext<'_>, _event: &Event, _: &mut Vec<OrderIntent>) {}
}

#[test]
fn flatten_closes_position_when_paused() {
    let inst = InstrumentId::new("test", "BTCUSDT");
    let mut instruments = HashMap::new();
    instruments.insert(
        inst.clone(),
        InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
    );
    let mut balances = HashMap::new();
    balances.insert(Asset("USDT".into()), Decimal::new(10_000, 0));
    balances.insert(Asset("BTC".into()), Decimal::new(1, 3));

    let registry = InstrumentRegistry::from_instruments(instruments);
    let mut state = GlobalState::new(registry, balances);
    if let Some(ix) = state.registry.index_of(&inst) {
        state.positions[ix.0] = Decimal::new(1, 3);
    }
    state.apply_account(&AccountEvent::OrderUpdate {
        id: OrderId::from_venue_u64(1),
        instrument: inst.clone(),
        side: Side::Buy,
        order_type: OrderType::Limit,
        price: Some(Decimal::ONE),
        stop_price: None,
        remaining_qty: Decimal::ONE,
        original_qty: Decimal::ONE,
        status: OrderStatus::Open,
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        time_in_force: athenas_pallas::events::TimeInForce::Gtc,
        reduce_only: false,
        replaces: None,
        leg_group: None,
        placed_at: time::OffsetDateTime::UNIX_EPOCH,
    });
    state.paused = true;

    let mut strat = Quiet;
    let risk = RiskEngine::new(vec![Box::new(PauseCheck)]);
    let exec = PaperExecution::new(PaperConfig::default());
    let mut intents = Vec::new();

    let ts = OffsetDateTime::now_utc();
    dispatch_event_sync(
        &mut state,
        &mut strat,
        &risk,
        &exec,
        Event::Market(MarketEvent::BookL1 {
            instrument: inst.clone(),
            ts,
            bid: Decimal::new(40_000, 0),
            ask: Decimal::new(40_010, 0),
            provenance: None,
        }),
        &mut intents,
    )
    .unwrap();

    dispatch_event_sync(
        &mut state,
        &mut strat,
        &risk,
        &exec,
        Event::Control(ControlEvent::Flatten),
        &mut intents,
    )
    .unwrap();

    assert!(state.position_qty(&inst).abs() < Decimal::new(1, 6));
    assert!(state.open_orders.is_empty());
}

fn spot_meta(base: &str) -> InstrumentMeta {
    InstrumentMeta::spot(Asset(base.into()), Asset("USDT".into()))
}

/// Two-position flatten where the second close is only fundable with the first close's
/// proceeds: a long AAAUSDT whose sale pays for buying back the short BBBUSDT. Pins that
/// closes run in registry order and that each close reads the live balances the previous
/// close's fill wrote.
#[test]
fn flatten_second_close_reads_first_close_proceeds() {
    let long = InstrumentId::new("test", "AAAUSDT");
    let short = InstrumentId::new("test", "BBBUSDT");
    let mut instruments = HashMap::new();
    instruments.insert(long.clone(), spot_meta("AAA"));
    instruments.insert(short.clone(), spot_meta("BBB"));
    let mut balances = HashMap::new();
    // Not enough quote to buy back the short (~100 plus slippage and fees) on its own.
    balances.insert(Asset("USDT".into()), Decimal::from(50u64));
    balances.insert(Asset("AAA".into()), Decimal::ONE);
    balances.insert(Asset("BBB".into()), Decimal::NEGATIVE_ONE);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    let ts = OffsetDateTime::now_utc();
    state.last_event_ts = Some(ts);
    let long_ix = state.registry.index_of(&long).unwrap().0;
    let short_ix = state.registry.index_of(&short).unwrap().0;
    state.positions[long_ix] = Decimal::ONE;
    state.positions[short_ix] = Decimal::NEGATIVE_ONE;
    state.l1[long_ix] = Some((ts, Decimal::from(100u64), Decimal::from(100u64)));
    state.l1[short_ix] = Some((ts, Decimal::from(100u64), Decimal::from(100u64)));

    let mut strat = Quiet;
    let risk = RiskEngine::default();
    let exec = PaperExecution::new(PaperConfig::default());
    let mut intents = Vec::new();
    dispatch_event_sync(
        &mut state,
        &mut strat,
        &risk,
        &exec,
        Event::Control(ControlEvent::Flatten),
        &mut intents,
    )
    .unwrap();

    // Hand-constructed expectation: sell the long first (registry order), then buy back
    // the short with the proceeds; no rejection on either leg.
    assert_eq!(state.fill_log.len(), 2);
    assert_eq!(state.fill_log[0].instrument, long);
    assert_eq!(state.fill_log[0].side, Side::Sell);
    assert_eq!(state.fill_log[0].qty, "1");
    assert_eq!(state.fill_log[1].instrument, short);
    assert_eq!(state.fill_log[1].side, Side::Buy);
    assert_eq!(state.fill_log[1].qty, "1");
    assert_eq!(state.positions[long_ix], Decimal::ZERO);
    assert_eq!(state.positions[short_ix], Decimal::ZERO);
    assert!(state.rejection_log.is_empty(), "{:?}", state.rejection_log);
    assert_eq!(state.risk_rejection_count, 0);
    assert_eq!(state.execution_rejection_count, 0);
}

/// CancelAll removes every resting order without touching positions or writing fills.
#[test]
fn cancel_all_clears_resting_orders_only() {
    let inst = InstrumentId::new("test", "AAAUSDT");
    let mut instruments = HashMap::new();
    instruments.insert(inst.clone(), spot_meta("AAA"));
    let mut balances = HashMap::new();
    balances.insert(Asset("USDT".into()), Decimal::from(10_000u64));
    balances.insert(Asset("AAA".into()), Decimal::ONE);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    let ts = OffsetDateTime::now_utc();
    state.last_event_ts = Some(ts);
    let ix = state.registry.index_of(&inst).unwrap().0;
    state.positions[ix] = Decimal::ONE;
    state.l1[ix] = Some((ts, Decimal::from(100u64), Decimal::from(100u64)));
    for venue_id in 1..=2u64 {
        state.apply_account(&AccountEvent::OrderUpdate {
            id: OrderId::from_venue_u64(venue_id),
            instrument: inst.clone(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            price: Some(Decimal::from(90u64)),
            stop_price: None,
            remaining_qty: Decimal::ONE,
            original_qty: Decimal::ONE,
            status: OrderStatus::Open,
            client_order_id: None,
            oco_group: None,
            strategy_id: None,
            time_in_force: athenas_pallas::events::TimeInForce::Gtc,
            reduce_only: false,
            replaces: None,
            leg_group: None,
            placed_at: OffsetDateTime::UNIX_EPOCH,
        });
    }
    assert_eq!(state.open_orders.len(), 2);

    let mut strat = Quiet;
    let risk = RiskEngine::default();
    let exec = PaperExecution::new(PaperConfig::default());
    let mut intents = Vec::new();
    dispatch_event_sync(
        &mut state,
        &mut strat,
        &risk,
        &exec,
        Event::Control(ControlEvent::CancelAll),
        &mut intents,
    )
    .unwrap();

    assert!(state.open_orders.is_empty());
    assert_eq!(state.positions[ix], Decimal::ONE, "position untouched");
    assert!(state.fill_log.is_empty(), "cancel-all must not fill");
    assert!(state.rejection_log.is_empty());
}
