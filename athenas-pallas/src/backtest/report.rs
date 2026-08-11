//! Backtest run report types and serialization.
#![allow(missing_docs)]

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use rust_decimal::Decimal;
use serde::Serialize;

use super::capsule::ReproducibilityCapsule;
use super::config::{BacktestConfig, DataFormat};
use super::corp_actions::CorpActionSettlement;
use super::source_loader::{data_format_name, resolve_format};
use crate::events::{ClientOrderId, EquityPoint, OrderId, OrderType, Side, StrategyId};
use crate::events::{FillRecord, OrderIntent, RejectionRecord};
use crate::instrument::{InstrumentId, RollLedger};
use crate::metrics::{
    cost_attribution, per_strategy_pnl, research_metrics, side_attribution,
    summarize_with_fills_and_rf, CostAttribution, ExposureMetrics, GreeksExposure,
    OptionAnalyticsFailure, OptionAnalyticsRow, PerformanceSummary, ResearchMetrics,
    RollingMetrics, SideAttribution, StrategyPnlRow, StressScenarioResult,
};
use crate::state::options::RecognizedStructure;
use crate::state::{BorrowEvent, CashFlowRecord, GlobalState, LiquidationRecord};

/// Effective run settings serialized with every report.
#[derive(Clone, Debug, Default, Serialize)]
pub struct BacktestParameters {
    pub fee_bps: String,
    pub slippage_bps: String,
    pub half_spread_bps: String,
    pub buy_and_hold_qty: Option<String>,
    pub periods_per_year: f64,
    pub bar_interval: Option<String>,
    pub session_filter: Option<String>,
    pub risk_free_annual: f64,
    pub max_position_abs: Option<String>,
    pub max_daily_loss_quote: Option<String>,
    pub margin_initial_rate: Option<String>,
    pub record_equity_curve: bool,
    pub strategy_path: Option<String>,
    pub strategy_parameters: std::collections::HashMap<String, serde_json::Value>,
    pub initial_balances: std::collections::BTreeMap<String, String>,
    /// Named fee schedule applied to fills.
    pub fee_schedule: String,
    /// Maker fee bps when using maker/taker schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_fee_bps: Option<String>,
    /// Taker fee bps when using maker/taker schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_fee_bps: Option<String>,
    /// Max bar participation fraction when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bar_participation: Option<String>,
    /// Market-order participation-remainder policy, recorded when a participation cap is
    /// active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participation_remainder: Option<String>,
    /// Bars of additional intent latency, recorded when non-zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_bars: Option<u32>,
    /// Intent release model, recorded alongside a non-zero latency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_model: Option<String>,
    /// OCO sibling-cancel trigger, recorded when non-default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oco_trigger: Option<String>,
    /// Day-order expiry model, recorded when non-default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_expiry: Option<String>,
    /// Short-selling margin model name, recorded when the policy is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_margin_model: Option<String>,
    /// Short-selling initial margin fraction, recorded when the policy is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_initial_pct: Option<String>,
    /// Short-selling maintenance margin fraction, recorded when the policy is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_maintenance_pct: Option<String>,
    /// General-collateral borrow rate (bps), recorded when the fallback is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling_general_collateral_rate_bps: Option<String>,
    /// Economics mode, recorded when non-default (`strict`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub economics: Option<String>,
    /// Named economic models observed during the run (`key -> model`), e.g.
    /// `perp_funding -> constant_1bp_8h`. Emitted only when non-empty.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub economic_models: std::collections::BTreeMap<String, String>,
    /// Projected gross-exposure cap, recorded when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_gross_exposure: Option<String>,
}

