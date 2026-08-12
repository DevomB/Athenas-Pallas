//! Portfolio risk reporting: exposure tracking in ONE declared currency, working-order
//! exposure and the gross-exposure gate, collateral utilization, greek exposure, defined-
//! risk recognition, stress scenarios, unified liquidation records, and drawdown
//! duration/recovery. Every expected number is hand-computed in the test body.

mod common;

use athenas_pallas::analytics::{AnalyticsConfig, InputSource};
use athenas_pallas::backtest::config::OptionEconomics;
use athenas_pallas::backtest::lifecycle::{apply_bar_lifecycle, apply_short_lifecycle};
use athenas_pallas::backtest::{BacktestConfig, BacktestRunner, DataFormat, ExtraInstrument};
use athenas_pallas::events::{
    OpenOrder, OrderId, OrderIntent, OrderIntentSource, OrderStatus, OrderType, Side, TimeInForce,
};
use athenas_pallas::execution::{OptionsPolicy, ShortOptionMarginModel, ShortSellingPolicy};
use athenas_pallas::instrument::{
    Asset, AssetClass, InstrumentId, InstrumentMeta, InstrumentRegistry, OptionContractMeta,
    OptionExerciseStyle, OptionKind, OptionSettlement,
};
use athenas_pallas::metrics::{
    defined_risk_structures, ExposureTracker, RollingMetrics, StressScenario,
};
use athenas_pallas::risk::{MaxGrossExposure, RiskCheck};
use athenas_pallas::state::{FxTable, GlobalState};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use time::macros::datetime;
use time::OffsetDateTime;

const NOW: OffsetDateTime = datetime!(2024-06-03 15:00:00 UTC);
const EXPIRY: OffsetDateTime = datetime!(2024-06-21 20:00:00 UTC);

fn d(text: &str) -> Decimal {
    text.parse().expect("decimal literal")
}

fn id(symbol: &str) -> InstrumentId {
    InstrumentId::new("test", symbol)
}

fn mark(state: &mut GlobalState, instrument: &InstrumentId, mid: Decimal) {
    let ix = state.registry.index_of(instrument).unwrap().0;
    state.l1[ix] = Some((NOW, mid, mid));
}

fn set_position(state: &mut GlobalState, instrument: &InstrumentId, qty: Decimal) {
    let ix = state.registry.index_of(instrument).unwrap().0;
    state.positions[ix] = qty;
}

fn forex_meta(base: &str, quote: &str) -> InstrumentMeta {
    let mut meta = InstrumentMeta::spot(base, quote);
    meta.asset_class = AssetClass::Forex;
    meta
}

fn equity_meta(base: &str) -> InstrumentMeta {
    let mut meta = InstrumentMeta::spot(base, "USD");
    meta.asset_class = AssetClass::Equity;
    meta
}

fn option_contract(
    kind: OptionKind,
    strike: u64,
    settlement: OptionSettlement,
) -> OptionContractMeta {
    OptionContractMeta {
        contract_multiplier: Decimal::from(100u64),
        tick_size: Decimal::new(1, 2),
        margin_initial_rate: None,
        expiry: "2024-06-21".into(),
        expiry_ts: EXPIRY,
        exercise_style: OptionExerciseStyle::European,
        settlement,
        deliverable_qty: (settlement == OptionSettlement::Physical).then(|| Decimal::from(100u64)),
        premium_currency: Asset::new("USD"),
        auto_exercise_threshold: Decimal::new(1, 2),
        kind,
        strike: Decimal::from(strike),
        underlying: id("SPY"),
        effective_ts: OffsetDateTime::UNIX_EPOCH,
        provenance: "test".into(),
    }
}

fn intent(instrument: InstrumentId, side: Side, qty: Decimal) -> OrderIntent {
    OrderIntent {
        instrument,
        side,
        order_type: OrderType::Market,
        price: None,
        stop_price: None,
        qty,
        client_order_id: None,
        oco_group: None,
        source: OrderIntentSource::User,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    }
}

fn resting_limit(instrument: InstrumentId, side: Side, qty: Decimal, price: Decimal) -> OpenOrder {
    OpenOrder {
        id: OrderId::from_venue_u64(1),
        instrument,
        side,
        order_type: OrderType::Limit,
        price: Some(price),
        stop_price: None,
        remaining_qty: qty,
        original_qty: qty,
        status: OrderStatus::Open,
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        replaces: None,
        placed_at: OffsetDateTime::UNIX_EPOCH,
        leg_group: None,
    }
}

