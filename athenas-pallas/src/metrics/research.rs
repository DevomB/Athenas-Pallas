//! Research-evaluation metrics and attribution: CAGR, annualized volatility, Calmar,
//! historical VaR/ES, cost attribution, and long/short side attribution.
//!
//! Everything here is reporting-only, emitted only when `[research] metrics = true`
//! (default false so default report shapes stay byte-stable), and every value carries the
//! name of the methodology that produced it.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::Serialize;

use super::ledger::{parsed_fill, OpenPosition};
use super::performance::RollingMetrics;
use crate::events::FillRecord;
use crate::instrument::InstrumentId;
use crate::state::{CashFlowKind, CashFlowRecord};

/// Methodology name: CAGR annualized over fractional calendar days (`365/days` exponent).
pub const CAGR_METHODOLOGY: &str = "cagr_calendar_days";

/// Methodology name: sample stdev of per-period returns times `sqrt(periods_per_year)`.
pub const ANN_VOL_METHODOLOGY: &str = "ann_vol_sqrt_t";

/// Methodology name: CAGR divided by max drawdown (`None` when the drawdown is zero).
pub const CALMAR_METHODOLOGY: &str = "calmar_cagr_over_max_dd";

/// Methodology name: empirical loss quantile of per-period returns.
pub const VAR_METHODOLOGY: &str = "historical_var";

/// Methodology name: mean loss of the tail at-or-beyond the historical VaR.
pub const ES_METHODOLOGY: &str = "historical_es";

/// Window label: tail metrics use every recorded per-period return.
pub const FULL_SAMPLE_WINDOW: &str = "full_sample";

/// Methodology name: fill fees grouped by instrument x strategy plus the cash-flow
/// ledger grouped by kind x instrument.
pub const COST_ATTRIBUTION_METHODOLOGY: &str = "fill_fees_plus_cash_flow_ledger";

/// Methodology name: average-cost realized PnL attributed to the side of the position
/// being closed (its sign before the fill).
pub const SIDE_ATTRIBUTION_METHODOLOGY: &str = "avg_cost_side_before_fill";

/// One research metric value with the methodology that produced it.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct MetricValue {
    /// The value itself.
    pub value: f64,
    /// Stable methodology name (see the module constants).
    pub methodology: &'static str,
}

/// Historical VaR and ES at one confidence level over the full return sample.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct TailRiskRow {
    /// Confidence level, e.g. `0.95`.
    pub confidence: f64,
    /// Sample window the quantile was taken over (always `full_sample` in v1).
    pub window: &'static str,
    /// Value-at-risk as a per-period loss magnitude (positive = loss).
    pub var: MetricValue,
    /// Expected shortfall: mean loss of the tail at-or-beyond the VaR return.
    pub es: MetricValue,
}

/// Extended research metrics (`[research] metrics = true` only; skip-if-none fields keep
/// the section shape stable across curve-recording modes).
#[derive(Clone, Debug, Serialize)]
pub struct ResearchMetrics {
    /// Compound annual growth rate (`cagr_calendar_days`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cagr: Option<MetricValue>,
    /// Annualized volatility (`ann_vol_sqrt_t`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ann_vol: Option<MetricValue>,
    /// Calmar ratio (`calmar_cagr_over_max_dd`; `None` when the max drawdown is zero).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calmar: Option<MetricValue>,
    /// Historical VaR/ES at 0.95 and 0.99 (empty when per-period returns are unavailable,
    /// i.e. `record_equity_curve = false` — streaming accumulators cannot honestly
    /// produce empirical quantiles).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tail_risk: Vec<TailRiskRow>,
}

/// Build the research metrics block from the streaming tracker plus (when the equity
/// curve was recorded) the materialized per-period returns.
pub fn research_metrics(
    rolling: &RollingMetrics,
    returns: &[f64],
    periods_per_year: f64,
    max_drawdown: f64,
) -> ResearchMetrics {
    let cagr = rolling.cagr();
    let calmar = match cagr {
        Some(cagr) if max_drawdown > 0.0 => Some(cagr / max_drawdown),
        _ => None,
    };
    let tail_risk = [0.95, 0.99]
        .into_iter()
        .filter_map(|confidence| {
            historical_var_es(returns, confidence).map(|(var, es)| TailRiskRow {
                confidence,
                window: FULL_SAMPLE_WINDOW,
                var: MetricValue {
                    value: var,
                    methodology: VAR_METHODOLOGY,
                },
                es: MetricValue {
                    value: es,
                    methodology: ES_METHODOLOGY,
                },
            })
        })
        .collect();
    ResearchMetrics {
        cagr: cagr.map(|value| MetricValue {
            value,
            methodology: CAGR_METHODOLOGY,
        }),
        ann_vol: rolling.ann_vol(periods_per_year).map(|value| MetricValue {
            value,
            methodology: ANN_VOL_METHODOLOGY,
        }),
        calmar: calmar.map(|value| MetricValue {
            value,
            methodology: CALMAR_METHODOLOGY,
        }),
        tail_risk,
    }
}

