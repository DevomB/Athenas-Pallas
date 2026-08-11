//! Adjustment-factor retrieval and adjusted OHLCV CSV materialization.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::str::FromStr;

use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime};

use super::cache::{factors_path, manifest_path};
use super::client::map_api_error;
use super::manifest::{format_utc, AdjustmentFactorRecord, DatabentoAdjustedManifest};
use super::request::DatabentoFetchConfig;
use super::schema::AdjustmentMode;
use crate::data::hash::sha256_file;
use crate::events::{Error, Result};

pub(super) fn adjusted_request_is_valid(
    cfg: &DatabentoFetchConfig,
    raw_path: &Path,
    adjusted_path: &Path,
) -> Result<bool> {
    let factor_path = factors_path(cfg);
    let manifest_path = manifest_path(cfg);
    if !adjusted_path.is_file() || !factor_path.is_file() || !manifest_path.is_file() {
        return Ok(false);
    }
    let manifest: DatabentoAdjustedManifest =
        match serde_json::from_reader(File::open(manifest_path)?) {
            Ok(manifest) => manifest,
            Err(_) => return Ok(false),
        };
    Ok(manifest.version == 1
        && manifest.adjustment_mode == cfg.adjustment_mode.as_str()
        && manifest.raw_sha256 == sha256_file(raw_path)?
        && manifest.adjustment_factors_sha256 == sha256_file(&factor_path)?
        && manifest.adjusted_sha256 == sha256_file(adjusted_path)?)
}

pub(super) async fn fetch_adjustment_factors(
    cfg: &DatabentoFetchConfig,
) -> Result<Vec<AdjustmentFactorRecord>> {
    use databento::reference::{adjustment, AdjustmentStatus};

    let mut client = databento::ReferenceClient::builder()
        .key_from_env()
        .map_err(|err| Error::Invalid(format!("databento missing API key: {err}")))?
        .build()
        .map_err(map_api_error)?;
    let params = adjustment::GetRangeParams::builder()
        .symbols(cfg.symbols.clone())
        .stype_in(cfg.stype_in.as_dbn())
        .start(cfg.start)
        .end(cfg.end)
        .build();
    client
        .adjustment_factors()
        .get_range(&params)
        .await
        .map_err(map_api_error)?
        .into_iter()
        .map(|factor| {
            Ok(AdjustmentFactorRecord {
                event_id: factor.event_id,
                ex_date: factor.ex_date.to_string(),
                status: match factor.status {
                    AdjustmentStatus::Apply => "apply",
                    AdjustmentStatus::Pending => "pending",
                    AdjustmentStatus::Rescind => "rescind",
                }
                .into(),
                factor: factor.factor,
                reason: factor.reason,
                option: factor.option,
                ts_created: format_utc(factor.ts_created)?,
            })
        })
        .collect()
}

pub(super) fn adjusted_manifest(
    cfg: &DatabentoFetchConfig,
    raw_path: &Path,
    adjusted_path: &Path,
    source_row_count: usize,
    factors: Vec<AdjustmentFactorRecord>,
) -> Result<DatabentoAdjustedManifest> {
    Ok(DatabentoAdjustedManifest {
        version: 1,
        raw_cache_path: raw_path.display().to_string(),
        raw_sha256: sha256_file(raw_path)?,
        adjustment_factors_sha256: sha256_file(&factors_path(cfg))?,
        adjusted_sha256: sha256_file(adjusted_path)?,
        source_row_count,
        adjustment_mode: cfg.adjustment_mode.as_str().into(),
        factors,
    })
}

#[derive(Deserialize, Serialize)]
struct CsvBar {
    ts: String,
    open: String,
    high: String,
    low: String,
    close: String,
    volume: String,
}

pub(super) fn materialize_adjusted_csv(
    raw_path: &Path,
    adjusted_path: &Path,
    factors: &[AdjustmentFactorRecord],
    mode: AdjustmentMode,
) -> Result<usize> {
    let active = active_factors(factors, mode)?;
    let tmp_path = adjusted_path.with_extension("csv.tmp");
    let mut reader = csv::Reader::from_path(raw_path).map_err(csv_io)?;
    let mut writer = csv::Writer::from_path(&tmp_path).map_err(csv_io)?;
    let mut rows = 0usize;
    for row in reader.deserialize::<CsvBar>() {
        let mut row = row.map_err(csv_io)?;
        let ts = OffsetDateTime::parse(&row.ts, &Rfc3339)
            .map_err(|error| Error::Invalid(format!("invalid raw OHLCV timestamp: {error}")))?;
        let mut price_factor = Decimal::ONE;
        let mut volume_factor = Decimal::ONE;
        // Adjustment lists are small. If this becomes a hotspot, replace the scan with a
        // reverse-date cumulative-factor cursor.
        for factor in active.iter().filter(|factor| ts.date() < factor.ex_date) {
            price_factor *= factor.factor;
            if matches!(factor.reason, 5 | 6) {
                volume_factor *= factor.factor;
            }
        }
        row.open = adjusted_decimal(&row.open, price_factor, "open")?;
        row.high = adjusted_decimal(&row.high, price_factor, "high")?;
        row.low = adjusted_decimal(&row.low, price_factor, "low")?;
        row.close = adjusted_decimal(&row.close, price_factor, "close")?;
        let volume = parse_decimal(&row.volume, "volume")?;
        row.volume = (volume / volume_factor).normalize().to_string();
        writer.serialize(row).map_err(csv_io)?;
        rows += 1;
    }
    writer.flush().map_err(Error::Io)?;
    drop(writer);
    if adjusted_path.exists() {
        fs::remove_file(adjusted_path)?;
    }
    fs::rename(tmp_path, adjusted_path)?;
    Ok(rows)
}

