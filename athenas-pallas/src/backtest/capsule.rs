//! Per-run reproducibility capsule: config, input hashes, engine version, report hash.
#![allow(missing_docs)]

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::config::BacktestConfig;
use super::report::{BacktestParameters, BacktestReport, DataSourceMetadata};
use super::source_loader::data_format_name;
use crate::data::hash::{sha256_bytes, sha256_file};
use crate::instrument::InstrumentId;

/// SHA-256 binding for one data-side `*.manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ManifestHashEntry {
    /// Instrument this manifest belongs to.
    pub instrument: InstrumentId,
    /// Absolute or configured path to the manifest file.
    pub manifest_path: String,
    /// Lowercase hex SHA-256 of the manifest bytes.
    pub sha256: String,
}

/// Effective run settings after defaults and inference (JSON-stable).
#[derive(Clone, Debug, Serialize)]
pub struct ResolvedRunConfig {
    pub instrument: InstrumentId,
    pub asset_class: String,
    pub data_path: String,
    pub data_format: String,
    pub fee_bps: String,
    pub slippage_bps: String,
    pub half_spread_bps: String,
    pub buy_and_hold_qty: Option<String>,
    pub periods_per_year: f64,
    pub bar_interval: Option<String>,
    pub session_filter: Option<String>,
    pub auto_periods_per_year: bool,
    pub risk_free_annual: f64,
    pub max_position_abs: Option<String>,
    pub max_daily_loss_quote: Option<String>,
    pub margin_initial_rate: Option<String>,
    pub record_equity_curve: bool,
    pub strategy_path: Option<String>,
    pub strategy_parameters: std::collections::HashMap<String, serde_json::Value>,
    pub initial_balances: std::collections::BTreeMap<String, String>,
    pub extra_instruments: Vec<ResolvedExtraInstrument>,
    pub fee_schedule: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_fee_bps: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_fee_bps: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bar_participation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participation_remainder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_bars: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oco_trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_expiry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_margin_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_initial_pct: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_maintenance_pct: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_general_collateral_rate_bps: Option<String>,
    /// Economics mode, recorded when non-default (`strict`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub economics: Option<String>,
}

/// Extra instrument as resolved for the capsule.
#[derive(Clone, Debug, Serialize)]
pub struct ResolvedExtraInstrument {
    pub instrument: InstrumentId,
    pub asset_class: String,
    pub data_path: Option<String>,
    pub data_format: Option<String>,
}

/// SHA-256 binding for one path-configured auxiliary economic input (funding-rate CSVs,
/// FX financing rate CSVs, analytics rate/div_yield/vol CSV series).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuxiliaryInputHash {
    /// What the input feeds, e.g. `funding_source:test:BTCUSD` or `analytics_rate`.
    pub role: String,
    /// Resolved file path as configured.
    pub path: String,
    /// Lowercase hex SHA-256 of the file bytes at capsule time.
    pub sha256: String,
}

/// Complete reproducibility envelope attached to every backtest report.
#[derive(Clone, Debug, Serialize)]
pub struct ReproducibilityCapsule {
    /// Resolved effective config for this run.
    pub resolved_config: ResolvedRunConfig,
    /// Hashes of adjacent data manifests (empty when none exist).
    pub data_manifest_hashes: Vec<ManifestHashEntry>,
    /// SHA-256 of strategy source file or deterministic directory digest.
    pub strategy_source_hash: Option<String>,
    /// Engine crate version (`athenas-pallas@<version>`).
    pub engine_version: String,
    /// SHA-256 of the report JSON excluding the `reproducibility` field.
    pub report_hash: String,
    /// Named economic models observed during the run (single source: a copy of the
    /// report's `parameters.economic_models`; omitted when empty so default capsules are
    /// byte-stable).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub economic_models: std::collections::BTreeMap<String, String>,
    /// Configured NAV reporting currency, when one was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reporting_currency: Option<String>,
    /// SHA-256 bindings for every path-configured economic input in the run config
    /// (config enumeration order; a file missing at capsule time is skipped — the run
    /// already failed closed at load if a configured source could not serve).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auxiliary_input_hashes: Vec<AuxiliaryInputHash>,
}

