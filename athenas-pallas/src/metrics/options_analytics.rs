//! Per-option analytics rows: the reporting glue between engine state and the
//! state-free [`crate::analytics`] models.
//!
//! Everything here is REPORTING ONLY — rows are written into the run report and the
//! external-strategy snapshot, never into execution, margin, or settlement paths.

use rust_decimal::prelude::ToPrimitive;
use rustc_hash::FxHashMap;
use serde::Serialize;
use time::OffsetDateTime;

use crate::analytics::inputs::ResolvedInputs;
use crate::analytics::{value_option, year_fraction, AnalyticsConfig, ValuationRequest};
use crate::instrument::{AssetClass, InstrumentId, InstrumentIndex, InstrumentMeta};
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
    let options = state.analytics_option_rows();
    if options.is_empty() {
        return Ok(None);
    }
    let inputs = config.resolve_at(ts).map_err(|error| named(&error))?;
    let mut report = OptionAnalytics::default();
    for &row in options {
        let (instrument, meta) = option_row(state, row);
        match value_option_row(state, meta, config, &inputs, ts) {
            Ok(valuation) => report
                .rows
                .push(analytics_row(instrument, valuation, &inputs)),
            Err(error) => report.failures.push(OptionAnalyticsFailure {
                instrument: instrument.clone(),
                error,
            }),
        }
    }
    Ok(Some(report))
}

/// Build one report row from a successful valuation — the single construction point shared
/// by the report pass and the planned snapshot, so the two can never disagree on a field.
fn analytics_row(
    instrument: &InstrumentId,
    valuation: crate::analytics::OptionValuation,
    inputs: &ResolvedInputs,
) -> OptionAnalyticsRow {
    OptionAnalyticsRow {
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
    }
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

/// Cached inputs of one memoized row valuation, as raw bits so equality is exact-value
/// equality (`f64::to_bits`; NaN never reaches a key because valuation inputs are
/// finite-validated). A row valuation is a pure deterministic function of the immutable
/// registry metadata, the immutable run config, the evaluation instant, and these values —
/// equal key at equal instant therefore means a BIT-IDENTICAL row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowValuationKey {
    /// Underlying mark fed to the model (`mid_or_last` as `f64`).
    underlying_mark: u64,
    /// Resolved risk-free rate.
    rate: u64,
    /// Resolved dividend yield.
    div_yield: u64,
    /// Resolved volatility.
    vol: u64,
}

/// Run-scoped memo for repeated [`analytics_greeks_snapshot`] passes over one immutable
/// config (the external-strategy adapter holds one per run).
///
/// This is a pure cache: every reused answer is keyed on ALL inputs the valuation depends
/// on, so the snapshot it produces is byte-identical to full recomputation. Cached state:
/// the one-time `config.validate()` outcome, the inputs resolved at the latest evaluation
/// instant (sources are last-at-or-before series, so an equal instant resolves to equal
/// values by construction), and per-row valued rows keyed by [`RowValuationKey`]. The row
/// memo is cleared whenever the evaluation instant changes (time-to-expiry moves with it),
/// which also bounds it at one entry per option row.
#[derive(Debug, Default)]
pub struct AnalyticsSnapshotPlan {
    /// `config.validate()` outcome, checked once (the config is immutable per run).
    config_valid: std::cell::OnceCell<bool>,
    /// Inputs resolved at the latest evaluation instant (`None` until the first success).
    resolved: Option<(OffsetDateTime, ResolvedInputs)>,
    /// Valued rows for the CURRENT instant: registry row index -> (key, row).
    memo: FxHashMap<usize, (RowValuationKey, OptionAnalyticsRow)>,
}