impl BacktestParameters {
    /// Effective run settings serialized with every report, resolved from `cfg`.
    pub(crate) fn from_config(cfg: &BacktestConfig) -> Self {
        Self {
            fee_bps: cfg.fee_bps.to_string(),
            slippage_bps: cfg.slippage_bps.to_string(),
            half_spread_bps: cfg.half_spread_bps.to_string(),
            buy_and_hold_qty: cfg.buy_and_hold_qty.map(|value| value.to_string()),
            periods_per_year: cfg.periods_per_year,
            bar_interval: cfg.bar_interval.clone(),
            session_filter: cfg.session_filter.clone(),
            risk_free_annual: cfg.risk_free_annual,
            max_position_abs: cfg.max_position_abs.map(|value| value.to_string()),
            max_daily_loss_quote: cfg.max_daily_loss_quote.map(|value| value.to_string()),
            margin_initial_rate: cfg.margin_initial_rate.map(|value| value.to_string()),
            record_equity_curve: cfg.record_equity_curve,
            strategy_path: cfg
                .strategy_path
                .as_ref()
                .map(|path| path.display().to_string()),
            strategy_parameters: cfg.strategy_parameters.clone(),
            initial_balances: cfg
                .opening_balances()
                .into_iter()
                .map(|(asset, amount)| (asset.to_string(), amount.to_string()))
                .collect(),
            fee_schedule: cfg.fee_schedule.clone(),
            maker_fee_bps: cfg.maker_fee_bps.map(|value| value.to_string()),
            taker_fee_bps: cfg.taker_fee_bps.map(|value| value.to_string()),
            max_bar_participation: cfg.max_bar_participation.map(|value| value.to_string()),
            // Active order-lifecycle policies are recorded only when non-default so default
            // runs keep a byte-stable report shape.
            participation_remainder: cfg
                .max_bar_participation
                .map(|_| "cancel_market_carry_resting".to_owned()),
            latency_bars: (cfg.latency_bars > 0).then_some(cfg.latency_bars),
            latency_model: (cfg.latency_bars > 0).then(|| "next_bar_open".to_owned()),
            oco_trigger: (cfg.oco_trigger != crate::execution::OcoTrigger::FullFill)
                .then(|| cfg.oco_trigger.name().to_owned()),
            day_expiry: (cfg.day_expiry != super::config::DayExpiryMode::DayUtc)
                .then(|| cfg.day_expiry.name().to_owned()),
            short_selling_margin_model: cfg
                .short_selling
                .enabled
                .then(|| cfg.short_selling.margin_model.name().to_owned()),
            short_selling_initial_pct: cfg
                .short_selling
                .enabled
                .then(|| cfg.short_selling.margin_model.initial_pct().to_string()),
            short_selling_maintenance_pct: cfg
                .short_selling
                .enabled
                .then(|| cfg.short_selling.margin_model.maintenance_pct().to_string()),
            short_selling_general_collateral_rate_bps: cfg
                .short_selling
                .enabled
                .then(|| {
                    cfg.short_selling
                        .general_collateral
                        .as_ref()
                        .map(|terms| terms.annual_rate_bps.to_string())
                })
                .flatten(),
            economics: (cfg.economics != super::config::EconomicsMode::Permissive)
                .then(|| cfg.economics.name().to_owned()),
            // Filled by the runner from the models observed during the run.
            economic_models: std::collections::BTreeMap::new(),
            max_gross_exposure: cfg.risk.max_gross_exposure.map(|value| value.to_string()),
        }
    }
}

/// One configured historical source.
#[derive(Clone, Debug, Serialize)]
pub struct DataSourceMetadata {
    pub instrument: InstrumentId,
    pub path: Option<String>,
    pub manifest_path: Option<String>,
    /// Raw or adjusted materialization policy read from the adjacent manifest.
    pub adjustment_mode: Option<String>,
    pub format: String,
}

/// Replay input metadata and observed time range.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DataMetadata {
    pub sources: Vec<DataSourceMetadata>,
    pub processed_events: u64,
    #[serde(with = "time::serde::rfc3339::option")]
    pub start: Option<time::OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub end: Option<time::OffsetDateTime>,
}

/// Final net position for one registered instrument.
#[derive(Clone, Debug, Serialize)]
pub struct FinalPosition {
    pub instrument: InstrumentId,
    pub qty: String,
}

/// Working venue order or accepted bar order awaiting the next market update.
#[derive(Clone, Debug, Serialize)]
pub struct PendingOrder {
    pub order_id: Option<OrderId>,
    pub instrument: InstrumentId,
    pub side: Side,
    pub order_type: OrderType,
    pub qty: String,
    pub price: Option<String>,
    pub stop_price: Option<String>,
    pub client_order_id: Option<ClientOrderId>,
    pub oco_group: Option<String>,
    pub strategy_id: Option<StrategyId>,
    pub state: String,
}

