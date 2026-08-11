//! Paid fetch pipeline: stream DBN records into atomic cache artifacts.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use databento::{
    dbn::{decode::DbnMetadata, OhlcvMsg},
    historical::timeseries::GetRangeParams,
};
use time::format_description::well_known::Rfc3339;

use super::cache::{
    basket_symbol_path, finalize_resolved, incomplete_basket_error, is_ohlcv_basket,
    match_input_symbol, note_symbol_hit, resolve_record_symbol, sanitize_segment,
};
use super::client::{client_from_env, format_fixed_price, map_api_error};
use super::manifest::{BasketFetchResult, SymbolAccum};
use super::normalize::{
    imbalance_event, mbo_event, mbp10_event, mbp1_event, statistic_event, status_event, trade_event,
};
use super::request::DatabentoFetchConfig;
use super::schema::DatabentoOhlcvSchema;
use crate::data::hash::sha256_file;
use crate::events::{Error, Result};

pub(super) async fn fetch_to_cache(
    cfg: &DatabentoFetchConfig,
    path: &Path,
) -> Result<BasketFetchResult> {
    if cfg.schema.is_ohlcv() {
        if is_ohlcv_basket(cfg) {
            fetch_ohlcv_basket_to_cache(cfg, path).await
        } else {
            fetch_ohlcv_to_cache(cfg, path).await
        }
    } else {
        fetch_events_to_cache(cfg, path).await
    }
}

async fn open_range_decoder(
    cfg: &DatabentoFetchConfig,
) -> Result<databento::historical::timeseries::AsyncDbnDecoder<impl tokio::io::AsyncReadExt>> {
    let mut client = client_from_env()?;
    let params = GetRangeParams::builder()
        .dataset(&cfg.dataset)
        .symbols(cfg.symbols.clone())
        .schema(cfg.schema.as_dbn())
        .date_time_range(cfg.start..cfg.end)
        .stype_in(cfg.stype_in.as_dbn())
        .build();
    client
        .timeseries()
        .get_range(&params)
        .await
        .map_err(map_api_error)
}

fn cache_parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(|| {
        Error::Invalid(format!(
            "invalid databento cache path '{}': missing parent directory",
            path.display()
        ))
    })
}

async fn fetch_ohlcv_to_cache(
    cfg: &DatabentoFetchConfig,
    path: &Path,
) -> Result<BasketFetchResult> {
    let parent = cache_parent(path)?;
    fs::create_dir_all(parent).map_err(|err| {
        Error::Invalid(format!(
            "invalid databento cache path '{}': {err}",
            parent.display()
        ))
    })?;

    let tmp_path = path.with_extension("csv.tmp");
    let mut decoder = open_range_decoder(cfg).await?;
    let symbol_map = decoder
        .metadata()
        .symbol_map()
        .map_err(|error| Error::Invalid(format!("malformed databento symbology: {error}")))?;

    let file = File::create(&tmp_path).map_err(|err| {
        Error::Invalid(format!(
            "invalid databento cache path '{}': {err}",
            tmp_path.display()
        ))
    })?;
    let mut writer = BufWriter::new(file);
    writeln!(writer, "ts,open,high,low,close,volume")?;

    let mut acc = BTreeMap::<String, SymbolAccum>::new();
    let mut rows = 0usize;
    while let Some(bar) = decoder.decode_record::<OhlcvMsg>().await.map_err(|err| {
        Error::Invalid(format!(
            "malformed databento data: failed decoding OHLCV row: {err}"
        ))
    })? {
        let symbol = resolve_record_symbol(&symbol_map, bar, cfg)?;
        note_symbol_hit(
            &mut acc,
            &cfg.symbols,
            &symbol,
            bar.hd.publisher_id,
            bar.hd.instrument_id,
        );
        write_bar(&mut writer, bar)?;
        rows += 1;
    }
    if rows == 0 {
        let _ = fs::remove_file(&tmp_path);
        return Err(Error::Invalid(
            "malformed databento data: decoded zero OHLCV rows".to_string(),
        ));
    }

    writer.flush()?;
    drop(writer);
    let resolved = finalize_resolved(cfg, &acc, None)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&tmp_path, path).map_err(|err| {
        Error::Invalid(format!(
            "invalid databento cache path '{}': {err}",
            path.display()
        ))
    })?;
    Ok(BasketFetchResult {
        source_row_count: rows,
        resolved,
    })
}

