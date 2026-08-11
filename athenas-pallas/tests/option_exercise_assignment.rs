//! Executable listed options: exercise, assignment, worthless expiry, cash and physical
//! settlement, the expiry placement gate, American early exercise, and the named
//! `cash_settle_intrinsic` shortfall fallback. Every expected number is hand-computed in
//! the test body.

use athenas_pallas::backtest::lifecycle::apply_bar_lifecycle;
use athenas_pallas::events::{MarketEvent, OrderIntent, OrderType, Side};
use athenas_pallas::execution::{
    OptionsPolicy, PaperConfig, PaperExecution, ScheduledAssignment, SyncExecutionGateway,
};
use athenas_pallas::instrument::{
    Asset, InstrumentId, InstrumentMeta, InstrumentRegistry, OptionContractMeta,
    OptionExerciseStyle, OptionKind, OptionSettlement,
};
use athenas_pallas::state::options::{exercise_option, OptionEventKind};
use athenas_pallas::state::{CashFlowKind, GlobalState};
use rust_decimal::Decimal;
use std::collections::HashMap;
use time::macros::datetime;
use time::OffsetDateTime;

const EXPIRY: OffsetDateTime = datetime!(2024-06-21 20:00:00 UTC);
const BEFORE_EXPIRY: OffsetDateTime = datetime!(2024-06-20 15:00:00 UTC);

/// One option leg registered against the shared `test:SPY` underlying.
struct Leg {
    symbol: &'static str,
    kind: OptionKind,
    strike: u64,
    style: OptionExerciseStyle,
    settlement: OptionSettlement,
    deliverable: Option<u64>,
    qty: Decimal,
}

impl Leg {
    fn cash(symbol: &'static str, kind: OptionKind, strike: u64, qty: Decimal) -> Self {
        Self {
            symbol,
            kind,
            strike,
            style: OptionExerciseStyle::European,
            settlement: OptionSettlement::Cash,
            deliverable: None,
            qty,
        }
    }

    fn physical(symbol: &'static str, kind: OptionKind, strike: u64, qty: Decimal) -> Self {
        Self {
            deliverable: Some(100),
            settlement: OptionSettlement::Physical,
            ..Self::cash(symbol, kind, strike, qty)
        }
    }

    fn american(self) -> Self {
        Self {
            style: OptionExerciseStyle::American,
            ..self
        }
    }

    fn contract(&self, underlying: &InstrumentId) -> OptionContractMeta {
        OptionContractMeta {
            contract_multiplier: Decimal::from(100u64),
            tick_size: Decimal::new(1, 2),
            margin_initial_rate: None,
            expiry: "2024-06-21".into(),
            expiry_ts: EXPIRY,
            exercise_style: self.style,
            settlement: self.settlement,
            deliverable_qty: self.deliverable.map(Decimal::from),
            premium_currency: Asset::new("USD"),
            auto_exercise_threshold: Decimal::new(1, 2),
            kind: self.kind,
            strike: Decimal::from(self.strike),
            underlying: underlying.clone(),
            effective_ts: OffsetDateTime::UNIX_EPOCH,
            provenance: "test".into(),
        }
    }
}

fn spy() -> InstrumentId {
    InstrumentId::new("test", "SPY")
}

fn id(symbol: &str) -> InstrumentId {
    InstrumentId::new("test", symbol)
}

/// State with `test:SPY` marked at `underlying_px`, `usd` cash, and the given option legs
/// (positions mirrored into base balances, marks at `ts`).
fn option_state(ts: OffsetDateTime, underlying_px: u64, usd: u64, legs: &[Leg]) -> GlobalState {
    let underlying = spy();
    let mut map = HashMap::from([(underlying.clone(), InstrumentMeta::spot("SPY", "USD"))]);
    for leg in legs {
        map.insert(
            id(leg.symbol),
            InstrumentMeta::option_meta(leg.symbol, "USD", leg.contract(&underlying)),
        );
    }
    let mut balances = HashMap::from([(Asset::new("USD"), Decimal::from(usd))]);
    for leg in legs {
        balances.insert(Asset::new(leg.symbol), leg.qty);
    }
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(map), balances);
    let underlying_ix = state.registry.index_of(&underlying).unwrap().0;
    let px = Decimal::from(underlying_px);
    state.l1[underlying_ix] = Some((ts, px, px));
    for leg in legs {
        let ix = state.registry.index_of(&id(leg.symbol)).unwrap().0;
        state.positions[ix] = leg.qty;
        state.l1[ix] = Some((ts, Decimal::ONE, Decimal::ONE));
    }
    state.last_event_ts = Some(ts);
    state
}