/// Historical `(VaR, ES)` at `confidence` over `returns` (methodology `historical_var` /
/// `historical_es`).
///
/// Deterministic empirical quantile: sort returns ascending, take the `k` worst with
/// `k = ceil((1 - confidence) * n)` clamped to at least 1. VaR is the NEGATED `k`-th
/// worst return (positive = per-period loss); ES is the negated mean of those `k` tail
/// returns (the tail at-or-beyond the VaR return). `None` when `returns` is empty.
pub fn historical_var_es(returns: &[f64], confidence: f64) -> Option<(f64, f64)> {
    if returns.is_empty() {
        return None;
    }
    let mut sorted = returns.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    // The 1e-9 guard keeps ceil deterministic when (1 - confidence) * n lands an ulp
    // above an integer (e.g. 0.05 x 40 = 2.0000000000000018 must stay k = 2).
    let k = ((((1.0 - confidence) * n as f64) - 1e-9).ceil() as usize).clamp(1, n);
    let var = -sorted[k - 1];
    let es = -(sorted[..k].iter().sum::<f64>() / k as f64);
    Some((var, es))
}

/// Fill fees attributed to one instrument x strategy bucket.
#[derive(Clone, Debug, Serialize)]
pub struct FeeAttributionRow {
    /// Filled instrument.
    pub instrument: InstrumentId,
    /// Sub-strategy label when the fill carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy_id: Option<String>,
    /// Sum of fill fees for this bucket (decimal string).
    pub fee: String,
}

/// Cash-flow ledger amounts attributed to one kind x instrument bucket.
#[derive(Clone, Debug, Serialize)]
pub struct CashFlowAttributionRow {
    /// Why the cash moved.
    pub kind: CashFlowKind,
    /// Instrument the movement was attributed to, when any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<InstrumentId>,
    /// Signed sum of amounts for this bucket (decimal string; positive = credit).
    pub amount: String,
}

/// Cost attribution over both cost substrates (`fill_fees_plus_cash_flow_ledger`).
///
/// CONSERVATION IDENTITIES (exact in `Decimal`, tested):
/// - `total_fill_fees` == the sum over `fees` rows == the sum of every
///   `FillRecord::fee` (the report's `total_fees`).
/// - `cash_flow_credits - cash_flow_debits` == the signed sum over `cash_flows` rows ==
///   the signed sum of every `CashFlowLedger` amount.
/// - `total_cost` == `total_fill_fees + cash_flow_debits - cash_flow_credits` (the run's
///   net cost: fees plus non-fill outflows minus non-fill inflows).
#[derive(Clone, Debug, Serialize)]
pub struct CostAttribution {
    /// Stable methodology name.
    pub methodology: &'static str,
    /// Fill fees by instrument x strategy (sorted; fees are on `FillRecord::fee`, never
    /// in the cash-flow ledger).
    pub fees: Vec<FeeAttributionRow>,
    /// Sum of all fill fees (== the report's `total_fees`).
    pub total_fill_fees: String,
    /// Cash-flow ledger amounts by kind x instrument (sorted).
    pub cash_flows: Vec<CashFlowAttributionRow>,
    /// Sum of positive cash-flow amounts (inflows).
    pub cash_flow_credits: String,
    /// Sum of absolute negative cash-flow amounts (outflows).
    pub cash_flow_debits: String,
    /// `total_fill_fees + cash_flow_debits - cash_flow_credits`.
    pub total_cost: String,
}

/// Aggregate fill fees and cash-flow ledger records into [`CostAttribution`].
pub fn cost_attribution(fills: &[FillRecord], cash_flows: &[CashFlowRecord]) -> CostAttribution {
    let mut fee_buckets: BTreeMap<(InstrumentId, Option<String>), Decimal> = BTreeMap::new();
    let mut total_fill_fees = Decimal::ZERO;
    for fill in fills {
        let Ok(fee) = fill.fee.parse::<Decimal>() else {
            continue;
        };
        total_fill_fees += fee;
        let key = (
            fill.instrument.clone(),
            fill.strategy_id.as_ref().map(|id| id.to_string()),
        );
        *fee_buckets.entry(key).or_default() += fee;
    }
    let mut flow_buckets: BTreeMap<(CashFlowKind, Option<InstrumentId>), Decimal> = BTreeMap::new();
    let mut credits = Decimal::ZERO;
    let mut debits = Decimal::ZERO;
    for flow in cash_flows {
        if flow.amount > Decimal::ZERO {
            credits += flow.amount;
        } else {
            debits += -flow.amount;
        }
        *flow_buckets
            .entry((flow.kind, flow.instrument.clone()))
            .or_default() += flow.amount;
    }
    CostAttribution {
        methodology: COST_ATTRIBUTION_METHODOLOGY,
        fees: fee_buckets
            .into_iter()
            .map(|((instrument, strategy_id), fee)| FeeAttributionRow {
                instrument,
                strategy_id,
                fee: fee.to_string(),
            })
            .collect(),
        total_fill_fees: total_fill_fees.to_string(),
        cash_flows: flow_buckets
            .into_iter()
            .map(|((kind, instrument), amount)| CashFlowAttributionRow {
                kind,
                instrument,
                amount: amount.to_string(),
            })
            .collect(),
        cash_flow_credits: credits.to_string(),
        cash_flow_debits: debits.to_string(),
        total_cost: (total_fill_fees + debits - credits).to_string(),
    }
}

