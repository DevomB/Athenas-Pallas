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
//! [`crate::state::options::compute_option_collateral`] — never a re-derivation.

use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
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
pub fn working_order_exposure_in(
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
        let exposures = position_exposures_in(state, &self.currency, &self.fx)?;
        let working = working_order_exposure_in(state, &self.currency, &self.fx)?;
        let (initial, maintenance, restricted) = self.margins(state)?;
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

    /// `(initial, maintenance, restricted)` in the tracker currency, reusing the engine's
    /// named margin models (see the module docs). Unpriceable rows contribute zero.
    fn margins(&self, state: &GlobalState) -> crate::Result<(Decimal, Decimal, Decimal)> {
        let mut initial = Decimal::ZERO;
        let mut maintenance = Decimal::ZERO;
        let mut restricted = Decimal::ZERO;
        let convert = |amount, quote| convert_in(state, &self.fx, amount, quote, &self.currency);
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
                        // reg_t_simple per row (see GlobalState::short_margin_reserved).
                        initial +=
                            convert(state.short.initial_pct() * borrowed * mid, &meta.quote)?;
                        maintenance +=
                            convert(state.short.maintenance_pct() * borrowed * mid, &meta.quote)?;
                    }
                }
                restricted += convert(state.short.restricted_proceeds(ix.0), &meta.quote)?;
            }
        }
        if let Some(model) = &self.short_option_margin {
            let collateral = compute_option_collateral(state, model, None);
            for (ix, _, meta) in state.registry.iter() {
                if let Some(Some(margin)) = collateral.margin_by_row.get(ix.0) {
                    // Short-option maintenance IS the initial requirement recomputed at
                    // current marks, which a live sample already reflects.
                    let converted = convert(*margin, &meta.quote)?;
                    initial += converted;
                    maintenance += converted;
                }
            }
            let mut reserved: Vec<(&Asset, &Decimal)> = collateral.reserved_cash.iter().collect();
            reserved.sort_by_key(|(asset, _)| *asset);
            for (asset, amount) in reserved {
                restricted += convert(*amount, asset)?;
            }
        }
        Ok((initial, maintenance, restricted))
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
/// Reuses [`compute_option_collateral`] — the same greedy registry-order pass the sell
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
    scenarios
        .iter()
        .map(|scenario| {
            run_scenario(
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

/// Revalue every positioned row under one scenario.
#[allow(clippy::too_many_arguments)]
fn run_scenario(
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
            match option_row_pnl(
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

/// Scenario PnL for one option row plus its model note and whether the intrinsic fallback
/// was used; `None` when the underlying has no mark to shift.
#[allow(clippy::too_many_arguments)]
fn option_row_pnl(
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
        match model_pnl_per_unit(state, analytics, inputs, ts, meta, factor, vol_shift) {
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

/// Model-path per-unit value change: shifted spot (and shifted vol) minus base, both under
/// the same named P4 model.
fn model_pnl_per_unit(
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
