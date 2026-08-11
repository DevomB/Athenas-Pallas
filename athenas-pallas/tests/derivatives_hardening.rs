//! Derivatives economics hardening: strict-mode fail-closed validation, historical perp
//! funding, maintenance tiers, liquidation fees, dated-futures expiry settlement, daily
//! variation margin, and FX financing — every expected number hand-computed.

use athenas_pallas::backtest::config::{instrument_meta_from_config, validate_instruments};
use athenas_pallas::backtest::lifecycle::apply_bar_lifecycle;
use athenas_pallas::backtest::{
    BacktestConfig, BacktestRunner, DataFormat, EconomicsMode, EconomicsRuntime,
    InstrumentEconomics, VariationMarginModel,
};
use athenas_pallas::events::{Event, OrderIntent, OrderIntentSource, OrderType, Side};
use athenas_pallas::execution::OptionsPolicy;
use athenas_pallas::instrument::{
    maintenance_margin, Asset, AssetClass, FuturesSettlement, InstrumentId, InstrumentMeta,
    MarginTier,
};
use athenas_pallas::state::{CashFlowKind, GlobalState, InstrumentRegistry};
use athenas_pallas::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use time::macros::datetime;

/// Market-buys one unit on each listed bar ordinal (1-based; fills at the next bar open).
struct BuyOnBars {
    instrument: InstrumentId,
    buy_bars: Vec<usize>,
    bars_seen: usize,
}

impl Strategy for BuyOnBars {
    fn on_event(&mut self, _: &StrategyContext<'_>, event: &Event, out: &mut Vec<OrderIntent>) {
        if !matches!(
            event,
            Event::Market(athenas_pallas::events::MarketEvent::Bar { .. })
        ) {
            return;
        }
        self.bars_seen += 1;
        if !self.buy_bars.contains(&self.bars_seen) {
            return;
        }
        out.push(OrderIntent {
            instrument: self.instrument.clone(),
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        });
    }
}

fn temp_file(label: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("pallas-{label}-{}.csv", uuid::Uuid::new_v4()));
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(contents.as_bytes()).unwrap();
    path
}

fn perp_config() -> BacktestConfig {
    BacktestConfig {
        instrument: InstrumentId::new("test", "BTCUSD"),
        asset_class: AssetClass::Perpetual,
        base_asset: Some("BTC".into()),
        quote_asset: Some("USD".into()),
        fee_bps: Decimal::ZERO,
        slippage_bps: Decimal::ZERO,
        half_spread_bps: Decimal::ZERO,
        ..BacktestConfig::default()
    }
}

fn validate(cfg: &BacktestConfig) -> Result<(), String> {
    let instruments = HashMap::from([(cfg.instrument.clone(), instrument_meta_from_config(cfg))]);
    validate_instruments(cfg, &instruments).map_err(|error| error.to_string())
}

#[test]
fn strict_mode_fails_closed_without_funding_source() {
    let mut cfg = perp_config();
    cfg.economics = EconomicsMode::Strict;

    // A strict perp without an explicit funding source is rejected before replay.
    let error = validate(&cfg).unwrap_err();
    assert!(error.contains("funding_source"), "{error}");
    assert!(error.contains("constant_1bp_8h"), "{error}");

    // With funding configured, the derived 10% initial-margin default is next to fail.
    cfg.instrument_economics.funding_source = Some("csv:unused.csv".into());
    let error = validate(&cfg).unwrap_err();
    assert!(error.contains("margin_initial_rate"), "{error}");

    // Permissive mode accepts the identical configuration.
    cfg.economics = EconomicsMode::Permissive;
    cfg.instrument_economics.funding_source = None;
    validate(&cfg).unwrap();
}