async fn fetch_ohlcv_basket_to_cache(
    cfg: &DatabentoFetchConfig,
    path: &Path,
) -> Result<BasketFetchResult> {
    let tmp_dir = prepare_basket_tmp_dir(path)?;
    let mut decoder = open_range_decoder(cfg).await?;
    let symbol_map = decoder
        .metadata()
        .symbol_map()
        .map_err(|error| Error::Invalid(format!("malformed databento symbology: {error}")))?;
    let mut writers = open_basket_writers(cfg, &tmp_dir)?;

    let mut acc = BTreeMap::<String, SymbolAccum>::new();
    let mut rows = 0usize;
    let fetch_result = async {
        while let Some(bar) = decoder.decode_record::<OhlcvMsg>().await.map_err(|err| {
            Error::Invalid(format!(
                "malformed databento data: failed decoding OHLCV row: {err}"
            ))
        })? {
            let symbol = resolve_record_symbol(&symbol_map, bar, cfg)?;
            let input = match_input_symbol(&cfg.symbols, &symbol)?;
            note_symbol_hit(
                &mut acc,
                &cfg.symbols,
                &symbol,
                bar.hd.publisher_id,
                bar.hd.instrument_id,
            );
            let writer = writers.get_mut(&input).ok_or_else(|| {
                Error::Invalid(format!(
                    "incomplete Databento basket: unexpected symbol '{input}'"
                ))
            })?;
            write_bar(writer, bar)?;
            rows += 1;
        }
        Ok::<(), Error>(())
    }
    .await;

    for mut writer in writers.into_values() {
        writer.flush()?;
    }

    if let Err(error) = fetch_result {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(error);
    }
    if rows == 0 {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(Error::Invalid(
            "malformed databento data: decoded zero OHLCV rows".to_string(),
        ));
    }

    let file_meta = basket_file_meta(cfg, &tmp_dir, &acc)?;
    let resolved = match finalize_resolved(cfg, &acc, Some(&file_meta)) {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(error);
        }
    };
    replace_basket_artifact(&tmp_dir, path)?;
    Ok(BasketFetchResult {
        source_row_count: rows,
        resolved,
    })
}

fn prepare_basket_tmp_dir(path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(cache_parent(path)?)?;
    let tmp_dir = path.with_extension("basket.tmp");
    if tmp_dir.exists() {
        fs::remove_dir_all(&tmp_dir)?;
    }
    fs::create_dir_all(&tmp_dir)?;
    Ok(tmp_dir)
}

fn open_basket_writers(
    cfg: &DatabentoFetchConfig,
    tmp_dir: &Path,
) -> Result<BTreeMap<String, BufWriter<File>>> {
    let mut writers = BTreeMap::new();
    for symbol in &cfg.symbols {
        let file_path = basket_symbol_path(tmp_dir, symbol);
        let mut writer = BufWriter::new(File::create(&file_path)?);
        writeln!(writer, "ts,open,high,low,close,volume")?;
        writers.insert(symbol.clone(), writer);
    }
    Ok(writers)
}

fn basket_file_meta(
    cfg: &DatabentoFetchConfig,
    tmp_dir: &Path,
    acc: &BTreeMap<String, SymbolAccum>,
) -> Result<BTreeMap<String, (String, String)>> {
    let mut file_meta = BTreeMap::new();
    for symbol in &cfg.symbols {
        let relative = format!("{}.csv", sanitize_segment(symbol));
        let file_path = tmp_dir.join(&relative);
        if !file_path.is_file() {
            let _ = fs::remove_dir_all(tmp_dir);
            return Err(incomplete_basket_error(cfg, acc));
        }
        file_meta.insert(symbol.clone(), (relative, sha256_file(&file_path)?));
    }
    Ok(file_meta)
}

