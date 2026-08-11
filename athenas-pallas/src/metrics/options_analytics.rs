//! Per-option analytics rows: the reporting glue between engine state and the
//! state-free [`crate::analytics`] models.
//!
//! Everything here is REPORTING ONLY — rows are written into the run report and the
//! external-strategy snapshot, never into execution, margin, or settlement paths.

use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use time::OffsetDateTime;

use crate::analytics::inputs::ResolvedInputs;
use crate::analytics::{value_option, year_fraction, AnalyticsConfig, ValuationRequest};
use crate::instrument::{AssetClass, InstrumentId, InstrumentMeta};
use crate::state::GlobalState;

/// One valued option row (JSON numbers are `f64`; theta per YEAR, rho per unit rate).
#[derive(Clone, Debug, Serialize)]
pub struct OptionAnalyticsRow {
    /// Option instrument the row values.
    pub instrument: InstrumentId,
    /// Named model: `black_scholes_merton`, `black_76`, or `crr_binomial_{steps}`.
    pub model: String,
    /// Theoretical price per unit of underlying.
    pub value: f64,
    /// dV/dS (dV/dF for `black_76`).
    pub delta: f64,
    /// d²V/dS².
    pub gamma: f64,
    /// dV/dvol per unit vol.
    pub vega: f64,
    /// -dV/dt per YEAR.
    pub theta: f64,
    /// dV/dr per unit rate.
    pub rho: f64,
    /// Source label of the volatility input.
    pub vol_source: String,
    /// Source label of the rate input.
    pub rate_source: String,
}

/// One option row that could not be valued; recorded, never silently dropped.
#[derive(Clone, Debug, Serialize)]
pub struct OptionAnalyticsFailure {
    /// Option instrument the failure belongs to.
    pub instrument: InstrumentId,
    /// Deterministic failure description.
    pub error: String,
}

/// Valued rows plus recorded failures for one evaluation pass (registry order).
#[derive(Clone, Debug, Default, Serialize)]
pub struct OptionAnalytics {
    /// Successfully valued option rows.
    pub rows: Vec<OptionAnalyticsRow>,
    /// Rows that failed valuation, with the reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<OptionAnalyticsFailure>,
}

/// Value every registered option row at `ts` using sourced inputs resolved at `ts`.
///
/// Returns `Ok(None)` when analytics is disabled or no option rows are registered
/// (skip-if-none report shape). Input-resolution failures (missing source, series not yet
/// observed at `ts`) fail closed with a named error; per-row model failures are recorded
/// in `failures`.
pub fn option_analytics(
    state: &GlobalState,
    config: &AnalyticsConfig,
    ts: OffsetDateTime,
) -> crate::Result<Option<OptionAnalytics>> {
    if !config.enabled {
        return Ok(None);
    }
    let named =
        |error: &dyn std::fmt::Display| crate::Error::Invalid(format!("analytics: {error}"));
    config.validate().map_err(|error| named(&error))?;
    let options: Vec<(&InstrumentId, &InstrumentMeta)> = state
        .registry
        .iter()
        .filter(|(_, _, meta)| meta.asset_class == AssetClass::Option)
        .map(|(_, instrument, meta)| (instrument, meta))
        .collect();
    if options.is_empty() {
        return Ok(None);
    }
    let inputs = config.resolve_at(ts).map_err(|error| named(&error))?;
    let mut report = OptionAnalytics::default();
    for (instrument, meta) in options {
        match value_option_row(state, meta, config, &inputs, ts) {
            Ok(valuation) => report.rows.push(OptionAnalyticsRow {
                instrument: instrument.clone(),
                model: valuation.model,
                value: valuation.value.price,
                delta: valuation.value.delta,
                gamma: valuation.value.gamma,
                vega: valuation.value.vega,
                theta: valuation.value.theta,
                rho: valuation.value.rho,
                vol_source: inputs.vol.source.clone(),
                rate_source: inputs.market.rate.source.clone(),
            }),
            Err(error) => report.failures.push(OptionAnalyticsFailure {
                instrument: instrument.clone(),
                error,
            }),
        }
    }
    Ok(Some(report))
}

/// Snapshot variant for the external-strategy `analytics_greeks` block: rows only, and
/// `None` whenever the pass is disabled, empty, or invalid at `ts` (the block is additive
/// telemetry; the report path still surfaces failures at finish).
pub fn analytics_greeks_snapshot(
    state: &GlobalState,
    config: &AnalyticsConfig,
    ts: OffsetDateTime,
) -> Option<Vec<OptionAnalyticsRow>> {
    match option_analytics(state, config, ts) {
        Ok(Some(analytics)) if !analytics.rows.is_empty() => Some(analytics.rows),
        _ => None,
    }
}

/// Value one option row from its registry metadata and the current underlying mark.
fn value_option_row(
    state: &GlobalState,
    meta: &InstrumentMeta,
    config: &AnalyticsConfig,
    inputs: &ResolvedInputs,
    ts: OffsetDateTime,
) -> Result<crate::analytics::OptionValuation, String> {
    value_option_row_shifted(state, meta, config, inputs, ts, 1.0, 0.0)
}

/// [`value_option_row`] with a shifted underlying mark (`x spot_mult`) and volatility
/// (`+ vol_shift`) — the stress-scenario entry point, sharing one valuation path so the
/// report and the stress numbers can never disagree on the model.
pub(crate) fn value_option_row_shifted(
    state: &GlobalState,
    meta: &InstrumentMeta,
    config: &AnalyticsConfig,
    inputs: &ResolvedInputs,
    ts: OffsetDateTime,
    spot_mult: f64,
    vol_shift: f64,
) -> Result<crate::analytics::OptionValuation, String> {
    let kind = meta.option_kind.ok_or("missing option_kind")?;
    let exercise_style = meta
        .option_exercise_style
        .ok_or("missing option_exercise_style")?;
    let strike = meta
        .option_strike
        .and_then(|strike| strike.to_f64())
        .ok_or("missing or non-numeric option_strike")?;
    let expiry_ts = meta.option_expiry_ts.ok_or("missing option_expiry_ts")?;
    let underlying = meta
        .option_underlying
        .as_ref()
        .ok_or("missing option_underlying")?;
    let underlying_meta = state
        .registry
        .meta_by_id(underlying)
        .ok_or_else(|| format!("underlying {underlying} is not registered"))?;
    let underlying_mark = state
        .mid_or_last(underlying)
        .and_then(|mark| mark.to_f64())
        .ok_or_else(|| format!("no mark for underlying {underlying}"))?;
    let t_years = year_fraction(ts, expiry_ts);
    if t_years <= 0.0 {
        return Err(format!("expired at evaluation ts ({expiry_ts} <= {ts})"));
    }
    value_option(&ValuationRequest {
        kind,
        exercise_style,
        underlying_is_forward: matches!(
            underlying_meta.asset_class,
            AssetClass::Future | AssetClass::Perpetual
        ),
        underlying_mark: underlying_mark * spot_mult,
        strike,
        t_years,
        rate: inputs.market.rate.value,
        div_yield: inputs.market.div_yield.value,
        vol: inputs.vol.value + vol_shift,
        crr_steps: config.crr_steps,
    })
    .map_err(|error| error.to_string())
}