#[test]
fn strict_mode_fails_closed_on_derived_maintenance() {
    let mut cfg = perp_config();
    cfg.economics = EconomicsMode::Strict;
    cfg.instrument_economics.funding_source = Some("csv:unused.csv".into());
    cfg.margin_initial_rate = Some(Decimal::new(1, 1));

    // maintenance = 0.5 x initial is a derived model; strict requires the explicit rate.
    let error = validate(&cfg).unwrap_err();
    assert!(error.contains("maintenance_half_initial"), "{error}");

    cfg.instrument_economics.margin_maintenance_rate = Some(Decimal::new(5, 2));
    validate(&cfg).unwrap();

    // Strict dated futures require the explicit expiry instant and named settlement.
    let mut fut = BacktestConfig {
        instrument: InstrumentId::new("test", "FUT"),
        asset_class: AssetClass::Future,
        base_asset: Some("FUT".into()),
        quote_asset: Some("USD".into()),
        economics: EconomicsMode::Strict,
        margin_initial_rate: Some(Decimal::new(1, 1)),
        expiry: Some("2025-03-21".into()),
        ..BacktestConfig::default()
    };
    fut.instrument_economics.margin_maintenance_rate = Some(Decimal::new(5, 2));
    let error = validate(&fut).unwrap_err();
    assert!(error.contains("expiry_midnight_utc"), "{error}");

    fut.option.expiry_ts = Some(datetime!(2025-03-21 14:30:00 UTC));
    let error = validate(&fut).unwrap_err();
    assert!(error.contains("settlement"), "{error}");

    fut.instrument_economics.futures_settlement = Some(FuturesSettlement::Cash);
    validate(&fut).unwrap();

    // Physical settlement is a named config error, never a silent downgrade.
    let error = BacktestConfig::load_toml_text(
        "[instrument]\nasset_class = \"future\"\nsettlement = \"physical\"\n",
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("physical"), "{error}");
    assert!(error.contains("unsupported"), "{error}");
}

#[test]
fn permissive_names_constant_model() {
    let data = temp_file(
        "perp-const",
        "ts,open,high,low,close,volume\n\
         2024-01-01,100,100,100,100,1\n\
         2024-01-02,100,100,100,100,1\n\
         2024-01-03,100,100,100,100,1\n",
    );
    let mut cfg = perp_config();
    cfg.data_path = data.clone();
    cfg.data_format = DataFormat::Ohlcv;
    cfg.buy_and_hold_qty = Some(Decimal::ONE);
    cfg.balances = HashMap::from([(Asset::new("USD"), Decimal::from(1_000u64))]);

    let report = BacktestRunner::run_buy_and_hold(&cfg).unwrap();

    // Buy fills at the bar-2 open; funding settles on the 00:00 boundaries of bars 2 and 3:
    // -1 x (100 x 1) x 0.0001 = -0.01 each.
    let funding: Vec<_> = report
        .cash_flows
        .iter()
        .filter(|flow| flow.kind == CashFlowKind::Funding)
        .collect();
    assert_eq!(funding.len(), 2);
    for flow in &funding {
        assert_eq!(flow.model, "constant_1bp_8h");
        assert_eq!(flow.amount, Decimal::new(-1, 2));
    }
    let models = &report.parameters.economic_models;
    assert_eq!(
        models.get("perp_funding").map(String::as_str),
        Some("constant_1bp_8h")
    );
    assert_eq!(
        models.get("maintenance_margin").map(String::as_str),
        Some("maintenance_half_initial")
    );
    std::fs::remove_file(data).unwrap();
}

#[test]
fn historical_funding_applied_at_boundaries_only() {
    // Rate is PER 8H INTERVAL; each 00/08/16 boundary consumes the LAST rate at-or-before
    // its instant. The 12:00 bar is not a boundary and must settle nothing.
    let rates = temp_file(
        "funding-rates",
        "ts,value\n2024-01-01T00:00:00Z,0.0002\n2024-01-03T00:00:00Z,-0.0005\n",
    );
    let data = temp_file(
        "perp-hist",
        "ts,open,high,low,close,volume\n\
         2024-01-01,100,100,100,100,1\n\
         2024-01-02,100,100,100,100,1\n\
         2024-01-02T12:00:00Z,100,100,100,100,1\n\
         2024-01-03,100,100,100,100,1\n\
         2024-01-04,100,100,100,100,1\n\
         2024-01-05,100,100,100,100,1\n",
    );
    let mut cfg = perp_config();
    cfg.data_path = data.clone();
    cfg.data_format = DataFormat::Ohlcv;
    cfg.balances = HashMap::from([(Asset::new("USD"), Decimal::from(1_000u64))]);
    cfg.instrument_economics = InstrumentEconomics {
        funding_source: Some(format!("csv:{}", rates.display())),
        ..InstrumentEconomics::default()
    };
    let mut strategy = BuyOnBars {
        instrument: cfg.instrument.clone(),
        buy_bars: vec![1],
        bars_seen: 0,
    };

    let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).unwrap();

    // Long 1 from the bar-2 open at 100. Hand-computed funding (funding = -sign x notional
    // x rate): 01-02 rate 0.0002 -> -0.02; 01-03..01-05 rate -0.0005 -> +0.05 each.
    let funding: Vec<_> = report
        .cash_flows
        .iter()
        .filter(|flow| flow.kind == CashFlowKind::Funding)
        .collect();
    let expected = [
        (datetime!(2024-01-02 00:00:00 UTC), Decimal::new(-2, 2)),
        (datetime!(2024-01-03 00:00:00 UTC), Decimal::new(5, 2)),
        (datetime!(2024-01-04 00:00:00 UTC), Decimal::new(5, 2)),
        (datetime!(2024-01-05 00:00:00 UTC), Decimal::new(5, 2)),
    ];
    assert_eq!(funding.len(), expected.len());
    for (flow, (ts, amount)) in funding.iter().zip(expected) {
        assert_eq!(flow.ts, ts);
        assert_eq!(flow.amount, amount);
        assert_eq!(flow.model, "historical_funding_csv");
    }
    assert_eq!(
        report
            .parameters
            .economic_models
            .get("perp_funding")
            .map(String::as_str),
        Some("historical_funding_csv")
    );
    std::fs::remove_file(data).unwrap();
    std::fs::remove_file(rates).unwrap();
}

