//! Streaming portfolio exposure/margin tracking, greek exposure aggregation, and
//! deterministic finish-time stress scenarios.
//!
//! Everything here is REPORTING ONLY (mirroring [`super::options_analytics`]): the tracker
//! observes state at each equity-sample point and never feeds execution. The one shared
//! piece is the exposure arithmetic, which [`crate::engine::risk::MaxGrossExposure`] reuses
//! so the pre-trade gate and the report agree on every number.
//!
//! Every number is expressed in ONE declared currency: multi-quote registries convert each
//! row at current FX mids through the bound [`FxTable`] (fail-closed on a missing rate for
//! a non-zero amount); single-quote registries pass through untouched (identity pairs need
//! no FX row). Margin numbers REUSE the engine's named models — futures/perp initial and
//! maintenance via [`crate::instrument::pricing`], equity shorts via the active
//! `reg_t_simple` ledger fractions, and short options via
//! `crate::state::options::compute_option_collateral` — never a re-derivation.

use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use serde::Serialize;
use time::OffsetDateTime;

use super::options_analytics::{value_option_row_shifted, OptionAnalyticsFailure};
use crate::analytics::inputs::ResolvedInputs;
use crate::analytics::AnalyticsConfig;
use crate::execution::ShortOptionMarginModel;
use crate::instrument::pricing::{
    maintenance_margin_required, margin_required, option_intrinsic_value,
};
use crate::instrument::{Asset, AssetClass, InstrumentId, InstrumentMeta};
use crate::state::options::{compute_option_collateral, RecognizedStructure};
use crate::state::{FxTable, GlobalState};

/// Contract multiplier applied to notional for derivative classes (1 otherwise), matching
/// the engine's position-exposure convention.
fn class_multiplier(meta: &InstrumentMeta) -> Decimal {
    match meta.asset_class {
        AssetClass::Future | AssetClass::Perpetual | AssetClass::Option => {
            meta.contract_multiplier.unwrap_or(Decimal::ONE)
        }
        _ => Decimal::ONE,
    }
}

/// Convert `amount` (denominated in `from`) into `to` at the current FX mid.
///
/// Identity pairs and zero amounts convert without a rate; a non-zero amount whose pair is
/// unbound or unmarked fails closed naming the pair.
fn convert_in(
    state: &GlobalState,
    fx: &FxTable,
    amount: Decimal,
    from: &Asset,
    to: &Asset,
) -> crate::Result<Decimal> {
    if amount.is_zero() || from == to {
        return Ok(amount);
    }
    let rate = fx.rate(state, from, to).ok_or_else(|| {
        crate::Error::Invalid(format!(
            "risk exposure in {to}: no FX rate for {from}->{to}"
        ))
    })?;
    Ok(amount * rate)
}

/// Position exposures across all registry rows, converted into one currency.
#[derive(Clone, Copy, Debug, Default)]
pub struct PositionExposures {
    /// Sum of absolute row exposures.
    pub gross: Decimal,
    /// Signed sum of row exposures.
    pub net: Decimal,
    /// Largest single absolute row exposure.
    pub max_abs_row: Decimal,
}

/// Per-row `|position x mid x multiplier|` exposures in `currency`.
///
/// Rows without a mark contribute zero (they cannot be valued yet — the same convention as
/// [`GlobalState::short_margin_reserved`]); rows with a mark but no bound FX rate fail
/// closed.
pub fn position_exposures_in(
    state: &GlobalState,
    currency: &Asset,
    fx: &FxTable,
) -> crate::Result<PositionExposures> {
    let mut out = PositionExposures::default();
    for (ix, _, meta) in state.registry.iter() {
        let position = state.positions[ix.0];
        if position.is_zero() {
            continue;
        }
        let Some(mid) = state.mid_or_last_ix(ix.0) else {
            continue;
        };
        let exposure = convert_in(
            state,
            fx,
            position * mid * class_multiplier(meta),
            &meta.quote,
            currency,
        )?;
        out.gross += exposure.abs();
        out.net += exposure;
        out.max_abs_row = out.max_abs_row.max(exposure.abs());
    }
    Ok(out)
}

/// Working-order exposure in `currency`: `sum |remaining x (limit-or-mark) x multiplier|`
/// over open orders. Orders with neither a limit price nor a current mark contribute zero.
///
/// Each order's instrument resolves to its dense registry row ONCE; meta and mark then
/// read by index instead of re-hashing the instrument id per lookup.
pub fn working_order_exposure_in(
    state: &GlobalState,
    currency: &Asset,
    fx: &FxTable,
) -> crate::Result<Decimal> {
    let mut total = Decimal::ZERO;
    for order in state.open_orders.values() {
        let Some(ix) = state.registry.index_of(&order.instrument) else {
            continue;
        };
        let Some(meta) = state.registry.meta(ix) else {
            continue;
        };
        let Some(price) = order.price.or_else(|| state.mid_or_last_ix(ix.0)) else {
            continue;
        };
        let notional = (order.remaining_qty * price * class_multiplier(meta)).abs();
        total += convert_in(state, fx, notional, &meta.quote, currency)?;
    }
    Ok(total)
}

/// One converted exposure/margin sample (internal Decimal form of [`ExposureMetrics`]).
#[derive(Clone, Copy, Debug, Default)]
struct ExposureSample {
    gross_exposure: Decimal,
    net_exposure: Decimal,
    leverage: Decimal,
    concentration_max_pct: Decimal,
    working_order_exposure: Decimal,
    initial_margin: Decimal,
    maintenance_margin: Decimal,
    collateral_utilization: Decimal,
    restricted_collateral: Decimal,
}

impl ExposureSample {
    /// Element-wise running maximum. `net_exposure` keeps the signed value of the sample
    /// with the largest absolute net (a large short book must not be hidden by max()).
    fn max_with(&mut self, sample: &ExposureSample) {
        if sample.net_exposure.abs() > self.net_exposure.abs() {
            self.net_exposure = sample.net_exposure;
        }
        self.gross_exposure = self.gross_exposure.max(sample.gross_exposure);
        self.leverage = self.leverage.max(sample.leverage);
        self.concentration_max_pct = self.concentration_max_pct.max(sample.concentration_max_pct);
        self.working_order_exposure = self
            .working_order_exposure
            .max(sample.working_order_exposure);
        self.initial_margin = self.initial_margin.max(sample.initial_margin);
        self.maintenance_margin = self.maintenance_margin.max(sample.maintenance_margin);
        self.collateral_utilization = self
            .collateral_utilization
            .max(sample.collateral_utilization);
        self.restricted_collateral = self.restricted_collateral.max(sample.restricted_collateral);
    }
}