struct ActiveFactor {
    ex_date: Date,
    factor: Decimal,
    reason: u32,
}

type FactorKey = (String, String, u32, u32);

fn active_factors(
    factors: &[AdjustmentFactorRecord],
    mode: AdjustmentMode,
) -> Result<Vec<ActiveFactor>> {
    let mut ordered = factors.to_vec();
    ordered.sort_by(|left, right| left.ts_created.cmp(&right.ts_created));
    let mut active = BTreeMap::new();
    for factor in ordered {
        if factor_applies(&factor, mode) {
            apply_factor_transition(&mut active, factor)?;
        }
    }
    active.into_values().map(parse_active_factor).collect()
}

/// Applies one factor record's `apply`/`rescind`/`pending` transition to the active set.
fn apply_factor_transition(
    active: &mut BTreeMap<FactorKey, AdjustmentFactorRecord>,
    factor: AdjustmentFactorRecord,
) -> Result<()> {
    let key = (
        factor.event_id.clone(),
        factor.ex_date.clone(),
        factor.option,
        factor.reason,
    );
    match factor.status.as_str() {
        "apply" => {
            if !factor.factor.is_finite() || factor.factor <= 0.0 {
                return Err(Error::Invalid(format!(
                    "unsupported nonpositive adjustment factor {} for event {}",
                    factor.factor, factor.event_id
                )));
            }
            active.insert(key, factor);
        }
        "rescind" => {
            active.remove(&key);
        }
        "pending" => {}
        status => {
            return Err(Error::Invalid(format!(
                "unknown adjustment factor status '{status}'"
            )))
        }
    }
    Ok(())
}

fn factor_applies(factor: &AdjustmentFactorRecord, mode: AdjustmentMode) -> bool {
    factor.option == 1 && mode.accepts_reason(factor.reason)
}

fn parse_active_factor(factor: AdjustmentFactorRecord) -> Result<ActiveFactor> {
    let date_format = format_description!("[year]-[month]-[day]");
    Ok(ActiveFactor {
        ex_date: Date::parse(&factor.ex_date, &date_format).map_err(|error| {
            Error::Invalid(format!(
                "invalid adjustment ex-date '{}': {error}",
                factor.ex_date
            ))
        })?,
        factor: Decimal::from_f64(factor.factor).ok_or_else(|| {
            Error::Invalid(format!("invalid adjustment factor {}", factor.factor))
        })?,
        reason: factor.reason,
    })
}

fn adjusted_decimal(value: &str, factor: Decimal, field: &str) -> Result<String> {
    Ok((parse_decimal(value, field)? * factor)
        .normalize()
        .to_string())
}

fn parse_decimal(value: &str, field: &str) -> Result<Decimal> {
    Decimal::from_str(value)
        .map_err(|error| Error::Invalid(format!("invalid raw OHLCV {field} '{value}': {error}")))
}

fn csv_io(error: csv::Error) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::databento::cache::{cache_path, raw_cache_path};
    use crate::data::databento::manifest::write_json_atomic;
    use crate::data::databento::test_util::cfg;

    #[test]
    fn split_adjustment_is_separate_and_factor_changes_invalidate_it() {
        let mut config = cfg();
        config.adjustment_mode = AdjustmentMode::SplitAdjusted;
        let root = std::env::temp_dir().join(format!("pallas-adjusted-{}", uuid::Uuid::new_v4()));
        config.cache_dir = root.clone();
        std::fs::create_dir_all(&root).unwrap();
        let raw = raw_cache_path(&config);
        std::fs::write(
            &raw,
            concat!(
                "ts,open,high,low,close,volume\n",
                "2025-01-01T00:00:00Z,100,110,90,105,10\n",
                "2025-01-03T00:00:00Z,50,55,45,52.5,20\n"
            ),
        )
        .unwrap();
        let factors = vec![AdjustmentFactorRecord {
            event_id: "split-1".into(),
            ex_date: "2025-01-02".into(),
            status: "apply".into(),
            factor: 0.5,
            reason: 5,
            option: 1,
            ts_created: "2025-01-01T20:00:00Z".into(),
        }];
        write_json_atomic(&factors_path(&config), &factors).unwrap();
        let adjusted = cache_path(&config);
        let rows =
            materialize_adjusted_csv(&raw, &adjusted, &factors, AdjustmentMode::SplitAdjusted)
                .unwrap();
        let manifest = adjusted_manifest(&config, &raw, &adjusted, rows, factors.clone()).unwrap();
        write_json_atomic(&manifest_path(&config), &manifest).unwrap();

        let mut reader = csv::Reader::from_path(&adjusted).unwrap();
        let bars: Vec<CsvBar> = reader.deserialize().map(|row| row.unwrap()).collect();
        assert_eq!(bars[0].close, "52.5");
        assert_eq!(bars[0].volume, "20");
        assert_eq!(bars[1].close, "52.5");
        assert!(adjusted_request_is_valid(&config, &raw, &adjusted).unwrap());

        let mut rescinded = factors;
        rescinded.push(AdjustmentFactorRecord {
            event_id: "split-1".into(),
            ex_date: "2025-01-02".into(),
            status: "rescind".into(),
            factor: 0.5,
            reason: 5,
            option: 1,
            ts_created: "2025-01-04T00:00:00Z".into(),
        });
        write_json_atomic(&factors_path(&config), &rescinded).unwrap();
        assert!(!adjusted_request_is_valid(&config, &raw, &adjusted).unwrap());
        assert!(active_factors(&rescinded, AdjustmentMode::SplitAdjusted)
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