#[test]
fn maintenance_tiers_select_correct_rate() {
    let mut meta = InstrumentMeta::perpetual("BTC", "USD", None, Some(Decimal::new(1, 1)));
    meta.margin_tiers = Some(vec![
        MarginTier {
            notional_ceiling: Decimal::from(10_000u64),
            maintenance_rate: Decimal::new(5, 2), // 5% up to 10k
        },
        MarginTier {
            notional_ceiling: Decimal::from(100_000u64),
            maintenance_rate: Decimal::new(1, 1), // 10% up to 100k
        },
    ]);

    // 5_000 notional sits in the first tier: 5_000 x 0.05 = 250.
    let low = maintenance_margin(&meta, Decimal::from(5_000u64), Decimal::ONE);
    assert_eq!(low.required, Decimal::from(250u64));
    assert_eq!(low.model, "margin_tiers");

    // Boundary is inclusive: exactly 10_000 keeps the first tier (500, not 1_000).
    let boundary = maintenance_margin(&meta, Decimal::from(10_000u64), Decimal::ONE);
    assert_eq!(boundary.required, Decimal::from(500u64));

    // 50_000 crosses into the second tier: 50_000 x 0.10 = 5_000.
    let mid = maintenance_margin(&meta, Decimal::from(50_000u64), Decimal::ONE);
    assert_eq!(mid.required, Decimal::from(5_000u64));

    // Above the top ceiling the TOP rate applies: 200_000 x 0.10 = 20_000.
    let high = maintenance_margin(&meta, Decimal::from(200_000u64), Decimal::ONE);
    assert_eq!(high.required, Decimal::from(20_000u64));

    // Explicit flat rate without tiers: 50_000 x 0.04 = 2_000.
    meta.margin_tiers = None;
    meta.margin_maintenance_rate = Some(Decimal::new(4, 2));
    let flat = maintenance_margin(&meta, Decimal::from(50_000u64), Decimal::ONE);
    assert_eq!(flat.required, Decimal::from(2_000u64));
    assert_eq!(flat.model, "margin_maintenance_rate");

    // Nothing explicit derives 0.5 x initial: 50_000 x 0.1 x 0.5 = 2_500.
    meta.margin_maintenance_rate = None;
    let derived = maintenance_margin(&meta, Decimal::from(50_000u64), Decimal::ONE);
    assert_eq!(derived.required, Decimal::from(2_500u64));
    assert_eq!(derived.model, "maintenance_half_initial");
}