/// Realized PnL attributed to one instrument x strategy x side bucket.
#[derive(Clone, Debug, Serialize)]
pub struct AttributionRow {
    /// Instrument the realized PnL belongs to.
    pub instrument: InstrumentId,
    /// Sub-strategy label when the closing fill carried one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy_id: Option<String>,
    /// `long` or `short`: the side of the position being closed (its sign before the
    /// closing fill).
    pub side: &'static str,
    /// Realized PnL net of allocated fees (decimal string).
    pub realized_pnl: String,
    /// Total base quantity closed into this bucket (decimal string).
    pub closed_qty: String,
}

/// Long/short realized-PnL attribution (`avg_cost_side_before_fill`).
///
/// CONSERVATION IDENTITY (exact in `Decimal`, tested): the sum of `realized_pnl` over
/// `rows` equals the total realized PnL of the same average-cost engine run per
/// (instrument, strategy) sub-book. When every instrument trades under a single strategy
/// bucket this equals the report-level trade ledger's `gross_profit - gross_loss`
/// exactly (multiple strategies interleaving one instrument keep separate cost bases, as
/// `per_strategy` already does).
#[derive(Clone, Debug, Serialize)]
pub struct SideAttribution {
    /// Stable methodology name.
    pub methodology: &'static str,
    /// Attribution rows, sorted by instrument, strategy, then side.
    pub rows: Vec<AttributionRow>,
}

/// Split realized PnL long vs short per instrument per strategy from chronological fills.
///
/// Runs the shared average-cost engine per (instrument, strategy) sub-book; each closing
/// fill's PnL attributes to the side of the position being closed — the position sign
/// BEFORE the fill — so a reversal fill books its realized portion against the old side.
pub fn side_attribution(fills: &[FillRecord]) -> SideAttribution {
    let mut positions: BTreeMap<(InstrumentId, Option<String>), OpenPosition> = BTreeMap::new();
    let mut buckets: BTreeMap<(InstrumentId, Option<String>, &'static str), (Decimal, Decimal)> =
        BTreeMap::new();
    for fill in fills {
        let Some((qty, price, fee, multiplier)) = parsed_fill(fill) else {
            continue;
        };
        let key = (
            fill.instrument.clone(),
            fill.strategy_id.as_ref().map(|id| id.to_string()),
        );
        let position = positions.entry(key.clone()).or_default();
        if let Some(close) = position.apply_detailed(fill.side, qty, price, fee, multiplier) {
            let side = if close.was_long { "long" } else { "short" };
            let bucket = buckets.entry((key.0, key.1, side)).or_default();
            bucket.0 += close.pnl;
            bucket.1 += close.close_qty;
        }
    }
    SideAttribution {
        methodology: SIDE_ATTRIBUTION_METHODOLOGY,
        rows: buckets
            .into_iter()
            .map(
                |((instrument, strategy_id, side), (realized_pnl, closed_qty))| AttributionRow {
                    instrument,
                    strategy_id,
                    side,
                    realized_pnl: realized_pnl.to_string(),
                    closed_qty: closed_qty.to_string(),
                },
            )
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn var_es_tail_indexing_is_deterministic() {
        // 40 returns: k(0.95) = ceil(2) = 2 -> VaR is the 2nd-worst; k(0.99) = ceil(0.4)
        // = 1 -> VaR is the worst.
        let mut returns = vec![0.01f64; 38];
        returns.push(-0.10);
        returns.push(-0.04);
        let (var95, es95) = historical_var_es(&returns, 0.95).unwrap();
        assert_eq!(var95, 0.04);
        assert!((es95 - 0.07).abs() < 1e-12);
        let (var99, es99) = historical_var_es(&returns, 0.99).unwrap();
        assert_eq!(var99, 0.10);
        assert_eq!(es99, 0.10);
        assert!(historical_var_es(&[], 0.95).is_none());
    }
}
