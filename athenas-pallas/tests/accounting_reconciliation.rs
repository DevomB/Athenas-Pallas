//! Shared accounting foundation: balances, positions, rolls, and lifecycle settlements must
//! tell one story.

mod common;

use athenas_pallas::backtest::lifecycle::apply_bar_lifecycle;
use athenas_pallas::backtest::{BacktestConfig, BacktestRunner, DataFormat};
use athenas_pallas::execution::OptionsPolicy;
use athenas_pallas::instrument::{
    apply_scheduled_roll, Asset, AssetClass, DatedContractLeg, DatedFuturesRollPolicy,
    InstrumentId, InstrumentMeta, InstrumentRegistry, OptionContractMeta, OptionExerciseStyle,
    OptionKind, RollLedger, RollTransition,
};
use athenas_pallas::state::options::OPTION_EXERCISE_CASH_SIMULATION_MODEL;
use athenas_pallas::state::{CashFlowKind, GlobalState};
use athenas_pallas::types::StrategyId;
use rust_decimal::Decimal;
use std::collections::HashMap;
use time::macros::datetime;

fn run_and_reconcile(cfg: &BacktestConfig) {
    // `settle_bar` calls `GlobalState::debug_assert_reconciled` after every bar in debug
    // builds, so a completed run is itself the invariant check.
    let report = BacktestRunner::run_buy_and_hold(cfg).expect("run");
    assert!(report.fill_count >= 1);
    let qty: Decimal = report.final_positions[0].qty.parse().expect("qty");
    assert!(qty > Decimal::ZERO, "buy-and-hold should hold a position");
}

#[test]
fn positions_match_balances_after_full_replay() {
    let example = BacktestConfig {
        data_path: common::fixture("EXAMPLE_1d.csv"),
        data_format: DataFormat::Ohlcv,
        instrument: InstrumentId::new("test", "EXAMPLE"),
        asset_class: AssetClass::Equity,
        balances: HashMap::from([(Asset::new("USD"), Decimal::new(10_000, 0))]),
        ..BacktestConfig::default()
    };
    run_and_reconcile(&example);

    let crypto = BacktestConfig {
        data_path: common::fixture("BTCUSDT_1d.csv"),
        data_format: DataFormat::Ohlcv,
        instrument: common::crypto_fixture_instrument(),
        asset_class: AssetClass::Crypto,
        base_asset: Some("BTC".into()),
        quote_asset: Some("USDT".into()),
        balances: HashMap::from([(Asset::new("USDT"), Decimal::new(10_000, 0))]),
        ..BacktestConfig::default()
    };
    run_and_reconcile(&crypto);
}

fn es_leg_meta(expiry: &str) -> InstrumentMeta {
    InstrumentMeta::future(
        "ES",
        "USD",
        Decimal::from(50u64),
        Decimal::new(25, 2),
        Some(Decimal::ONE),
        Some(expiry.into()),
    )
}

fn es_two_leg_policy(front: &InstrumentId, back: &InstrumentId) -> DatedFuturesRollPolicy {
    DatedFuturesRollPolicy {
        root: "ES".into(),
        legs: vec![
            DatedContractLeg {
                instrument: front.clone(),
                contract_multiplier: Decimal::from(50u64),
                expiry: Some("2024-12-20".into()),
            },
            DatedContractLeg {
                instrument: back.clone(),
                contract_multiplier: Decimal::from(50u64),
                expiry: Some("2025-03-21".into()),
            },
        ],
        transitions: vec![RollTransition {
            roll_at: datetime!(2024-12-13 0:00 UTC),
            from: front.clone(),
            to: back.clone(),
        }],
    }
}

/// Long one front contract from 5000, with the base balances a fill would have written.
fn es_two_leg_state(front: &InstrumentId, back: &InstrumentId) -> GlobalState {
    let mut map = HashMap::new();
    // Fill settlement keeps base balances in step with positions; per-leg base assets keep
    // the two contracts' inventories distinct.
    let mut front_meta = es_leg_meta("2024-12-20");
    front_meta.base = Asset::new("ESZ4");
    let mut back_meta = es_leg_meta("2025-03-21");
    back_meta.base = Asset::new("ESH5");
    map.insert(front.clone(), front_meta);
    map.insert(back.clone(), back_meta);
    let registry = InstrumentRegistry::from_instruments(map);
    let balances = HashMap::from([
        (Asset::new("USD"), Decimal::from(100_000u64)),
        (Asset::new("ESZ4"), Decimal::ONE),
    ]);
    let mut state = GlobalState::new(registry, balances);
    let front_ix = state.registry.index_of(front).unwrap().0;
    state.positions[front_ix] = Decimal::ONE;
    state.average_entry_price[front_ix] = Some(Decimal::from(5000u64));
    state
}

#[test]
fn roll_updates_base_balances_and_strategy_positions() {
    let front = InstrumentId::new("cme", "ESZ4");
    let back = InstrumentId::new("cme", "ESH5");
    let policy = es_two_leg_policy(&front, &back);
    let mut state = es_two_leg_state(&front, &back);
    let front_ix = state.registry.index_of(&front).unwrap().0;
    let back_ix = state.registry.index_of(&back).unwrap().0;
    let sleeve = StrategyId::new("trend");
    state
        .strategy_positions
        .insert((front_ix, sleeve.clone()), Decimal::ONE);

    let mut ledger = RollLedger::default();
    apply_scheduled_roll(
        &mut state,
        &mut ledger,
        &policy,
        datetime!(2024-12-13 0:00 UTC),
        Decimal::from(5100u64),
        Decimal::from(5110u64),
    )
    .expect("roll")
    .expect("recorded");

    // Base balances follow the close/open legs the way fills would have.
    assert_eq!(
        state.balances.get(&Asset::new("ESZ4")).copied(),
        Some(Decimal::ZERO)
    );
    assert_eq!(
        state.balances.get(&Asset::new("ESH5")).copied(),
        Some(Decimal::ONE)
    );
    // Strategy attribution rides the roll onto the new leg.
    assert_eq!(
        state.strategy_positions.get(&(front_ix, sleeve.clone())),
        None
    );
    assert_eq!(
        state.strategy_positions.get(&(back_ix, sleeve)).copied(),
        Some(Decimal::ONE)
    );
    // Realized PnL moved cash through the ledger: (5100 - 5000) * 1 * 50.
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied(),
        Some(Decimal::from(105_000u64))
    );
    let flows = state.cash_flows.records();
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0].kind, CashFlowKind::RollPnl);
    assert_eq!(flows[0].amount, Decimal::from(5_000u64));
    assert_eq!(flows[0].model, "close_open_roll");
}

