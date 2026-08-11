//! Typed Databento request configuration and CLI input parsing.

use std::collections::BTreeSet;
use std::path::PathBuf;

use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime, PrimitiveDateTime};

use super::schema::{AdjustmentMode, DatabentoOhlcvSchema, DatabentoSType};
use crate::events::{Error, Result};

/// Typed historical Databento request configuration.
#[derive(Clone, Debug)]
pub struct DatabentoFetchConfig {
    /// Databento dataset code.
    pub dataset: String,
    /// Requested symbols for one atomic basket (order preserved).
    pub symbols: Vec<String>,
    /// OHLCV aggregation schema.
    pub schema: DatabentoOhlcvSchema,
    /// Inclusive UTC start.
    pub start: OffsetDateTime,
    /// Exclusive UTC end.
    pub end: OffsetDateTime,
    /// Input symbol type.
    pub stype_in: DatabentoSType,
    /// Cache directory.
    pub cache_dir: PathBuf,
    /// Replace existing cache.
    pub refresh_data: bool,
    /// Cost warning threshold in USD.
    pub cost_warning_usd: f64,
    /// Continue without prompting when above the cost warning.
    pub yes: bool,
    /// Estimate cost and exit without fetching.
    pub estimate_only: bool,
    /// Raw, split-adjusted, or total-return-adjusted materialization.
    pub adjustment_mode: AdjustmentMode,
    /// Fetch and persist point-in-time instrument definitions.
    pub import_definitions: bool,
}

/// Parse a comma-separated Databento symbol list into a deduplicated ordered basket.
pub fn parse_symbol_list(value: &str) -> Result<Vec<String>> {
    let mut symbols = Vec::new();
    let mut seen = BTreeSet::new();
    for part in value.split(',') {
        let symbol = part.trim();
        if symbol.is_empty() {
            continue;
        }
        if !seen.insert(symbol.to_string()) {
            return Err(Error::Invalid(format!(
                "duplicate databento symbol '{symbol}'"
            )));
        }
        symbols.push(symbol.to_string());
    }
    if symbols.is_empty() {
        return Err(Error::Invalid(
            "databento basket requires at least one symbol".into(),
        ));
    }
    Ok(symbols)
}

/// Parse a Databento CLI datetime.
///
/// Date-only values must use American `MM-DD-YYYY` format and are interpreted as UTC midnight.
pub fn parse_datetime(value: &str) -> Result<OffsetDateTime> {
    let value = value.trim();
    if let Ok(dt) = OffsetDateTime::parse(value, &Rfc3339) {
        return Ok(dt);
    }
    let date_fmt = format_description!("[month]-[day]-[year]");
    if let Ok(date) = Date::parse(value, &date_fmt) {
        return Ok(date
            .with_hms(0, 0, 0)
            .map_err(|err| Error::Invalid(format!("invalid databento date '{value}': {err}")))?
            .assume_utc());
    }
    let datetime_fmt = format_description!("[month]-[day]-[year] [hour]:[minute]:[second]");
    if let Ok(dt) = PrimitiveDateTime::parse(value, &datetime_fmt) {
        return Ok(dt.assume_utc());
    }
    Err(Error::Invalid(format!(
        "invalid databento datetime '{value}'; use American MM-DD-YYYY format, e.g. 01-31-2025, or RFC3339"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_symbol_list_rejects_duplicates_and_empties() {
        assert_eq!(
            parse_symbol_list("AAPL, MSFT").unwrap(),
            vec!["AAPL".to_string(), "MSFT".to_string()]
        );
        assert!(parse_symbol_list("AAPL,AAPL")
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
        assert!(parse_symbol_list(" , ")
            .unwrap_err()
            .to_string()
            .contains("at least one symbol"));
    }

    #[test]
    fn parses_american_date_only_as_utc_midnight() {
        let dt = parse_datetime("01-01-2025").unwrap();
        assert_eq!(
            dt,
            Date::from_calendar_date(2025, time::Month::January, 1)
                .unwrap()
                .midnight()
                .assume_utc()
        );
    }

    #[test]
    fn rejects_iso_date_only_format() {
        let err = parse_datetime("2025-01-01").unwrap_err();
        assert!(err.to_string().contains("American MM-DD-YYYY format"));
    }
}