impl ReproducibilityCapsule {
    /// Build the capsule for a finished report (before the capsule is attached).
    pub fn from_run(cfg: &BacktestConfig, report: &BacktestReport) -> Self {
        let resolved_config = ResolvedRunConfig::from_run(cfg, &report.parameters);
        let data_manifest_hashes = hash_data_manifests(&report.data.sources);
        let strategy_source_hash = cfg
            .strategy_path
            .as_ref()
            .and_then(|path| hash_strategy_source(path).ok());
        let engine_version = engine_version();
        let report_hash = hash_report_body(report);
        Self {
            resolved_config,
            data_manifest_hashes,
            strategy_source_hash,
            engine_version,
            report_hash,
            economic_models: report.parameters.economic_models.clone(),
            reporting_currency: cfg
                .reporting_currency
                .as_ref()
                .map(std::string::ToString::to_string),
            auxiliary_input_hashes: hash_auxiliary_inputs(cfg),
        }
    }
}

/// Enumerate every path-configured economic input from `cfg` and hash the files that
/// exist: per-instrument perp `funding_source` CSVs (primary then extras, config order),
/// `[fx.financing]` long/short rate CSVs, and `[analytics]` rate/div_yield/vol CSV
/// series. Inline analytics constants carry no file and are skipped.
fn hash_auxiliary_inputs(cfg: &BacktestConfig) -> Vec<AuxiliaryInputHash> {
    let mut inputs: Vec<(String, String)> = Vec::new();
    let mut funding = |instrument: &InstrumentId, source: &Option<String>| {
        if let Some(path) = source.as_deref().and_then(csv_label_path) {
            inputs.push((format!("funding_source:{instrument}"), path.to_owned()));
        }
    };
    funding(&cfg.instrument, &cfg.instrument_economics.funding_source);
    for extra in &cfg.extra_instruments {
        funding(&extra.instrument, &extra.economics.funding_source);
    }
    if let Some(financing) = &cfg.fx_financing {
        for (role, label) in [
            ("fx_financing_long_rate_source", &financing.long_rate_source),
            (
                "fx_financing_short_rate_source",
                &financing.short_rate_source,
            ),
        ] {
            if let Some(path) = csv_label_path(label) {
                inputs.push((role.to_owned(), path.to_owned()));
            }
        }
    }
    for (role, input) in [
        ("analytics_rate", &cfg.analytics.rate),
        ("analytics_div_yield", &cfg.analytics.div_yield),
        ("analytics_vol", &cfg.analytics.vol),
    ] {
        if let Some(crate::analytics::InputSource::Series { source, .. }) = input {
            if let Some(path) = csv_label_path(source) {
                inputs.push((role.to_owned(), path.to_owned()));
            }
        }
    }
    inputs
        .into_iter()
        .filter_map(|(role, path)| {
            let sha256 = sha256_file(Path::new(&path)).ok()?;
            Some(AuxiliaryInputHash { role, path, sha256 })
        })
        .collect()
}

/// Path behind a `csv:<path>` source label (`None` for any other label form).
fn csv_label_path(label: &str) -> Option<&str> {
    label.trim().strip_prefix("csv:")
}

impl ResolvedRunConfig {
    fn from_run(cfg: &BacktestConfig, parameters: &BacktestParameters) -> Self {
        Self {
            instrument: cfg.instrument.clone(),
            asset_class: cfg.asset_class.name().into(),
            data_path: cfg.data_path.display().to_string(),
            data_format: data_format_name(cfg.data_format).into(),
            fee_bps: parameters.fee_bps.clone(),
            slippage_bps: parameters.slippage_bps.clone(),
            half_spread_bps: parameters.half_spread_bps.clone(),
            buy_and_hold_qty: parameters.buy_and_hold_qty.clone(),
            periods_per_year: parameters.periods_per_year,
            bar_interval: parameters.bar_interval.clone(),
            session_filter: parameters.session_filter.clone(),
            auto_periods_per_year: cfg.auto_periods_per_year,
            risk_free_annual: parameters.risk_free_annual,
            max_position_abs: parameters.max_position_abs.clone(),
            max_daily_loss_quote: parameters.max_daily_loss_quote.clone(),
            margin_initial_rate: parameters.margin_initial_rate.clone(),
            record_equity_curve: parameters.record_equity_curve,
            strategy_path: parameters.strategy_path.clone(),
            strategy_parameters: parameters.strategy_parameters.clone(),
            initial_balances: parameters.initial_balances.clone(),
            extra_instruments: cfg
                .extra_instruments
                .iter()
                .map(|extra| ResolvedExtraInstrument {
                    instrument: extra.instrument.clone(),
                    asset_class: extra.asset_class.name().into(),
                    data_path: extra
                        .data_path
                        .as_ref()
                        .map(|path| path.display().to_string()),
                    data_format: extra.data_format.map(data_format_name).map(str::to_owned),
                })
                .collect(),
            fee_schedule: parameters.fee_schedule.clone(),
            maker_fee_bps: parameters.maker_fee_bps.clone(),
            taker_fee_bps: parameters.taker_fee_bps.clone(),
            max_bar_participation: parameters.max_bar_participation.clone(),
            participation_remainder: parameters.participation_remainder.clone(),
            latency_bars: parameters.latency_bars,
            latency_model: parameters.latency_model.clone(),
            oco_trigger: parameters.oco_trigger.clone(),
            day_expiry: parameters.day_expiry.clone(),
            short_selling_margin_model: parameters.short_selling_margin_model.clone(),
            short_selling_initial_pct: parameters.short_selling_initial_pct.clone(),
            short_selling_maintenance_pct: parameters.short_selling_maintenance_pct.clone(),
            short_selling_general_collateral_rate_bps: parameters
                .short_selling_general_collateral_rate_bps
                .clone(),
            economics: parameters.economics.clone(),
        }
    }
}

