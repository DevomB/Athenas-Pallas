//! Fail-closed multi-currency NAV: reporting currency, FX binding, and no-lookahead conversion.

mod common;

use athenas_pallas::backtest::{BacktestConfig, BacktestRunner, DataFormat, ExtraInstrument};
use athenas_pallas::instrument::{Asset, AssetClass, InstrumentId};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

fn write_csv(dir: &std::path::Path, name: &str, rows: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).expect("create csv");
    writeln!(file, "ts,open,high,low,close,volume").expect("header");
    for row in rows {
        writeln!(file, "{row}").expect("row");
    }
    path
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pallas_fx_reporting_{label}"));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn forex_extra(symbol: &str, data_path: Option<PathBuf>) -> ExtraInstrument {
    ExtraInstrument {
        instrument: InstrumentId::new("test", symbol),
        asset_class: AssetClass::Forex,
        lot_size: None,
        tick_size: None,
        contract_multiplier: None,
        expiry: None,
        margin_initial_rate: None,
        option_kind: None,
        option_strike: None,
        option_underlying: None,
        data_path,
        data_format: Some(DataFormat::Ohlcv),
    }
}

/// Primary USD-quoted equity plus a EUR-quoted forex leg with replay data: a multi-quote,
/// multi-instrument run that samples portfolio-level NAV.
fn multi_quote_config(label: &str) -> BacktestConfig {
    let dir = temp_dir(label);
    let aaa = write_csv(
        &dir,
        "aaa.csv",
        &[
            "2024-01-02T01:00:00Z,100,100,100,100,1000",
            "2024-01-03T01:00:00Z,100,100,100,100,1000",
        ],
    );
    let gbpeur = write_csv(
        &dir,
        "gbpeur.csv",
        &[
            "2024-01-02T00:00:00Z,1.15,1.15,1.15,1.15,1000",
            "2024-01-03T00:00:00Z,1.16,1.16,1.16,1.16,1000",
        ],
    );
    BacktestConfig {
        data_path: aaa,
        data_format: DataFormat::Ohlcv,
        instrument: InstrumentId::new("test", "AAA"),
        asset_class: AssetClass::Equity,
        base_asset: Some("AAA".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([(Asset::new("USD"), Decimal::new(10_000, 0))]),
        fee_bps: Decimal::ZERO,
        slippage_bps: Decimal::ZERO,
        half_spread_bps: Decimal::ZERO,
        extra_instruments: vec![forex_extra("GBPEUR", Some(gbpeur))],
        ..BacktestConfig::default()
    }
}

#[test]
fn multi_quote_without_reporting_currency_fails_closed() {
    let cfg = multi_quote_config("no_reporting");
    let error = BacktestRunner::run_buy_and_hold(&cfg)
        .expect_err("multi-quote registry without reporting currency must fail")
        .to_string();
    assert!(
        error.contains("multi-currency registry requires reporting_currency"),
        "{error}"
    );
}

#[test]
fn missing_fx_pair_fails_closed() {
    let mut cfg = multi_quote_config("missing_pair");
    cfg.reporting_currency = Some(Asset::new("USD"));
    // GBPEUR binds GBP<->EUR only; the EUR quote has no path to USD.
    let error = BacktestRunner::run_buy_and_hold(&cfg)
        .expect_err("unbindable quote<->reporting pair must fail")
        .to_string();
    assert!(error.contains("EUR<->USD"), "{error}");
}

#[test]
fn nav_converts_at_event_timestamps_no_lookahead() {
    let dir = temp_dir("no_lookahead");
    // AAA holds at 100 so the USD bucket is a constant 10000 (fees and spread are zero);
    // every NAV move comes from the EURUSD rate applied to the 1000 EUR cash balance.
    let aaa = write_csv(
        &dir,
        "aaa.csv",
        &[
            "2024-01-02T01:00:00Z,100,100,100,100,1000",
            "2024-01-03T01:00:00Z,100,100,100,100,1000",
            "2024-01-04T01:00:00Z,100,100,100,100,1000",
        ],
    );
    let eurusd = write_csv(
        &dir,
        "eurusd.csv",
        &[
            "2024-01-02T00:00:00Z,1.10,1.10,1.10,1.10,1000",
            "2024-01-03T00:00:00Z,1.20,1.20,1.20,1.20,1000",
            "2024-01-04T00:00:00Z,1.30,1.30,1.30,1.30,1000",
        ],
    );
    let cfg = BacktestConfig {
        data_path: aaa,
        data_format: DataFormat::Ohlcv,
        instrument: InstrumentId::new("test", "AAA"),
        asset_class: AssetClass::Equity,
        base_asset: Some("AAA".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([
            (Asset::new("USD"), Decimal::new(10_000, 0)),
            (Asset::new("EUR"), Decimal::new(1_000, 0)),
        ]),
        fee_bps: Decimal::ZERO,
        slippage_bps: Decimal::ZERO,
        half_spread_bps: Decimal::ZERO,
        extra_instruments: vec![
            forex_extra("EURUSD", Some(eurusd)),
            // Registered EUR-quoted leg (no data) that makes the registry multi-quote.
            forex_extra("GBPEUR", None),
        ],
        reporting_currency: Some(Asset::new("USD")),
        ..BacktestConfig::default()
    };
    let report = BacktestRunner::run_buy_and_hold(&cfg).expect("run");
    // Six merged bar events: EURUSD then AAA per day. Each sample must use the EURUSD rate
    // already observed at that timestamp, never a later one: 10000 + 1000 * rate.
    let expected = [
        Decimal::from(11_100u64),
        Decimal::from(11_100u64),
        Decimal::from(11_200u64),
        Decimal::from(11_200u64),
        Decimal::from(11_300u64),
        Decimal::from(11_300u64),
    ];
    let sampled: Vec<Decimal> = report
        .equity_curve
        .iter()
        .map(|point| point.equity_quote)
        .collect();
    assert_eq!(sampled, expected, "curve: {sampled:?}");
}

#[test]
fn single_quote_run_unchanged() {
    let base_cfg = BacktestConfig {
        data_path: common::fixture("EXAMPLE_1d.csv"),
        data_format: DataFormat::Ohlcv,
        instrument: InstrumentId::new("test", "EXAMPLE"),
        asset_class: AssetClass::Equity,
        balances: HashMap::from([(Asset::new("USD"), Decimal::new(10_000, 0))]),
        ..BacktestConfig::default()
    };
    let without = BacktestRunner::run_buy_and_hold(&base_cfg).expect("run without reporting");
    let mut with_cfg = base_cfg;
    with_cfg.reporting_currency = Some(Asset::new("USD"));
    let with = BacktestRunner::run_buy_and_hold(&with_cfg).expect("run with reporting");

    assert_eq!(
        normalize(serde_json::to_value(&without).expect("json")),
        normalize(serde_json::to_value(&with).expect("json")),
        "single-quote reports must match byte-for-byte modulo volatile fields"
    );
}

/// Strip run-volatile fields: random order ids, wall time, and the capsule derived from them.
fn normalize(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("reproducibility");
        object.remove("wall_time_ms");
    }
    scrub_order_ids(&mut value);
    value
}

fn scrub_order_ids(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(id) = map.get_mut("order_id") {
                *id = serde_json::Value::String("<order-id>".into());
            }
            for nested in map.values_mut() {
                scrub_order_ids(nested);
            }
        }
        serde_json::Value::Array(items) => {
            for nested in items {
                scrub_order_ids(nested);
            }
        }
        _ => {}
    }
}