#[test]
fn liquidation_charges_fee_once() {
    let id = InstrumentId::new("test", "BTCUSD");
    let mut meta = InstrumentMeta::perpetual("BTC", "USD", None, Some(Decimal::new(1, 1)));
    meta.liquidation_fee_bps = Some(Decimal::from(100u64)); // 1%
    let registry = InstrumentRegistry::from_instruments(HashMap::from([(id, meta)]));
    let mut state = GlobalState::new(
        registry,
        HashMap::from([(Asset::new("USD"), Decimal::from(50u64))]),
    );
    // Short 1 from 100 with $50 cash; mid 200 -> equity -50 < maintenance 10 -> liquidate.
    state.positions[0] = Decimal::NEGATIVE_ONE;
    state.average_entry_price[0] = Some(Decimal::from(100u64));
    state.l1[0] = Some((
        datetime!(2024-06-03 09:30:00 UTC),
        Decimal::from(200u64),
        Decimal::from(200u64),
    ));

    apply_bar_lifecycle(
        &mut state,
        datetime!(2024-06-03 09:30:00 UTC),
        &OptionsPolicy::default(),
    );

    // Realized close: (200 - 100) x (-1) = -100; fee: 200 x 1 x 1% = 2, charged ONCE.
    let flows = state.cash_flows.records().to_vec();
    let liquidation: Vec<_> = flows
        .iter()
        .filter(|flow| flow.kind == CashFlowKind::Liquidation)
        .collect();
    assert_eq!(liquidation.len(), 1);
    assert_eq!(liquidation[0].amount, Decimal::from(-100i64));
    let fees: Vec<_> = flows
        .iter()
        .filter(|flow| flow.kind == CashFlowKind::LiquidationFee)
        .collect();
    assert_eq!(fees.len(), 1);
    assert_eq!(fees[0].amount, Decimal::from(-2i64));
    assert_eq!(fees[0].model, "liquidation_fee_bps");
    assert_eq!(state.positions[0], Decimal::ZERO);

    // The next lifecycle pass has no position left and must not re-charge.
    apply_bar_lifecycle(
        &mut state,
        datetime!(2024-06-03 10:30:00 UTC),
        &OptionsPolicy::default(),
    );
    let fee_count = state
        .cash_flows
        .records()
        .iter()
        .filter(|flow| flow.kind == CashFlowKind::LiquidationFee)
        .count();
    assert_eq!(fee_count, 1);
}

/// Dated-futures run config: multiplier 10, x10 margin, frictionless costs, and a
/// date-only expiry (permissive derives midnight UTC and names the model).
fn dated_future_config(data: PathBuf, instrument: &InstrumentId) -> BacktestConfig {
    BacktestConfig {
        data_path: data,
        data_format: DataFormat::Ohlcv,
        instrument: instrument.clone(),
        asset_class: AssetClass::Future,
        base_asset: Some("FUT".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([(Asset::new("USD"), Decimal::from(1_000u64))]),
        fee_bps: Decimal::ZERO,
        slippage_bps: Decimal::ZERO,
        half_spread_bps: Decimal::ZERO,
        contract_multiplier: Some(Decimal::from(10u64)),
        margin_initial_rate: Some(Decimal::new(1, 1)),
        lot_size: Some(Decimal::ONE),
        tick_size: Some(Decimal::ONE),
        expiry: Some("2025-01-04".into()),
        ..BacktestConfig::default()
    }
}

#[test]
fn dated_future_cash_settles_at_expiry_and_rejects_new_orders() {
    let data = temp_file(
        "future-expiry",
        "ts,open,high,low,close,volume\n\
         2025-01-01,100,100,100,100,1\n\
         2025-01-02,100,100,100,100,1\n\
         2025-01-03,110,110,110,110,1\n\
         2025-01-04,120,120,120,120,1\n\
         2025-01-05,120,120,120,120,1\n\
         2025-01-06,120,120,120,120,1\n",
    );
    let instrument = InstrumentId::new("test", "FUT");
    let cfg = dated_future_config(data.clone(), &instrument);
    let mut strategy = BuyOnBars {
        instrument: instrument.clone(),
        buy_bars: vec![1, 5],
        bars_seen: 0,
    };

    let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).unwrap();

    // Long 1 from the bar-2 open at 100; the first event at-or-after 2025-01-04T00:00:00Z
    // cash-settles at the final mark 120: (120 - 100) x 1 x 10 = +200.
    let settlements: Vec<_> = report
        .cash_flows
        .iter()
        .filter(|flow| flow.kind == CashFlowKind::FuturesSettlement)
        .collect();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].ts, datetime!(2025-01-04 00:00:00 UTC));
    assert_eq!(settlements[0].amount, Decimal::from(200u64));
    assert_eq!(settlements[0].model, "futures_expiry_cash_mark");

    // The close goes through the fill path with the named simulation model.
    assert_eq!(report.fill_count, 2);
    let close = &report.fills[1];
    assert_eq!(
        close.simulation_model.as_deref(),
        Some("futures_expiry_cash")
    );
    assert_eq!(close.side, Side::Sell);
    assert_eq!(
        close.price.parse::<Decimal>().unwrap(),
        Decimal::from(120u64)
    );

    // The bar-5 buy releases at the bar-6 open, after expiry: rejected by name.
    assert_eq!(report.execution_rejection_count, 1);
    assert!(
        report
            .rejections
            .iter()
            .any(|rejection| rejection.reason.contains("instrument expired")),
        "{:?}",
        report.rejections
    );
    assert_eq!(
        report
            .final_positions
            .iter()
            .find(|position| position.instrument == instrument)
            .unwrap()
            .qty,
        "0"
    );
    assert_eq!(
        report.pnl.parse::<Decimal>().unwrap(),
        Decimal::from(200u64)
    );
    assert_eq!(
        report
            .parameters
            .economic_models
            .get("futures_expiry_time")
            .map(String::as_str),
        Some("expiry_midnight_utc")
    );
    std::fs::remove_file(data).unwrap();
}