/// Engine version string embedded in every capsule.
pub fn engine_version() -> String {
    format!("athenas-pallas@{}", env!("CARGO_PKG_VERSION"))
}

fn hash_data_manifests(sources: &[DataSourceMetadata]) -> Vec<ManifestHashEntry> {
    let mut out = Vec::new();
    for source in sources {
        let Some(manifest_path) = &source.manifest_path else {
            continue;
        };
        let Ok(sha256) = sha256_file(Path::new(manifest_path)) else {
            continue;
        };
        out.push(ManifestHashEntry {
            instrument: source.instrument.clone(),
            manifest_path: manifest_path.clone(),
            sha256,
        });
    }
    out
}

fn hash_report_body(report: &BacktestReport) -> String {
    let mut value = match serde_json::to_value(report) {
        Ok(value) => value,
        Err(_) => return sha256_bytes(b""),
    };
    if let Some(object) = value.as_object_mut() {
        object.remove("reproducibility");
    }
    match serde_json::to_vec(&value) {
        Ok(bytes) => sha256_bytes(&bytes),
        Err(_) => sha256_bytes(b""),
    }
}

fn hash_strategy_source(path: &Path) -> std::io::Result<String> {
    if path.is_file() {
        return sha256_file(path);
    }
    if !path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "strategy path missing",
        ));
    }
    let mut files = collect_files(path)?;
    files.sort();
    let mut hasher = Sha256::new();
    for file in files {
        let rel = file.strip_prefix(path).unwrap_or(&file);
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update([0]);
        let mut handle = File::open(&file)?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = handle.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        hasher.update([0]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn collect_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir)? {
            classify_entry(&entry?, &mut stack, &mut out)?;
        }
    }
    Ok(out)
}

/// Route one directory entry: descend into source directories, keep source files, skip
/// generated trees and build artifacts.
fn classify_entry(
    entry: &std::fs::DirEntry,
    stack: &mut Vec<PathBuf>,
    out: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    let path = entry.path();
    let file_type = entry.file_type()?;
    if file_type.is_dir() {
        if !is_generated_dir(&entry.file_name().to_string_lossy()) {
            stack.push(path);
        }
    } else if file_type.is_file() && !is_generated_file(&path) {
        out.push(path);
    }
    Ok(())
}

fn is_generated_dir(name: &str) -> bool {
    // Source capsules intentionally skip conventional build/cache trees; use a
    // manifest-based include list if a strategy ever requires generated source.
    name.starts_with('.')
        || name == "__pycache__"
        || name == "target"
        || name == "build"
        || name.starts_with("build-")
}