fn usd(state: &GlobalState) -> Decimal {
    state
        .balances
        .get(&Asset::new("USD"))
        .copied()
        .unwrap_or(Decimal::ZERO)
}

fn simulation_models(state: &GlobalState) -> Vec<String> {
    state
        .fill_log
        .iter()
        .filter_map(|fill| fill.simulation_model.clone())
        .collect()
}

#[test]
fn worthless_expiry_records_zero_settlement() {
    // Underlying at 100 vs strike 100: intrinsic 0 < threshold 0.01 -> worthless.
    let mut state = option_state(
        EXPIRY,
        100,
        10_000,
        &[Leg::cash("CALL100", OptionKind::Call, 100, Decimal::ONE)],
    );
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());

    assert_eq!(usd(&state), Decimal::from(10_000u64), "zero cash moved");
    assert!(state.cash_flows.is_empty(), "no zero-amount noise records");
    assert!(state.positions.iter().all(Decimal::is_zero));
    assert_eq!(
        simulation_models(&state),
        vec!["option_expired_worthless".to_string()]
    );
    assert_eq!(state.fill_log[0].price, "0");
    let events = &state.options.events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, OptionEventKind::WorthlessExpiry);
    assert_eq!(events[0].qty, Decimal::ONE);
    assert_eq!(events[0].intrinsic, Decimal::ZERO);
    assert_eq!(events[0].model, "intrinsic_below_threshold");
    state.debug_assert_reconciled();
}

#[test]
fn cash_exercise_exact_cash() {
    // Long 2 calls struck 100, underlying 120: intrinsic 20 x 2 x 100 = +4000.
    let mut state = option_state(
        EXPIRY,
        120,
        10_000,
        &[Leg::cash(
            "CALL100",
            OptionKind::Call,
            100,
            Decimal::from(2u64),
        )],
    );
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());

    assert_eq!(usd(&state), Decimal::from(14_000u64));
    let flows = state.cash_flows.records();
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0].kind, CashFlowKind::OptionSettlement);
    assert_eq!(flows[0].amount, Decimal::from(4_000u64));
    assert_eq!(flows[0].model, "european_cash_intrinsic");
    assert_eq!(
        simulation_models(&state),
        vec!["option_exercise_cash".to_string()]
    );
    assert_eq!(state.fill_log[0].qty, "2");
    assert_eq!(state.fill_log[0].price, "20");
    assert_eq!(state.options.events[0].kind, OptionEventKind::Exercise);
    assert_eq!(state.options.events[0].settlement, "cash");
    state.debug_assert_reconciled();
}

#[test]
fn physical_exercise_exact_deliverable_and_cash() {
    // Long 1 physical call struck 90 (100 shares/contract), underlying 120, cash 10_000:
    // delivery buys 100 SPY at 90 -> cash 10_000 - 9_000 = 1_000, SPY inventory +100.
    let mut state = option_state(
        EXPIRY,
        120,
        10_000,
        &[Leg::physical("CALL90", OptionKind::Call, 90, Decimal::ONE)],
    );
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());

    assert_eq!(usd(&state), Decimal::from(1_000u64));
    assert_eq!(
        state.balances.get(&Asset::new("SPY")).copied(),
        Some(Decimal::from(100u64))
    );
    let spy_ix = state.registry.index_of(&spy()).unwrap().0;
    assert_eq!(state.positions[spy_ix], Decimal::from(100u64));
    // No cash-flow record: the intrinsic transfers through the delivery price itself.
    assert!(state.cash_flows.is_empty());
    // Underlying delivery fill at the strike plus the option close row, both named.
    let models = simulation_models(&state);
    assert_eq!(
        models,
        vec![
            "option_exercise_physical".to_string(),
            "option_exercise_physical".to_string()
        ]
    );
    assert_eq!(state.fill_log[0].instrument, spy());
    assert_eq!(state.fill_log[0].qty, "100");
    assert_eq!(state.fill_log[0].price, "90");
    assert_eq!(state.fill_log[1].instrument, id("CALL90"));
    assert_eq!(state.fill_log[1].price, "30", "intrinsic on the close row");
    assert_eq!(state.options.events[0].settlement, "physical");
    state.debug_assert_reconciled();
}