/// [`analytics_greeks_snapshot`] with a run-scoped [`AnalyticsSnapshotPlan`]: identical
/// wire behavior (same rows, same bytes, same omission semantics), with the run-constant
/// work — config validation, option-row collection — hoisted out of the per-event path and
/// unchanged row valuations reused instead of recomputed.
pub fn analytics_greeks_snapshot_planned(
    state: &GlobalState,
    config: &AnalyticsConfig,
    ts: OffsetDateTime,
    plan: &mut AnalyticsSnapshotPlan,
) -> Option<Vec<OptionAnalyticsRow>> {
    if !config.enabled {
        return None;
    }
    if !*plan.config_valid.get_or_init(|| config.validate().is_ok()) {
        return None;
    }
    let options = state.analytics_option_rows();
    if options.is_empty() {
        return None;
    }
    if plan.resolved.as_ref().is_none_or(|(at, _)| *at != ts) {
        // New evaluation instant: re-resolve the sourced inputs and drop the row memo
        // (valuations depend on time-to-expiry). Resolution failure omits the block,
        // exactly like the unplanned path.
        let inputs = config.resolve_at(ts).ok()?;
        plan.resolved = Some((ts, inputs));
        plan.memo.clear();
    }
    let (_, inputs) = plan.resolved.as_ref().expect("resolved at ts above");
    let mut rows = Vec::with_capacity(options.len());
    for &row in options {
        let (instrument, meta) = option_row(state, row);
        let key = meta
            .option_underlying
            .as_ref()
            .and_then(|underlying| state.mid_or_last(underlying))
            .and_then(|mark| mark.to_f64())
            .map(|mark| RowValuationKey {
                underlying_mark: mark.to_bits(),
                rate: inputs.market.rate.value.to_bits(),
                div_yield: inputs.market.div_yield.value.to_bits(),
                vol: inputs.vol.value.to_bits(),
            });
        if let (Some(key), Some((cached_key, cached_row))) = (key, plan.memo.get(&row)) {
            if *cached_key == key {
                rows.push(cached_row.clone());
                continue;
            }
        }
        if let Ok(valuation) = value_option_row(state, meta, config, inputs, ts) {
            let valued = analytics_row(instrument, valuation, inputs);
            if let Some(key) = key {
                plan.memo.insert(row, (key, valued.clone()));
            }
            rows.push(valued);
        }
        // Failed rows are dropped, matching the unplanned snapshot (the finish-time
        // report path is where failures are surfaced).
    }
    if rows.is_empty() {
        return None;
    }
    Some(rows)
}

