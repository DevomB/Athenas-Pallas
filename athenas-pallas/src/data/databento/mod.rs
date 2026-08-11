//! Databento historical OHLCV fetch and CSV cache support.

mod adjust;
mod cache;
mod client;
mod definitions;
mod fetch;
mod inspect;
mod manifest;
mod normalize;
mod request;
mod schema;

pub use cache::{basket_symbol_path, cache_path, inspection_path, manifest_path};
pub use definitions::{apply_definition_to_config, load_definition_for_symbol};
pub use inspect::DatabentoInspection;
pub use manifest::{
    AdjustmentFactorRecord, DatabentoAdjustedManifest, DatabentoCacheManifest,
    DatabentoCacheResult, DatabentoInstrumentDefinition, DatabentoResolvedSymbol,
};
pub use request::{parse_datetime, parse_symbol_list, DatabentoFetchConfig};
pub use schema::{AdjustmentMode, DatabentoOhlcvSchema, DatabentoSType};

use std::collections::BTreeSet;
use std::fs::File;
use std::path::Path;

use adjust::{
    adjusted_manifest, adjusted_request_is_valid, fetch_adjustment_factors,
    materialize_adjusted_csv,
};
use cache::{
    cache_manifest, cached_request_is_valid, definitions_path, factors_path, raw_cache_path,
    raw_manifest_path,
};
use client::{confirm_cost, require_api_key};
use definitions::fetch_definitions;
use fetch::fetch_to_cache;
use inspect::inspect_request;
use manifest::write_json_atomic;

use crate::events::{Error, Result};

/// Resolve or fetch the cached Databento CSV.
pub fn ensure_cached_csv(cfg: &DatabentoFetchConfig) -> Result<DatabentoCacheResult> {
    validate_fetch_config(cfg)?;

    let raw_path = raw_cache_path(cfg);
    let path = cache_path(cfg);
    let raw_valid = !cfg.refresh_data && cached_request_is_valid(cfg, &raw_path)?;
    let definitions_ready = !cfg.import_definitions || definitions_path(cfg).is_file();
    if reusable_adjusted_cache(cfg, &raw_path, &path, raw_valid, definitions_ready)? {
        return Ok(DatabentoCacheResult {
            cache_path: path,
            estimated_cost_usd: None,
            fetched: false,
            definitions_path: cfg.import_definitions.then(|| definitions_path(cfg)),
        });
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| Error::Invalid(format!("databento async runtime failure: {err}")))?;
    let estimated_cost_usd = ensure_raw_cache(cfg, &raw_path, &path, raw_valid, &rt)?;
    if cfg.estimate_only {
        return Ok(DatabentoCacheResult {
            cache_path: path,
            estimated_cost_usd,
            fetched: false,
            definitions_path: None,
        });
    }
    ensure_definitions(cfg, definitions_ready, &rt)?;

    if cfg.adjustment_mode == AdjustmentMode::Raw {
        return Ok(DatabentoCacheResult {
            cache_path: raw_path,
            estimated_cost_usd,
            fetched: !raw_valid,
            definitions_path: cfg.import_definitions.then(|| definitions_path(cfg)),
        });
    }
    materialize_adjusted_cache(cfg, &raw_path, &path, &rt)?;
    Ok(DatabentoCacheResult {
        cache_path: path,
        estimated_cost_usd,
        fetched: true,
        definitions_path: cfg.import_definitions.then(|| definitions_path(cfg)),
    })
}

