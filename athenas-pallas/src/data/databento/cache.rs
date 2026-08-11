//! Cache-path derivation and cache-contract validation for Databento requests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use databento::dbn::{
    symbol_map::{SymbolIndex, TsSymbolMap},
    Record,
};
use time::macros::format_description;
use time::OffsetDateTime;

use super::manifest::{
    format_utc, BasketFetchResult, DatabentoCacheManifest, DatabentoResolvedSymbol, SymbolAccum,
    CACHE_MANIFEST_VERSION,
};
use super::request::DatabentoFetchConfig;
use super::schema::AdjustmentMode;
use crate::data::hash::{sha256_bytes, sha256_file};
use crate::events::{Error, Result};

/// Compute the engine CSV cache path for a Databento request.
pub fn cache_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    let raw = raw_cache_path(cfg);
    if cfg.adjustment_mode == AdjustmentMode::Raw {
        raw
    } else {
        raw.with_file_name(format!(
            "{}_{}.csv",
            raw.file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("databento"),
            cfg.adjustment_mode.as_str()
        ))
    }
}

pub(super) fn raw_cache_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    let stem = format!(
        "{}_{}_{}_{}_{}",
        sanitize_segment(&cfg.dataset),
        symbols_cache_segment(&cfg.symbols),
        cfg.schema.as_str(),
        cache_datetime(cfg.start),
        cache_datetime(cfg.end),
    );
    if is_ohlcv_basket(cfg) {
        cfg.cache_dir.join(format!("{stem}.basket"))
    } else if cfg.schema.is_ohlcv() {
        cfg.cache_dir.join(format!("{stem}.csv"))
    } else {
        cfg.cache_dir.join(format!("{stem}.jsonl"))
    }
}

pub(super) fn is_ohlcv_basket(cfg: &DatabentoFetchConfig) -> bool {
    cfg.schema.is_ohlcv() && cfg.symbols.len() > 1
}

fn symbols_cache_segment(symbols: &[String]) -> String {
    let joined = symbols
        .iter()
        .map(|symbol| sanitize_segment(symbol))
        .collect::<Vec<_>>()
        .join("+");
    if joined.len() <= 120 {
        joined
    } else {
        format!("basket_{}", &sha256_bytes(joined.as_bytes())[..16])
    }
}

/// Per-symbol CSV path inside a multi-symbol OHLCV basket directory.
pub fn basket_symbol_path(basket_dir: &Path, symbol: &str) -> PathBuf {
    basket_dir.join(format!("{}.csv", sanitize_segment(symbol)))
}

/// JSON output path for a read-only request inspection.
pub fn inspection_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    cache_path(cfg).with_extension("inspect.json")
}

/// JSON provenance path paired with the raw CSV cache.
pub fn manifest_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    cache_path(cfg).with_extension("manifest.json")
}

pub(super) fn raw_manifest_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    raw_cache_path(cfg).with_extension("manifest.json")
}

pub(super) fn factors_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    raw_cache_path(cfg).with_extension("factors.json")
}

pub(super) fn definitions_path(cfg: &DatabentoFetchConfig) -> PathBuf {
    raw_cache_path(cfg).with_extension("definitions.json")
}

pub(super) fn cache_manifest(
    cfg: &DatabentoFetchConfig,
    path: &Path,
    materialization: &BasketFetchResult,
) -> Result<DatabentoCacheManifest> {
    ensure_basket_complete(cfg, &materialization.resolved)?;
    let raw_sha256 = if is_ohlcv_basket(cfg) {
        basket_integrity_hash(&materialization.resolved)
    } else {
        sha256_file(path)?
    };
    Ok(DatabentoCacheManifest {
        version: CACHE_MANIFEST_VERSION,
        dataset: cfg.dataset.clone(),
        input_symbols: cfg.symbols.clone(),
        resolved: materialization.resolved.clone(),
        stype_in: cfg.stype_in.as_str().into(),
        schema: cfg.schema.as_str().into(),
        start: format_utc(cfg.start)?,
        end: format_utc(cfg.end)?,
        retrieved_at: format_utc(OffsetDateTime::now_utc())?,
        source_row_count: materialization.source_row_count,
        raw_sha256,
        adjustment_mode: "raw".into(),
        databento_client: "databento-rs 0.53.x".into(),
    })
}

