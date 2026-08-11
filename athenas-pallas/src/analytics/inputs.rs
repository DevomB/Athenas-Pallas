//! Sourced market inputs and the `[analytics]` run policy.
//!
//! Every number that feeds a model carries the source it came from; a missing or
//! unparseable source is an error, never a default.

use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::american::CRR_MAX_STEPS;
use super::surface::SURFACE_INTERPOLATION_POLICY;

/// Named American pricing model (the only one supported in v1).
pub const AMERICAN_MODEL_CRR: &str = "crr_binomial";

/// One `f64` input plus the label of where it came from (e.g. `manual:fomc-2024`,
/// `csv:data/rates/sofr.csv`).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SourcedF64 {
    /// The value itself.
    pub value: f64,
    /// Provenance label recorded next to every number derived from this input.
    pub source: String,
}

/// Sourced market inputs shared by every valuation in one evaluation pass.
///
/// Only the fields v1 consumes exist here; borrow/forward curves are later phases and are
/// deliberately NOT modeled as speculative fields.
#[derive(Clone, Debug, PartialEq)]
pub struct MarketInputs {
    /// Annualized continuously-compounded risk-free rate.
    pub rate: SourcedF64,
    /// Annualized continuously-compounded dividend yield.
    pub div_yield: SourcedF64,
}

/// Typed input-resolution failure; analytics never substitutes a default.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// A required `[analytics]` input is not configured.
    #[error("{field} requires an inline {{ value, source }} or {{ csv }} input when [analytics] is enabled")]
    Missing {
        /// Config field, e.g. `analytics.rate`.
        field: &'static str,
    },
    /// A configured value or source failed validation.
    #[error("{field}: {message}")]
    Invalid {
        /// Config field the failure belongs to.
        field: String,
        /// Human-readable cause.
        message: String,
    },
    /// A CSV series holds no observation at or before the evaluation instant.
    #[error("{source_label}: no observation at or before {ts}")]
    NoObservation {
        /// Source label of the series.
        source_label: String,
        /// Evaluation instant that failed to resolve.
        ts: OffsetDateTime,
    },
}

/// One configured analytics input: an inline constant WITH a source label, or a CSV series
/// (`ts,value` rows) resolved as the LAST row at-or-before each evaluation instant.
#[derive(Clone, Debug, PartialEq)]
pub enum InputSource {
    /// Inline constant with an explicit provenance label.
    Constant {
        /// The value.
        value: f64,
        /// Provenance label (must be non-empty).
        source: String,
    },
    /// Time series loaded from CSV at config time (missing file fails closed at load).
    Series {
        /// Source label, `csv:{path}`.
        source: String,
        /// `(ts, value)` observations sorted ascending by `ts`.
        rows: Vec<(OffsetDateTime, f64)>,
    },
}

impl InputSource {
    /// Inline constant; fails closed on non-finite values or an empty source label.
    pub fn constant(field: &str, value: f64, source: &str) -> Result<Self, InputError> {
        if !value.is_finite() {
            return Err(invalid(field, "value must be finite"));
        }
        let source = source.trim();
        if source.is_empty() {
            return Err(invalid(field, "source label must not be empty"));
        }
        Ok(Self::Constant {
            value,
            source: source.to_owned(),
        })
    }