/// Listed-option activity for the run (present only when option rows are registered).
#[derive(Clone, Debug, Serialize)]
pub struct OptionsReport {
    /// Short-option margin model (`premium_plus_pct_underlying`), when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_margin_model: Option<String>,
    /// `a` parameter of the short-option margin model, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_margin_a: Option<String>,
    /// `b` parameter of the short-option margin model, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_margin_b: Option<String>,
    /// Named exercise-shortfall fallback policy (`cash_settle_intrinsic`).
    pub exercise_shortfall: String,
    /// Named multi-leg execution policy.
    pub multi_leg: String,
    /// At-expiry exercises of long positions.
    pub exercises: usize,
    /// At-expiry assignments of short positions.
    pub assignments: usize,
    /// Positions expired below their auto-exercise threshold.
    pub worthless_expiries: usize,
    /// American early exercises via the `exercise` intent.
    pub early_exercises: usize,
    /// Scheduled early assignments via `[[options.assignments]]`.
    pub scheduled_assignments: usize,
    /// Maintenance-breach forced covers (`short_option_liquidation` blotter rows).
    pub short_option_liquidations: usize,
    /// Auditable settlement decisions, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<crate::state::OptionEvent>,
    /// Distinct multi-leg group ids seen on fills, first-seen order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub leg_groups: Vec<String>,
}

/// Option analytics for the run (present only when `[analytics]` is enabled and option rows
/// are registered). REPORTING ONLY: these theoretical values never feed execution.
///
/// v1 evaluates ONCE at replay finish (the last accepted event instant) — the cheap
/// contract; per-sample greeks along the equity curve are a later phase.
#[derive(Clone, Debug, Serialize)]
pub struct AnalyticsReport {
    /// Instant the pass was evaluated at (the last accepted event timestamp).
    #[serde(with = "time::serde::rfc3339")]
    pub evaluated_ts: time::OffsetDateTime,
    /// Valued option rows (registry order); each row names its model and input sources.
    pub rows: Vec<OptionAnalyticsRow>,
    /// Option rows that could not be valued, with the reason — never silent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<OptionAnalyticsFailure>,
}

/// Short-selling policy activity for the run (present only when the policy is enabled).
#[derive(Clone, Debug, Serialize)]
pub struct ShortSellingReport {
    /// Named margin model (`reg_t_simple`).
    pub margin_model: String,
    /// Initial margin fraction of short market value.
    pub initial_pct: String,
    /// Maintenance margin fraction of short market value.
    pub maintenance_pct: String,
    /// Total borrow cost accrued (`act360_daily_close`), quote units.
    pub total_borrow_cost: String,
    /// Dividends paid on short positions over ex-dates (positive = paid out).
    pub dividends_paid_short: String,
    /// Lender-recall forced buy-ins executed.
    pub forced_buyins: usize,
    /// Maintenance-breach forced covers (`short_liquidation` blotter rows).
    pub liquidations: usize,
    /// Auditable borrow-ledger movements, oldest first.
    pub borrow_events: Vec<BorrowEvent>,
}

/// Portfolio risk section (present when `[risk] report = true` or stress scenarios are
/// configured). Every cash number is in `currency`; sub-blocks are skip-if-none so the
/// section keeps a stable shape.
#[derive(Clone, Debug, Serialize)]
pub struct RiskReport {
    /// Declared currency of every number in this section.
    pub currency: String,
    /// Latest exposure/margin sample (omitted when the tracker is off or never sampled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<ExposureMetrics>,
    /// Per-metric running maxima across all samples.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak: Option<ExposureMetrics>,
    /// Per-underlying greek exposure, or the exact reason it is unavailable (present only
    /// when option rows are registered).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub greeks: Option<GreeksExposure>,
    /// Covered/secured/vertical structures recognized by the collateral classification.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub defined_risk_structures: Vec<RecognizedStructure>,
    /// Finish-time stress scenario results (`[[risk.stress]]` order).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stress: Vec<StressScenarioResult>,
}

pub(crate) struct ReportDetails {
    pub parameters: BacktestParameters,
    pub data: DataMetadata,
    pub fills: Vec<FillRecord>,
    pub total_fees: String,
    pub turnover: String,
    pub risk_rejection_count: u64,
    pub execution_rejection_count: u64,
    pub rejections: Vec<RejectionRecord>,
    pub pending_orders: Vec<PendingOrder>,
    pub final_positions: Vec<FinalPosition>,
    pub first_fill_event: Option<u64>,
    pub first_fill_ts: Option<time::OffsetDateTime>,
    pub strategy_diagnostics: serde_json::Map<String, serde_json::Value>,
    pub corp_action_settlements: Vec<CorpActionSettlement>,
    pub roll_ledger: RollLedger,
    pub cash_flows: Vec<CashFlowRecord>,
    pub short_selling: Option<ShortSellingReport>,
    pub options: Option<OptionsReport>,
    pub analytics: Option<AnalyticsReport>,
    pub risk: Option<RiskReport>,
    pub liquidations: Vec<LiquidationRecord>,
}