#[test]
fn short_call_assignment_mirrors_exercise() {
    // Short 1 call struck 100, underlying 120: the rational counterparty exercises
    // (same 0.01 threshold), so assignment pays out intrinsic: -20 x 1 x 100 = -2000.
    let mut state = option_state(
        EXPIRY,
        120,
        10_000,
        &[Leg::cash(
            "CALL100",
            OptionKind::Call,
            100,
            Decimal::NEGATIVE_ONE,
        )],
    );
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());

    assert_eq!(usd(&state), Decimal::from(8_000u64));
    assert_eq!(
        state.cash_flows.records()[0].amount,
        Decimal::from(-2_000i64)
    );
    assert_eq!(
        simulation_models(&state),
        vec!["option_assignment_cash".to_string()]
    );
    assert_eq!(state.fill_log[0].side, Side::Buy, "closing a short");
    assert_eq!(state.options.events[0].kind, OptionEventKind::Assignment);
    assert!(state.positions.iter().all(Decimal::is_zero));
    state.debug_assert_reconciled();
}

fn market_buy(instrument: InstrumentId) -> OrderIntent {
    OrderIntent {
        instrument,
        side: Side::Buy,
        order_type: OrderType::Market,
        price: None,
        stop_price: None,
        qty: Decimal::ONE,
        client_order_id: None,
        oco_group: None,
        source: athenas_pallas::events::OrderIntentSource::User,
        time_in_force: Default::default(),
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    }
}

#[test]
fn expired_option_orders_rejected() {
    let legs = [Leg::cash("CALL100", OptionKind::Call, 100, Decimal::ZERO)];
    let gateway = PaperExecution::new(PaperConfig::default());

    // Placement strictly before expiry_ts is accepted.
    let mut open_state = option_state(BEFORE_EXPIRY, 120, 10_000, &legs);
    open_state.apply_market(&MarketEvent::BookL1 {
        instrument: id("CALL100"),
        ts: BEFORE_EXPIRY,
        bid: Decimal::ONE,
        ask: Decimal::ONE,
        provenance: None,
    });
    assert!(gateway
        .place_market(&open_state, &market_buy(id("CALL100")))
        .is_ok());

    // State time at (or past) expiry_ts rejects placement with the expiry named.
    let expired_state = option_state(EXPIRY, 120, 10_000, &legs);
    let error = gateway
        .place_market(&expired_state, &market_buy(id("CALL100")))
        .unwrap_err()
        .to_string();
    assert!(error.contains("instrument expired"), "{error}");
    assert!(error.contains("2024-06-21"), "{error}");

    // Non-option rows are untouched by the gate.
    assert!(gateway
        .place_market(&expired_state, &market_buy(spy()))
        .is_ok());
}

#[test]
fn exercise_settles_once() {
    let mut state = option_state(
        EXPIRY,
        120,
        10_000,
        &[Leg::cash(
            "CALL100",
            OptionKind::Call,
            100,
            Decimal::from(2u64),
        )],
    );
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());

    assert_eq!(
        usd(&state),
        Decimal::from(14_000u64),
        "settled exactly once"
    );
    assert_eq!(state.fill_log.len(), 1);
    assert_eq!(state.cash_flows.len(), 1);
    assert_eq!(state.options.events.len(), 1);
}