pub(super) fn cached_request_is_valid(cfg: &DatabentoFetchConfig, path: &Path) -> Result<bool> {
    let artifact_ok = if is_ohlcv_basket(cfg) {
        path.is_dir()
    } else {
        path.is_file()
    };
    if !artifact_ok {
        return Ok(false);
    }
    let manifest_path = raw_manifest_path(cfg);
    if !manifest_path.is_file() {
        return Ok(false);
    }
    let manifest: DatabentoCacheManifest =
        match serde_json::from_reader(File::open(&manifest_path)?) {
            Ok(manifest) => manifest,
            Err(_) => return Ok(false),
        };
    Ok(manifest_matches_request(&manifest, cfg)?
        && ensure_basket_complete(cfg, &manifest.resolved).is_ok()
        && basket_files_match_manifest(cfg, &manifest, path)?
        && raw_hash_matches(cfg, &manifest, path)?)
}

fn manifest_matches_request(
    manifest: &DatabentoCacheManifest,
    cfg: &DatabentoFetchConfig,
) -> Result<bool> {
    Ok(manifest.version == CACHE_MANIFEST_VERSION
        && manifest.dataset == cfg.dataset
        && manifest.input_symbols == cfg.symbols
        && manifest.stype_in == cfg.stype_in.as_str()
        && manifest.schema == cfg.schema.as_str()
        && manifest.start == format_utc(cfg.start)?
        && manifest.end == format_utc(cfg.end)?
        && manifest.adjustment_mode == "raw")
}