    /// Load a `ts,value` CSV series (an optional `ts,value` header row is skipped). A
    /// missing or unparseable file is an immediate error.
    pub fn from_csv_path(field: &str, path: &Path) -> Result<Self, InputError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| invalid(field, &format!("cannot read {}: {error}", path.display())))?;
        let mut rows = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || (index == 0 && line.eq_ignore_ascii_case("ts,value")) {
                continue;
            }
            let (ts_text, value_text) = line.split_once(',').ok_or_else(|| {
                invalid(
                    field,
                    &format!("row {} must be `ts,value`: `{line}`", index + 1),
                )
            })?;
            let ts = parse_ts(field, ts_text)?;
            let value: f64 = value_text.trim().parse().map_err(|_| {
                invalid(
                    field,
                    &format!("row {} has invalid value `{value_text}`", index + 1),
                )
            })?;
            if !value.is_finite() {
                return Err(invalid(field, &format!("row {} must be finite", index + 1)));
            }
            rows.push((ts, value));
        }
        if rows.is_empty() {
            return Err(invalid(field, &format!("{} holds no rows", path.display())));
        }
        rows.sort_by_key(|(ts, _)| *ts);
        Ok(Self::Series {
            source: format!("csv:{}", path.display()),
            rows,
        })
    }

    /// Resolve the input at `ts`: constants pass through; series take the LAST observation
    /// at-or-before `ts` and fail closed when none exists yet.
    pub fn resolve_at(&self, ts: OffsetDateTime) -> Result<SourcedF64, InputError> {
        match self {
            Self::Constant { value, source } => Ok(SourcedF64 {
                value: *value,
                source: source.clone(),
            }),
            Self::Series { source, rows } => rows
                .iter()
                .take_while(|(row_ts, _)| *row_ts <= ts)
                .last()
                .map(|(_, value)| SourcedF64 {
                    value: *value,
                    source: source.clone(),
                })
                .ok_or_else(|| InputError::NoObservation {
                    source_label: source.clone(),
                    ts,
                }),
        }
    }
}

/// RFC 3339 instant, or a bare `YYYY-MM-DD` date read as midnight UTC.
fn parse_ts(field: &str, text: &str) -> Result<OffsetDateTime, InputError> {
    let text = text.trim();
    if let Ok(ts) = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339) {
        return Ok(ts);
    }
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")
        .map_err(|error| invalid(field, &error.to_string()))?;
    time::Date::parse(text, &format)
        .map(|date| date.midnight().assume_utc())
        .map_err(|_| {
            invalid(
                field,
                &format!("timestamp `{text}` must be RFC 3339 or YYYY-MM-DD"),
            )
        })
}

fn invalid(field: &str, message: &str) -> InputError {
    InputError::Invalid {
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

/// Sourced inputs resolved for one evaluation instant.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedInputs {
    /// Rate and dividend yield.
    pub market: MarketInputs,
    /// v1 volatility input (see the module-root volatility boundary note).
    pub vol: SourcedF64,
}

/// `[analytics]` run policy: disabled by default, fail-closed when enabled.
#[derive(Clone, Debug, PartialEq)]
pub struct AnalyticsConfig {
    /// Master switch (`--analytics` on the CLI). Disabled runs never touch analytics code.
    pub enabled: bool,
    /// Named American pricing model; only `crr_binomial` is supported.
    pub american_model: String,
    /// CRR tree steps (`1..=2000`, default 200).
    pub crr_steps: u32,
    /// Implied-volatility interval tolerance (default `1e-8`).
    pub iv_tol: f64,
    /// Implied-volatility iteration budget (default 100).
    pub iv_max_iter: u32,
    /// Named surface interpolation policy; only `linear_strike_nearest_expiry` is supported.
    pub surface_interpolation: String,
    /// Sourced risk-free rate (required when enabled).
    pub rate: Option<InputSource>,
    /// Sourced dividend yield (required when enabled).
    pub div_yield: Option<InputSource>,
    /// Sourced volatility (required when enabled; the v1 substitute for a quote-driven
    /// surface).
    pub vol: Option<InputSource>,
}

impl Default for AnalyticsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            american_model: AMERICAN_MODEL_CRR.to_owned(),
            crr_steps: 200,
            iv_tol: 1e-8,
            iv_max_iter: 100,
            surface_interpolation: SURFACE_INTERPOLATION_POLICY.to_owned(),
            rate: None,
            div_yield: None,
            vol: None,
        }
    }
}