#[test]
fn variation_margin_toml_opt_in_parses_and_fails_closed() {
    let parsed = BacktestConfig::load_toml_text(
        "[futures]\nvariation_margin = \"daily_mark_settlement\"\n",
        None,
    )
    .unwrap();
    assert_eq!(
        parsed.futures_variation_margin,
        Some(VariationMarginModel::DailyMarkSettlement)
    );
    let error = BacktestConfig::load_toml_text("[futures]\nvariation_margin = \"weekly\"\n", None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("daily_mark_settlement"), "{error}");
}

#[test]
fn daily_mark_settlement_conserves_equity_vs_mark_to_market() {
    let cfg = BacktestConfig {
        instrument: InstrumentId::new("test", "FUT"),
        asset_class: AssetClass::Future,
        base_asset: Some("FUT".into()),
        quote_asset: Some("USD".into()),
        contract_multiplier: Some(Decimal::from(5u64)),
        margin_initial_rate: Some(Decimal::new(1, 1)),
        futures_variation_margin: Some(VariationMarginModel::DailyMarkSettlement),
        ..BacktestConfig::default()
    };
    let registry = InstrumentRegistry::from_instruments(HashMap::from([(
        cfg.instrument.clone(),
        instrument_meta_from_config(&cfg),
    )]));
    let mut state = GlobalState::new(
        registry,
        HashMap::from([(Asset::new("USD"), Decimal::from(1_000u64))]),
    );
    state.positions[0] = Decimal::from(2u64);
    state.average_entry_price[0] = Some(Decimal::from(100u64));
    let mark = |state: &mut GlobalState, ts, mid: Decimal| {
        state.l1[0] = Some((ts, mid, mid));
    };
    let mut runtime = EconomicsRuntime::from_config(&cfg, &state.registry).unwrap();

    // Day 1 only arms the clock.
    mark(
        &mut state,
        datetime!(2024-01-01 12:00:00 UTC),
        Decimal::from(110u64),
    );
    runtime
        .apply_daily(&mut state, datetime!(2024-01-01 12:00:00 UTC))
        .unwrap();
    assert!(state.cash_flows.is_empty());

    // Day 2 at mark 110: settle (110 - 100) x 2 x 5 = +100 and reset entry to 110.
    // Total equity is conserved: 1_000 cash + 100 unrealized before, 1_100 cash + 0 after.
    let before = state.mark_to_market_equity_ix(0).unwrap();
    runtime
        .apply_daily(&mut state, datetime!(2024-01-02 09:00:00 UTC))
        .unwrap();
    let after = state.mark_to_market_equity_ix(0).unwrap();
    assert_eq!(before, after);
    assert_eq!(after, Decimal::from(1_100u64));
    let flows = state.cash_flows.records();
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0].kind, CashFlowKind::FuturesSettlement);
    assert_eq!(flows[0].amount, Decimal::from(100u64));
    assert_eq!(flows[0].model, "daily_mark_settlement");
    assert_eq!(state.average_entry_price[0], Some(Decimal::from(110u64)));

    // Day 3 at mark 104: settle (104 - 110) x 2 x 5 = -60; equity again conserved at 1_040.
    mark(
        &mut state,
        datetime!(2024-01-03 09:00:00 UTC),
        Decimal::from(104u64),
    );
    let before = state.mark_to_market_equity_ix(0).unwrap();
    runtime
        .apply_daily(&mut state, datetime!(2024-01-03 09:00:00 UTC))
        .unwrap();
    let after = state.mark_to_market_equity_ix(0).unwrap();
    assert_eq!(before, after);
    assert_eq!(after, Decimal::from(1_040u64));
    assert_eq!(state.cash_flows.records()[1].amount, Decimal::from(-60i64));
    assert_eq!(state.average_entry_price[0], Some(Decimal::from(104u64)));
}