fn validate_fetch_config(cfg: &DatabentoFetchConfig) -> Result<()> {
    if cfg.symbols.is_empty() {
        return Err(Error::Invalid(
            "databento basket requires at least one symbol".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    for symbol in &cfg.symbols {
        if symbol.trim().is_empty() {
            return Err(Error::Invalid(
                "databento basket symbols must be non-empty".into(),
            ));
        }
        if !seen.insert(symbol.clone()) {
            return Err(Error::Invalid(format!(
                "duplicate databento symbol '{symbol}'"
            )));
        }
    }
    if cfg.end <= cfg.start {
        return Err(Error::Invalid(
            "invalid databento range: --end must be after --start".to_string(),
        ));
    }
    if cfg.cost_warning_usd < 0.0 {
        return Err(Error::Invalid(
            "invalid databento cost warning: --cost-warning-usd must be >= 0".to_string(),
        ));
    }
    if !cfg.schema.is_ohlcv() && cfg.adjustment_mode != AdjustmentMode::Raw {
        return Err(Error::Invalid(
            "adjustment policies apply only to OHLCV schemas".into(),
        ));
    }
    if cfg.symbols.len() > 1 && cfg.adjustment_mode != AdjustmentMode::Raw {
        return Err(Error::Invalid(
            "multi-symbol Databento baskets only support raw adjustment; request one symbol for adjusted materialization".into(),
        ));
    }
    if matches!(
        cfg.stype_in,
        DatabentoSType::Continuous | DatabentoSType::Parent
    ) {
        return Err(Error::Invalid(
            "continuous/parent symbols require a fetch path bound to DatedFuturesRollPolicy + RollLedger; request a dated raw symbol or configure an explicit engine roll instead".into(),
        ));
    }
    Ok(())
}

fn reusable_adjusted_cache(
    cfg: &DatabentoFetchConfig,
    raw_path: &Path,
    path: &Path,
    raw_valid: bool,
    definitions_ready: bool,
) -> Result<bool> {
    Ok(raw_valid
        && definitions_ready
        && cfg.adjustment_mode != AdjustmentMode::Raw
        && !cfg.estimate_only
        && adjusted_request_is_valid(cfg, raw_path, path)?)
}

fn ensure_raw_cache(
    cfg: &DatabentoFetchConfig,
    raw_path: &Path,
    path: &Path,
    raw_valid: bool,
    rt: &tokio::runtime::Runtime,
) -> Result<Option<f64>> {
    if !raw_valid || cfg.estimate_only {
        dotenvy::dotenv().ok();
        require_api_key()?;
        let inspection = rt.block_on(inspect_request(cfg))?;
        println!(
            "Databento estimated cost: ${:.6}; cache: {}",
            inspection.estimated_cost_usd,
            path.display()
        );

        if cfg.estimate_only {
            write_json_atomic(&inspection_path(cfg), &inspection)?;
            return Ok(Some(inspection.estimated_cost_usd));
        }

        confirm_cost(cfg, inspection.estimated_cost_usd)?;
        let materialization = rt.block_on(fetch_to_cache(cfg, raw_path))?;
        let manifest = cache_manifest(cfg, raw_path, &materialization)?;
        write_json_atomic(&raw_manifest_path(cfg), &manifest)?;
        return Ok(Some(inspection.estimated_cost_usd));
    }
    Ok(None)
}

fn ensure_definitions(
    cfg: &DatabentoFetchConfig,
    definitions_ready: bool,
    rt: &tokio::runtime::Runtime,
) -> Result<()> {
    if cfg.import_definitions && (!definitions_ready || cfg.refresh_data) {
        dotenvy::dotenv().ok();
        require_api_key()?;
        let definitions = rt.block_on(fetch_definitions(cfg))?;
        write_json_atomic(&definitions_path(cfg), &definitions)?;
    }
    Ok(())
}

fn materialize_adjusted_cache(
    cfg: &DatabentoFetchConfig,
    raw_path: &Path,
    path: &Path,
    rt: &tokio::runtime::Runtime,
) -> Result<()> {
    dotenvy::dotenv().ok();
    require_api_key()?;
    let factors = if !cfg.refresh_data && factors_path(cfg).is_file() {
        serde_json::from_reader(File::open(factors_path(cfg))?)?
    } else {
        let factors = rt.block_on(fetch_adjustment_factors(cfg))?;
        write_json_atomic(&factors_path(cfg), &factors)?;
        factors
    };
    let source_row_count = materialize_adjusted_csv(raw_path, path, &factors, cfg.adjustment_mode)?;
    let manifest = adjusted_manifest(cfg, raw_path, path, source_row_count, factors)?;
    write_json_atomic(&manifest_path(cfg), &manifest)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_util {
    use std::path::PathBuf;

    use super::{
        parse_datetime, AdjustmentMode, DatabentoFetchConfig, DatabentoOhlcvSchema,
        DatabentoResolvedSymbol, DatabentoSType,
    };

    pub(crate) fn cfg() -> DatabentoFetchConfig {
        DatabentoFetchConfig {
            dataset: "EQUS.MINI".to_string(),
            symbols: vec!["AAPL".to_string()],
            schema: DatabentoOhlcvSchema::Ohlcv1D,
            start: parse_datetime("01-01-2025").unwrap(),
            end: parse_datetime("02-01-2025").unwrap(),
            stype_in: DatabentoSType::RawSymbol,
            cache_dir: PathBuf::from("data/databento"),
            refresh_data: false,
            cost_warning_usd: 1.0,
            yes: false,
            estimate_only: false,
            adjustment_mode: AdjustmentMode::Raw,
            import_definitions: false,
        }
    }

    pub(crate) fn resolved_aapl(rows: usize) -> DatabentoResolvedSymbol {
        DatabentoResolvedSymbol {
            input_symbol: "AAPL".into(),
            resolved_symbol: "AAPL".into(),
            publisher_ids: vec![1],
            instrument_ids: vec![32],
            source_row_count: rows,
            relative_path: None,
            sha256: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::cfg;
    use super::*;

    #[test]
    fn replay_rejects_implicit_vendor_roll_symbols() {
        let mut config = cfg();
        config.stype_in = DatabentoSType::Continuous;
        let error = ensure_cached_csv(&config).unwrap_err();
        assert!(error.to_string().contains("DatedFuturesRollPolicy"));
    }
}