fn is_generated_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
        || path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "a" | "dll" | "dylib" | "exe" | "lib" | "o" | "obj" | "pdb" | "pyc" | "so"
                )
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backtest::report::{DataMetadata, FinalPosition};
    use crate::instrument::InstrumentId;
    use rust_decimal::Decimal;
    use std::collections::HashMap;
    use std::io::Write;

    fn empty_report() -> BacktestReport {
        BacktestReport {
            pnl: "0".into(),
            pnl_pct: "0".into(),
            max_drawdown: 0.0,
            sharpe: 0.0,
            sortino: 0.0,
            fill_count: 0,
            equity_curve: Vec::new(),
            fills: Vec::new(),
            wall_time_ms: 0,
            win_rate: 0.0,
            profit_factor: 0.0,
            closed_trades: 0,
            per_strategy: Vec::new(),
            parameters: BacktestParameters::default(),
            data: DataMetadata::default(),
            total_fees: "0".into(),
            turnover: "0".into(),
            risk_rejection_count: 0,
            execution_rejection_count: 0,
            rejections: Vec::new(),
            pending_orders: Vec::new(),
            final_positions: vec![FinalPosition {
                instrument: InstrumentId::new("test", "EXAMPLE"),
                qty: "0".into(),
            }],
            first_fill_event: None,
            first_fill_ts: None,
            strategy_diagnostics: serde_json::Map::new(),
            corp_action_settlements: Vec::new(),
            roll_ledger: Default::default(),
            cash_flows: Vec::new(),
            short_selling: None,
            options: None,
            analytics: None,
            risk: None,
            liquidations: Vec::new(),
            max_drawdown_duration_days: None,
            max_drawdown_recovery_days: None,
            research_metrics: None,
            cost_attribution: None,
            attribution: None,
            reproducibility: None,
        }
    }

    #[test]
    fn engine_version_includes_crate_version() {
        let version = engine_version();
        assert!(version.starts_with("athenas-pallas@"));
        assert!(version.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn capsule_hashes_report_body_without_itself() {
        let cfg = BacktestConfig::default();
        let report = empty_report();
        let capsule = ReproducibilityCapsule::from_run(&cfg, &report);
        assert!(!capsule.report_hash.is_empty());
        assert_eq!(capsule.engine_version, engine_version());
        assert!(capsule.data_manifest_hashes.is_empty());
        assert!(capsule.strategy_source_hash.is_none());
        assert_eq!(capsule.resolved_config.instrument.exchange, "test");
        assert_eq!(capsule.resolved_config.instrument.symbol, "EXAMPLE");

        let expected = {
            let mut value = serde_json::to_value(&report).unwrap();
            value.as_object_mut().unwrap().remove("reproducibility");
            sha256_bytes(&serde_json::to_vec(&value).unwrap())
        };
        assert_eq!(capsule.report_hash, expected);
    }

    #[test]
    fn strategy_source_hash_tracks_file_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "pallas-capsule-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let strategy = dir.join("strategy.py");
        {
            let mut f = File::create(&strategy).unwrap();
            writeln!(f, "print('a')").unwrap();
        }
        let hash_a = hash_strategy_source(&strategy).unwrap();
        {
            let mut f = File::create(&strategy).unwrap();
            writeln!(f, "print('b')").unwrap();
        }
        let hash_b = hash_strategy_source(&strategy).unwrap();
        assert_ne!(hash_a, hash_b);

        let cfg = BacktestConfig {
            strategy_path: Some(strategy),
            ..BacktestConfig::default()
        };
        let report = empty_report();
        let capsule = ReproducibilityCapsule::from_run(&cfg, &report);
        assert_eq!(
            capsule.strategy_source_hash.as_deref(),
            Some(hash_b.as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strategy_source_hash_ignores_build_artifacts() {
        let dir = std::env::temp_dir().join(format!(
            "pallas-capsule-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("build")).unwrap();
        std::fs::write(dir.join("strategy.py"), "print('source')\n").unwrap();
        let expected = hash_strategy_source(&dir).unwrap();
        std::fs::write(dir.join("build").join("strategy.exe"), "binary").unwrap();
        assert_eq!(hash_strategy_source(&dir).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_manifest_hashes_include_adjacent_manifest() {
        let dir = std::env::temp_dir().join(format!(
            "pallas-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("bars.manifest.json");
        {
            let mut f = File::create(&manifest).unwrap();
            write!(f, r#"{{"version":1,"adjustment_mode":"raw"}}"#).unwrap();
        }
        let instrument = InstrumentId::new("test", "EXAMPLE");
        let sources = vec![DataSourceMetadata {
            instrument: instrument.clone(),
            path: Some(dir.join("bars.csv").display().to_string()),
            manifest_path: Some(manifest.display().to_string()),
            adjustment_mode: Some("raw".into()),
            format: "ohlcv".into(),
        }];
        let hashes = hash_data_manifests(&sources);
        assert_eq!(hashes.len(), 1);
        assert_eq!(hashes[0].instrument, instrument);
        assert_eq!(hashes[0].sha256, sha256_file(&manifest).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolved_config_uses_default_balances_when_empty() {
        let cfg = BacktestConfig {
            balances: HashMap::new(),
            base_asset: Some("EXAMPLE".into()),
            quote_asset: Some("USD".into()),
            fee_bps: Decimal::from(10u64),
            ..BacktestConfig::default()
        };
        let parameters = BacktestParameters {
            fee_bps: "10".into(),
            periods_per_year: 252.0,
            ..BacktestParameters::from_config(&cfg)
        };
        let resolved = ResolvedRunConfig::from_run(&cfg, &parameters);
        assert_eq!(resolved.periods_per_year, 252.0);
        assert_eq!(
            resolved.initial_balances.get("USD").map(String::as_str),
            Some("10000")
        );
    }
}