#[test]
fn american_early_exercise_intent_and_scheduled_assignment() {
    // Early exercise: long 2 American calls struck 100, underlying 115, before expiry.
    let mut state = option_state(
        BEFORE_EXPIRY,
        115,
        10_000,
        &[Leg::cash("CALL100", OptionKind::Call, 100, Decimal::from(2u64)).american()],
    );
    exercise_option(&mut state, BEFORE_EXPIRY, &id("CALL100"), Decimal::ONE).unwrap();
    // Intrinsic 15 x 1 x 100 = +1500; one contract stays open.
    assert_eq!(usd(&state), Decimal::from(11_500u64));
    assert_eq!(
        state.cash_flows.records()[0].model,
        "american_cash_intrinsic"
    );
    let call_ix = state.registry.index_of(&id("CALL100")).unwrap().0;
    assert_eq!(state.positions[call_ix], Decimal::ONE);
    assert_eq!(state.options.events[0].kind, OptionEventKind::EarlyExercise);
    state.debug_assert_reconciled();

    // Validation failures are hard errors naming the cause.
    let error = exercise_option(&mut state, BEFORE_EXPIRY, &id("CALL100"), Decimal::TEN)
        .unwrap_err()
        .to_string();
    assert!(error.contains("exceeds long position"), "{error}");
    let mut european = option_state(
        BEFORE_EXPIRY,
        115,
        10_000,
        &[Leg::cash("CALL100", OptionKind::Call, 100, Decimal::ONE)],
    );
    let error = exercise_option(&mut european, BEFORE_EXPIRY, &id("CALL100"), Decimal::ONE)
        .unwrap_err()
        .to_string();
    assert!(error.contains("requires American style"), "{error}");

    // Scheduled assignment: short 3 American puts struck 100, underlying 90; the explicit
    // schedule assigns 2 -> intrinsic 10 x (-2) x 100 = -2000, one contract stays short.
    let mut short_state = option_state(
        BEFORE_EXPIRY,
        90,
        10_000,
        &[Leg::cash("PUT100", OptionKind::Put, 100, Decimal::from(-3i64)).american()],
    );
    let policy = OptionsPolicy {
        assignments: vec![ScheduledAssignment {
            instrument: id("PUT100"),
            date: BEFORE_EXPIRY.date(),
            qty: Decimal::from(2u64),
        }],
        ..OptionsPolicy::default()
    };
    apply_bar_lifecycle(&mut short_state, BEFORE_EXPIRY, &policy);
    assert_eq!(usd(&short_state), Decimal::from(8_000u64));
    let put_ix = short_state.registry.index_of(&id("PUT100")).unwrap().0;
    assert_eq!(short_state.positions[put_ix], Decimal::NEGATIVE_ONE);
    assert_eq!(
        short_state.options.events[0].kind,
        OptionEventKind::ScheduledAssignment
    );
    assert_eq!(short_state.options.events[0].qty, Decimal::from(2u64));
    // Without a schedule, shorts are never early-assigned: same state, default policy.
    let mut unassigned = option_state(
        BEFORE_EXPIRY,
        90,
        10_000,
        &[Leg::cash("PUT100", OptionKind::Put, 100, Decimal::from(-3i64)).american()],
    );
    apply_bar_lifecycle(&mut unassigned, BEFORE_EXPIRY, &OptionsPolicy::default());
    assert_eq!(usd(&unassigned), Decimal::from(10_000u64));
    assert!(unassigned.options.events.is_empty());
}

#[test]
fn exercise_shortfall_falls_back_to_cash_named() {
    // Long 1 physical call struck 90 but only 500 cash: the 9_000 delivery leg cannot be
    // funded, so the NAMED cash_settle_intrinsic fallback pays intrinsic 30 x 100 = 3000.
    let mut state = option_state(
        EXPIRY,
        120,
        500,
        &[Leg::physical("CALL90", OptionKind::Call, 90, Decimal::ONE)],
    );
    apply_bar_lifecycle(&mut state, EXPIRY, &OptionsPolicy::default());

    assert_eq!(usd(&state), Decimal::from(3_500u64));
    assert!(
        state
            .balances
            .get(&Asset::new("SPY"))
            .copied()
            .unwrap_or_default()
            .is_zero(),
        "no partial delivery"
    );
    let flows = state.cash_flows.records();
    assert_eq!(flows[0].model, "cash_settle_intrinsic");
    assert_eq!(flows[0].amount, Decimal::from(3_000u64));
    assert_eq!(
        simulation_models(&state),
        vec!["option_exercise_cash".to_string()]
    );
    assert_eq!(state.options.events[0].settlement, "physical");
    assert_eq!(state.options.events[0].model, "cash_settle_intrinsic");
    state.debug_assert_reconciled();
}