/// JSON-serializable run output.
#[derive(Clone, Debug, Serialize)]
pub struct BacktestReport {
    /// Net PnL in quote currency.
    pub pnl: String,
    /// PnL as fraction of starting equity.
    pub pnl_pct: String,
    /// Peak-to-trough drawdown (0..1).
    pub max_drawdown: f64,
    /// Annualized Sharpe ratio.
    pub sharpe: f64,
    /// Annualized Sortino ratio.
    pub sortino: f64,
    /// Number of fills.
    pub fill_count: u64,
    /// Mark-to-market equity samples.
    pub equity_curve: Vec<EquityPoint>,
    /// Per-fill blotter when recorded.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fills: Vec<FillRecord>,
    /// Wall-clock runtime in milliseconds.
    pub wall_time_ms: u64,
    /// Fraction of position-closing fills with positive PnL.
    pub win_rate: f64,
    /// Gross profit / gross loss.
    pub profit_factor: f64,
    /// Count of fills that closed all or part of an open position.
    pub closed_trades: usize,
    /// Per-sub-strategy realized PnL when fills carry a `strategy_id` (empty otherwise).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub per_strategy: Vec<StrategyPnlRow>,
    /// Effective run settings, including arbitrary external-strategy parameters.
    pub parameters: BacktestParameters,
    /// Input source and observed replay-range metadata.
    pub data: DataMetadata,
    /// Sum of all fill fees.
    pub total_fees: String,
    /// Gross traded notional across all fills.
    pub turnover: String,
    /// Number of risk-rule rejections.
    pub risk_rejection_count: u64,
    /// Number of execution-layer rejections.
    pub execution_rejection_count: u64,
    /// Structured rejection details.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rejections: Vec<RejectionRecord>,
    /// Orders still working or awaiting a future market update at replay end.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending_orders: Vec<PendingOrder>,
    /// Final net positions for every registered instrument.
    pub final_positions: Vec<FinalPosition>,
    /// One-based accepted event index where the first fill occurred.
    pub first_fill_event: Option<u64>,
    /// Timestamp of the first fill, when any fill occurred.
    #[serde(with = "time::serde::rfc3339::option")]
    pub first_fill_ts: Option<time::OffsetDateTime>,
    /// Latest structured diagnostics reported by an external strategy.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub strategy_diagnostics: serde_json::Map<String, serde_json::Value>,
    /// Corporate-action cash/position settlements applied during the run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub corp_action_settlements: Vec<CorpActionSettlement>,
    /// Auditable dated-futures close/open roll ledger.
    #[serde(skip_serializing_if = "RollLedger::is_empty")]
    pub roll_ledger: RollLedger,
    /// Non-fill cash movements applied during the run (funding, coupons, settlements, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cash_flows: Vec<CashFlowRecord>,
    /// Short-selling policy activity (omitted when the policy is disabled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_selling: Option<ShortSellingReport>,
    /// Listed-option activity (omitted when no option rows are registered).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<OptionsReport>,
    /// Option analytics evaluated at finish (omitted unless `[analytics]` is enabled and
    /// option rows are registered; theoretical values are reporting-only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analytics: Option<AnalyticsReport>,
    /// Portfolio risk section (omitted unless `[risk] report = true` or stress scenarios
    /// are configured — default report shapes stay byte-stable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<RiskReport>,
    /// Forced liquidations across every path, oldest first (omitted when none occurred).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub liquidations: Vec<LiquidationRecord>,
    /// Peak-to-trough duration of the max drawdown in days (emitted only when
    /// `[risk] report = true`; see CHANGELOG for the report-shape rationale).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_drawdown_duration_days: Option<f64>,
    /// Trough-to-recovery duration of the max drawdown in days (`None` while unrecovered;
    /// emitted only when `[risk] report = true`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_drawdown_recovery_days: Option<f64>,
    /// Extended research metrics: CAGR, annualized vol, Calmar, historical VaR/ES — every
    /// value beside its methodology name (emitted only when `[research] metrics = true`
    /// so default report shapes stay byte-stable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub research_metrics: Option<ResearchMetrics>,
    /// Cost attribution over fill fees and the cash-flow ledger, with exact conservation
    /// identities documented on the type (same `[research]` gate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_attribution: Option<CostAttribution>,
    /// Realized PnL split long vs short per instrument per strategy (same `[research]`
    /// gate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<SideAttribution>,
    /// Per-run reproducibility capsule (config + input/report hashes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reproducibility: Option<ReproducibilityCapsule>,
}