impl AnalyticsConfig {
    /// Fail closed on unsupported names, out-of-range solver settings, and (when enabled)
    /// missing sourced inputs.
    pub fn validate(&self) -> Result<(), InputError> {
        if self.american_model != AMERICAN_MODEL_CRR {
            return Err(invalid(
                "analytics.american_model",
                &format!(
                    "unsupported `{}`; only {AMERICAN_MODEL_CRR} is supported",
                    self.american_model
                ),
            ));
        }
        if self.crr_steps == 0 || self.crr_steps > CRR_MAX_STEPS {
            return Err(invalid(
                "analytics.crr_steps",
                &format!("must be in 1..=2000, got {}", self.crr_steps),
            ));
        }
        if !(self.iv_tol.is_finite() && self.iv_tol > 0.0) {
            return Err(invalid("analytics.iv_tol", "must be positive and finite"));
        }
        if self.iv_max_iter == 0 {
            return Err(invalid("analytics.iv_max_iter", "must be positive"));
        }
        if self.surface_interpolation != SURFACE_INTERPOLATION_POLICY {
            return Err(invalid(
                "analytics.surface_interpolation",
                &format!(
                    "unsupported `{}`; only {SURFACE_INTERPOLATION_POLICY} is supported",
                    self.surface_interpolation
                ),
            ));
        }
        if self.enabled {
            for (field, input) in [
                ("analytics.rate", &self.rate),
                ("analytics.div_yield", &self.div_yield),
                ("analytics.vol", &self.vol),
            ] {
                if input.is_none() {
                    return Err(InputError::Missing { field });
                }
            }
        }
        Ok(())
    }

    /// Resolve rate, dividend yield, and volatility at `ts` (enabled configs only).
    pub fn resolve_at(&self, ts: OffsetDateTime) -> Result<ResolvedInputs, InputError> {
        let required = |field, input: &Option<InputSource>| {
            input
                .as_ref()
                .ok_or(InputError::Missing { field })
                .and_then(|source| source.resolve_at(ts))
        };
        Ok(ResolvedInputs {
            market: MarketInputs {
                rate: required("analytics.rate", &self.rate)?,
                div_yield: required("analytics.div_yield", &self.div_yield)?,
            },
            vol: required("analytics.vol", &self.vol)?,
        })
    }

    /// Configured CSV path helper used by TOML loading (resolves relative to `base_dir`).
    pub fn resolve_csv_path(base_dir: Option<&Path>, value: &str) -> PathBuf {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return path;
        }
        match base_dir {
            Some(base) => base.join(path),
            None => path,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn constant_requires_source_label() {
        assert!(InputSource::constant("analytics.rate", 0.05, "manual:fomc-2024").is_ok());
        let error = InputSource::constant("analytics.rate", 0.05, "  ").unwrap_err();
        assert!(error.to_string().contains("source label"), "{error}");
        let error = InputSource::constant("analytics.rate", f64::NAN, "x").unwrap_err();
        assert!(error.to_string().contains("finite"), "{error}");
    }

    #[test]
    fn series_resolves_last_at_or_before() {
        let series = InputSource::Series {
            source: "csv:test".into(),
            rows: vec![
                (datetime!(2024-01-01 00:00:00 UTC), 0.05),
                (datetime!(2024-02-01 00:00:00 UTC), 0.06),
            ],
        };
        let resolved = series
            .resolve_at(datetime!(2024-01-15 00:00:00 UTC))
            .unwrap();
        assert_eq!(resolved.value, 0.05);
        let resolved = series
            .resolve_at(datetime!(2024-02-01 00:00:00 UTC))
            .unwrap();
        assert_eq!(resolved.value, 0.06);
        let error = series
            .resolve_at(datetime!(2023-12-31 00:00:00 UTC))
            .unwrap_err();
        assert!(matches!(error, InputError::NoObservation { .. }), "{error}");
    }

    #[test]
    fn missing_csv_fails_closed() {
        let error =
            InputSource::from_csv_path("analytics.rate", Path::new("definitely/missing/rates.csv"))
                .unwrap_err();
        assert!(error.to_string().contains("cannot read"), "{error}");
    }

    #[test]
    fn enabled_config_requires_all_sources() {
        let mut config = AnalyticsConfig::default();
        config.validate().unwrap();

        config.enabled = true;
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("analytics.rate"), "{error}");

        config.rate = Some(InputSource::constant("analytics.rate", 0.05, "manual:test").unwrap());
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("analytics.div_yield"), "{error}");

        config.div_yield =
            Some(InputSource::constant("analytics.div_yield", 0.0, "manual:test").unwrap());
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("analytics.vol"), "{error}");

        config.vol = Some(InputSource::constant("analytics.vol", 0.2, "manual:test").unwrap());
        config.validate().unwrap();

        config.crr_steps = 5000;
        assert!(config.validate().is_err());
    }
}