/// One exposure/margin sample serialized into the report's `risk` section (all values in
/// the section's declared currency; ratios are plain fractions).
#[derive(Clone, Debug, Serialize)]
pub struct ExposureMetrics {
    /// Sum of absolute per-row `position x mid x multiplier` exposures.
    pub gross_exposure: String,
    /// Signed sum of per-row exposures (peak = sample with the largest absolute net).
    pub net_exposure: String,
    /// `gross_exposure / equity` (0 when equity is not positive).
    pub leverage: String,
    /// Largest absolute row exposure / gross exposure (0 when gross is zero).
    pub concentration_max_pct: String,
    /// `sum |remaining x limit-or-mark x multiplier|` over open orders.
    pub working_order_exposure: String,
    /// Initial margin: futures/perp `margin_required`, equity-short `reg_t_simple`
    /// initial, short-option collateral margin.
    pub initial_margin: String,
    /// Maintenance margin: futures/perp named-model maintenance, equity-short
    /// `reg_t_simple` maintenance, short-option margin recomputed at current marks.
    pub maintenance_margin: String,
    /// `(initial_margin + restricted_collateral) / equity` (0 when equity is not positive).
    pub collateral_utilization: String,
    /// Restricted short-sale proceeds plus cash restricted by cash-secured puts.
    pub restricted_collateral: String,
}

impl From<&ExposureSample> for ExposureMetrics {
    fn from(sample: &ExposureSample) -> Self {
        Self {
            gross_exposure: sample.gross_exposure.to_string(),
            net_exposure: sample.net_exposure.to_string(),
            leverage: sample.leverage.to_string(),
            concentration_max_pct: sample.concentration_max_pct.to_string(),
            working_order_exposure: sample.working_order_exposure.to_string(),
            initial_margin: sample.initial_margin.to_string(),
            maintenance_margin: sample.maintenance_margin.to_string(),
            collateral_utilization: sample.collateral_utilization.to_string(),
            restricted_collateral: sample.restricted_collateral.to_string(),
        }
    }
}

/// Streaming exposure/margin tracker updated at each equity-sample point.
///
/// Follows the [`super::RollingMetrics`] pattern: running LAST + per-metric MAX
/// aggregates, constant memory, no per-bar vectors. Each sample costs one pass over the
/// registry rows and open orders. Disabled runs never construct one (zero cost).
#[derive(Clone, Debug)]
pub struct ExposureTracker {
    currency: Asset,
    fx: FxTable,
    short_option_margin: Option<ShortOptionMarginModel>,
    last: Option<ExposureSample>,
    peak: Option<ExposureSample>,
}

impl ExposureTracker {
    /// New tracker reporting in `currency`, converting through `fx`, with the run's
    /// short-option margin model (when configured) for option collateral numbers.
    pub fn new(
        currency: Asset,
        fx: FxTable,
        short_option_margin: Option<ShortOptionMarginModel>,
    ) -> Self {
        Self {
            currency,
            fx,
            short_option_margin,
            last: None,
            peak: None,
        }
    }

    /// Declared reporting currency of every tracked number.
    pub fn currency(&self) -> &Asset {
        &self.currency
    }

    /// Record one sample against the current state; `equity` must already be in the
    /// tracker's currency (the same value the equity curve samples).
    pub fn record(&mut self, state: &GlobalState, equity: Decimal) -> crate::Result<()> {
        let (exposures, working, (initial, maintenance, restricted)) = self.sample(state)?;
        let ratio = |numerator: Decimal, denominator: Decimal| {
            if denominator > Decimal::ZERO {
                numerator / denominator
            } else {
                Decimal::ZERO
            }
        };
        let sample = ExposureSample {
            gross_exposure: exposures.gross,
            net_exposure: exposures.net,
            leverage: ratio(exposures.gross, equity),
            concentration_max_pct: ratio(exposures.max_abs_row, exposures.gross),
            working_order_exposure: working,
            initial_margin: initial,
            maintenance_margin: maintenance,
            collateral_utilization: ratio(initial + restricted, equity),
            restricted_collateral: restricted,
        };
        match &mut self.peak {
            Some(peak) => peak.max_with(&sample),
            None => self.peak = Some(sample),
        }
        self.last = Some(sample);
        Ok(())
    }

    /// One fused sample: a SINGLE ascending registry walk converts each row's position
    /// exposure in place (row order — exactly the first conversion phase of the former
    /// sequential passes) while collecting every margin amount UNconverted into a small
    /// scratch; the remaining conversion phases then run in the former pass order —
    /// working orders (order-store order), margins (row order: futures/perp initial,
    /// maintenance, then short initial, maintenance, restricted), and finally short-option
    /// collateral. A state with several unbindable currencies therefore still names the
    /// SAME first pair the three-pass implementation did, and every accumulator receives
    /// the same additions in the same order (bit-identical `Decimal` results, including
    /// scale). The exposure and working-order arithmetic stays identical to
    /// [`position_exposures_in`] / [`working_order_exposure_in`] so the pre-trade gate and
    /// this report agree on every number (asserted by the oracle test below).
    fn sample(
        &self,
        state: &GlobalState,
    ) -> crate::Result<(PositionExposures, Decimal, (Decimal, Decimal, Decimal))> {
        let mut exposures = PositionExposures::default();
        let mut margins: Vec<(MarginKind, Decimal, &Asset)> = Vec::new();
        let short_active = state.short.is_active();
        for (ix, _, meta) in state.registry.iter() {
            let row = ix.0;
            let position = state.positions[row];
            let borrowed = if short_active {
                state.short.borrowed_qty(row)
            } else {
                Decimal::ZERO
            };
            let mid = if !position.is_zero() || !borrowed.is_zero() {
                state.mid_or_last_ix(row)
            } else {
                None
            };
            if let (false, Some(mid)) = (position.is_zero(), mid) {
                let exposure =
                    self.convert(state, position * mid * class_multiplier(meta), &meta.quote)?;
                exposures.gross += exposure.abs();
                exposures.net += exposure;
                exposures.max_abs_row = exposures.max_abs_row.max(exposure.abs());
                if matches!(meta.asset_class, AssetClass::Future | AssetClass::Perpetual) {
                    push_futures_margins(meta, mid, position, &mut margins);
                }
            }
            if short_active {
                push_short_margins(state, row, meta, borrowed, mid, &mut margins);
            }
        }
        let working = working_order_exposure_in(state, &self.currency, &self.fx)?;
        let mut initial = Decimal::ZERO;
        let mut maintenance = Decimal::ZERO;
        let mut restricted = Decimal::ZERO;
        for &(kind, amount, quote) in &margins {
            let converted = self.convert(state, amount, quote)?;
            match kind {
                MarginKind::Initial => initial += converted,
                MarginKind::Maintenance => maintenance += converted,
                MarginKind::Restricted => restricted += converted,
            }
        }
        self.add_option_collateral(state, &mut initial, &mut maintenance, &mut restricted)?;
        Ok((exposures, working, (initial, maintenance, restricted)))
    }

    /// [`convert_in`] into the tracker currency.
    fn convert(
        &self,
        state: &GlobalState,
        amount: Decimal,
        from: &Asset,
    ) -> crate::Result<Decimal> {
        convert_in(state, &self.fx, amount, from, &self.currency)
    }

    /// Final conversion phase: short-option collateral margins (topology-row order) and
    /// reserved cash, exactly where the former sequential implementation converted them.
    fn add_option_collateral(
        &self,
        state: &GlobalState,
        initial: &mut Decimal,
        maintenance: &mut Decimal,
        restricted: &mut Decimal,
    ) -> crate::Result<()> {
        let Some(model) = &self.short_option_margin else {
            return Ok(());
        };
        let collateral = compute_option_collateral(state, model, None);
        for facts in &state.option_topology().rows {
            if let Some(Some(margin)) = collateral.margin_by_row.get(&facts.ix) {
                // Short-option maintenance IS the initial requirement recomputed at
                // current marks, which a live sample already reflects.
                let converted = self.convert(state, *margin, &facts.quote)?;
                *initial += converted;
                *maintenance += converted;
            }
        }
        // `reserved_cash` is a BTreeMap: already in ascending asset order.
        for (asset, amount) in &collateral.reserved_cash {
            *restricted += self.convert(state, *amount, asset)?;
        }
        Ok(())
    }

