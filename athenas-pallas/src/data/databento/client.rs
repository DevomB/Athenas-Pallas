//! API client construction, credential checks, and cost confirmation.

use std::io::{self, IsTerminal, Write};

use databento::HistoricalClient;

use super::request::DatabentoFetchConfig;
use super::schema::PRICE_SCALE;
use crate::events::{Error, Result};

pub(super) fn client_from_env() -> Result<HistoricalClient> {
    HistoricalClient::builder()
        .key_from_env()
        .map_err(|err| Error::Invalid(format!("databento missing API key: {err}")))?
        .build()
        .map_err(map_api_error)
}

pub(super) fn require_api_key() -> Result<()> {
    match std::env::var("DATABENTO_API_KEY") {
        Ok(value) if !value.trim().is_empty() => Ok(()),
        _ => Err(Error::Invalid(
            "databento missing API key: set DATABENTO_API_KEY in the repo-root .env before fetching or estimating uncached data".to_string(),
        )),
    }
}

pub(super) fn confirm_cost(cfg: &DatabentoFetchConfig, estimated_cost_usd: f64) -> Result<()> {
    if estimated_cost_usd <= cfg.cost_warning_usd {
        return Ok(());
    }
    if cfg.yes {
        eprintln!(
            "Databento cost warning: estimated ${estimated_cost_usd:.6} exceeds threshold ${:.6}; continuing because --yes was supplied.",
            cfg.cost_warning_usd
        );
        return Ok(());
    }
    eprintln!(
        "Databento cost warning: estimated ${estimated_cost_usd:.6} exceeds threshold ${:.6}.",
        cfg.cost_warning_usd
    );
    if !io::stdin().is_terminal() {
        return Err(Error::Invalid(
            "databento cost warning: non-interactive run aborted; rerun with --yes to continue"
                .to_string(),
        ));
    }
    eprint!("Continue with fetch? Type yes to continue: ");
    io::stderr().flush()?;
    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    match response.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(Error::Invalid(
            "databento cost warning: fetch aborted by user".to_string(),
        )),
    }
}

pub(super) fn map_api_error(err: databento::Error) -> Error {
    Error::Invalid(format!("databento API/entitlement failure: {err}"))
}

pub(super) fn format_fixed_price(value: i64) -> String {
    let value = i128::from(value);
    let negative = value < 0;
    let abs = if negative { -value } else { value };
    let whole = abs / PRICE_SCALE;
    let frac = abs % PRICE_SCALE;
    let sign = if negative { "-" } else { "" };
    if frac == 0 {
        return format!("{sign}{whole}");
    }
    let mut frac_text = format!("{frac:09}");
    while frac_text.ends_with('0') {
        frac_text.pop();
    }
    format!("{sign}{whole}.{frac_text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_fixed_prices_without_float_rounding() {
        assert_eq!(format_fixed_price(123_450_000_000), "123.45");
        assert_eq!(format_fixed_price(1), "0.000000001");
        assert_eq!(format_fixed_price(-1_250_000_000), "-1.25");
    }
}
