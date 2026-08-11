//! Point-in-time instrument definition import and typed mapping.

use std::fs::File;
use std::path::Path;

use databento::{dbn::Schema, historical::timeseries::GetRangeParams};

use super::client::{client_from_env, format_fixed_price, map_api_error};
use super::manifest::{format_utc, DatabentoInstrumentDefinition};
use super::request::DatabentoFetchConfig;
use crate::events::{Error, Result};

/// Load the unique active definition matching `symbol`.
pub fn load_definition_for_symbol(
    path: &Path,
    symbol: &str,
) -> Result<DatabentoInstrumentDefinition> {
    let records: Vec<DatabentoInstrumentDefinition> = serde_json::from_reader(File::open(path)?)?;
    let mut matching: Vec<_> = records
        .into_iter()
        .filter(|record| record.raw_symbol == symbol)
        .collect();
    matching.sort_by(|left, right| left.ts_recv.cmp(&right.ts_recv));
    let mut active = None;
    for record in matching {
        if record.update_action == "delete" {
            active = None;
        } else {
            active = Some(record);
        }
    }
    active.ok_or_else(|| {
        Error::Invalid(format!(
            "no active point-in-time definition found for raw symbol '{symbol}'"
        ))
    })
}

/// Apply one mapped point-in-time definition onto a backtest config.
///
/// Options FAIL CLOSED here: Databento definitions do not identify exercise style, so
/// replay refuses to build option economics from them — options require explicit verified
/// TOML metadata instead.
pub fn apply_definition_to_config(
    cfg: &mut crate::backtest::BacktestConfig,
    definition: DatabentoInstrumentDefinition,
) -> Result<()> {
    use crate::backtest::config::{parse_asset_class, parse_option_kind};

    if definition.option_kind.is_some() {
        return Err(Error::Invalid(
            "Databento option definitions do not identify exercise style; replay requires explicit verified European-option metadata".into(),
        ));
    }
    cfg.asset_class = parse_asset_class(&definition.asset_class).map_err(Error::Invalid)?;
    cfg.instrument = crate::types::InstrumentId::new("databento", definition.raw_symbol.clone());
    cfg.base_asset = Some(definition.raw_symbol);
    cfg.quote_asset = Some(definition.currency);
    cfg.tick_size = Some(
        definition
            .tick_size
            .parse()
            .map_err(|_| Error::Invalid("bad definition tick_size".into()))?,
    );
    cfg.lot_size = Some(
        definition
            .lot_size
            .parse()
            .map_err(|_| Error::Invalid("bad definition lot_size".into()))?,
    );
    cfg.contract_multiplier = definition
        .contract_multiplier
        .map(|value| {
            value
                .parse()
                .map_err(|_| Error::Invalid("bad definition contract_multiplier".into()))
        })
        .transpose()?;
    cfg.expiry = definition.expiration;
    cfg.option.kind = definition
        .option_kind
        .map(|value| parse_option_kind(&value).map_err(Error::Invalid))
        .transpose()?;
    cfg.option.strike = definition
        .option_strike
        .map(|value| {
            value
                .parse()
                .map_err(|_| Error::Invalid("bad definition option_strike".into()))
        })
        .transpose()?;
    cfg.option.underlying = definition
        .option_underlying
        .map(|symbol| crate::types::InstrumentId::new("databento", symbol));
    Ok(())
}

pub(super) async fn fetch_definitions(
    cfg: &DatabentoFetchConfig,
) -> Result<Vec<DatabentoInstrumentDefinition>> {
    use databento::dbn::InstrumentDefMsg;

    let mut client = client_from_env()?;
    let params = GetRangeParams::builder()
        .dataset(&cfg.dataset)
        .symbols(cfg.symbols.clone())
        .schema(Schema::Definition)
        .date_time_range(cfg.start..cfg.end)
        .stype_in(cfg.stype_in.as_dbn())
        .build();
    let mut decoder = client
        .timeseries()
        .get_range(&params)
        .await
        .map_err(map_api_error)?;
    let mut definitions = Vec::new();
    while let Some(record) = decoder
        .decode_record::<InstrumentDefMsg>()
        .await
        .map_err(|error| {
            Error::Invalid(format!("malformed databento definition record: {error}"))
        })?
    {
        definitions.push(map_definition(record)?);
    }
    if definitions.is_empty() {
        return Err(Error::Invalid(format!(
            "databento returned no point-in-time definitions for '{}'",
            cfg.symbols.join(",")
        )));
    }
    Ok(definitions)
}