    /// Latest sample, serialized (None before the first sample).
    pub fn last_metrics(&self) -> Option<ExposureMetrics> {
        self.last.as_ref().map(ExposureMetrics::from)
    }

    /// Per-metric running maxima, serialized (None before the first sample).
    pub fn peak_metrics(&self) -> Option<ExposureMetrics> {
        self.peak.as_ref().map(ExposureMetrics::from)
    }
}

/// Which margin accumulator a collected row amount belongs to.
#[derive(Clone, Copy)]
enum MarginKind {
    Initial,
    Maintenance,
    Restricted,
}

/// Collect a positioned futures/perp row's unconverted initial and maintenance margin
/// amounts (emission order: initial, then maintenance — the conversion-call order of the
/// former margin pass).
fn push_futures_margins<'a>(
    meta: &'a InstrumentMeta,
    mid: Decimal,
    position: Decimal,
    margins: &mut Vec<(MarginKind, Decimal, &'a Asset)>,
) {
    margins.push((
        MarginKind::Initial,
        margin_required(meta, mid, position),
        &meta.quote,
    ));
    margins.push((
        MarginKind::Maintenance,
        maintenance_margin_required(meta, mid, position),
        &meta.quote,
    ));
}

/// Collect a row's unconverted short-ledger margin amounts: `reg_t_simple` initial and
/// maintenance for an open borrow with a mark (see `GlobalState::short_margin_reserved`),
/// then the row's restricted proceeds. A scale-0 zero is skipped because adding it to a
/// `Decimal` accumulator is a provable no-op (any other zero could still widen the
/// accumulator's scale and change the serialized string).
fn push_short_margins<'a>(
    state: &GlobalState,
    row: usize,
    meta: &'a InstrumentMeta,
    borrowed: Decimal,
    mid: Option<Decimal>,
    margins: &mut Vec<(MarginKind, Decimal, &'a Asset)>,
) {
    if let (false, Some(mid)) = (borrowed.is_zero(), mid) {
        margins.push((
            MarginKind::Initial,
            state.short.initial_pct() * borrowed * mid,
            &meta.quote,
        ));
        margins.push((
            MarginKind::Maintenance,
            state.short.maintenance_pct() * borrowed * mid,
            &meta.quote,
        ));
    }
    let proceeds = state.short.restricted_proceeds(row);
    if !(proceeds.is_zero() && proceeds.scale() == 0) {
        margins.push((MarginKind::Restricted, proceeds, &meta.quote));
    }
}

/// Position-weighted greek sums for one underlying (contract-multiplier aware).
#[derive(Clone, Debug, Serialize)]
pub struct UnderlyingGreeks {
    /// The options' shared underlying instrument.
    pub underlying: InstrumentId,
    /// `sum(delta x position x multiplier)` over its option rows.
    pub delta: f64,
    /// `sum(gamma x position x multiplier)`.
    pub gamma: f64,
    /// `sum(vega x position x multiplier)`.
    pub vega: f64,
}

/// Greek exposure block of the `risk` section: aggregated when the analytics pass produced
/// valid rows, otherwise the exact failure reason (never silent).
#[derive(Clone, Debug, Serialize)]
pub struct GreeksExposure {
    /// `"ok"` or `"unavailable"`.
    pub status: &'static str,
    /// Exact reason when unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Per-underlying sums (registry order of underlyings), present when `status = ok`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub per_underlying: Vec<UnderlyingGreeks>,
}

/// Aggregate per-underlying delta/gamma/vega exposure from the finish-time analytics rows.
///
/// `rows`/`failures` come from the run's [`super::OptionAnalyticsRow`] pass; any recorded
/// failure makes the whole block unavailable with the P4 failure text (partial sums would
/// misstate exposure).
pub fn greeks_exposure(
    state: &GlobalState,
    analytics_enabled: bool,
    rows: Option<&[super::OptionAnalyticsRow]>,
    failures: &[OptionAnalyticsFailure],
) -> GreeksExposure {
    let unavailable = |reason: String| GreeksExposure {
        status: "unavailable",
        reason: Some(reason),
        per_underlying: Vec::new(),
    };
    if !analytics_enabled {
        return unavailable("[analytics] is not enabled".into());
    }
    if !failures.is_empty() {
        let reasons: Vec<String> = failures
            .iter()
            .map(|failure| format!("{}: {}", failure.instrument, failure.error))
            .collect();
        return unavailable(reasons.join("; "));
    }
    let Some(rows) = rows.filter(|rows| !rows.is_empty()) else {
        return unavailable("no valued option rows".into());
    };
    let mut per_underlying: Vec<UnderlyingGreeks> = Vec::new();
    for row in rows {
        let Some(ix) = state.registry.index_of(&row.instrument) else {
            continue;
        };
        let position = state.positions[ix.0];
        if position.is_zero() {
            continue;
        }
        let Some(meta) = state.registry.meta(ix) else {
            continue;
        };
        let Some(underlying) = meta.option_underlying.clone() else {
            continue;
        };
        let weight =
            position.to_f64().unwrap_or(0.0) * class_multiplier(meta).to_f64().unwrap_or(1.0);
        let entry = match per_underlying
            .iter_mut()
            .find(|entry| entry.underlying == underlying)
        {
            Some(entry) => entry,
            None => {
                per_underlying.push(UnderlyingGreeks {
                    underlying,
                    delta: 0.0,
                    gamma: 0.0,
                    vega: 0.0,
                });
                per_underlying.last_mut().expect("just pushed")
            }
        };
        entry.delta += row.delta * weight;
        entry.gamma += row.gamma * weight;
        entry.vega += row.vega * weight;
    }
    GreeksExposure {
        status: "ok",
        reason: None,
        per_underlying,
    }
}

/// Recognized covered/secured/vertical structures from the P3 collateral classification.
///
/// Reuses `compute_option_collateral` — the same greedy registry-order pass the sell
/// gate and maintenance sweep run — so the reported structures are exactly the ones whose
/// margin relief the engine granted.
pub fn defined_risk_structures(
    state: &GlobalState,
    model: &ShortOptionMarginModel,
) -> Vec<RecognizedStructure> {
    compute_option_collateral(state, model, None).structures
}

/// One configured `[[risk.stress]]` scenario.
#[derive(Clone, Debug)]
pub struct StressScenario {
    /// Scenario label reported per result row.
    pub name: String,
    /// Percentage spot shift applied to every mark (e.g. `-20` = -20%); must be >= -100.
    pub spot_shift_pct: Decimal,
    /// Absolute volatility shift applied when options revalue through analytics models.
    pub vol_shift_abs: Option<f64>,
}

