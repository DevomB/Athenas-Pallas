//! Manifest, provenance, and result types persisted next to Databento caches.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::events::{Error, Result};

pub(super) const CACHE_MANIFEST_VERSION: u32 = 2;

/// Result of resolving a Databento cache request.
#[derive(Clone, Debug)]
pub struct DatabentoCacheResult {
    /// Final engine CSV path.
    pub cache_path: PathBuf,
    /// Estimated Databento cost in USD when an API estimate was needed.
    pub estimated_cost_usd: Option<f64>,
    /// Whether data was fetched during this call.
    pub fetched: bool,
    /// Persisted typed point-in-time definitions when requested.
    pub definitions_path: Option<PathBuf>,
}

/// One resolved instrument observed while materializing a basket.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DatabentoResolvedSymbol {
    /// Requested input symbol.
    pub input_symbol: String,
    /// Vendor-resolved symbol recorded from the stream.
    pub resolved_symbol: String,
    /// Distinct publisher ids observed for this symbol.
    pub publisher_ids: Vec<u16>,
    /// Distinct numeric instrument ids observed for this symbol.
    pub instrument_ids: Vec<u32>,
    /// Rows materialized for this symbol.
    pub source_row_count: usize,
    /// Relative path inside a multi-symbol OHLCV basket directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    /// SHA-256 of the per-symbol file when split into a basket directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Versioned provenance for a materialized raw Databento cache.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DatabentoCacheManifest {
    /// Manifest schema version.
    pub version: u32,
    /// Databento dataset code.
    pub dataset: String,
    /// Requested publisher/raw input symbols.
    pub input_symbols: Vec<String>,
    /// Every resolved symbol/publisher observed; must cover the full input basket.
    pub resolved: Vec<DatabentoResolvedSymbol>,
    /// Input symbology.
    pub stype_in: String,
    /// Databento schema.
    pub schema: String,
    /// Inclusive request start.
    pub start: String,
    /// Exclusive request end.
    pub end: String,
    /// Retrieval timestamp.
    pub retrieved_at: String,
    /// Materialized row count across the complete basket.
    pub source_row_count: usize,
    /// SHA-256 of the final raw artifact (file hash or basket integrity hash).
    pub raw_sha256: String,
    /// Explicit adjustment policy.
    pub adjustment_mode: String,
    /// Databento Rust client compatibility line.
    pub databento_client: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct SymbolAccum {
    pub(super) input_symbol: String,
    pub(super) resolved_symbol: String,
    pub(super) publishers: BTreeSet<u16>,
    pub(super) instrument_ids: BTreeSet<u32>,
    pub(super) rows: usize,
}

#[derive(Clone, Debug)]
pub(super) struct BasketFetchResult {
    pub(super) source_row_count: usize,
    pub(super) resolved: Vec<DatabentoResolvedSymbol>,
}

/// One persisted adjustment-factor record, including non-applied statuses.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdjustmentFactorRecord {
    /// Corporate-action event identifier.
    pub event_id: String,
    /// Effective date.
    pub ex_date: String,
    /// `apply`, `pending`, or `rescind`.
    pub status: String,
    /// Vendor factor.
    pub factor: f64,
    /// Vendor reason code.
    pub reason: u32,
    /// Shareholder option number.
    pub option: u32,
    /// Record publication time.
    pub ts_created: String,
}

/// Provenance for a separately materialized adjusted OHLCV cache.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DatabentoAdjustedManifest {
    /// Manifest schema version.
    pub version: u32,
    /// Immutable raw CSV input.
    pub raw_cache_path: String,
    /// SHA-256 of the raw CSV.
    pub raw_sha256: String,
    /// SHA-256 of the persisted factor response.
    pub adjustment_factors_sha256: String,
    /// SHA-256 of the adjusted CSV.
    pub adjusted_sha256: String,
    /// Materialized row count.
    pub source_row_count: usize,
    /// Explicit adjustment policy.
    pub adjustment_mode: String,
    /// All returned factor statuses, including pending/rescinded records.
    pub factors: Vec<AdjustmentFactorRecord>,
}

/// Engine-relevant point-in-time fields mapped from a Databento definition record.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DatabentoInstrumentDefinition {
    /// Capture time of this definition version.
    pub ts_recv: String,
    /// Publisher and numeric instrument identity.
    pub publisher_id: u16,
    /// Publisher instrument id.
    pub instrument_id: u32,
    /// Publisher raw symbol.
    pub raw_symbol: String,
    /// Engine asset class.
    pub asset_class: String,
    /// Quote/settlement currency.
    pub currency: String,
    /// Minimum price increment.
    pub tick_size: String,
    /// Minimum round-lot quantity.
    pub lot_size: String,
    /// Economic contract multiplier for derivatives.
    pub contract_multiplier: Option<String>,
    /// Last eligible trade time.
    pub expiration: Option<String>,
    /// `call` or `put`.
    pub option_kind: Option<String>,
    /// Option strike.
    pub option_strike: Option<String>,
    /// Publisher raw underlying symbol.
    pub option_underlying: Option<String>,
    /// `add`, `modify`, or `delete`.
    pub update_action: String,
}

pub(super) fn format_utc(value: OffsetDateTime) -> Result<String> {
    value
        .format(&Rfc3339)
        .map_err(|error| Error::Invalid(format!("invalid databento metadata timestamp: {error}")))
}

pub(super) fn write_json_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        Error::Invalid(format!(
            "invalid databento metadata path '{}': missing parent directory",
            path.display()
        ))
    })?;
    fs::create_dir_all(parent)?;
    let tmp = path.with_extension("json.tmp");
    let mut writer = BufWriter::new(File::create(&tmp)?);
    serde_json::to_writer_pretty(&mut writer, value)?;
    writer.flush()?;
    drop(writer);
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(tmp, path)?;
    Ok(())
}