fn map_definition(
    record: &databento::dbn::InstrumentDefMsg,
) -> Result<DatabentoInstrumentDefinition> {
    use databento::dbn::InstrumentClass;

    let instrument_class = record.instrument_class().map_err(map_dbn_error)?;
    let asset_class = definition_asset_class(instrument_class)?;
    let raw_symbol = nonempty_definition(record.raw_symbol(), "raw_symbol")?;
    let currency = nonempty_definition(record.currency(), "currency")?;
    let tick_size = positive_fixed(record.min_price_increment, "min_price_increment")?;
    let round_lot = definition_round_lot(record, &raw_symbol)?;
    let derivative = matches!(
        instrument_class,
        InstrumentClass::Future | InstrumentClass::Call | InstrumentClass::Put
    );
    let contract_multiplier = definition_multiplier(record, &raw_symbol, derivative)?;
    let expiration = definition_expiration(record, &raw_symbol, derivative)?;
    let (option_kind, option_strike, option_underlying) =
        definition_option_fields(record, instrument_class)?;
    let update_action = definition_update_action(record, &raw_symbol)?;
    Ok(DatabentoInstrumentDefinition {
        ts_recv: format_utc(record.ts_recv().ok_or_else(|| {
            Error::Invalid(format!("definition '{raw_symbol}' missing ts_recv"))
        })?)?,
        publisher_id: record.hd.publisher_id,
        instrument_id: record.hd.instrument_id,
        raw_symbol,
        asset_class: asset_class.into(),
        currency,
        tick_size,
        lot_size: round_lot.to_string(),
        contract_multiplier,
        expiration,
        option_kind,
        option_strike,
        option_underlying,
        update_action,
    })
}

fn definition_asset_class(class: databento::dbn::InstrumentClass) -> Result<&'static str> {
    use databento::dbn::InstrumentClass;
    match class {
        InstrumentClass::Stock => Ok("equity"),
        InstrumentClass::Future => Ok("future"),
        InstrumentClass::Call | InstrumentClass::Put => Ok("option"),
        InstrumentClass::Bond => Ok("bond"),
        InstrumentClass::FxSpot => Ok("forex"),
        other => Err(Error::Invalid(format!(
            "unsupported Databento instrument class {other:?}"
        ))),
    }
}

fn definition_round_lot(
    record: &databento::dbn::InstrumentDefMsg,
    raw_symbol: &str,
) -> Result<i32> {
    let round_lot = if record.min_lot_size_round_lot > 0 {
        record.min_lot_size_round_lot
    } else {
        record.min_lot_size
    };
    (round_lot > 0).then_some(round_lot).ok_or_else(|| {
        Error::Invalid(format!(
            "unsupported instrument '{raw_symbol}': missing positive round lot"
        ))
    })
}

fn definition_multiplier(
    record: &databento::dbn::InstrumentDefMsg,
    raw_symbol: &str,
    derivative: bool,
) -> Result<Option<String>> {
    if !derivative {
        return Ok(None);
    }
    if record.unit_of_measure_qty != databento::dbn::UNDEF_PRICE && record.unit_of_measure_qty > 0 {
        return positive_fixed(record.unit_of_measure_qty, "unit_of_measure_qty").map(Some);
    }
    if record.contract_multiplier > 0 {
        return Ok(Some(record.contract_multiplier.to_string()));
    }
    Err(Error::Invalid(format!(
        "unsupported derivative '{raw_symbol}': missing contract multiplier"
    )))
}

fn definition_expiration(
    record: &databento::dbn::InstrumentDefMsg,
    raw_symbol: &str,
    derivative: bool,
) -> Result<Option<String>> {
    if !derivative {
        return Ok(None);
    }
    let expiration = record.expiration().ok_or_else(|| {
        Error::Invalid(format!(
            "unsupported derivative '{raw_symbol}': missing expiration"
        ))
    })?;
    format_utc(expiration).map(Some)
}