#[test]
fn fx_financing_requires_explicit_source() {
    // A lone rate is dead configuration and fails closed at load.
    let error = BacktestConfig::load_toml_text(
        "[fx.financing]\nlong_rate_source = \"csv:long.csv\"\n",
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("together"), "{error}");

    // Labels must be `csv:<path>`.
    let error = BacktestConfig::load_toml_text(
        "[fx.financing]\nlong_rate_source = \"long.csv\"\nshort_rate_source = \"csv:short.csv\"\n",
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("csv:"), "{error}");

    // FX rows without configured financing run with NONE, and the run names that.
    let cfg = BacktestConfig {
        instrument: InstrumentId::new("test", "EURUSD"),
        asset_class: AssetClass::Forex,
        base_asset: None,
        quote_asset: None,
        ..BacktestConfig::default()
    };
    let registry = InstrumentRegistry::from_instruments(HashMap::from([(
        cfg.instrument.clone(),
        instrument_meta_from_config(&cfg),
    )]));
    let mut state = GlobalState::new(registry, HashMap::new());
    let runtime = EconomicsRuntime::from_config(&cfg, &state.registry).unwrap();
    runtime.record_run_models(&cfg, &mut state);
    assert_eq!(
        state
            .economic_models
            .get("fx_financing")
            .map(String::as_str),
        Some("none")
    );
}

#[test]
fn fx_financing_hand_computed_daily() {
    // 3600 annual bps act/360 = 0.001/day; 1800 annual bps = 0.0005/day.
    let long_rates = temp_file("fx-long", "ts,value\n2024-01-01,3600\n");
    let short_rates = temp_file("fx-short", "ts,value\n2024-01-01,1800\n");
    let cfg = BacktestConfig {
        instrument: InstrumentId::new("test", "EURUSD"),
        asset_class: AssetClass::Forex,
        base_asset: None,
        quote_asset: None,
        fx_financing: Some(athenas_pallas::backtest::FxFinancingSources {
            long_rate_source: format!("csv:{}", long_rates.display()),
            short_rate_source: format!("csv:{}", short_rates.display()),
        }),
        ..BacktestConfig::default()
    };
    let registry = InstrumentRegistry::from_instruments(HashMap::from([(
        cfg.instrument.clone(),
        instrument_meta_from_config(&cfg),
    )]));
    let mut state = GlobalState::new(
        registry,
        HashMap::from([(Asset::new("USD"), Decimal::from(10_000u64))]),
    );
    state.l1[0] = Some((
        datetime!(2024-01-01 12:00:00 UTC),
        Decimal::new(125, 2),
        Decimal::new(125, 2),
    ));
    let mut runtime = EconomicsRuntime::from_config(&cfg, &state.registry).unwrap();

    // Long 2 EURUSD at 1.25: notional 2.5. Day 1 arms the clock; day 2 debits the long
    // rate: -2.5 x 0.001 = -0.0025.
    state.positions[0] = Decimal::from(2u64);
    runtime
        .apply_daily(&mut state, datetime!(2024-01-01 12:00:00 UTC))
        .unwrap();
    assert!(state.cash_flows.is_empty(), "first day only arms the clock");
    runtime
        .apply_daily(&mut state, datetime!(2024-01-02 12:00:00 UTC))
        .unwrap();
    let flows = state.cash_flows.records().to_vec();
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0].kind, CashFlowKind::FinancingFx);
    assert_eq!(flows[0].model, "act360_daily");
    assert_eq!(flows[0].amount, Decimal::new(-25, 4));

    // Short 3 at 1.25: notional 3.75 credits the short rate: +3.75 x 0.0005 = +0.001875.
    state.positions[0] = Decimal::from(-3i64);
    runtime
        .apply_daily(&mut state, datetime!(2024-01-03 12:00:00 UTC))
        .unwrap();
    let flows = state.cash_flows.records().to_vec();
    assert_eq!(flows.len(), 2);
    assert_eq!(flows[1].amount, Decimal::new(1_875, 6));

    // A two-day gap charges both elapsed days: +0.001875 x 2 = +0.00375.
    runtime
        .apply_daily(&mut state, datetime!(2024-01-05 12:00:00 UTC))
        .unwrap();
    let flows = state.cash_flows.records().to_vec();
    assert_eq!(flows.len(), 3);
    assert_eq!(flows[2].amount, Decimal::new(375, 5));

    std::fs::remove_file(long_rates).unwrap();
    std::fs::remove_file(short_rates).unwrap();
}
