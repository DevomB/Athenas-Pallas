//! `--config` TOML + CLI flag composition (CLI wins) and dual-scope fee/slippage rules.

use athenas_pallas::backtest::BacktestConfig;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::process::Command;

fn fixture_csv() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/data/EXAMPLE_1d.csv")
        .to_string_lossy()
        .replace('\\', "/")
}

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "pallas-config-precedence-{}-{name}",
        uuid::Uuid::new_v4()
    ))
}

/// Run `pallas-backtest` and return the report's `reproducibility.resolved_config`.
fn resolved_config(args: &[&str]) -> serde_json::Value {
    let output_path = temp_path("report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_pallas-backtest"))
        .args(args)
        .arg("--output")
        .arg(&output_path)
        .output()
        .expect("run pallas-backtest");
    assert!(
        output.status.success(),
        "backtest failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&output_path).expect("read report"))
            .expect("parse report");
    std::fs::remove_file(&output_path).ok();
    report["reproducibility"]["resolved_config"].clone()
}

fn write_toml(contents: &str) -> PathBuf {
    let path = temp_path("config.toml");
    std::fs::write(&path, contents).expect("write toml");
    path
}

fn example_toml() -> String {
    format!(
        r#"
[instrument]
exchange = "test"
symbol = "EXAMPLE"
asset_class = "equity"
base_asset = "EXAMPLE"
quote_asset = "USD"

[backtest]
data = "{data}"
data_format = "ohlcv"
fee_bps = 25
slippage_bps = 9
half_spread_bps = 4
"#,
        data = fixture_csv()
    )
}

#[test]
fn cli_overrides_toml_fee_bps() {
    let config = write_toml(&example_toml());
    let resolved = resolved_config(&["--config", config.to_str().unwrap(), "--fee-bps", "7"]);
    std::fs::remove_file(&config).ok();

    // The explicitly-passed flag wins over the TOML value...
    assert_eq!(resolved["fee_bps"], "7");
    // ...while flags left at their built-in defaults do not clobber TOML settings.
    assert_eq!(resolved["slippage_bps"], "9");
    assert_eq!(resolved["half_spread_bps"], "4");
    assert_eq!(resolved["data_format"], "ohlcv");
}

#[test]
fn toml_only_and_cli_only_unchanged() {
    // TOML-only: every TOML value survives untouched by CLI defaults.
    let config = write_toml(&example_toml());
    let resolved = resolved_config(&["--config", config.to_str().unwrap()]);
    std::fs::remove_file(&config).ok();
    assert_eq!(resolved["fee_bps"], "25");
    assert_eq!(resolved["slippage_bps"], "9");
    assert_eq!(resolved["half_spread_bps"], "4");
    assert_eq!(resolved["instrument"]["exchange"], "test");
    assert_eq!(resolved["instrument"]["symbol"], "EXAMPLE");
    assert_eq!(resolved["asset_class"], "equity");

    // CLI-only without flags: the historical built-in defaults.
    let resolved = resolved_config(&["--data", &fixture_csv()]);
    assert_eq!(resolved["fee_bps"], "10");
    assert_eq!(resolved["slippage_bps"], "5");
    assert_eq!(resolved["half_spread_bps"], "5");
    assert_eq!(resolved["instrument"]["exchange"], "test");
    assert_eq!(resolved["instrument"]["symbol"], "EXAMPLE");
    assert_eq!(resolved["asset_class"], "equity");
    assert_eq!(resolved["data_format"], "auto");

    // CLI-only with explicit flags: applied exactly as before.
    let resolved = resolved_config(&[
        "--data",
        &fixture_csv(),
        "--fee-bps",
        "3",
        "--slippage-bps",
        "2",
        "--half-spread-bps",
        "1",
        "--asset-class",
        "crypto",
        "--instrument",
        "test:EXAMPLE",
    ]);
    assert_eq!(resolved["fee_bps"], "3");
    assert_eq!(resolved["slippage_bps"], "2");
    assert_eq!(resolved["half_spread_bps"], "1");
    assert_eq!(resolved["asset_class"], "crypto");
}

#[test]
fn conflicting_dual_scope_fee_bps_rejected() {
    let error = BacktestConfig::load_toml_text("fee_bps = 12\n[backtest]\nfee_bps = 25\n", None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("conflicting fee_bps"), "{error}");
    assert!(error.contains("document root sets 12"), "{error}");
    assert!(error.contains("[backtest].fee_bps sets 25"), "{error}");
    assert!(error.contains("canonical"), "{error}");

    let error =
        BacktestConfig::load_toml_text("slippage_bps = 1\n[backtest]\nslippage_bps = 2\n", None)
            .unwrap_err()
            .to_string();
    assert!(error.contains("conflicting slippage_bps"), "{error}");
}

#[test]
fn matching_dual_scope_accepted() {
    let config = BacktestConfig::load_toml_text(
        "fee_bps = 25\nslippage_bps = 9\n[backtest]\nfee_bps = 25\nslippage_bps = 9\n",
        None,
    )
    .unwrap();
    assert_eq!(config.fee_bps, Decimal::from(25u64));
    assert_eq!(config.slippage_bps, Decimal::from(9u64));

    // Single-scope forms keep working: root-only and [backtest]-only.
    let root_only = BacktestConfig::load_toml_text("fee_bps = 11\n", None).unwrap();
    assert_eq!(root_only.fee_bps, Decimal::from(11u64));
    let scoped_only = BacktestConfig::load_toml_text("[backtest]\nfee_bps = 13\n", None).unwrap();
    assert_eq!(scoped_only.fee_bps, Decimal::from(13u64));
}