fn definition_option_fields(
    record: &databento::dbn::InstrumentDefMsg,
    class: databento::dbn::InstrumentClass,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    use databento::dbn::InstrumentClass;
    let kind = match class {
        InstrumentClass::Call => Some("call".into()),
        InstrumentClass::Put => Some("put".into()),
        _ => None,
    };
    let strike = kind
        .as_ref()
        .map(|_| positive_fixed(record.strike_price, "strike_price"))
        .transpose()?;
    let underlying = kind
        .as_ref()
        .map(|_| nonempty_definition(record.underlying(), "underlying"))
        .transpose()?;
    Ok((kind, strike, underlying))
}

fn definition_update_action(
    record: &databento::dbn::InstrumentDefMsg,
    raw_symbol: &str,
) -> Result<String> {
    use databento::dbn::SecurityUpdateAction;
    let action = match record.security_update_action().map_err(map_dbn_error)? {
        SecurityUpdateAction::Add => "add",
        SecurityUpdateAction::Modify => "modify",
        SecurityUpdateAction::Delete => "delete",
        #[allow(deprecated)]
        SecurityUpdateAction::Invalid => {
            return Err(Error::Invalid(format!(
                "invalid definition update action for '{raw_symbol}'"
            )))
        }
    };
    Ok(action.into())
}

fn nonempty_definition(
    value: std::result::Result<&str, databento::dbn::Error>,
    field: &str,
) -> Result<String> {
    let value = value.map_err(map_dbn_error)?.trim();
    if value.is_empty() {
        Err(Error::Invalid(format!(
            "unsupported instrument definition: missing {field}"
        )))
    } else {
        Ok(value.into())
    }
}

fn positive_fixed(value: i64, field: &str) -> Result<String> {
    if value == databento::dbn::UNDEF_PRICE || value <= 0 {
        Err(Error::Invalid(format!(
            "unsupported instrument definition: missing positive {field}"
        )))
    } else {
        Ok(format_fixed_price(value))
    }
}

fn map_dbn_error(error: databento::dbn::Error) -> Error {
    Error::Invalid(format!("malformed Databento definition: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn futures_and_options_definitions_round_trip_without_symbol_inference() {
        use databento::dbn::record::str_to_c_chars;
        use databento::dbn::{InstrumentDefMsg, UNDEF_PRICE};
        use time::macros::datetime;

        let expiry = datetime!(2025-12-19 21:00 UTC);
        let mut future = InstrumentDefMsg::default();
        future.hd.publisher_id = 1;
        future.hd.instrument_id = 101;
        future.ts_recv = datetime!(2025-01-02 00:00 UTC).unix_timestamp_nanos() as u64;
        future.min_price_increment = 250_000_000;
        future.unit_of_measure_qty = 50_000_000_000;
        future.min_lot_size_round_lot = 1;
        future.expiration = expiry.unix_timestamp_nanos() as u64;
        future.raw_symbol = str_to_c_chars("ESZ5").unwrap();
        future.currency = str_to_c_chars("USD").unwrap();
        future.instrument_class = b'F' as _;
        future.security_update_action = b'A' as _;

        let mapped_future = map_definition(&future).unwrap();
        assert_eq!(mapped_future.asset_class, "future");
        assert_eq!(mapped_future.tick_size, "0.25");
        assert_eq!(mapped_future.contract_multiplier.as_deref(), Some("50"));

        let mut option = future.clone();
        option.hd.instrument_id = 202;
        option.raw_symbol = str_to_c_chars("AAPL  251219C00200000").unwrap();
        option.instrument_class = b'C' as _;
        option.strike_price = 200_000_000_000;
        option.unit_of_measure_qty = 100_000_000_000;
        option.underlying = str_to_c_chars("AAPL").unwrap();
        let mapped_option = map_definition(&option).unwrap();
        assert_eq!(mapped_option.option_kind.as_deref(), Some("call"));
        assert_eq!(mapped_option.option_strike.as_deref(), Some("200"));
        assert_eq!(mapped_option.option_underlying.as_deref(), Some("AAPL"));

        let json = serde_json::to_string(&[mapped_future, mapped_option]).unwrap();
        let decoded: Vec<DatabentoInstrumentDefinition> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.len(), 2);

        option.strike_price = UNDEF_PRICE;
        assert!(map_definition(&option)
            .unwrap_err()
            .to_string()
            .contains("strike_price"));
    }
}
