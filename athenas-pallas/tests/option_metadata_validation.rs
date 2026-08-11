//! Fail-closed option metadata: every missing economic field is a config error, the
//! Databento definitions path stays rejected for options, and provenance is recorded.

use athenas_pallas::backtest::config::{
    instrument_meta_from_config, validate_instruments, OptionEconomics,
};
use athenas_pallas::backtest::{BacktestConfig, DataFormat, ExtraInstrument};
use athenas_pallas::instrument::{
    Asset, AssetClass, InstrumentId, InstrumentMeta, OptionExerciseStyle, OptionKind,
    OptionSettlement,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::path::PathBuf;
use time::macros::datetime;

fn option_id() -> InstrumentId {
    InstrumentId::new("test", "SPY_C500")
}

fn underlying_id() -> InstrumentId {
    InstrumentId::new("test", "SPY")
}

/// Complete cash-settled European option economics; tests knock out one field at a time.
fn complete_option() -> OptionEconomics {
    OptionEconomics {
        kind: Some(OptionKind::Call),
        strike: Some(Decimal::from(500u64)),
        underlying: Some(underlying_id()),
        exercise_style: Some(OptionExerciseStyle::European),
        settlement: Some(OptionSettlement::Cash),
        deliverable_qty: None,
        premium_currency: Some(Asset::new("USD")),
        auto_exercise_threshold: Some(Decimal::new(1, 2)),
        expiry_ts: Some(datetime!(2024-06-21 20:00:00 UTC)),
        effective_ts: None,
    }
}

fn config_with(option: OptionEconomics) -> BacktestConfig {
    let mut config = BacktestConfig {
        instrument: option_id(),
        asset_class: AssetClass::Option,
        option,
        contract_multiplier: Some(Decimal::from(100u64)),
        ..BacktestConfig::default()
    };
    config.extra_instruments.push(ExtraInstrument {
        instrument: underlying_id(),
        asset_class: AssetClass::Equity,
        lot_size: None,
        tick_size: None,
        contract_multiplier: None,
        expiry: None,
        margin_initial_rate: None,
        option: OptionEconomics::default(),
        economics: Default::default(),
        data_path: Some(PathBuf::from("spy.csv")),
        data_format: Some(DataFormat::Ohlcv),
    });
    config
}

fn instruments_for(config: &BacktestConfig) -> HashMap<InstrumentId, InstrumentMeta> {
    HashMap::from([
        (option_id(), instrument_meta_from_config(config)),
        (underlying_id(), InstrumentMeta::spot("SPY", "USD")),
    ])
}

fn validation_error(option: OptionEconomics) -> String {
    let config = config_with(option);
    let instruments = instruments_for(&config);
    validate_instruments(&config, &instruments)
        .unwrap_err()
        .to_string()
}

#[test]
fn complete_metadata_validates_and_records_provenance() {
    let config = config_with(complete_option());
    let instruments = instruments_for(&config);
    validate_instruments(&config, &instruments).unwrap();
    let meta = &instruments[&option_id()];
    assert_eq!(meta.option_provenance.as_deref(), Some("toml"));
    assert_eq!(
        meta.option_effective_ts,
        Some(time::OffsetDateTime::UNIX_EPOCH),
        "statically-configured metadata is effective from the epoch"
    );
}

#[test]
fn missing_settlement_is_a_config_error() {
    let error = validation_error(OptionEconomics {
        settlement: None,
        ..complete_option()
    });
    assert!(error.contains("requires option_settlement"), "{error}");
}

#[test]
fn missing_threshold_is_a_config_error() {
    let error = validation_error(OptionEconomics {
        auto_exercise_threshold: None,
        ..complete_option()
    });
    assert!(
        error.contains("positive option_auto_exercise_threshold"),
        "{error}"
    );
}

#[test]
fn physical_without_deliverable_is_a_config_error() {
    let error = validation_error(OptionEconomics {
        settlement: Some(OptionSettlement::Physical),
        deliverable_qty: None,
        ..complete_option()
    });
    assert!(error.contains("positive option_deliverable_qty"), "{error}");

    // The converse is dead configuration and also fails closed.
    let error = validation_error(OptionEconomics {
        settlement: Some(OptionSettlement::Cash),
        deliverable_qty: Some(Decimal::from(100u64)),
        ..complete_option()
    });
    assert!(error.contains("must not set"), "{error}");
}

#[test]
fn date_only_expiry_is_a_config_error() {
    // No expiry_ts (and no expiry_time_utc to combine with a date) -> actionable error.
    let error = validation_error(OptionEconomics {
        expiry_ts: None,
        ..complete_option()
    });
    assert!(error.contains("expiry_time_utc"), "{error}");
    assert!(error.contains("expiry_ts"), "{error}");

    // The TOML surface enforces the same rule at parse time for a date-only [instrument].
    let dangling =
        BacktestConfig::load_toml_text("[instrument]\nexpiry_time_utc = \"20:00:00\"\n", None)
            .unwrap_err()
            .to_string();
    assert!(
        dangling.contains("requires the date-only expiry"),
        "{dangling}"
    );
}

#[test]
fn premium_currency_must_match_quote() {
    let error = validation_error(OptionEconomics {
        premium_currency: Some(Asset::new("EUR")),
        ..complete_option()
    });
    assert!(error.contains("must equal the quote asset"), "{error}");
}

/// The Databento definitions path stays rejected for options: definitions do not identify
/// exercise style, so option economics can never be inferred from them.
#[cfg(feature = "databento")]
#[test]
fn databento_option_definitions_still_rejected() {
    use athenas_pallas::data::databento::{
        apply_definition_to_config, DatabentoInstrumentDefinition,
    };

    let definition = DatabentoInstrumentDefinition {
        ts_recv: "2026-01-01T00:00:00Z".into(),
        publisher_id: 1,
        instrument_id: 2,
        raw_symbol: "AAPL  251219C00200000".into(),
        asset_class: "option".into(),
        currency: "USD".into(),
        tick_size: "0.01".into(),
        lot_size: "1".into(),
        contract_multiplier: Some("100".into()),
        expiration: Some("2025-12-19T00:00:00Z".into()),
        option_kind: Some("call".into()),
        option_strike: Some("200".into()),
        option_underlying: Some("AAPL".into()),
        update_action: "add".into(),
    };
    let mut config = BacktestConfig::default();
    let error = apply_definition_to_config(&mut config, definition)
        .unwrap_err()
        .to_string();
    assert!(error.contains("do not identify exercise style"), "{error}");
}