pub(crate) fn report_from_summary(
    s: PerformanceSummary,
    wall_time_ms: u64,
    details: ReportDetails,
) -> BacktestReport {
    let per_strategy = per_strategy_pnl(&details.fills);
    let fill_count = details.fills.len() as u64;
    BacktestReport {
        pnl: s.pnl.to_string(),
        pnl_pct: s.pnl_pct.to_string(),
        max_drawdown: s.max_drawdown,
        sharpe: s.sharpe,
        sortino: s.sortino,
        fill_count,
        equity_curve: s.equity,
        fills: details.fills,
        wall_time_ms,
        win_rate: s.win_rate,
        profit_factor: s.profit_factor,
        closed_trades: s.closed_trades,
        per_strategy,
        parameters: details.parameters,
        data: details.data,
        total_fees: details.total_fees,
        turnover: details.turnover,
        risk_rejection_count: details.risk_rejection_count,
        execution_rejection_count: details.execution_rejection_count,
        rejections: details.rejections,
        pending_orders: details.pending_orders,
        final_positions: details.final_positions,
        first_fill_event: details.first_fill_event,
        first_fill_ts: details.first_fill_ts,
        strategy_diagnostics: details.strategy_diagnostics,
        corp_action_settlements: details.corp_action_settlements,
        roll_ledger: details.roll_ledger,
        cash_flows: details.cash_flows,
        short_selling: details.short_selling,
        options: details.options,
        analytics: details.analytics,
        risk: details.risk,
        liquidations: details.liquidations,
        max_drawdown_duration_days: None,
        max_drawdown_recovery_days: None,
        research_metrics: None,
        cost_attribution: None,
        attribution: None,
        reproducibility: None,
    }
}

impl BacktestReport {
    /// Write pretty JSON to disk.
    pub fn write_json(&self, path: &Path) -> crate::Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        let mut f = File::create(path)?;
        f.write_all(json.as_bytes())?;
        Ok(())
    }
}

/// Build the report from either the recorded equity curve or streamed [`RollingMetrics`].
///
/// When `record_equity_curve` is false, `equity` is empty and metrics come from the O(1)
/// streaming accumulator instead of a materialized `Vec<EquityPoint>`.
pub(crate) fn finalize_report(
    cfg: &BacktestConfig,
    equity: Vec<EquityPoint>,
    metrics: &RollingMetrics,
    periods_per_year: f64,
    mut details: ReportDetails,
    started: Instant,
) -> BacktestReport {
    details.parameters.periods_per_year = periods_per_year;
    let fills = &details.fills;
    let summary = if cfg.record_equity_curve {
        summarize_with_fills_and_rf(equity, periods_per_year, fills, cfg.risk_free_annual)
    } else {
        metrics.streaming_summary(periods_per_year, fills, cfg.risk_free_annual)
    };
    // Research sections are gated (default off) so default report shapes — and the golden
    // fixtures hashed into reproducibility capsules — stay byte-stable.
    let research = cfg.research.metrics.then(|| {
        research_metrics(
            metrics,
            &summary.returns,
            periods_per_year,
            summary.max_drawdown.max(metrics.max_drawdown()),
        )
    });
    let mut report = report_from_summary(summary, started.elapsed().as_millis() as u64, details);
    if cfg.research.metrics {
        report.research_metrics = research;
        report.cost_attribution = Some(cost_attribution(&report.fills, &report.cash_flows));
        report.attribution = Some(side_attribution(&report.fills));
    }
    if report.max_drawdown == 0.0 {
        report.max_drawdown = metrics.max_drawdown();
    }
    // Drawdown duration/recovery are gated behind the risk report so default report
    // shapes (and the golden fixtures hashed into reproducibility capsules) stay
    // byte-stable; the streaming tracker computes them either way.
    if cfg.risk.report {
        report.max_drawdown_duration_days = metrics.max_drawdown_duration_days();
        report.max_drawdown_recovery_days = metrics.max_drawdown_recovery_days();
    }
    report.reproducibility = Some(ReproducibilityCapsule::from_run(cfg, &report));
    report
}