/// Id and metadata of one cached option row (indices come from the run-scoped
/// `GlobalState::analytics_option_rows` list, which derives them from this same registry).
fn option_row(state: &GlobalState, row: usize) -> (&InstrumentId, &InstrumentMeta) {
    let ix = InstrumentIndex(row);
    let instrument = state
        .registry
        .id(ix)
        .expect("cached option row is registered");
    let meta = state
        .registry
        .meta(ix)
        .expect("cached option row has metadata");
    (instrument, meta)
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rust_decimal::Decimal;
    use time::macros::datetime;

    use super::*;
    use crate::analytics::InputSource;
    use crate::instrument::{
        Asset, InstrumentRegistry, OptionContractMeta, OptionExerciseStyle, OptionKind,
        OptionSettlement,
    };

    const UNDERLYING: &str = "SPY";
    const EVAL_TS: OffsetDateTime = datetime!(2024-06-03 15:00:00 UTC);

    /// One marked underlying plus `n_options` European cash-settled option rows.
    fn state_with_options(n_options: usize) -> GlobalState {
        let underlying = InstrumentId::new("test", UNDERLYING);
        let mut instruments =
            HashMap::from([(underlying.clone(), InstrumentMeta::spot(UNDERLYING, "USD"))]);
        for index in 0..n_options {
            let symbol = format!("OPT{index}");
            let contract = OptionContractMeta {
                contract_multiplier: Decimal::from(100u64),
                tick_size: Decimal::new(1, 2),
                margin_initial_rate: None,
                expiry: "2024-09-20".into(),
                expiry_ts: datetime!(2024-09-20 20:00:00 UTC),
                exercise_style: OptionExerciseStyle::European,
                settlement: OptionSettlement::Cash,
                deliverable_qty: None,
                premium_currency: Asset::new("USD"),
                auto_exercise_threshold: Decimal::new(1, 2),
                kind: OptionKind::Call,
                strike: Decimal::from(90 + 5 * index as u64),
                underlying: underlying.clone(),
                effective_ts: OffsetDateTime::UNIX_EPOCH,
                provenance: "test".into(),
            };
            instruments.insert(
                InstrumentId::new("test", &symbol),
                InstrumentMeta::option_meta(symbol.as_str(), "USD", contract),
            );
        }
        let mut state = GlobalState::new(
            InstrumentRegistry::from_instruments(instruments),
            HashMap::new(),
        );
        set_mid(&mut state, Decimal::from(100u64));
        state
    }

    fn set_mid(state: &mut GlobalState, mid: Decimal) {
        let ix = state
            .registry
            .index_of(&InstrumentId::new("test", UNDERLYING))
            .unwrap()
            .0;
        state.l1[ix] = Some((EVAL_TS, mid, mid));
    }

    fn enabled_config() -> AnalyticsConfig {
        AnalyticsConfig {
            enabled: true,
            rate: Some(InputSource::constant("analytics.rate", 0.05, "manual:test").unwrap()),
            div_yield: Some(
                InputSource::constant("analytics.div_yield", 0.01, "manual:test").unwrap(),
            ),
            vol: Some(InputSource::constant("analytics.vol", 0.2, "manual:test").unwrap()),
            ..AnalyticsConfig::default()
        }
    }

    fn wire_bytes(rows: &Option<Vec<OptionAnalyticsRow>>) -> Vec<u8> {
        serde_json::to_vec(rows).unwrap()
    }

    /// A memo hit must produce the exact bytes a full recomputation would put on the wire.
    #[test]
    fn planned_memo_hit_is_wire_identical_to_recompute() {
        let state = state_with_options(3);
        let config = enabled_config();
        let mut plan = AnalyticsSnapshotPlan::default();
        let first = analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan);
        assert_eq!(plan.memo.len(), 3, "all rows memoized");
        let second = analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan);
        let fresh = analytics_greeks_snapshot(&state, &config, EVAL_TS);
        assert_eq!(first.as_ref().unwrap().len(), 3);
        assert_eq!(wire_bytes(&first), wire_bytes(&fresh));
        assert_eq!(wire_bytes(&second), wire_bytes(&fresh));
    }

    /// The second same-instant pass must actually come from the memo (observed by
    /// tampering with a cached row and seeing the tampered value re-emitted), and any
    /// key change must fall back to full revaluation.
    #[test]
    fn planned_second_pass_reuses_memo_until_a_key_input_changes() {
        let mut state = state_with_options(1);
        let config = enabled_config();
        let mut plan = AnalyticsSnapshotPlan::default();
        analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan).unwrap();
        let row = *plan.memo.keys().next().unwrap();
        plan.memo.get_mut(&row).unwrap().1.value = -1.0;
        let tampered =
            analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan).unwrap();
        assert_eq!(tampered[0].value, -1.0, "unchanged inputs reuse the memo");
        // Underlying mid change: the tampered entry's key no longer matches, so the row
        // is revalued and matches an unplanned recomputation exactly.
        set_mid(&mut state, Decimal::from(105u64));
        let revalued = analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan);
        let fresh = analytics_greeks_snapshot(&state, &config, EVAL_TS);
        assert_eq!(wire_bytes(&revalued), wire_bytes(&fresh));
        assert_ne!(revalued.as_ref().unwrap()[0].value, -1.0);
    }

    /// Instant changes (time-to-expiry) and resolved-input changes (a rate series step)
    /// must both miss the memo and match full recomputation at the new key.
    #[test]
    fn planned_misses_on_ts_and_resolved_input_change() {
        let state = state_with_options(2);
        let mut config = enabled_config();
        config.rate = Some(InputSource::Series {
            source: "csv:test-rates".into(),
            rows: vec![
                (datetime!(2024-01-01 00:00:00 UTC), 0.05),
                (datetime!(2024-06-10 00:00:00 UTC), 0.07),
            ],
        });
        let mut plan = AnalyticsSnapshotPlan::default();
        let first = analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan);
        assert_eq!(
            wire_bytes(&first),
            wire_bytes(&analytics_greeks_snapshot(&state, &config, EVAL_TS))
        );
        // Later instant, across the rate step: both ts and the resolved rate change.
        let later = datetime!(2024-06-10 15:00:00 UTC);
        let second = analytics_greeks_snapshot_planned(&state, &config, later, &mut plan);
        let fresh_later = analytics_greeks_snapshot(&state, &config, later);
        assert_eq!(wire_bytes(&second), wire_bytes(&fresh_later));
        assert_ne!(wire_bytes(&first), wire_bytes(&second));
        // Back to the first instant: the memo was cleared on the instant change, so the
        // pass revalues and still matches recomputation.
        let third = analytics_greeks_snapshot_planned(&state, &config, EVAL_TS, &mut plan);
        assert_eq!(wire_bytes(&third), wire_bytes(&first));
    }

    /// The planned snapshot must omit the block in exactly the cases the unplanned one
    /// does: disabled, invalid config, no option rows, unresolvable inputs.
    #[test]
    fn planned_omission_semantics_match_unplanned() {
        let state = state_with_options(1);
        let disabled = AnalyticsConfig::default();
        assert!(analytics_greeks_snapshot_planned(
            &state,
            &disabled,
            EVAL_TS,
            &mut AnalyticsSnapshotPlan::default()
        )
        .is_none());
        assert!(analytics_greeks_snapshot(&state, &disabled, EVAL_TS).is_none());

        let mut invalid = enabled_config();
        invalid.crr_steps = 0;
        let mut plan = AnalyticsSnapshotPlan::default();
        assert!(analytics_greeks_snapshot_planned(&state, &invalid, EVAL_TS, &mut plan).is_none());
        assert!(analytics_greeks_snapshot(&state, &invalid, EVAL_TS).is_none());

        let no_options = GlobalState::new(
            InstrumentRegistry::from_instruments(HashMap::from([(
                InstrumentId::new("test", UNDERLYING),
                InstrumentMeta::spot(UNDERLYING, "USD"),
            )])),
            HashMap::new(),
        );
        let config = enabled_config();
        let mut plan = AnalyticsSnapshotPlan::default();
        assert!(
            analytics_greeks_snapshot_planned(&no_options, &config, EVAL_TS, &mut plan).is_none()
        );
        assert!(analytics_greeks_snapshot(&no_options, &config, EVAL_TS).is_none());

        // Sourced input not yet observable at ts: block omitted, and a later resolvable
        // instant still produces the recomputation-identical block through the same plan.
        let mut unresolved = enabled_config();
        unresolved.vol = Some(InputSource::Series {
            source: "csv:test-vol".into(),
            rows: vec![(datetime!(2024-06-10 00:00:00 UTC), 0.2)],
        });
        let mut plan = AnalyticsSnapshotPlan::default();
        assert!(
            analytics_greeks_snapshot_planned(&state, &unresolved, EVAL_TS, &mut plan).is_none()
        );
        assert!(analytics_greeks_snapshot(&state, &unresolved, EVAL_TS).is_none());
        let later = datetime!(2024-06-10 15:00:00 UTC);
        let planned = analytics_greeks_snapshot_planned(&state, &unresolved, later, &mut plan);
        assert_eq!(
            wire_bytes(&planned),
            wire_bytes(&analytics_greeks_snapshot(&state, &unresolved, later))
        );
        assert!(planned.is_some());
    }
}