#[test]
fn lifecycle_settles_once_and_writes_blotter_rows() {
    let underlying = InstrumentId::new("test", "SPY");
    let option = InstrumentId::new("test", "CALL100");
    let mut map = HashMap::from([(underlying.clone(), InstrumentMeta::spot("SPY", "USD"))]);
    map.insert(
        option.clone(),
        InstrumentMeta::option_meta(
            "CALL100",
            "USD",
            OptionContractMeta {
                contract_multiplier: Decimal::from(100u64),
                tick_size: Decimal::new(1, 2),
                margin_initial_rate: None,
                expiry: "2024-06-03".into(),
                expiry_ts: datetime!(2024-06-03 20:00:00 UTC),
                exercise_style: OptionExerciseStyle::European,
                settlement: athenas_pallas::instrument::OptionSettlement::Cash,
                deliverable_qty: None,
                premium_currency: Asset::new("USD"),
                auto_exercise_threshold: Decimal::new(1, 2),
                kind: OptionKind::Call,
                strike: Decimal::from(100u64),
                underlying: underlying.clone(),
                effective_ts: time::OffsetDateTime::UNIX_EPOCH,
                provenance: "test".into(),
            },
        ),
    );
    let balances = HashMap::from([
        (Asset::new("USD"), Decimal::from(10_000u64)),
        (Asset::new("CALL100"), Decimal::ONE),
    ]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(map), balances);
    let expiry_ts = datetime!(2024-06-03 20:00:00 UTC);
    let option_ix = state.registry.index_of(&option).unwrap().0;
    let underlying_ix = state.registry.index_of(&underlying).unwrap().0;
    state.positions[option_ix] = Decimal::ONE;
    state.l1[option_ix] = Some((expiry_ts, Decimal::ONE, Decimal::ONE));
    state.l1[underlying_ix] = Some((expiry_ts, Decimal::from(120u64), Decimal::from(120u64)));

    apply_bar_lifecycle(&mut state, expiry_ts, &OptionsPolicy::default());

    // Intrinsic 20 * qty 1 * multiplier 100 = 2000 cash, position closed with a signed delta.
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied(),
        Some(Decimal::from(12_000u64))
    );
    assert_eq!(state.positions[option_ix], Decimal::ZERO);
    assert_eq!(
        state.balances.get(&Asset::new("CALL100")).copied(),
        Some(Decimal::ZERO)
    );
    state.debug_assert_reconciled();
    let expiry_fills: Vec<_> = state
        .fill_log
        .iter()
        .filter(|f| f.simulation_model.as_deref() == Some(OPTION_EXERCISE_CASH_SIMULATION_MODEL))
        .cloned()
        .collect();
    assert_eq!(expiry_fills.len(), 1, "exactly one blotter row");
    assert_eq!(expiry_fills[0].qty, "1");
    assert_eq!(expiry_fills[0].price, "20");
    let flows = state.cash_flows.records();
    assert_eq!(flows.len(), 1, "exactly one cash-flow record");
    assert_eq!(flows[0].kind, CashFlowKind::OptionSettlement);
    assert_eq!(flows[0].model, "european_cash_intrinsic");
    assert_eq!(flows[0].amount, Decimal::from(2_000u64));

    // Re-running settlement must not double-apply: the position is flat, so the expired row
    // is skipped entirely.
    apply_bar_lifecycle(&mut state, expiry_ts, &OptionsPolicy::default());
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied(),
        Some(Decimal::from(12_000u64))
    );
    assert_eq!(state.fill_log.len(), expiry_fills.len());
    assert_eq!(state.cash_flows.len(), 1);
}

#[test]
fn shared_base_asset_registry_rejected() {
    let cfg = BacktestConfig {
        data_path: common::fixture("EXAMPLE_1d.csv"),
        data_format: DataFormat::Ohlcv,
        instrument: InstrumentId::new("nyse", "AAPL"),
        asset_class: AssetClass::Equity,
        base_asset: Some("AAPL".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([(Asset::new("USD"), Decimal::new(10_000, 0))]),
        extra_instruments: vec![athenas_pallas::backtest::ExtraInstrument {
            instrument: InstrumentId::new("nasdaq", "AAPL"),
            asset_class: AssetClass::Equity,
            lot_size: None,
            tick_size: None,
            contract_multiplier: None,
            expiry: None,
            margin_initial_rate: None,
            option: Default::default(),
            economics: Default::default(),
            data_path: None,
            data_format: None,
        }],
        ..BacktestConfig::default()
    };
    let error = BacktestRunner::run_buy_and_hold(&cfg)
        .expect_err("shared cash-regime base must be rejected")
        .to_string();
    assert!(error.contains("share base asset"), "{error}");
    assert!(error.contains("nyse:AAPL"), "{error}");
    assert!(error.contains("nasdaq:AAPL"), "{error}");
}