fn replace_basket_artifact(tmp_dir: &Path, path: &Path) -> Result<()> {
    if path.exists() {
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    fs::rename(tmp_dir, path)?;
    Ok(())
}

async fn fetch_events_to_cache(
    cfg: &DatabentoFetchConfig,
    path: &Path,
) -> Result<BasketFetchResult> {
    use databento::dbn::{ImbalanceMsg, MboMsg, Mbp10Msg, Mbp1Msg, StatMsg, StatusMsg, TradeMsg};

    fs::create_dir_all(cache_parent(path)?)?;
    let tmp_path = path.with_extension("jsonl.tmp");
    let mut decoder = open_range_decoder(cfg).await?;
    let symbol_map = decoder
        .metadata()
        .symbol_map()
        .map_err(|error| Error::Invalid(format!("malformed databento symbology: {error}")))?;
    let mut writer = BufWriter::new(File::create(&tmp_path)?);
    let mut acc = BTreeMap::<String, SymbolAccum>::new();
    let mut rows = 0usize;

    macro_rules! decode {
        ($record:ty, $convert:expr) => {{
            while let Some(record) = decoder.decode_record::<$record>().await.map_err(|error| {
                Error::Invalid(format!(
                    "malformed Databento {} record: {error}",
                    cfg.schema.as_str()
                ))
            })? {
                let symbol = resolve_record_symbol(&symbol_map, record, cfg)?;
                note_symbol_hit(
                    &mut acc,
                    &cfg.symbols,
                    &symbol,
                    record.hd.publisher_id,
                    record.hd.instrument_id,
                );
                let instrument = crate::instrument::InstrumentId::new("databento", symbol);
                if let Some(event) = $convert(record, cfg, &instrument)? {
                    serde_json::to_writer(&mut writer, &event)?;
                    writer.write_all(b"\n")?;
                    rows += 1;
                }
            }
        }};
    }

    match cfg.schema {
        DatabentoOhlcvSchema::Trades => decode!(TradeMsg, trade_event),
        DatabentoOhlcvSchema::Mbp1 => decode!(Mbp1Msg, mbp1_event),
        DatabentoOhlcvSchema::Mbp10 => decode!(Mbp10Msg, mbp10_event),
        DatabentoOhlcvSchema::Mbo => decode!(MboMsg, mbo_event),
        DatabentoOhlcvSchema::Status => decode!(StatusMsg, status_event),
        DatabentoOhlcvSchema::Imbalance => decode!(ImbalanceMsg, imbalance_event),
        DatabentoOhlcvSchema::Statistics => decode!(StatMsg, statistic_event),
        _ => unreachable!("OHLCV handled by fetch_ohlcv_to_cache"),
    }

    finalize_events_artifact(cfg, &tmp_path, path, writer, &acc, rows)
}

fn finalize_events_artifact(
    cfg: &DatabentoFetchConfig,
    tmp_path: &Path,
    path: &Path,
    mut writer: BufWriter<File>,
    acc: &BTreeMap<String, SymbolAccum>,
    rows: usize,
) -> Result<BasketFetchResult> {
    if rows == 0 {
        let _ = fs::remove_file(tmp_path);
        return Err(Error::Invalid(format!(
            "malformed databento data: decoded zero {} events",
            cfg.schema.as_str()
        )));
    }
    writer.flush()?;
    drop(writer);
    let resolved = match finalize_resolved(cfg, acc, None) {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = fs::remove_file(tmp_path);
            return Err(error);
        }
    };
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(tmp_path, path)?;
    Ok(BasketFetchResult {
        source_row_count: rows,
        resolved,
    })
}

fn write_bar(writer: &mut BufWriter<File>, bar: &OhlcvMsg) -> Result<()> {
    let ts = bar.hd.ts_event().ok_or_else(|| {
        Error::Invalid("malformed databento data: OHLCV row missing ts_event".to_string())
    })?;
    let ts = ts
        .format(&Rfc3339)
        .map_err(|err| Error::Invalid(format!("malformed databento timestamp: {err}")))?;
    writeln!(
        writer,
        "{},{},{},{},{},{}",
        ts,
        format_fixed_price(bar.open),
        format_fixed_price(bar.high),
        format_fixed_price(bar.low),
        format_fixed_price(bar.close),
        bar.volume
    )?;
    Ok(())
}