/// One stress-scenario result (all cash numbers in the risk section's currency).
#[derive(Clone, Debug, Serialize)]
pub struct StressScenarioResult {
    /// Configured scenario name.
    pub name: String,
    /// Portfolio PnL under the shifted marks.
    pub pnl: String,
    /// Finish equity plus the scenario PnL.
    pub equity_after: String,
    /// Named per-row valuation models and skips (registry order), e.g.
    /// `test:CALL110: intrinsic_only`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub model_notes: Vec<String>,
}

/// Deterministic finish-time revaluation of the final portfolio under shifted marks.
///
/// Linear rows revalue at `mid x (1 + spot_shift_pct/100)` (contract-multiplier aware).
/// Option rows revalue through the P4 analytics models when `[analytics]` is enabled and
/// the row values cleanly (the vol shift applies there); otherwise they revalue at
/// intrinsic under the shifted underlying spot, with `intrinsic_only` noted per row.
/// Cross-currency conversion uses UNSHIFTED FX mids (the scenario stresses positions, not
/// the reporting basis). Rows without a mark are skipped with a note — never silently.
pub fn stress_scenarios(
    state: &GlobalState,
    scenarios: &[StressScenario],
    analytics: &AnalyticsConfig,
    ts: Option<OffsetDateTime>,
    currency: &Asset,
    fx: &FxTable,
    base_equity: Decimal,
) -> crate::Result<Vec<StressScenarioResult>> {
    let inputs = match (analytics.enabled, ts) {
        (true, Some(ts)) => analytics.resolve_at(ts).ok(),
        _ => None,
    };
    // Scenario-invariant base valuations, hoisted out of the scenario loop: each positioned
    // option row's unshifted model value (`spot_mult = 1, vol_shift = 0`) is identical for
    // every scenario, so compute it once here instead of once per option per scenario
    // (American rows re-price a full CRR tree per valuation). A row whose base valuation
    // fails keeps its failure reason so every scenario still records the exact same
    // `intrinsic_only (reason)` note the per-scenario computation produced.
    let base_values: FxHashMap<usize, Result<f64, String>> = match (inputs.as_ref(), ts) {
        (Some(inputs), Some(ts)) => state
            .registry
            .iter()
            .filter(|(ix, _, meta)| {
                meta.asset_class == AssetClass::Option && !state.positions[ix.0].is_zero()
            })
            .map(|(ix, _, meta)| {
                (
                    ix.0,
                    value_option_row_shifted(state, meta, analytics, inputs, ts, 1.0, 0.0)
                        .map(|valued| valued.value.price),
                )
            })
            .collect(),
        _ => FxHashMap::default(),
    };
    scenarios
        .iter()
        .map(|scenario| {
            run_scenario(
                state,
                scenario,
                analytics,
                inputs.as_ref(),
                &base_values,
                ts,
                currency,
                fx,
                base_equity,
            )
        })
        .collect()
}

/// Revalue every positioned row under one scenario.
#[allow(clippy::too_many_arguments)]
fn run_scenario(
    state: &GlobalState,
    scenario: &StressScenario,
    analytics: &AnalyticsConfig,
    inputs: Option<&ResolvedInputs>,
    base_values: &FxHashMap<usize, Result<f64, String>>,
    ts: Option<OffsetDateTime>,
    currency: &Asset,
    fx: &FxTable,
    base_equity: Decimal,
) -> crate::Result<StressScenarioResult> {
    let factor = Decimal::ONE + scenario.spot_shift_pct / Decimal::from(100u64);
    let vol_shift = scenario.vol_shift_abs.unwrap_or(0.0);
    let mut pnl = Decimal::ZERO;
    let mut notes: Vec<String> = Vec::new();
    let mut intrinsic_used = false;
    for (ix, id, meta) in state.registry.iter() {
        let position = state.positions[ix.0];
        if position.is_zero() {
            continue;
        }
        let row_pnl = if meta.asset_class == AssetClass::Option {
            match option_row_pnl(
                state,
                analytics,
                inputs,
                base_values.get(&ix.0),
                ts,
                meta,
                position,
                factor,
                vol_shift,
            ) {
                Some((amount, note, intrinsic)) => {
                    intrinsic_used |= intrinsic;
                    notes.push(format!("{id}: {note}"));
                    amount
                }
                None => {
                    notes.push(format!("{id}: no_mark_skipped"));
                    continue;
                }
            }
        } else {
            let Some(mid) = state.mid_or_last_ix(ix.0) else {
                notes.push(format!("{id}: no_mark_skipped"));
                continue;
            };
            position * mid * (factor - Decimal::ONE) * class_multiplier(meta)
        };
        pnl += convert_in(state, fx, row_pnl, &meta.quote, currency)?;
    }
    if scenario.vol_shift_abs.is_some() && intrinsic_used {
        notes.push("vol_shift_abs ignored on intrinsic_only rows".into());
    }
    Ok(StressScenarioResult {
        name: scenario.name.clone(),
        pnl: pnl.to_string(),
        equity_after: (base_equity + pnl).to_string(),
        model_notes: notes,
    })
}

/// Scenario PnL for one option row plus its model note and whether the intrinsic fallback
/// was used; `None` when the underlying has no mark to shift.
#[allow(clippy::too_many_arguments)]
fn option_row_pnl(
    state: &GlobalState,
    analytics: &AnalyticsConfig,
    inputs: Option<&ResolvedInputs>,
    base_value: Option<&Result<f64, String>>,
    ts: Option<OffsetDateTime>,
    meta: &InstrumentMeta,
    position: Decimal,
    factor: Decimal,
    vol_shift: f64,
) -> Option<(Decimal, String, bool)> {
    let underlying = meta.option_underlying.as_ref()?;
    let underlying_mid = state.mid_or_last(underlying)?;
    let contracts = position * class_multiplier(meta);
    if let (Some(inputs), Some(ts)) = (inputs, ts) {
        // The model path is only reachable when the base map was built (same inputs/ts
        // gate) and this row was positioned (the caller skips zero positions), so its
        // hoisted base valuation is always present.
        let base_value = base_value.expect("base valuation precomputed for positioned option row");
        match model_pnl_per_unit(
            state, analytics, inputs, ts, meta, base_value, factor, vol_shift,
        ) {
            Ok((per_unit, model)) => return Some((per_unit * contracts, model, false)),
            Err(reason) => {
                return intrinsic_pnl(meta, underlying_mid, factor, contracts)
                    .map(|amount| (amount, format!("intrinsic_only ({reason})"), true))
            }
        }
    }
    intrinsic_pnl(meta, underlying_mid, factor, contracts)
        .map(|amount| (amount, "intrinsic_only".to_owned(), true))
}

/// Model-path per-unit value change: shifted spot (and shifted vol) minus the hoisted
/// scenario-invariant base, both under the same named P4 model.
#[allow(clippy::too_many_arguments)]
fn model_pnl_per_unit(
    state: &GlobalState,
    analytics: &AnalyticsConfig,
    inputs: &ResolvedInputs,
    ts: OffsetDateTime,
    meta: &InstrumentMeta,
    base_value: &Result<f64, String>,
    factor: Decimal,
    vol_shift: f64,
) -> Result<(Decimal, String), String> {
    // Base failure first (the pre-hoist evaluation order), so the per-scenario fallback
    // reason is byte-identical to computing the base inline.
    let base_price = *base_value.as_ref().map_err(Clone::clone)?;
    let spot_mult = factor
        .to_f64()
        .filter(|mult| mult.is_finite() && *mult >= 0.0)
        .ok_or_else(|| "non-finite spot shift".to_owned())?;
    let shifted =
        value_option_row_shifted(state, meta, analytics, inputs, ts, spot_mult, vol_shift)?;
    let per_unit = Decimal::from_f64(shifted.value.price - base_price)
        .ok_or_else(|| "non-finite model value".to_owned())?;
    Ok((per_unit, shifted.model))
}