fn basket_files_match_manifest(
    cfg: &DatabentoFetchConfig,
    manifest: &DatabentoCacheManifest,
    basket_dir: &Path,
) -> Result<bool> {
    if !is_ohlcv_basket(cfg) {
        return Ok(true);
    }
    for entry in &manifest.resolved {
        let Some(relative) = entry.relative_path.as_deref() else {
            return Ok(false);
        };
        let Some(expected) = entry.sha256.as_deref() else {
            return Ok(false);
        };
        let file_path = basket_dir.join(relative);
        if !file_path.is_file() || sha256_file(&file_path)? != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

fn raw_hash_matches(
    cfg: &DatabentoFetchConfig,
    manifest: &DatabentoCacheManifest,
    path: &Path,
) -> Result<bool> {
    if is_ohlcv_basket(cfg) {
        Ok(manifest.raw_sha256 == basket_integrity_hash(&manifest.resolved))
    } else {
        Ok(manifest.raw_sha256 == sha256_file(path)?)
    }
}

pub(super) fn resolve_record_symbol(
    symbol_map: &TsSymbolMap,
    record: &impl Record,
    cfg: &DatabentoFetchConfig,
) -> Result<String> {
    if let Some(symbol) = symbol_map.get_for_rec(record) {
        return Ok(symbol.clone());
    }
    if cfg.symbols.len() == 1 {
        return Ok(cfg.symbols[0].clone());
    }
    Err(Error::Invalid(format!(
        "malformed databento data: unresolved instrument_id {} in multi-symbol basket",
        record.header().instrument_id
    )))
}

pub(super) fn match_input_symbol(
    input_symbols: &[String],
    resolved_symbol: &str,
) -> Result<String> {
    input_symbols
        .iter()
        .find(|symbol| symbol.as_str() == resolved_symbol)
        .cloned()
        .ok_or_else(|| {
            Error::Invalid(format!(
                "incomplete Databento basket: unexpected resolved symbol '{resolved_symbol}'"
            ))
        })
}

pub(super) fn note_symbol_hit(
    acc: &mut BTreeMap<String, SymbolAccum>,
    input_symbols: &[String],
    resolved_symbol: &str,
    publisher_id: u16,
    instrument_id: u32,
) {
    let input_symbol = input_symbols
        .iter()
        .find(|symbol| symbol.as_str() == resolved_symbol)
        .cloned()
        .unwrap_or_else(|| resolved_symbol.to_string());
    let entry = acc
        .entry(input_symbol.clone())
        .or_insert_with(|| SymbolAccum {
            input_symbol,
            resolved_symbol: resolved_symbol.to_string(),
            publishers: BTreeSet::new(),
            instrument_ids: BTreeSet::new(),
            rows: 0,
        });
    entry.publishers.insert(publisher_id);
    entry.instrument_ids.insert(instrument_id);
    entry.rows += 1;
}

pub(super) fn finalize_resolved(
    cfg: &DatabentoFetchConfig,
    acc: &BTreeMap<String, SymbolAccum>,
    files: Option<&BTreeMap<String, (String, String)>>,
) -> Result<Vec<DatabentoResolvedSymbol>> {
    let mut resolved = Vec::with_capacity(cfg.symbols.len());
    for symbol in &cfg.symbols {
        let Some(entry) = acc.get(symbol) else {
            return Err(incomplete_basket_error(cfg, acc));
        };
        if entry.rows == 0 || entry.publishers.is_empty() {
            return Err(incomplete_basket_error(cfg, acc));
        }
        let (relative_path, sha256) = match files {
            Some(map) => {
                let (relative, hash) = map.get(symbol).ok_or_else(|| {
                    Error::Invalid(format!(
                        "incomplete Databento basket: missing file for symbol '{symbol}'"
                    ))
                })?;
                (Some(relative.clone()), Some(hash.clone()))
            }
            None => (None, None),
        };
        resolved.push(DatabentoResolvedSymbol {
            input_symbol: entry.input_symbol.clone(),
            resolved_symbol: entry.resolved_symbol.clone(),
            publisher_ids: entry.publishers.iter().copied().collect(),
            instrument_ids: entry.instrument_ids.iter().copied().collect(),
            source_row_count: entry.rows,
            relative_path,
            sha256,
        });
    }
    ensure_basket_complete(cfg, &resolved)?;
    Ok(resolved)
}

pub(super) fn ensure_basket_complete(
    cfg: &DatabentoFetchConfig,
    resolved: &[DatabentoResolvedSymbol],
) -> Result<()> {
    let seen: BTreeSet<&str> = resolved
        .iter()
        .filter(|entry| entry.source_row_count > 0 && !entry.publisher_ids.is_empty())
        .map(|entry| entry.input_symbol.as_str())
        .collect();
    let missing: Vec<&str> = cfg
        .symbols
        .iter()
        .map(String::as_str)
        .filter(|symbol| !seen.contains(symbol))
        .collect();
    if !missing.is_empty() {
        return Err(Error::Invalid(format!(
            "incomplete Databento basket: missing symbols {}; partial cache rejected",
            missing.join(", ")
        )));
    }
    Ok(())
}

pub(super) fn incomplete_basket_error(
    cfg: &DatabentoFetchConfig,
    acc: &BTreeMap<String, SymbolAccum>,
) -> Error {
    let seen: BTreeSet<&str> = acc
        .iter()
        .filter(|(_, entry)| entry.rows > 0)
        .map(|(symbol, _)| symbol.as_str())
        .collect();
    let missing: Vec<&str> = cfg
        .symbols
        .iter()
        .map(String::as_str)
        .filter(|symbol| !seen.contains(symbol))
        .collect();
    Error::Invalid(format!(
        "incomplete Databento basket: missing symbols {}; partial cache rejected",
        missing.join(", ")
    ))
}

fn basket_integrity_hash(resolved: &[DatabentoResolvedSymbol]) -> String {
    let mut lines: Vec<String> = resolved
        .iter()
        .map(|entry| {
            format!(
                "{}={}",
                entry.relative_path.as_deref().unwrap_or(""),
                entry.sha256.as_deref().unwrap_or("")
            )
        })
        .collect();
    lines.sort();
    sha256_bytes(lines.join("\n").as_bytes())
}

pub(super) fn sanitize_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

fn cache_datetime(value: OffsetDateTime) -> String {
    value
        .format(&format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .expect("cache datetime format is static and valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::databento::manifest::write_json_atomic;
    use crate::data::databento::test_util::{cfg, resolved_aapl};

    #[test]
    fn builds_stable_cache_path() {
        let path = cache_path(&cfg());
        assert_eq!(
            path,
            PathBuf::from(
                "data/databento/EQUS_MINI_AAPL_ohlcv-1d_20250101T000000Z_20250201T000000Z.csv"
            )
        );
    }

    #[test]
    fn builds_multi_symbol_basket_cache_path() {
        let mut config = cfg();
        config.symbols = vec!["AAPL".into(), "MSFT".into()];
        assert_eq!(
            cache_path(&config),
            PathBuf::from(
                "data/databento/EQUS_MINI_AAPL+MSFT_ohlcv-1d_20250101T000000Z_20250201T000000Z.basket"
            )
        );
    }

    #[test]
    fn cache_reuse_requires_matching_manifest_and_checksum() {
        let mut config = cfg();
        let root = std::env::temp_dir().join(format!("pallas-databento-{}", uuid::Uuid::new_v4()));
        config.cache_dir = root.clone();
        let csv = cache_path(&config);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&csv, "ts,open,high,low,close,volume\n").unwrap();
        assert!(!cached_request_is_valid(&config, &csv).unwrap());

        let materialization = BasketFetchResult {
            source_row_count: 1,
            resolved: vec![resolved_aapl(1)],
        };
        let manifest = cache_manifest(&config, &csv, &materialization).unwrap();
        write_json_atomic(&manifest_path(&config), &manifest).unwrap();
        assert!(cached_request_is_valid(&config, &csv).unwrap());

        std::fs::write(&csv, "tampered").unwrap();
        assert!(!cached_request_is_valid(&config, &csv).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incomplete_basket_manifest_is_rejected() {
        let mut config = cfg();
        config.symbols = vec!["AAPL".into(), "MSFT".into()];
        let error = ensure_basket_complete(&config, &[resolved_aapl(1)]).unwrap_err();
        assert!(error.to_string().contains("missing symbols MSFT"));
        assert!(error.to_string().contains("partial cache rejected"));
    }

    #[test]
    fn partial_basket_cache_is_not_accepted() {
        let mut config = cfg();
        config.symbols = vec!["AAPL".into(), "MSFT".into()];
        let root = std::env::temp_dir().join(format!("pallas-basket-{}", uuid::Uuid::new_v4()));
        config.cache_dir = root.clone();
        let basket = cache_path(&config);
        std::fs::create_dir_all(&basket).unwrap();
        let aapl = basket_symbol_path(&basket, "AAPL");
        std::fs::write(
            &aapl,
            "ts,open,high,low,close,volume\n2025-01-01T00:00:00Z,1,1,1,1,1\n",
        )
        .unwrap();
        let aapl_hash = sha256_file(&aapl).unwrap();
        let mut partial = resolved_aapl(1);
        partial.relative_path = Some("AAPL.csv".into());
        partial.sha256 = Some(aapl_hash);
        let materialization = BasketFetchResult {
            source_row_count: 1,
            resolved: vec![partial],
        };
        let error = cache_manifest(&config, &basket, &materialization).unwrap_err();
        assert!(error.to_string().contains("partial cache rejected"));
        assert!(!cached_request_is_valid(&config, &basket).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn complete_basket_cache_reuses_when_all_symbol_files_match() {
        let mut config = cfg();
        config.symbols = vec!["AAPL".into(), "MSFT".into()];
        let root = std::env::temp_dir().join(format!("pallas-basket-ok-{}", uuid::Uuid::new_v4()));
        config.cache_dir = root.clone();
        let basket = cache_path(&config);
        std::fs::create_dir_all(&basket).unwrap();
        let aapl = basket_symbol_path(&basket, "AAPL");
        let msft = basket_symbol_path(&basket, "MSFT");
        std::fs::write(
            &aapl,
            "ts,open,high,low,close,volume\n2025-01-01T00:00:00Z,1,1,1,1,1\n",
        )
        .unwrap();
        std::fs::write(
            &msft,
            "ts,open,high,low,close,volume\n2025-01-01T00:00:00Z,2,2,2,2,2\n",
        )
        .unwrap();
        let resolved = vec![
            DatabentoResolvedSymbol {
                input_symbol: "AAPL".into(),
                resolved_symbol: "AAPL".into(),
                publisher_ids: vec![1],
                instrument_ids: vec![32],
                source_row_count: 1,
                relative_path: Some("AAPL.csv".into()),
                sha256: Some(sha256_file(&aapl).unwrap()),
            },
            DatabentoResolvedSymbol {
                input_symbol: "MSFT".into(),
                resolved_symbol: "MSFT".into(),
                publisher_ids: vec![2],
                instrument_ids: vec![64],
                source_row_count: 1,
                relative_path: Some("MSFT.csv".into()),
                sha256: Some(sha256_file(&msft).unwrap()),
            },
        ];
        let materialization = BasketFetchResult {
            source_row_count: 2,
            resolved,
        };
        let manifest = cache_manifest(&config, &basket, &materialization).unwrap();
        write_json_atomic(&manifest_path(&config), &manifest).unwrap();
        assert!(cached_request_is_valid(&config, &basket).unwrap());

        std::fs::write(&msft, "tampered").unwrap();
        assert!(!cached_request_is_valid(&config, &basket).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }
}