/// Input source and observed replay-range metadata for every configured instrument.
pub(crate) fn report_data(
    cfg: &BacktestConfig,
    format: DataFormat,
    processed_events: u64,
    start: Option<time::OffsetDateTime>,
    end: Option<time::OffsetDateTime>,
) -> DataMetadata {
    let mut sources = vec![DataSourceMetadata {
        instrument: cfg.instrument.clone(),
        path: Some(cfg.data_path.display().to_string()),
        manifest_path: adjacent_manifest(&cfg.data_path),
        adjustment_mode: adjacent_adjustment_mode(&cfg.data_path),
        format: data_format_name(format).into(),
    }];
    sources.extend(cfg.extra_instruments.iter().map(|extra| {
        let configured = extra.data_format.unwrap_or(DataFormat::Auto);
        let format = extra
            .data_path
            .as_deref()
            .and_then(|path| resolve_format(path, configured).ok())
            .unwrap_or(configured);
        DataSourceMetadata {
            instrument: extra.instrument.clone(),
            path: extra
                .data_path
                .as_ref()
                .map(|path| path.display().to_string()),
            manifest_path: extra.data_path.as_deref().and_then(adjacent_manifest),
            adjustment_mode: extra
                .data_path
                .as_deref()
                .and_then(adjacent_adjustment_mode),
            format: data_format_name(format).into(),
        }
    }));
    DataMetadata {
        sources,
        processed_events,
        start,
        end,
    }
}

fn adjacent_manifest(path: &Path) -> Option<String> {
    let manifest = path.with_extension("manifest.json");
    manifest.is_file().then(|| manifest.display().to_string())
}

fn adjacent_adjustment_mode(path: &Path) -> Option<String> {
    let manifest = path.with_extension("manifest.json");
    let value: serde_json::Value =
        serde_json::from_reader(std::fs::File::open(manifest).ok()?).ok()?;
    value
        .get("adjustment_mode")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Total fees and gross traded notional across all fills.
pub(crate) fn report_costs(fills: &[FillRecord], state: &GlobalState) -> (Decimal, Decimal) {
    let total_fees = fills
        .iter()
        .filter_map(|fill| fill.fee.parse::<Decimal>().ok())
        .sum::<Decimal>();
    let turnover = fills
        .iter()
        .filter_map(|fill| {
            let price = fill.price.parse::<Decimal>().ok()?;
            let qty = fill.qty.parse::<Decimal>().ok()?;
            let multiplier = state
                .registry
                .meta_by_id(&fill.instrument)
                .and_then(|meta| meta.contract_multiplier)
                .unwrap_or(Decimal::ONE);
            Some(price.abs() * qty.abs() * multiplier)
        })
        .sum::<Decimal>();
    (total_fees, turnover)
}

/// Working venue orders plus accepted bar orders still awaiting their next market update.
pub(crate) fn report_pending_orders(
    state: &GlobalState,
    deferred: &[OrderIntent],
) -> Vec<PendingOrder> {
    let mut pending_orders: Vec<_> = state
        .open_orders
        .values()
        .map(|order| PendingOrder {
            order_id: Some(order.id.clone()),
            instrument: order.instrument.clone(),
            side: order.side,
            order_type: order.order_type,
            qty: order.remaining_qty.to_string(),
            price: order.price.map(|value| value.to_string()),
            stop_price: order.stop_price.map(|value| value.to_string()),
            client_order_id: order.client_order_id.clone(),
            oco_group: order.oco_group.clone(),
            strategy_id: order.strategy_id.clone(),
            state: "working".into(),
        })
        .collect();
    pending_orders.extend(deferred.iter().map(|intent| PendingOrder {
        order_id: None,
        instrument: intent.instrument.clone(),
        side: intent.side,
        order_type: intent.order_type,
        qty: intent.qty.to_string(),
        price: intent.price.map(|value| value.to_string()),
        stop_price: intent.stop_price.map(|value| value.to_string()),
        client_order_id: intent.client_order_id.clone(),
        oco_group: intent.oco_group.clone(),
        strategy_id: intent.strategy_id.clone(),
        state: "awaiting_next_market".into(),
    }));
    pending_orders
}

/// Final net positions for every registered instrument, in registry order.
pub(crate) fn report_final_positions(state: &GlobalState) -> Vec<FinalPosition> {
    state
        .registry
        .iter()
        .map(|(index, instrument, _)| FinalPosition {
            instrument: instrument.clone(),
            qty: state.positions[index.0].to_string(),
        })
        .collect()
}
