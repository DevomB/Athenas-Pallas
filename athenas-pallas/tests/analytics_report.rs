//! Option analytics integration: the report section appears only with enabled + valid
//! sourced inputs, missing sources fail the run with a named error, output is
//! deterministic, and the layering guard keeps analytics out of execution paths.

use athenas_pallas::analytics::{AnalyticsConfig, InputSource};
use athenas_pallas::backtest::config::OptionEconomics;
use athenas_pallas::backtest::{BacktestConfig, BacktestRunner, DataFormat, ExtraInstrument};
use athenas_pallas::instrument::{
    Asset, AssetClass, InstrumentId, OptionExerciseStyle, OptionKind, OptionSettlement,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

fn option_id() -> InstrumentId {
    InstrumentId::new("test", "SPY_C500")
}

fn underlying_id() -> InstrumentId {
    InstrumentId::new("test", "SPY")
}

/// Write a small OHLCV CSV and return its path (unique per test + process).
fn write_csv(name: &str, closes: &[u64]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "pallas_analytics_{}_{}_{name}.csv",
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

/// Multi-instrument run: primary = European cash call (strike 500, expiry 2024-06-21
/// 20:00 UTC), extra = its equity underlying, both with replay data.
fn option_run_config() -> BacktestConfig {
    let option_csv = write_csv("option", &[6, 6, 7]);
    let underlying_csv = write_csv("underlying", &[500, 502, 504]);
    BacktestConfig {
        data_path: option_csv,
        data_format: DataFormat::Ohlcv,
        instrument: option_id(),
        asset_class: AssetClass::Option,
        base_asset: Some("SPY_C500".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([(Asset::new("USD"), Decimal::from(100_000u64))]),
        contract_multiplier: Some(Decimal::from(100u64)),
        option: OptionEconomics {
            kind: Some(OptionKind::Call),
            strike: Some(Decimal::from(500u64)),
            underlying: Some(underlying_id()),
            exercise_style: Some(OptionExerciseStyle::European),
            settlement: Some(OptionSettlement::Cash),
            deliverable_qty: None,
            premium_currency: Some(Asset::new("USD")),
            auto_exercise_threshold: Some(Decimal::new(1, 2)),
            expiry_ts: Some(time::macros::datetime!(2024-06-21 20:00:00 UTC)),
            effective_ts: None,
        },
        extra_instruments: vec![ExtraInstrument {
            instrument: underlying_id(),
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
fn greeks_block_appears_only_with_enabled_and_valid_inputs() {
    // Disabled (default): the report has no analytics section at all.
    let disabled = option_run_config();
    let report = BacktestRunner::run_buy_and_hold(&disabled).unwrap();
    assert!(report.analytics.is_none());
    let json = serde_json::to_value(&report).unwrap();
    assert!(
        json.get("analytics").is_none(),
        "disabled run must omit the analytics key entirely"
    );

    // Enabled with valid sourced inputs: one row for the registered option, carrying the
    // named model and both source labels.
    let mut enabled = option_run_config();
    enabled.analytics = enabled_analytics();
    let report = BacktestRunner::run_buy_and_hold(&enabled).unwrap();
    let analytics = report.analytics.expect("analytics section");
    assert_eq!(analytics.rows.len(), 1);
    assert!(analytics.failures.is_empty(), "{:?}", analytics.failures);
    let row = &analytics.rows[0];
    assert_eq!(row.instrument, option_id());
    assert_eq!(row.model, "black_scholes_merton");
    assert_eq!(row.vol_source, "manual:test");
    assert_eq!(row.rate_source, "manual:fomc-2024");
    assert!(row.value.is_finite() && row.value > 0.0, "{}", row.value);
    assert!(
        row.delta > 0.0 && row.delta < 1.0,
        "call delta {}",
        row.delta
    );
    assert!(row.gamma > 0.0 && row.vega > 0.0);
    assert_eq!(
        analytics.evaluated_ts,
        time::macros::datetime!(2024-06-05 00:00:00 UTC),
        "v1 evaluates once, at the last accepted event instant"
    );
}

#[test]
fn missing_rate_source_fails_the_run_with_a_named_error() {
    let mut cfg = option_run_config();
    cfg.analytics.enabled = true; // no rate/div_yield/vol configured
    let error = BacktestRunner::run_buy_and_hold(&cfg)
        .unwrap_err()
        .to_string();
    assert!(error.contains("analytics.rate"), "{error}");

    // A rate series that starts after the replay range fails closed at evaluation.
    let mut late = option_run_config();
    late.analytics = enabled_analytics();
    late.analytics.rate = Some(InputSource::Series {
        source: "csv:late-rates".into(),
        rows: vec![(time::macros::datetime!(2030-01-01 00:00:00 UTC), 0.05)],
    });
    let error = BacktestRunner::run_buy_and_hold(&late)
        .unwrap_err()
        .to_string();
    assert!(error.contains("no observation at or before"), "{error}");
}

#[test]
fn analytics_section_is_deterministic_across_runs() {
    let mut cfg = option_run_config();
    cfg.analytics = enabled_analytics();
    let first = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    let second = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    assert_eq!(
        serde_json::to_string(&first.analytics).unwrap(),
        serde_json::to_string(&second.analytics).unwrap()
    );
}

#[test]
fn expired_options_are_recorded_as_failures_not_dropped() {
    let mut cfg = option_run_config();
    cfg.analytics = enabled_analytics();
    // Expiry before the replay range: valuation must fail closed per row, visibly.
    cfg.option.expiry_ts = Some(time::macros::datetime!(2024-06-01 20:00:00 UTC));
    cfg.expiry = Some("2024-06-01".into());
    let report = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    let analytics = report.analytics.expect("analytics section");
    assert!(analytics.rows.is_empty());
    assert_eq!(analytics.failures.len(), 1);
    assert_eq!(analytics.failures[0].instrument, option_id());
    assert!(
        analytics.failures[0].error.contains("expired"),
        "{}",
        analytics.failures[0].error
    );
}

/// LAYERING GUARD: analytics never feeds execution. No source file under `execution/`,
/// `engine/`, or `state/` may reference `crate::analytics`; market prices drive fills and
/// settlement, theoretical values are reporting/strategy inputs only. This test walks the
/// real source tree so any future import fails loudly here.
#[test]
fn layering_guard_no_analytics_import_in_execution_engine_state() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    for module in ["execution", "engine", "state"] {
        let mut pending = vec![src.join(module)];
        let mut visited = 0usize;
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                    continue;
                }
                visited += 1;
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !text.contains("crate::analytics"),
                    "{} references crate::analytics; {module}/ must never import analytics \
                     (theoretical values cannot feed execution)",
                    path.display()
                );
            }
        }
        assert!(visited > 0, "no sources found under src/{module}");
    }
}