#[test]
fn gross_net_leverage_concentration_in_reporting_currency() {
    // AAA long 10 @ 100 USD -> +1000 USD. GBPEUR short 2 @ 1.25 EUR -> -2.5 EUR, which
    // converts at the EURUSD mid 1.20 -> -3 USD. EURUSD itself carries no position.
    let instruments = HashMap::from([
        (id("AAA"), equity_meta("AAA")),
        (id("GBPEUR"), forex_meta("GBP", "EUR")),
        (id("EURUSD"), forex_meta("EUR", "USD")),
    ]);
    let balances = HashMap::from([
        (Asset::new("USD"), Decimal::from(10_000u64)),
        (Asset::new("AAA"), Decimal::from(10u64)),
        (Asset::new("GBP"), Decimal::from(-2i64)),
    ]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    mark(&mut state, &id("AAA"), Decimal::from(100u64));
    mark(&mut state, &id("GBPEUR"), d("1.25"));
    mark(&mut state, &id("EURUSD"), d("1.20"));
    set_position(&mut state, &id("AAA"), Decimal::from(10u64));
    set_position(&mut state, &id("GBPEUR"), Decimal::from(-2i64));

    let fx = FxTable::from_registry(&state.registry).unwrap();
    let usd = Asset::new("USD");
    // Equity in USD: USD bucket 10_000 cash + 10 x 100 AAA = 11_000; EUR bucket
    // -2 x 1.25 = -2.5 EUR x 1.20 = -3 USD. Total 10_997.
    let equity = state.portfolio_equity_in(&usd, &fx).unwrap();
    assert_eq!(equity, Decimal::from(10_997u64));

    let mut tracker = ExposureTracker::new(usd, fx, None);
    tracker.record(&state, equity).unwrap();
    let last = tracker.last_metrics().expect("one sample");
    // gross = 1000 + 3 = 1003; net = 1000 - 3 = 997.
    assert_eq!(d(&last.gross_exposure), Decimal::from(1003u64));
    assert_eq!(d(&last.net_exposure), Decimal::from(997u64));
    // leverage = 1003 / 10_997; concentration = 1000 / 1003.
    assert_eq!(
        d(&last.leverage),
        Decimal::from(1003u64) / Decimal::from(10_997u64)
    );
    assert_eq!(
        d(&last.concentration_max_pct),
        Decimal::from(1000u64) / Decimal::from(1003u64)
    );
    assert_eq!(d(&last.working_order_exposure), Decimal::ZERO);
    assert_eq!(d(&last.initial_margin), Decimal::ZERO);
    assert_eq!(d(&last.restricted_collateral), Decimal::ZERO);
    assert_eq!(d(&last.collateral_utilization), Decimal::ZERO);
    // A second identical sample leaves peak == last.
    tracker.record(&state, equity).unwrap();
    let peak = tracker.peak_metrics().expect("peak");
    assert_eq!(d(&peak.gross_exposure), Decimal::from(1003u64));
    assert_eq!(d(&peak.net_exposure), Decimal::from(997u64));
}

#[test]
fn working_orders_count_toward_exposure_and_risk_checks() {
    // Long 10 AAA @ 100 -> 1000 gross. A resting buy limit 5 @ 90 adds |5 x 90| = 450.
    let instruments = HashMap::from([(id("AAA"), equity_meta("AAA"))]);
    let balances = HashMap::from([
        (Asset::new("USD"), Decimal::from(10_000u64)),
        (Asset::new("AAA"), Decimal::from(10u64)),
    ]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    mark(&mut state, &id("AAA"), Decimal::from(100u64));
    set_position(&mut state, &id("AAA"), Decimal::from(10u64));
    state.open_orders.apply_order_update(resting_limit(
        id("AAA"),
        Side::Buy,
        Decimal::from(5u64),
        Decimal::from(90u64),
    ));

    let fx = FxTable::from_registry(&state.registry).unwrap();
    let usd = Asset::new("USD");
    let mut tracker = ExposureTracker::new(usd.clone(), fx.clone(), None);
    tracker.record(&state, Decimal::from(10_000u64)).unwrap();
    let last = tracker.last_metrics().expect("one sample");
    assert_eq!(d(&last.working_order_exposure), Decimal::from(450u64));
    assert_eq!(d(&last.gross_exposure), Decimal::from(1000u64));

    // Projected gross for a market buy of 1 @ mid 100: 1000 + 450 + 100 = 1550.
    let breach = MaxGrossExposure {
        limit: Decimal::from(1500u64),
        currency: usd.clone(),
        fx: fx.clone(),
    };
    let buy_one = intent(id("AAA"), Side::Buy, Decimal::ONE);
    let error = breach.check(&state, &buy_one).unwrap_err().to_string();
    assert!(error.contains("1550"), "{error}");
    assert!(error.contains("working 450"), "{error}");
    // Below the cap it passes; without the resting order 1100 <= 1500 also passes.
    let roomy = MaxGrossExposure {
        limit: Decimal::from(1600u64),
        currency: usd,
        fx,
    };
    assert!(roomy.check(&state, &buy_one).is_ok());
    let mut engine_close = intent(id("AAA"), Side::Sell, Decimal::ONE);
    engine_close.source = OrderIntentSource::Flatten;
    assert!(
        breach.check(&state, &engine_close).is_ok(),
        "engine-sourced closes bypass the gate"
    );
}

#[test]
fn gate_and_tracker_agree_on_mixed_currency_numbers() {
    // AAA long 10 @ 100 USD -> +1000 USD. BBB (EUR-quoted) short 4 @ 50 -> -200 EUR,
    // converting at the EURUSD mid 1.20 -> -240 USD. A resting buy limit 2 @ 30 on BBB
    // adds |2 x 30| = 60 EUR -> 72 USD of working-order exposure.
    let mut bbb = InstrumentMeta::spot("BBB", "EUR");
    bbb.asset_class = AssetClass::Equity;
    let instruments = HashMap::from([
        (id("AAA"), equity_meta("AAA")),
        (id("BBB"), bbb),
        (id("EURUSD"), forex_meta("EUR", "USD")),
    ]);
    let balances = HashMap::from([(Asset::new("USD"), Decimal::from(10_000u64))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    mark(&mut state, &id("AAA"), Decimal::from(100u64));
    mark(&mut state, &id("BBB"), Decimal::from(50u64));
    mark(&mut state, &id("EURUSD"), d("1.20"));
    set_position(&mut state, &id("AAA"), Decimal::from(10u64));
    set_position(&mut state, &id("BBB"), Decimal::from(-4i64));
    state.open_orders.apply_order_update(resting_limit(
        id("BBB"),
        Side::Buy,
        Decimal::from(2u64),
        Decimal::from(30u64),
    ));

    let fx = FxTable::from_registry(&state.registry).unwrap();
    let usd = Asset::new("USD");
    let mut tracker = ExposureTracker::new(usd.clone(), fx.clone(), None);
    tracker.record(&state, Decimal::from(10_000u64)).unwrap();
    let last = tracker.last_metrics().expect("one sample");
    assert_eq!(d(&last.gross_exposure), Decimal::from(1240u64));
    assert_eq!(d(&last.net_exposure), Decimal::from(760u64));
    assert_eq!(d(&last.working_order_exposure), Decimal::from(72u64));

    // The gate's shared functions report the SAME numbers the tracker sampled.
    let shared = athenas_pallas::metrics::risk::position_exposures_in(&state, &usd, &fx).unwrap();
    assert_eq!(shared.gross, d(&last.gross_exposure));
    assert_eq!(shared.net, d(&last.net_exposure));
    let shared_working =
        athenas_pallas::metrics::risk::working_order_exposure_in(&state, &usd, &fx).unwrap();
    assert_eq!(shared_working, d(&last.working_order_exposure));

    // Projected gross for a market buy of 1 AAA @ 100: 1240 + 72 + 100 = 1412.
    let breach = MaxGrossExposure {
        limit: d("1411"),
        currency: usd.clone(),
        fx: fx.clone(),
    };
    let buy_one = intent(id("AAA"), Side::Buy, Decimal::ONE);
    let error = breach.check(&state, &buy_one).unwrap_err().to_string();
    assert!(error.contains("exceeds max 1411"), "{error}");
    let roomy = MaxGrossExposure {
        limit: d("1412"),
        currency: usd,
        fx,
    };
    assert!(roomy.check(&state, &buy_one).is_ok());
}

#[test]
fn collateral_utilization_includes_restricted() {
    // Equity short: sell 10 AAA @ 100 with the reg_t_simple ledger active -> borrowed 10,
    // restricted proceeds 1000. CSP: short 1 physical PUT100 (100 shares/contract)
    // restricts strike x deliverable = 10_000 cash.
    let instruments = HashMap::from([
        (id("AAA"), equity_meta("AAA")),
        (id("SPY"), InstrumentMeta::spot("SPY", "USD")),
        (
            id("PUT100"),
            InstrumentMeta::option_meta(
                "PUT100",
                "USD",
                option_contract(OptionKind::Put, 100, OptionSettlement::Physical),
            ),
        ),
    ]);
    let balances = HashMap::from([(Asset::new("USD"), Decimal::from(12_000u64))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.short.activate("reg_t_simple", d("0.5"), d("0.3"));
    state.last_event_ts = Some(NOW);
    state.apply_account(&athenas_pallas::events::AccountEvent::Fill {
        order_id: OrderId::from_venue_u64(9),
        instrument: id("AAA"),
        side: Side::Sell,
        price: Decimal::from(100u64),
        qty: Decimal::from(10u64),
        fee: Decimal::ZERO,
        fee_asset: Asset::new("USD"),
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        simulation_model: None,
        fee_schedule: None,
        participation_model: None,
        leg_group: None,
    });
    mark(&mut state, &id("AAA"), Decimal::from(100u64));
    mark(&mut state, &id("SPY"), Decimal::from(100u64));
    mark(&mut state, &id("PUT100"), Decimal::from(5u64));
    set_position(&mut state, &id("PUT100"), Decimal::NEGATIVE_ONE);

    let fx = FxTable::from_registry(&state.registry).unwrap();
    let mut tracker = ExposureTracker::new(
        Asset::new("USD"),
        fx,
        Some(ShortOptionMarginModel::default()),
    );
    tracker.record(&state, Decimal::from(20_000u64)).unwrap();
    let last = tracker.last_metrics().expect("one sample");
    // Exposures: AAA -10 x 100 = -1000; PUT100 -1 x 5 x 100 = -500. gross 1500, net -1500.
    assert_eq!(d(&last.gross_exposure), Decimal::from(1500u64));
    assert_eq!(d(&last.net_exposure), Decimal::from(-1500i64));
    // reg_t_simple: initial 0.5 x 10 x 100 = 500; maintenance 0.3 x 10 x 100 = 300. The
    // CSP is fully cash-secured -> zero option margin.
    assert_eq!(d(&last.initial_margin), Decimal::from(500u64));
    assert_eq!(d(&last.maintenance_margin), Decimal::from(300u64));
    // Restricted: 1000 short proceeds + 10_000 CSP cash = 11_000.
    assert_eq!(d(&last.restricted_collateral), Decimal::from(11_000u64));
    // Utilization = (500 + 11_000) / 20_000 = 0.575.
    assert_eq!(d(&last.collateral_utilization), d("0.575"));
}

#[test]
fn vertical_recognized_as_defined_risk_max_loss() {
    // Long 1 CALL100, short 1 CALL110, SPY at 200: recognized vertical with max loss
    // |110 - 100| x 100 = 1000. Naked margin would be max(0.2 x 200 - 0, 0.1 x 200) x 100
    // = 4000, so relief = 3000.
    let instruments = HashMap::from([
        (id("SPY"), InstrumentMeta::spot("SPY", "USD")),
        (
            id("CALL100"),
            InstrumentMeta::option_meta(
                "CALL100",
                "USD",
                option_contract(OptionKind::Call, 100, OptionSettlement::Cash),
            ),
        ),
        (
            id("CALL110"),
            InstrumentMeta::option_meta(
                "CALL110",
                "USD",
                option_contract(OptionKind::Call, 110, OptionSettlement::Cash),
            ),
        ),
    ]);
    let balances = HashMap::from([(Asset::new("USD"), Decimal::from(10_000u64))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    mark(&mut state, &id("SPY"), Decimal::from(200u64));
    mark(&mut state, &id("CALL100"), Decimal::from(5u64));
    mark(&mut state, &id("CALL110"), Decimal::from(5u64));
    set_position(&mut state, &id("CALL100"), Decimal::ONE);
    set_position(&mut state, &id("CALL110"), Decimal::NEGATIVE_ONE);

    let structures = defined_risk_structures(&state, &ShortOptionMarginModel::default());
    assert_eq!(structures.len(), 1, "{structures:?}");
    let vertical = &structures[0];
    assert_eq!(vertical.kind, "vertical");
    assert_eq!(vertical.legs, vec![id("CALL110"), id("CALL100")]);
    assert_eq!(vertical.qty, Decimal::ONE);
    assert_eq!(vertical.max_loss, Decimal::from(1000u64));
    assert_eq!(vertical.margin_relief, Some(Decimal::from(3000u64)));
}

/// Write a small OHLCV CSV and return its path (unique per test + process).
fn write_csv(name: &str, closes: &[u64]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "pallas_risk_{}_{}_{name}.csv",
        std::process::id(),
        std::thread::current()
            .name()
            .unwrap_or("t")
            .replace("::", "_"),
    ));
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(file, "ts,open,high,low,close,volume").unwrap();
    for (day, close) in closes.iter().enumerate() {
        writeln!(
            file,
            "2024-06-{:02} 00:00:00,{close},{close},{close},{close},100",
            day + 3
        )
        .unwrap();
    }
    path
}

/// Multi-instrument run: primary = European cash call (strike 500), extra = its equity
/// underlying, both with replay data (buy-and-hold longs 1 call).
fn option_run_config() -> BacktestConfig {
    let option_csv = write_csv("option", &[6, 6, 7]);
    let underlying_csv = write_csv("underlying", &[500, 502, 504]);
    BacktestConfig {
        data_path: option_csv,
        data_format: DataFormat::Ohlcv,
        instrument: id("SPY_C500"),
        asset_class: AssetClass::Option,
        base_asset: Some("SPY_C500".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([(Asset::new("USD"), Decimal::from(100_000u64))]),
        contract_multiplier: Some(Decimal::from(100u64)),
        option: OptionEconomics {
            kind: Some(OptionKind::Call),
            strike: Some(Decimal::from(500u64)),
            underlying: Some(id("SPY")),
            exercise_style: Some(OptionExerciseStyle::European),
            settlement: Some(OptionSettlement::Cash),
            deliverable_qty: None,
            premium_currency: Some(Asset::new("USD")),
            auto_exercise_threshold: Some(Decimal::new(1, 2)),
            expiry_ts: Some(EXPIRY),
            effective_ts: None,
        },
        extra_instruments: vec![ExtraInstrument {
            instrument: id("SPY"),
            asset_class: AssetClass::Equity,
            lot_size: None,
            tick_size: None,
            contract_multiplier: None,
            expiry: None,
            margin_initial_rate: None,
            option: OptionEconomics::default(),
            economics: Default::default(),
            data_path: Some(underlying_csv),
            data_format: Some(DataFormat::Ohlcv),
        }],
        ..BacktestConfig::default()
    }
}

fn enabled_analytics() -> AnalyticsConfig {
    AnalyticsConfig {
        enabled: true,
        rate: Some(InputSource::constant("analytics.rate", 0.05, "manual:fomc-2024").unwrap()),
        div_yield: Some(InputSource::constant("analytics.div_yield", 0.0, "manual:none").unwrap()),
        vol: Some(InputSource::constant("analytics.vol", 0.2, "manual:test").unwrap()),
        ..AnalyticsConfig::default()
    }
}

#[test]
fn greeks_exposure_present_only_with_valid_inputs() {
    // Valid: analytics enabled, one long call (position 1, multiplier 100) -> the
    // per-underlying sums are exactly the analytics row scaled by 100.
    let mut cfg = option_run_config();
    cfg.risk.report = true;
    cfg.analytics = enabled_analytics();
    let report = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    let risk = report.risk.as_ref().expect("risk section");
    assert_eq!(risk.currency, "USD");
    assert!(risk.last.is_some() && risk.peak.is_some());
    let greeks = risk.greeks.as_ref().expect("greeks block");
    assert_eq!(greeks.status, "ok");
    assert!(greeks.reason.is_none());
    assert_eq!(greeks.per_underlying.len(), 1);
    let per = &greeks.per_underlying[0];
    assert_eq!(per.underlying, id("SPY"));
    let row = &report.analytics.as_ref().unwrap().rows[0];
    assert!((per.delta - row.delta * 100.0).abs() < 1e-12);
    assert!((per.gamma - row.gamma * 100.0).abs() < 1e-12);
    assert!((per.vega - row.vega * 100.0).abs() < 1e-12);
    assert_eq!(
        report.parameters.economic_models.get("risk_currency"),
        Some(&"USD".to_string())
    );

    // Disabled analytics: the block names the reason instead of guessing.
    let mut disabled = option_run_config();
    disabled.risk.report = true;
    let report = BacktestRunner::run_buy_and_hold(&disabled).unwrap();
    let greeks = report.risk.unwrap().greeks.expect("greeks block");
    assert_eq!(greeks.status, "unavailable");
    assert!(
        greeks.reason.as_deref().unwrap().contains("not enabled"),
        "{greeks:?}"
    );
    assert!(greeks.per_underlying.is_empty());

    // Enabled but invalid (expired option): the exact P4 failure text is the reason.
    let mut expired = option_run_config();
    expired.risk.report = true;
    expired.analytics = enabled_analytics();
    expired.option.expiry_ts = Some(datetime!(2024-06-01 20:00:00 UTC));
    expired.expiry = Some("2024-06-01".into());
    let report = BacktestRunner::run_buy_and_hold(&expired).unwrap();
    let greeks = report.risk.unwrap().greeks.expect("greeks block");
    assert_eq!(greeks.status, "unavailable");
    assert!(
        greeks.reason.as_deref().unwrap().contains("expired"),
        "{greeks:?}"
    );
}

#[test]
fn stress_scenarios_deterministic_across_runs() {
    // No analytics: the long call revalues at intrinsic under the shifted spot. Final SPY
    // mid 504, strike 500, +10% -> intrinsic goes 4 -> 54.4; pnl = 50.4 x 1 x 100 = 5040.
    let mut cfg = option_run_config();
    cfg.risk.stress = vec![
        StressScenario {
            name: "up10".into(),
            spot_shift_pct: Decimal::from(10u64),
            vol_shift_abs: None,
        },
        StressScenario {
            name: "up10vol".into(),
            spot_shift_pct: Decimal::from(10u64),
            vol_shift_abs: Some(0.05),
        },
    ];
    let first = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    let second = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    assert_eq!(
        serde_json::to_string(&first.risk).unwrap(),
        serde_json::to_string(&second.risk).unwrap(),
        "stress output must be byte-identical across runs"
    );
    let risk = first.risk.expect("risk section from stress alone");
    // Stress alone (report = false) still names the currency but omits last/peak.
    assert_eq!(risk.currency, "USD");
    assert!(risk.last.is_none() && risk.peak.is_none());
    assert_eq!(risk.stress.len(), 2);
    let up10 = &risk.stress[0];
    assert_eq!(up10.name, "up10");
    assert_eq!(d(&up10.pnl), Decimal::from(5040u64));
    let final_equity = first.equity_curve.last().unwrap().equity_quote;
    assert_eq!(d(&up10.equity_after), final_equity + Decimal::from(5040u64));
    assert!(
        up10.model_notes
            .iter()
            .any(|note| note == "test:SPY_C500: intrinsic_only"),
        "{:?}",
        up10.model_notes
    );
    // A configured vol shift that cannot apply is called out, never silently ignored.
    let up10vol = &risk.stress[1];
    assert!(
        up10vol
            .model_notes
            .iter()
            .any(|note| note.contains("vol_shift_abs ignored")),
        "{:?}",
        up10vol.model_notes
    );

    // With analytics, the same scenario revalues through the named model and the vol
    // shift applies (pnl strictly above intrinsic-only for a long call).
    let mut modeled = cfg.clone();
    modeled.analytics = enabled_analytics();
    let report = BacktestRunner::run_buy_and_hold(&modeled).unwrap();
    let risk = report.risk.expect("risk section");
    assert!(
        risk.stress[0]
            .model_notes
            .iter()
            .any(|note| note == "test:SPY_C500: black_scholes_merton"),
        "{:?}",
        risk.stress[0].model_notes
    );
    assert!(d(&risk.stress[1].pnl) > d(&risk.stress[0].pnl));
}

#[test]
fn liquidation_records_complete_and_ordered() {
    // Two underwater short perps (registry order PERPA < PERPB), initial 10%, derived
    // maintenance = half-initial. A: equity 50 + (200-100) x (-1) = -50, maintenance
    // 0.05 x 200 = 10 -> shortfall 60, fee 10 bps of 200 = 0.2. Liquidating A debits
    // 100 + 0.2, so B sees equity -150.2 -> shortfall 160.2.
    let mut perp_a = InstrumentMeta::perpetual("AAA", "USD", Some(Decimal::ONE), Some(d("0.1")));
    perp_a.liquidation_fee_bps = Some(Decimal::from(10u64));
    let perp_b = InstrumentMeta::perpetual("BBB", "USD", Some(Decimal::ONE), Some(d("0.1")));
    let instruments = HashMap::from([(id("PERPA"), perp_a), (id("PERPB"), perp_b)]);
    let balances = HashMap::from([(Asset::new("USD"), Decimal::from(50u64))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    for symbol in ["PERPA", "PERPB"] {
        let ix = state.registry.index_of(&id(symbol)).unwrap().0;
        state.positions[ix] = Decimal::NEGATIVE_ONE;
        state.average_entry_price[ix] = Some(Decimal::from(100u64));
        state.l1[ix] = Some((NOW, Decimal::from(200u64), Decimal::from(200u64)));
    }
    apply_bar_lifecycle(&mut state, NOW, &OptionsPolicy::default());
    assert_eq!(state.liquidations.len(), 2, "{:?}", state.liquidations);
    let a = &state.liquidations[0];
    assert_eq!(a.instrument, id("PERPA"));
    assert_eq!(a.qty, Decimal::NEGATIVE_ONE);
    assert_eq!(a.price, Decimal::from(200u64));
    assert_eq!(a.shortfall, Decimal::from(60u64));
    assert_eq!(a.fee, d("0.2"));
    assert_eq!(a.model, "mid_price_liquidation");
    assert_eq!(a.ts, NOW);
    let b = &state.liquidations[1];
    assert_eq!(b.instrument, id("PERPB"));
    assert_eq!(b.shortfall, d("160.2"));
    assert_eq!(b.fee, Decimal::ZERO);
}

#[test]
fn short_equity_liquidation_recorded() {
    // Equity-short maintenance breach: borrowed 10 @ sold 100, mid 150. row equity =
    // 1000 - 1500 + (1000 - 1000) = -500; shortfall = 0.3 x 1500 + 500 = 950.
    let instruments = HashMap::from([(id("AAA"), equity_meta("AAA"))]);
    let balances = HashMap::from([(Asset::new("USD"), Decimal::from(1000u64))]);
    let mut short_state =
        GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    short_state
        .short
        .activate("reg_t_simple", d("0.5"), d("0.3"));
    short_state.last_event_ts = Some(NOW);
    short_state.apply_account(&athenas_pallas::events::AccountEvent::Fill {
        order_id: OrderId::from_venue_u64(3),
        instrument: id("AAA"),
        side: Side::Sell,
        price: Decimal::from(100u64),
        qty: Decimal::from(10u64),
        fee: Decimal::ZERO,
        fee_asset: Asset::new("USD"),
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        simulation_model: None,
        fee_schedule: None,
        participation_model: None,
        leg_group: None,
    });
    mark(&mut short_state, &id("AAA"), Decimal::from(150u64));
    let policy = ShortSellingPolicy {
        enabled: true,
        ..ShortSellingPolicy::default()
    };
    apply_short_lifecycle(&mut short_state, NOW, &policy);
    assert_eq!(short_state.liquidations.len(), 1);
    let record = &short_state.liquidations[0];
    assert_eq!(record.instrument, id("AAA"));
    assert_eq!(record.qty, Decimal::from(-10i64));
    assert_eq!(record.price, Decimal::from(150u64));
    assert_eq!(record.shortfall, Decimal::from(950u64));
    assert_eq!(record.model, "short_liquidation");
}

#[test]
fn short_option_liquidation_recorded() {
    // Short-option maintenance breach: 2 naked cash calls struck 110 with SPY at 130 need
    // max(0.2 x 130, 0.1 x 130) x 100 x 2 = 5200 against 3000 free -> shortfall 2200.
    let instruments = HashMap::from([
        (id("SPY"), InstrumentMeta::spot("SPY", "USD")),
        (
            id("CALL110"),
            InstrumentMeta::option_meta(
                "CALL110",
                "USD",
                option_contract(OptionKind::Call, 110, OptionSettlement::Cash),
            ),
        ),
    ]);
    let balances = HashMap::from([(Asset::new("USD"), Decimal::from(3000u64))]);
    let mut option_state =
        GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    mark(&mut option_state, &id("SPY"), Decimal::from(130u64));
    mark(&mut option_state, &id("CALL110"), Decimal::from(5u64));
    set_position(&mut option_state, &id("CALL110"), Decimal::from(-2i64));
    let policy = OptionsPolicy {
        short_margin: Some(ShortOptionMarginModel::default()),
        ..OptionsPolicy::default()
    };
    apply_bar_lifecycle(&mut option_state, NOW, &policy);
    assert_eq!(option_state.liquidations.len(), 1);
    let record = &option_state.liquidations[0];
    assert_eq!(record.instrument, id("CALL110"));
    assert_eq!(record.qty, Decimal::from(-2i64));
    assert_eq!(record.price, Decimal::from(5u64));
    assert_eq!(record.shortfall, Decimal::from(2200u64));
    assert_eq!(record.model, "short_option_liquidation");
}

#[test]
fn drawdown_duration_hand_computed() {
    // Peak 110 at day 1, trough 99 at day 3 (dd = 0.1, duration 2 days), recovery at day 6
    // (111 >= 110, 3 days after the trough).
    let day = |offset: i64| datetime!(2024-06-01 00:00:00 UTC) + time::Duration::days(offset);
    let mut metrics = RollingMetrics::new();
    metrics.record(day(0), Decimal::from(100u64), 252.0);
    metrics.record(day(1), Decimal::from(110u64), 252.0);
    metrics.record(day(3), Decimal::from(99u64), 252.0);
    assert_eq!(metrics.max_drawdown_duration_days(), Some(2.0));
    assert_eq!(metrics.max_drawdown_recovery_days(), None, "unrecovered");
    metrics.record(day(4), Decimal::from(105u64), 252.0);
    assert_eq!(metrics.max_drawdown_recovery_days(), None, "105 < 110");
    metrics.record(day(6), Decimal::from(111u64), 252.0);
    assert_eq!(metrics.max_drawdown_duration_days(), Some(2.0));
    assert_eq!(metrics.max_drawdown_recovery_days(), Some(3.0));
    // An equal-depth later drawdown (120 -> 108, dd = 0.1) does NOT displace the first
    // episode: ties keep the earliest deepest drawdown.
    metrics.record(day(7), Decimal::from(120u64), 252.0);
    metrics.record(day(9), Decimal::from(108u64), 252.0);
    assert_eq!(metrics.max_drawdown_duration_days(), Some(2.0));
    assert_eq!(metrics.max_drawdown_recovery_days(), Some(3.0));

    // Report gating: default runs omit the fields; `[risk] report = true` emits them.
    let base = BacktestConfig {
        data_path: common::fixture("EXAMPLE_1d.csv"),
        data_format: DataFormat::Ohlcv,
        instrument: id("EXAMPLE"),
        asset_class: AssetClass::Equity,
        ..BacktestConfig::default()
    };
    let default_report = BacktestRunner::run_buy_and_hold(&base).unwrap();
    assert!(default_report.max_drawdown_duration_days.is_none());
    let json = serde_json::to_value(&default_report).unwrap();
    assert!(json.get("max_drawdown_duration_days").is_none());
    assert!(json.get("risk").is_none());
    assert!(json.get("liquidations").is_none());

    let mut with_risk = base;
    with_risk.risk.report = true;
    let report = BacktestRunner::run_buy_and_hold(&with_risk).unwrap();
    assert!(report.max_drawdown > 0.0);
    assert!(report.max_drawdown_duration_days.unwrap() > 0.0);
    let risk = report.risk.expect("risk section");
    assert_eq!(risk.currency, "USD");
    assert!(risk.last.is_some() && risk.peak.is_some());
}

#[test]
fn risk_toml_parses_and_validates() {
    let cfg = BacktestConfig::load_toml_text(
        concat!(
            "[risk]\n",
            "report = true\n",
            "max_gross_exposure = \"500000\"\n",
            "[[risk.stress]]\n",
            "name = \"crash\"\n",
            "spot_shift_pct = \"-20\"\n",
            "vol_shift_abs = 0.1\n",
        ),
        None,
    )
    .unwrap();
    assert!(cfg.risk.report);
    assert_eq!(cfg.risk.max_gross_exposure, Some(Decimal::from(500_000u64)));
    assert_eq!(cfg.risk.stress.len(), 1);
    assert_eq!(cfg.risk.stress[0].name, "crash");
    assert_eq!(cfg.risk.stress[0].spot_shift_pct, Decimal::from(-20i64));
    assert_eq!(cfg.risk.stress[0].vol_shift_abs, Some(0.1));

    let error = BacktestConfig::load_toml_text(
        concat!(
            "[[risk.stress]]\n",
            "name = \"x\"\n",
            "spot_shift_pct = \"-20\"\n",
            "[[risk.stress]]\n",
            "name = \"x\"\n",
            "spot_shift_pct = \"10\"\n",
        ),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("duplicate scenario name"), "{error}");
}