/// Intrinsic-path PnL: `intrinsic(shifted spot) - intrinsic(spot)`, per contract block.
fn intrinsic_pnl(
    meta: &InstrumentMeta,
    underlying_mid: Decimal,
    factor: Decimal,
    contracts: Decimal,
) -> Option<Decimal> {
    let kind = meta.option_kind?;
    let strike = meta.option_strike?;
    let before = option_intrinsic_value(kind, underlying_mid, strike);
    let after = option_intrinsic_value(kind, underlying_mid * factor, strike);
    Some((after - before) * contracts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{OpenOrder, OrderId, OrderStatus, OrderType, Side, TimeInForce};
    use crate::instrument::{
        InstrumentRegistry, OptionContractMeta, OptionExerciseStyle, OptionKind, OptionSettlement,
    };
    use std::collections::HashMap;
    use time::macros::datetime;
    use time::OffsetDateTime;

    const NOW: OffsetDateTime = datetime!(2026-06-01 15:00:00 UTC);
    const EXPIRY: OffsetDateTime = datetime!(2026-09-18 20:00:00 UTC);

    fn iid(symbol: &str) -> InstrumentId {
        InstrumentId::new("test", symbol)
    }

    fn dec(value: i64) -> Decimal {
        Decimal::from(value)
    }

    // ------------------------------------------------------------------------------
    // Oracle: the pre-fusion three-pass implementation (exposure pass, working-order
    // pass, margin pass), kept verbatim as the executable contract the fused
    // single-walk sample must reproduce bit-for-bit — values, scales, and the first
    // fail-closed error alike.
    // ------------------------------------------------------------------------------

    fn oracle_exposures(
        state: &GlobalState,
        currency: &Asset,
        fx: &FxTable,
    ) -> crate::Result<PositionExposures> {
        let mut out = PositionExposures::default();
        for (ix, _, meta) in state.registry.iter() {
            let position = state.positions[ix.0];
            if position.is_zero() {
                continue;
            }
            let Some(mid) = state.mid_or_last_ix(ix.0) else {
                continue;
            };
            let exposure = convert_in(
                state,
                fx,
                position * mid * class_multiplier(meta),
                &meta.quote,
                currency,
            )?;
            out.gross += exposure.abs();
            out.net += exposure;
            out.max_abs_row = out.max_abs_row.max(exposure.abs());
        }
        Ok(out)
    }

    fn oracle_working(
        state: &GlobalState,
        currency: &Asset,
        fx: &FxTable,
    ) -> crate::Result<Decimal> {
        let mut total = Decimal::ZERO;
        for order in state.open_orders.values() {
            let Some(meta) = state.registry.meta_by_id(&order.instrument) else {
                continue;
            };
            let Some(price) = order.price.or_else(|| state.mid_or_last(&order.instrument)) else {
                continue;
            };
            let notional = (order.remaining_qty * price * class_multiplier(meta)).abs();
            total += convert_in(state, fx, notional, &meta.quote, currency)?;
        }
        Ok(total)
    }

    #[allow(clippy::type_complexity)]
    fn oracle_margins(
        state: &GlobalState,
        currency: &Asset,
        fx: &FxTable,
        short_option_margin: Option<&ShortOptionMarginModel>,
    ) -> crate::Result<(Decimal, Decimal, Decimal)> {
        let mut initial = Decimal::ZERO;
        let mut maintenance = Decimal::ZERO;
        let mut restricted = Decimal::ZERO;
        let convert = |amount, quote| convert_in(state, fx, amount, quote, currency);
        for (ix, _, meta) in state.registry.iter() {
            let position = state.positions[ix.0];
            if matches!(meta.asset_class, AssetClass::Future | AssetClass::Perpetual)
                && !position.is_zero()
            {
                if let Some(mid) = state.mid_or_last_ix(ix.0) {
                    initial += convert(margin_required(meta, mid, position), &meta.quote)?;
                    maintenance += convert(
                        maintenance_margin_required(meta, mid, position),
                        &meta.quote,
                    )?;
                }
            }
            if state.short.is_active() {
                let borrowed = state.short.borrowed_qty(ix.0);
                if !borrowed.is_zero() {
                    if let Some(mid) = state.mid_or_last_ix(ix.0) {
                        initial +=
                            convert(state.short.initial_pct() * borrowed * mid, &meta.quote)?;
                        maintenance +=
                            convert(state.short.maintenance_pct() * borrowed * mid, &meta.quote)?;
                    }
                }
                restricted += convert(state.short.restricted_proceeds(ix.0), &meta.quote)?;
            }
        }
        if let Some(model) = short_option_margin {
            let collateral = compute_option_collateral(state, model, None);
            for facts in &state.option_topology().rows {
                if let Some(Some(margin)) = collateral.margin_by_row.get(&facts.ix) {
                    let converted = convert(*margin, &facts.quote)?;
                    initial += converted;
                    maintenance += converted;
                }
            }
            for (asset, amount) in &collateral.reserved_cash {
                restricted += convert(*amount, asset)?;
            }
        }
        Ok((initial, maintenance, restricted))
    }

    /// Assert the fused sample reproduces the three-pass oracle exactly: every number
    /// compared as its serialized string (`Decimal` equality ignores scale; report strings
    /// do not), and a failing state must name the identical first pair.
    fn assert_matches_oracle(
        state: &GlobalState,
        currency: &Asset,
        fx: &FxTable,
        short_option_margin: Option<ShortOptionMarginModel>,
        label: &str,
    ) {
        let tracker = ExposureTracker::new(currency.clone(), fx.clone(), short_option_margin);
        let fused = tracker.sample(state);
        let oracle = oracle_exposures(state, currency, fx).and_then(|exposures| {
            let working = oracle_working(state, currency, fx)?;
            let margins = oracle_margins(state, currency, fx, short_option_margin.as_ref())?;
            Ok((exposures, working, margins))
        });
        match (fused, oracle) {
            (Ok((fe, fw, (fi, fm, fr))), Ok((oe, ow, (oi, om, or_)))) => {
                assert_eq!(fe.gross.to_string(), oe.gross.to_string(), "{label}: gross");
                assert_eq!(fe.net.to_string(), oe.net.to_string(), "{label}: net");
                assert_eq!(
                    fe.max_abs_row.to_string(),
                    oe.max_abs_row.to_string(),
                    "{label}: max_abs_row"
                );
                assert_eq!(fw.to_string(), ow.to_string(), "{label}: working");
                assert_eq!(fi.to_string(), oi.to_string(), "{label}: initial");
                assert_eq!(fm.to_string(), om.to_string(), "{label}: maintenance");
                assert_eq!(fr.to_string(), or_.to_string(), "{label}: restricted");
            }
            (Err(fused), Err(oracle)) => {
                assert_eq!(
                    fused.to_string(),
                    oracle.to_string(),
                    "{label}: first fail-closed error must be identical"
                );
            }
            (fused, oracle) => panic!(
                "{label}: fused and oracle disagree on success: fused {:?} vs oracle {:?}",
                fused.map(|_| ()),
                oracle.map(|_| ())
            ),
        }
    }

    // ------------------------------------------------------------------------------
    // Deterministic generator (no rand dependency): splitmix64.
    // ------------------------------------------------------------------------------

    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(
                seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .wrapping_add(0xD1B5_4A32_D192_ED03),
            )
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }

        fn chance(&mut self, num: u64, den: u64) -> bool {
            self.below(den) < num
        }

        fn int_range(&mut self, lo: i64, hi: i64) -> i64 {
            lo + self.below((hi - lo + 1) as u64) as i64
        }

        /// Integer-or-fractional decimal in `[lo, hi]` (two decimal places when
        /// fractional).
        fn dec_range(&mut self, lo: i64, hi: i64) -> Decimal {
            if self.chance(1, 3) {
                Decimal::new(self.int_range(lo * 100, hi * 100), 2)
            } else {
                Decimal::from(self.int_range(lo, hi))
            }
        }
    }

    fn option_meta(rng: &mut Lcg, symbol: &str, strike: i64) -> InstrumentMeta {
        InstrumentMeta::option_meta(
            symbol,
            "USD",
            OptionContractMeta {
                contract_multiplier: if rng.chance(1, 2) { dec(100) } else { dec(1) },
                tick_size: Decimal::new(1, 2),
                margin_initial_rate: None,
                expiry: "2026-09-18".into(),
                expiry_ts: EXPIRY,
                exercise_style: OptionExerciseStyle::European,
                settlement: OptionSettlement::Cash,
                deliverable_qty: None,
                premium_currency: Asset::new("USD"),
                auto_exercise_threshold: Decimal::new(1, 2),
                kind: if rng.chance(1, 2) {
                    OptionKind::Call
                } else {
                    OptionKind::Put
                },
                strike: dec(strike),
                underlying: iid("SPY"),
                effective_ts: OffsetDateTime::UNIX_EPOCH,
                provenance: "test".into(),
            },
        )
    }

    fn resting_limit(
        order: u64,
        instrument: InstrumentId,
        qty: Decimal,
        price: Option<Decimal>,
    ) -> OpenOrder {
        OpenOrder {
            id: OrderId::from_venue_u64(order),
            instrument,
            side: if order % 2 == 0 {
                Side::Buy
            } else {
                Side::Sell
            },
            order_type: OrderType::Limit,
            price,
            stop_price: None,
            remaining_qty: qty,
            original_qty: qty,
            status: OrderStatus::Open,
            client_order_id: None,
            oco_group: None,
            strategy_id: None,
            time_in_force: TimeInForce::Gtc,
            reduce_only: false,
            replaces: None,
            placed_at: OffsetDateTime::UNIX_EPOCH,
            leg_group: None,
        }
    }

    /// Randomized instrument universe: three quote currencies whose FX rows are only
    /// SOMETIMES registered (exercising the fail-closed path), equities, perps, and
    /// options on SPY.
    fn random_instruments(rng: &mut Lcg) -> (HashMap<InstrumentId, InstrumentMeta>, Vec<String>) {
        let mut instruments = HashMap::from([(iid("SPY"), InstrumentMeta::spot("SPY", "USD"))]);
        let quotes = ["USD", "EUR", "GBP"];
        for pair in [("EUR", "EURUSD"), ("GBP", "GBPUSD")] {
            if rng.chance(3, 4) {
                let mut meta = InstrumentMeta::spot(pair.0, "USD");
                meta.asset_class = AssetClass::Forex;
                instruments.insert(iid(pair.1), meta);
            }
        }
        let mut equities = Vec::new();
        for index in 0..6u64 {
            let symbol = format!("EQ{index}");
            let mut meta = InstrumentMeta::spot(symbol.as_str(), quotes[(index % 3) as usize]);
            meta.asset_class = AssetClass::Equity;
            instruments.insert(iid(&symbol), meta);
            equities.push(symbol);
        }
        for index in 0..3u64 {
            let symbol = format!("PERP{index}");
            let mut meta = InstrumentMeta::perpetual(
                symbol.as_str(),
                quotes[(index % 3) as usize],
                Some(if rng.chance(1, 2) { dec(2) } else { dec(1) }),
                Some(Decimal::new(1, 1)),
            );
            meta.margin_maintenance_rate = Some(Decimal::new(5, 2));
            instruments.insert(iid(&symbol), meta);
        }
        for index in 0..4i64 {
            let symbol = format!("OPT{index}");
            let meta = option_meta(rng, &symbol, 80 + 10 * index);
            instruments.insert(iid(&symbol), meta);
        }
        (instruments, equities)
    }

    /// Randomized book: marks (some rows unmarked), positions, perp entry prices, and
    /// borrows opened through the active ledger for shorted equities.
    fn populate_random_book(rng: &mut Lcg, state: &mut GlobalState) {
        let ids: Vec<(usize, InstrumentId)> = state
            .registry
            .iter()
            .map(|(ix, id, _)| (ix.0, id.clone()))
            .collect();
        for (ix, id) in &ids {
            if rng.chance(4, 5) {
                let mid = rng.dec_range(1, 300);
                state.l1[*ix] = Some((NOW, mid, mid));
            }
            let meta = state.registry.meta(crate::instrument::InstrumentIndex(*ix));
            let class = meta.map(|meta| meta.asset_class);
            if !rng.chance(2, 3) {
                continue;
            }
            let qty = dec(rng.int_range(-5, 5));
            state.positions[*ix] = qty;
            if matches!(class, Some(AssetClass::Future | AssetClass::Perpetual)) {
                state.average_entry_price[*ix] = rng.chance(3, 4).then(|| rng.dec_range(50, 200));
            }
            if state.short.is_active()
                && matches!(class, Some(AssetClass::Equity))
                && qty < Decimal::ZERO
            {
                state.short.apply_fill_delta(
                    NOW,
                    id,
                    *ix,
                    Decimal::ZERO,
                    qty,
                    rng.dec_range(10, 200),
                );
            }
        }
    }

    /// One randomized mixed-book state plus working orders (some unpriceable, one
    /// unregistered), its FX table, an optional short-option margin model, and the
    /// tracker currency (mostly USD, sometimes EUR).
    fn random_state(seed: u64) -> (GlobalState, FxTable, Option<ShortOptionMarginModel>, Asset) {
        let mut rng = Lcg::new(seed);
        let (instruments, equities) = random_instruments(&mut rng);
        let balances = HashMap::from([(Asset::new("USD"), dec(1_000_000))]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, balances);
        state.last_event_ts = Some(NOW);
        if rng.chance(1, 2) {
            state
                .short
                .activate("reg_t_simple", Decimal::new(5, 1), Decimal::new(3, 1));
        }
        populate_random_book(&mut rng, &mut state);
        for order in 0..rng.below(6) {
            let instrument = if rng.chance(1, 8) {
                iid("GHOST")
            } else {
                iid(&equities[(order % equities.len() as u64) as usize])
            };
            let price = rng.chance(2, 3).then(|| rng.dec_range(10, 200));
            state.open_orders.apply_order_update(resting_limit(
                order + 1,
                instrument,
                dec(rng.int_range(1, 5)),
                price,
            ));
        }
        let fx = FxTable::from_registry(&state.registry).unwrap();
        let model = rng.chance(1, 2).then(ShortOptionMarginModel::default);
        let currency = if rng.chance(1, 4) {
            Asset::new("EUR")
        } else {
            Asset::new("USD")
        };
        (state, fx, model, currency)
    }

    /// Fused single-walk sampling reproduces the sequential three-pass oracle across
    /// randomized mixed states — same numbers (down to serialized scale) and the same
    /// first fail-closed error when FX bindings are missing.
    #[test]
    fn fused_sample_matches_three_pass_oracle_randomized() {
        let mut errors = 0usize;
        for seed in 0..50u64 {
            let (state, fx, model, currency) = random_state(seed);
            if oracle_exposures(&state, &currency, &fx).is_err() {
                errors += 1;
            }
            assert_matches_oracle(&state, &currency, &fx, model, &format!("seed {seed}"));
        }
        assert!(
            errors > 0,
            "expected some seeds to exercise the fail-closed path"
        );
    }

    /// The pre-trade gate's shared exposure functions and the fused tracker sample agree
    /// number-for-number on a mixed-currency book (documented gate/report identity).
    #[test]
    fn gate_functions_agree_with_fused_sample() {
        for seed in [3u64, 7, 11, 19] {
            let (state, fx, model, currency) = random_state(seed);
            let tracker = ExposureTracker::new(currency.clone(), fx.clone(), model);
            let (Ok((fused, fused_working, _)), Ok(shared), Ok(shared_working)) = (
                tracker.sample(&state),
                position_exposures_in(&state, &currency, &fx),
                working_order_exposure_in(&state, &currency, &fx),
            ) else {
                continue;
            };
            assert_eq!(fused.gross.to_string(), shared.gross.to_string());
            assert_eq!(fused.net.to_string(), shared.net.to_string());
            assert_eq!(
                fused.max_abs_row.to_string(),
                shared.max_abs_row.to_string()
            );
            assert_eq!(fused_working.to_string(), shared_working.to_string());
        }
    }

    // ------------------------------------------------------------------------------
    // Stress base-hoist oracle: the pre-hoist implementation (base revalued inside
    // EVERY scenario), kept verbatim as the executable contract the hoisted path must
    // reproduce byte-for-byte — pnl strings, model notes, and skips alike.
    // ------------------------------------------------------------------------------

    fn oracle_model_pnl_per_unit(
        state: &GlobalState,
        analytics: &AnalyticsConfig,
        inputs: &ResolvedInputs,
        ts: OffsetDateTime,
        meta: &InstrumentMeta,
        factor: Decimal,
        vol_shift: f64,
    ) -> Result<(Decimal, String), String> {
        let base = value_option_row_shifted(state, meta, analytics, inputs, ts, 1.0, 0.0)?;
        let spot_mult = factor
            .to_f64()
            .filter(|mult| mult.is_finite() && *mult >= 0.0)
            .ok_or_else(|| "non-finite spot shift".to_owned())?;
        let shifted =
            value_option_row_shifted(state, meta, analytics, inputs, ts, spot_mult, vol_shift)?;
        let per_unit = Decimal::from_f64(shifted.value.price - base.value.price)
            .ok_or_else(|| "non-finite model value".to_owned())?;
        Ok((per_unit, shifted.model))
    }

    #[allow(clippy::too_many_arguments)]
    fn oracle_option_row_pnl(
        state: &GlobalState,
        analytics: &AnalyticsConfig,
        inputs: Option<&ResolvedInputs>,
        ts: Option<OffsetDateTime>,
        meta: &InstrumentMeta,
        position: Decimal,
        factor: Decimal,
        vol_shift: f64,
    ) -> Option<(Decimal, String, bool)> {
        let underlying = meta.option_underlying.as_ref()?;
        let underlying_mid = state.mid_or_last(underlying)?;
        let contracts = position * class_multiplier(meta);
        if let (Some(inputs), Some(ts)) = (inputs, ts) {
            match oracle_model_pnl_per_unit(state, analytics, inputs, ts, meta, factor, vol_shift) {
                Ok((per_unit, model)) => return Some((per_unit * contracts, model, false)),
                Err(reason) => {
                    return intrinsic_pnl(meta, underlying_mid, factor, contracts)
                        .map(|amount| (amount, format!("intrinsic_only ({reason})"), true))
                }
            }
        }
        intrinsic_pnl(meta, underlying_mid, factor, contracts)
            .map(|amount| (amount, "intrinsic_only".to_owned(), true))
    }

    #[allow(clippy::too_many_arguments)]
    fn oracle_run_scenario(
        state: &GlobalState,
        scenario: &StressScenario,
        analytics: &AnalyticsConfig,
        inputs: Option<&ResolvedInputs>,
        ts: Option<OffsetDateTime>,
        currency: &Asset,
        fx: &FxTable,
        base_equity: Decimal,
    ) -> crate::Result<StressScenarioResult> {
        let factor = Decimal::ONE + scenario.spot_shift_pct / Decimal::from(100u64);
        let vol_shift = scenario.vol_shift_abs.unwrap_or(0.0);
        let mut pnl = Decimal::ZERO;
        let mut notes: Vec<String> = Vec::new();
        let mut intrinsic_used = false;
        for (ix, id, meta) in state.registry.iter() {
            let position = state.positions[ix.0];
            if position.is_zero() {
                continue;
            }
            let row_pnl = if meta.asset_class == AssetClass::Option {
                match oracle_option_row_pnl(
                    state, analytics, inputs, ts, meta, position, factor, vol_shift,
                ) {
                    Some((amount, note, intrinsic)) => {
                        intrinsic_used |= intrinsic;
                        notes.push(format!("{id}: {note}"));
                        amount
                    }
                    None => {
                        notes.push(format!("{id}: no_mark_skipped"));
                        continue;
                    }
                }
            } else {
                let Some(mid) = state.mid_or_last_ix(ix.0) else {
                    notes.push(format!("{id}: no_mark_skipped"));
                    continue;
                };
                position * mid * (factor - Decimal::ONE) * class_multiplier(meta)
            };
            pnl += convert_in(state, fx, row_pnl, &meta.quote, currency)?;
        }
        if scenario.vol_shift_abs.is_some() && intrinsic_used {
            notes.push("vol_shift_abs ignored on intrinsic_only rows".into());
        }
        Ok(StressScenarioResult {
            name: scenario.name.clone(),
            pnl: pnl.to_string(),
            equity_after: (base_equity + pnl).to_string(),
            model_notes: notes,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn oracle_stress(
        state: &GlobalState,
        scenarios: &[StressScenario],
        analytics: &AnalyticsConfig,
        ts: Option<OffsetDateTime>,
        currency: &Asset,
        fx: &FxTable,
        base_equity: Decimal,
    ) -> crate::Result<Vec<StressScenarioResult>> {
        let inputs = match (analytics.enabled, ts) {
            (true, Some(ts)) => analytics.resolve_at(ts).ok(),
            _ => None,
        };
        scenarios
            .iter()
            .map(|scenario| {
                oracle_run_scenario(
                    state,
                    scenario,
                    analytics,
                    inputs.as_ref(),
                    ts,
                    currency,
                    fx,
                    base_equity,
                )
            })
            .collect()
    }

    /// SPY-underlying cash option contract for the stress fixture.
    fn stress_contract(
        kind: OptionKind,
        style: OptionExerciseStyle,
        strike: i64,
        expiry_ts: OffsetDateTime,
    ) -> OptionContractMeta {
        OptionContractMeta {
            contract_multiplier: dec(100),
            tick_size: Decimal::new(1, 2),
            margin_initial_rate: None,
            expiry: "2026-09-18".into(),
            expiry_ts,
            exercise_style: style,
            settlement: OptionSettlement::Cash,
            deliverable_qty: None,
            premium_currency: Asset::new("USD"),
            auto_exercise_threshold: Decimal::new(1, 2),
            kind,
            strike: dec(strike),
            underlying: iid("SPY"),
            effective_ts: OffsetDateTime::UNIX_EPOCH,
            provenance: "test".into(),
        }
    }

    /// Enabled analytics with constant sourced inputs for the stress fixture.
    fn stress_analytics() -> AnalyticsConfig {
        let constant = |field: &str, value: f64| {
            Some(crate::analytics::InputSource::constant(field, value, "manual:test").unwrap())
        };
        AnalyticsConfig {
            enabled: true,
            rate: constant("analytics.rate", 0.03),
            div_yield: constant("analytics.div_yield", 0.01),
            vol: constant("analytics.vol", 0.25),
            ..AnalyticsConfig::default()
        }
    }

    /// Mixed stress fixture: SPY-marked BSM European call (long), CRR American put
    /// (short), a base-failure row (already expired at NOW), and a row whose underlying
    /// has no mark.
    fn stress_fixture() -> (GlobalState, AnalyticsConfig, FxTable) {
        use OptionExerciseStyle::{American, European};
        use OptionKind::{Call, Put};
        let mut nomark = stress_contract(Call, European, 50, EXPIRY);
        nomark.underlying = iid("GHOST");
        let option = |symbol, contract| InstrumentMeta::option_meta(symbol, "USD", contract);
        let expired = datetime!(2026-05-01 20:00:00 UTC);
        let instruments = HashMap::from([
            (iid("SPY"), InstrumentMeta::spot("SPY", "USD")),
            (
                iid("CALLE"),
                option("CALLE", stress_contract(Call, European, 100, EXPIRY)),
            ),
            (
                iid("PUTA"),
                option("PUTA", stress_contract(Put, American, 110, EXPIRY)),
            ),
            (
                iid("EXPC"),
                option("EXPC", stress_contract(Call, European, 90, expired)),
            ),
            (iid("NOMARK"), option("NOMARK", nomark)),
        ]);
        let balances = HashMap::from([(Asset::new("USD"), dec(100_000))]);
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        let spy = state.registry.index_of(&iid("SPY")).unwrap().0;
        state.l1[spy] = Some((NOW, dec(100), dec(100)));
        for (symbol, qty) in [("CALLE", 2), ("PUTA", -1), ("EXPC", 1), ("NOMARK", 3)] {
            let ix = state.registry.index_of(&iid(symbol)).unwrap().0;
            state.positions[ix] = dec(qty);
        }
        let fx = FxTable::from_registry(&state.registry).unwrap();
        (state, stress_analytics(), fx)
    }

    fn stress_fixture_scenarios() -> Vec<StressScenario> {
        vec![
            StressScenario {
                name: "down20".into(),
                spot_shift_pct: dec(-20),
                vol_shift_abs: Some(0.10),
            },
            StressScenario {
                name: "up10".into(),
                spot_shift_pct: dec(10),
                vol_shift_abs: None,
            },
            StressScenario {
                name: "flat".into(),
                spot_shift_pct: Decimal::ZERO,
                vol_shift_abs: None,
            },
        ]
    }

    /// The hoisted-base stress path reproduces the pre-hoist per-scenario oracle exactly
    /// on a multi-scenario multi-option book, and stays byte-identical across runs.
    #[test]
    fn stress_hoisted_bases_match_per_scenario_oracle() {
        let (state, analytics, fx) = stress_fixture();
        let scenarios = stress_fixture_scenarios();
        let usd = Asset::new("USD");
        let equity = dec(100_000);
        let hoisted =
            stress_scenarios(&state, &scenarios, &analytics, Some(NOW), &usd, &fx, equity).unwrap();
        let oracle =
            oracle_stress(&state, &scenarios, &analytics, Some(NOW), &usd, &fx, equity).unwrap();
        assert_eq!(
            serde_json::to_string(&hoisted).unwrap(),
            serde_json::to_string(&oracle).unwrap(),
            "hoisted bases must reproduce the per-scenario computation exactly"
        );
        // The model path genuinely ran: BSM on the European row, CRR on the American row.
        assert!(
            hoisted[0]
                .model_notes
                .iter()
                .any(|note| note == "test:CALLE: black_scholes_merton"),
            "{:?}",
            hoisted[0].model_notes
        );
        assert!(
            hoisted[0]
                .model_notes
                .iter()
                .any(|note| note.starts_with("test:PUTA: crr_binomial")),
            "{:?}",
            hoisted[0].model_notes
        );
        let rerun =
            stress_scenarios(&state, &scenarios, &analytics, Some(NOW), &usd, &fx, equity).unwrap();
        assert_eq!(
            serde_json::to_string(&hoisted).unwrap(),
            serde_json::to_string(&rerun).unwrap(),
            "stress output must be byte-identical across runs"
        );
    }

    /// A row whose (hoisted) base valuation fails still records the identical
    /// `intrinsic_only (reason)` note in EVERY scenario, and rows without an underlying
    /// mark keep their per-scenario `no_mark_skipped` note.
    #[test]
    fn stress_base_failure_note_recorded_per_scenario() {
        let (state, analytics, fx) = stress_fixture();
        let scenarios = stress_fixture_scenarios();
        let usd = Asset::new("USD");
        let results = stress_scenarios(
            &state,
            &scenarios,
            &analytics,
            Some(NOW),
            &usd,
            &fx,
            dec(100_000),
        )
        .unwrap();
        assert_eq!(results.len(), scenarios.len());
        let expc_note_of = |result: &StressScenarioResult| {
            result
                .model_notes
                .iter()
                .find(|note| note.starts_with("test:EXPC: "))
                .cloned()
                .unwrap_or_else(|| panic!("missing EXPC note in {:?}", result.model_notes))
        };
        let first_note = expc_note_of(&results[0]);
        assert!(
            first_note.starts_with("test:EXPC: intrinsic_only (expired at evaluation ts"),
            "{first_note}"
        );
        for result in &results {
            assert_eq!(
                expc_note_of(result),
                first_note,
                "base-failure note must be identical in every scenario"
            );
            assert!(
                result
                    .model_notes
                    .iter()
                    .any(|note| note == "test:NOMARK: no_mark_skipped"),
                "{:?}",
                result.model_notes
            );
        }
        // Scenarios with a configured vol shift also call out the intrinsic-only rows.
        assert!(
            results[0]
                .model_notes
                .iter()
                .any(|note| note == "vol_shift_abs ignored on intrinsic_only rows"),
            "{:?}",
            results[0].model_notes
        );
    }
}
