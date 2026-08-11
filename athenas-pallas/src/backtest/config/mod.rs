//! Backtest run configuration.
#![allow(missing_docs)]

mod file;
pub mod resolver;

use rust_decimal::Decimal;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::corp_actions::CorpAction;
use crate::instrument::{
    Asset, AssetClass, FuturesSettlement, InstrumentId, InstrumentMeta, MarginTier,
    OptionExerciseStyle, OptionKind, OptionSettlement, FUTURE_EXPIRY_EXPLICIT_MODEL,
    FUTURE_EXPIRY_MIDNIGHT_MODEL,
};

/// Economics mode: how the run treats derived/hardcoded economic defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EconomicsMode {
    /// Derived defaults are allowed; every one is recorded by name under the report's
    /// `parameters.economic_models`.
    #[default]
    Permissive,
    /// Any run that would consume a derived/hardcoded economic default is a hard config
    /// error before replay.
    Strict,
}

impl EconomicsMode {
    /// Stable label recorded in report parameters.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Permissive => "permissive",
            Self::Strict => "strict",
        }
    }

    /// Parse a user-facing label.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "permissive" => Ok(Self::Permissive),
            "strict" => Ok(Self::Strict),
            other => Err(format!(
                "unsupported economics `{other}`; use permissive or strict"
            )),
        }
    }
}

/// Parse a user-facing economics-mode label.
pub fn parse_economics_mode(s: &str) -> Result<EconomicsMode, String> {
    EconomicsMode::parse(s)
}

/// Explicit per-instrument derivative economics shared by the primary instrument and
/// extras. Everything defaults to unset; strict economics fails closed on the specific
/// derived defaults each unset field would otherwise trigger.
#[derive(Clone, Debug, Default)]
pub struct InstrumentEconomics {
    /// Historical perp funding-rate source (`csv:<path>`; `ts,rate` rows, rate per 8h).
    pub funding_source: Option<String>,
    /// Explicit flat maintenance margin as a fraction of notional.
    pub margin_maintenance_rate: Option<Decimal>,
    /// Tiered maintenance margin, ascending ceilings (overrides the flat rate).
    pub margin_tiers: Vec<MarginTier>,
    /// Penalty fee in bps of liquidated notional on forced liquidation.
    pub liquidation_fee_bps: Option<Decimal>,
    /// Explicit dated-futures settlement kind (only `cash` exists).
    pub futures_settlement: Option<FuturesSettlement>,
}

impl InstrumentEconomics {
    /// True when nothing is configured (the permissive-default row shape).
    pub fn is_unset(&self) -> bool {
        self.funding_source.is_none()
            && self.margin_maintenance_rate.is_none()
            && self.margin_tiers.is_empty()
            && self.liquidation_fee_bps.is_none()
            && self.futures_settlement.is_none()
    }
}

/// `[futures]` run policy: opt-in daily variation-margin settlement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariationMarginModel {
    /// At each UTC-day rollover, realize the mark move since the last settlement to quote
    /// cash and reset the average entry price to the settle mark.
    DailyMarkSettlement,
}

impl VariationMarginModel {
    /// Stable model name recorded on cash flows and in `economic_models`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::DailyMarkSettlement => "daily_mark_settlement",
        }
    }

    /// Parse a user-facing label; unknown names are hard errors.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "daily_mark_settlement" => Ok(Self::DailyMarkSettlement),
            other => Err(format!(
                "unsupported futures.variation_margin `{other}`; only daily_mark_settlement is supported"
            )),
        }
    }
}

/// `[fx.financing]` sources: both sides are required together — a lone rate is dead
/// configuration masking an intent mismatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FxFinancingSources {
    /// Financing rate for long FX positions (`csv:<path>`; ANNUAL bps, `ts,rate` rows).
    pub long_rate_source: String,
    /// Financing rate for short FX positions (`csv:<path>`; ANNUAL bps, `ts,rate` rows).
    pub short_rate_source: String,
}

/// Explicit option economics shared by the primary instrument and extras.
///
/// Every field is `Option` at the config layer; [`validate_instruments`] fails closed on any
/// option row whose required economics are missing. Nothing is ever inferred from symbols.
#[derive(Clone, Debug, Default)]
pub struct OptionEconomics {
    /// Explicit option right.
    pub kind: Option<OptionKind>,
    /// Explicit option strike.
    pub strike: Option<Decimal>,
    /// Linked option underlying.
    pub underlying: Option<InstrumentId>,
    /// Explicit exercise convention.
    pub exercise_style: Option<OptionExerciseStyle>,
    /// Cash or physical settlement.
    pub settlement: Option<OptionSettlement>,
    /// Base units of underlying per contract (physical settlement).
    pub deliverable_qty: Option<Decimal>,
    /// Currency the premium settles in.
    pub premium_currency: Option<Asset>,
    /// Minimum intrinsic per unit at which the holder auto-exercises.
    pub auto_exercise_threshold: Option<Decimal>,
    /// Exact expiration instant.
    pub expiry_ts: Option<time::OffsetDateTime>,
    /// Instant the metadata snapshot became effective (Unix epoch = static config).
    pub effective_ts: Option<time::OffsetDateTime>,
}

impl OptionEconomics {
    /// Field-wise merge: `other`'s set fields override, unset fields keep existing values
    /// (mirrors how scalar TOML/CLI settings compose).
    pub(crate) fn merge_from(&mut self, other: OptionEconomics) {
        let OptionEconomics {
            kind,
            strike,
            underlying,
            exercise_style,
            settlement,
            deliverable_qty,
            premium_currency,
            auto_exercise_threshold,
            expiry_ts,
            effective_ts,
        } = other;
        merge_field(&mut self.kind, kind);
        merge_field(&mut self.strike, strike);
        merge_field(&mut self.underlying, underlying);
        merge_field(&mut self.exercise_style, exercise_style);
        merge_field(&mut self.settlement, settlement);
        merge_field(&mut self.deliverable_qty, deliverable_qty);
        merge_field(&mut self.premium_currency, premium_currency);
        merge_field(&mut self.auto_exercise_threshold, auto_exercise_threshold);
        merge_field(&mut self.expiry_ts, expiry_ts);
        merge_field(&mut self.effective_ts, effective_ts);
    }
}

/// Overwrite `target` only when `value` is set.
fn merge_field<T>(target: &mut Option<T>, value: Option<T>) {
    if value.is_some() {
        *target = value;
    }
}

/// Extra instrument registered alongside the primary backtest symbol.
#[derive(Clone, Debug)]
pub struct ExtraInstrument {
    /// Instrument id.
    pub instrument: InstrumentId,
    /// Asset class.
    pub asset_class: AssetClass,
    /// Optional lot size.
    pub lot_size: Option<Decimal>,
    /// Optional tick size.
    pub tick_size: Option<Decimal>,
    /// Optional futures multiplier.
    pub contract_multiplier: Option<Decimal>,
    /// Optional expiry.
    pub expiry: Option<String>,
    /// Optional initial margin rate.
    pub margin_initial_rate: Option<Decimal>,
    /// Explicit option economics.
    pub option: OptionEconomics,
    /// Explicit derivative economics (funding source, maintenance, liquidation fee, ...).
    pub economics: InstrumentEconomics,
    /// Historical CSV for this symbol (multi-instrument replay).
    pub data_path: Option<PathBuf>,
    /// CSV layout for `data_path`.
    pub data_format: Option<DataFormat>,
}

/// CSV layout for historical data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DataFormat {
    #[default]
    Auto,
    Ohlcv,
    Fx,
    Jsonl,
}

impl DataFormat {
    /// Parse user-facing data-format aliases.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ohlcv" => Ok(Self::Ohlcv),
            "fx" => Ok(Self::Fx),
            "jsonl" | "events" => Ok(Self::Jsonl),
            _ => Err(format!("unsupported data format `{s}`")),
        }
    }
}

/// Parse user-facing asset-class aliases.
pub fn parse_asset_class(s: &str) -> Result<AssetClass, String> {
    AssetClass::parse(s)
}

/// Parse an option right.
pub fn parse_option_kind(s: &str) -> Result<OptionKind, String> {
    match s.to_ascii_lowercase().as_str() {
        "call" => Ok(OptionKind::Call),
        "put" => Ok(OptionKind::Put),
        _ => Err(format!("unsupported option kind `{s}`; use call or put")),
    }
}

/// Parse an explicit option exercise style.
pub fn parse_option_exercise_style(s: &str) -> Result<OptionExerciseStyle, String> {
    OptionExerciseStyle::parse(s)
}

/// Parse an explicit option settlement kind.
pub fn parse_option_settlement(s: &str) -> Result<OptionSettlement, String> {
    OptionSettlement::parse(s)
}

/// Parse user-facing data-format aliases.
pub fn parse_data_format(s: &str) -> Result<DataFormat, String> {
    DataFormat::parse(s)
}

/// What "day" means for [`crate::events::TimeInForce::Day`] order expiry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DayExpiryMode {
    /// Expire at UTC-date rollover.
    #[default]
    DayUtc,
    /// Expire at session-day rollover; requires a `session_filter` so accepted events define
    /// the trading day.
    DaySession,
}

impl DayExpiryMode {
    /// Stable label recorded in report parameters.
    pub fn name(&self) -> &'static str {
        match self {
            Self::DayUtc => "day_utc",
            Self::DaySession => "day_session",
        }
    }

    /// Parse a user-facing label.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "day_utc" => Ok(Self::DayUtc),
            "day_session" => Ok(Self::DaySession),
            other => Err(format!(
                "unsupported day_expiry `{other}`; use day_utc or day_session"
            )),
        }
    }
}

/// Parse a user-facing OCO trigger label.
pub fn parse_oco_trigger(s: &str) -> Result<crate::execution::OcoTrigger, String> {
    crate::execution::OcoTrigger::parse(s)
}

/// Parse a user-facing day-expiry label.
pub fn parse_day_expiry(s: &str) -> Result<DayExpiryMode, String> {
    DayExpiryMode::parse(s)
}

/// `[risk]` run policies: portfolio risk reporting, the gross-exposure cap, and
/// finish-time stress scenarios.
#[derive(Clone, Debug, Default)]
pub struct RiskSettings {
    /// Emit the streaming `risk` report section (`[risk] report = true`, CLI
    /// `--risk-report`). DEFAULT FALSE so default report shapes stay byte-stable.
    pub report: bool,
    /// Reject intents whose projected gross exposure — positions plus working orders plus
    /// the intent — exceeds this (reporting-currency units; multi-quote registries must
    /// name a `reporting_currency`).
    pub max_gross_exposure: Option<Decimal>,
    /// Deterministic finish-time stress scenarios (`[[risk.stress]]`).
    pub stress: Vec<crate::metrics::StressScenario>,
}

/// Fail-closed `[risk]` validation: positive cap, named unique scenarios, spot shifts that
/// cannot produce negative prices, finite vol shifts.
pub fn validate_risk_settings(config: &BacktestConfig) -> crate::Result<()> {
    let invalid = |message: String| Err(crate::Error::Invalid(message));
    if let Some(limit) = config.risk.max_gross_exposure {
        if limit <= Decimal::ZERO {
            return invalid("risk.max_gross_exposure must be positive".into());
        }
    }
    let mut names = std::collections::HashSet::new();
    for scenario in &config.risk.stress {
        if scenario.name.trim().is_empty() {
            return invalid("risk.stress: every scenario requires a non-empty name".into());
        }
        if !names.insert(scenario.name.as_str()) {
            return invalid(format!(
                "risk.stress: duplicate scenario name `{}`",
                scenario.name
            ));
        }
        if scenario.spot_shift_pct < Decimal::from(-100i64) {
            return invalid(format!(
                "risk.stress `{}`: spot_shift_pct must be >= -100 (prices cannot go negative)",
                scenario.name
            ));
        }
        if scenario
            .vol_shift_abs
            .is_some_and(|shift| !shift.is_finite())
        {
            return invalid(format!(
                "risk.stress `{}`: vol_shift_abs must be finite",
                scenario.name
            ));
        }
    }
    Ok(())
}

/// `[research]` run policies: extended research metrics and attribution sections.
#[derive(Clone, Debug, Default)]
pub struct ResearchSettings {
    /// Emit the research metrics, cost-attribution, and side-attribution report sections
    /// (`[research] metrics = true`, CLI `--research-metrics`). DEFAULT FALSE so default
    /// report shapes stay byte-stable.
    pub metrics: bool,
}

/// Optional progress callback for CLI/integration consumers (`bar N` messages).
pub type ProgressHook = Arc<dyn Fn(&str) + Send + Sync>;

/// User-facing backtest settings.
#[derive(Clone)]
pub struct BacktestConfig {
    pub data_path: PathBuf,
    pub data_format: DataFormat,
    pub instrument: InstrumentId,
    pub asset_class: AssetClass,
    pub balances: HashMap<Asset, Decimal>,
    pub fee_bps: Decimal,
    pub slippage_bps: Decimal,
    pub half_spread_bps: Decimal,
    /// Quantity used by the built-in buy-and-hold strategy; one instrument lot when omitted.
    pub buy_and_hold_qty: Option<Decimal>,
    pub periods_per_year: f64,
    /// Declared bar interval (e.g. `30m`, `1d`) for Sharpe annualization when set.
    pub bar_interval: Option<String>,
    /// Session filter: `none`, `equity_rth`, `forex_245`.
    pub session_filter: Option<String>,
    /// When true, override `periods_per_year` from `bar_interval` or inferred bar spacing.
    pub auto_periods_per_year: bool,
    pub lot_size: Option<Decimal>,
    pub tick_size: Option<Decimal>,
    pub contract_multiplier: Option<Decimal>,
    pub expiry: Option<String>,
    /// Explicit option economics for the primary instrument (fail-closed when incomplete).
    pub option: OptionEconomics,
    pub record_equity_curve: bool,
    pub strategy_path: Option<PathBuf>,
    /// Arbitrary JSON-compatible parameters forwarded to external strategy initialization.
    pub strategy_parameters: HashMap<String, serde_json::Value>,
    pub python_exe: String,
    pub output_path: Option<PathBuf>,
    pub verbose: bool,
    pub on_progress: Option<ProgressHook>,
    /// Annualized risk-free rate for Sharpe/Sortino (e.g. `0.05`).
    pub risk_free_annual: f64,
    /// Max absolute position in base units for the primary instrument.
    pub max_position_abs: Option<Decimal>,
    /// Default initial margin rate when not set on instrument meta.
    pub margin_initial_rate: Option<Decimal>,
    /// Max daily loss in primary quote units (backtest risk).
    pub max_daily_loss_quote: Option<Decimal>,
    /// Additional instruments to register in the replay registry.
    pub extra_instruments: Vec<ExtraInstrument>,
    /// Explicit base asset when symbol parsing is insufficient.
    pub base_asset: Option<String>,
    /// Explicit quote asset when symbol parsing is insufficient.
    pub quote_asset: Option<String>,
    /// Corporate actions settled against positions/cash during replay (not bar adjustments).
    pub corp_actions: Vec<CorpAction>,
    /// Explicit dated-futures roll schedule; applied when replay time reaches each transition.
    pub roll_policy: Option<crate::instrument::DatedFuturesRollPolicy>,
    /// Named fee schedule: `flat_bps` (default) or `maker_taker_bps`.
    pub fee_schedule: String,
    /// Maker fee in bps when `fee_schedule` is `maker_taker_bps`.
    pub maker_fee_bps: Option<Decimal>,
    /// Taker fee in bps when `fee_schedule` is `maker_taker_bps` (defaults to `fee_bps`).
    pub taker_fee_bps: Option<Decimal>,
    /// Cap each fill to this fraction of latest bar volume; `None` = unlimited.
    pub max_bar_participation: Option<Decimal>,
    /// NAV reporting currency; required when registered instruments quote in more than one asset.
    pub reporting_currency: Option<Asset>,
    /// Bars of additional intent latency beyond the next-bar-open contract (0 = next bar open).
    pub latency_bars: u32,
    /// When OCO sibling cancellation fires (full fill by default).
    pub oco_trigger: crate::execution::OcoTrigger,
    /// What "day" means for Day-order expiry.
    pub day_expiry: DayExpiryMode,
    /// Equity short-selling policy (disabled by default; `[short_selling]` in TOML or
    /// `--short-selling` on the CLI).
    pub short_selling: crate::execution::ShortSellingPolicy,
    /// Listed-option run policies (`[options]` in TOML): exercise-shortfall fallback and
    /// the explicit early-assignment schedule.
    pub options: crate::execution::OptionsPolicy,
    /// Option analytics policy (`[analytics]` in TOML, `--analytics` on the CLI; disabled
    /// by default). Reporting/strategy inputs only — never a fill, margin, or settlement
    /// input.
    pub analytics: crate::analytics::AnalyticsConfig,
    /// Economics mode (`economics = "strict"` in TOML, `--economics` on the CLI).
    /// Permissive keeps derived defaults but names every one in the report; strict
    /// hard-errors before replay on any run that would consume one.
    pub economics: EconomicsMode,
    /// Explicit derivative economics for the primary instrument.
    pub instrument_economics: InstrumentEconomics,
    /// `[futures] variation_margin` (absent = mark-at-close, no daily settlement).
    pub futures_variation_margin: Option<VariationMarginModel>,
    /// `[fx.financing]` daily FX financing sources (absent = no financing).
    pub fx_financing: Option<FxFinancingSources>,
    /// `[risk]` policies: risk report section (default off), gross-exposure cap, stress
    /// scenarios.
    pub risk: RiskSettings,
    /// `[research]` policies: research metrics/attribution sections (default off).
    pub research: ResearchSettings,
}

impl std::fmt::Debug for BacktestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BacktestConfig")
            .field("data_path", &self.data_path)
            .field("instrument", &self.instrument)
            .field("on_progress", &self.on_progress.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for BacktestConfig {
    fn default() -> Self {
        Self {
            data_path: PathBuf::new(),
            data_format: DataFormat::Auto,
            instrument: InstrumentId::new("test", "EXAMPLE"),
            asset_class: AssetClass::Equity,
            balances: HashMap::new(),
            base_asset: Some("EXAMPLE".into()),
            quote_asset: Some("USD".into()),
            fee_bps: Decimal::from(10u64),
            slippage_bps: Decimal::from(5u64),
            half_spread_bps: Decimal::from(5u64),
            buy_and_hold_qty: None,
            periods_per_year: 365.0,
            bar_interval: None,
            session_filter: None,
            auto_periods_per_year: true,
            lot_size: None,
            tick_size: None,
            contract_multiplier: None,
            expiry: None,
            option: OptionEconomics::default(),
            record_equity_curve: true,
            strategy_path: None,
            strategy_parameters: HashMap::new(),
            python_exe: "python".into(),
            output_path: None,
            verbose: false,
            on_progress: None,
            risk_free_annual: 0.0,
            max_position_abs: None,
            margin_initial_rate: None,
            max_daily_loss_quote: None,
            extra_instruments: Vec::new(),
            corp_actions: Vec::new(),
            roll_policy: None,
            fee_schedule: "flat_bps".into(),
            maker_fee_bps: None,
            taker_fee_bps: None,
            max_bar_participation: None,
            reporting_currency: None,
            latency_bars: 0,
            oco_trigger: crate::execution::OcoTrigger::FullFill,
            day_expiry: DayExpiryMode::DayUtc,
            short_selling: crate::execution::ShortSellingPolicy::default(),
            options: crate::execution::OptionsPolicy::default(),
            analytics: crate::analytics::AnalyticsConfig::default(),
            economics: EconomicsMode::Permissive,
            instrument_economics: InstrumentEconomics::default(),
            futures_variation_margin: None,
            fx_financing: None,
            risk: RiskSettings::default(),
            research: ResearchSettings::default(),
        }
    }
}

impl BacktestConfig {
    /// Resolved base/quote for instrument metadata construction.
    pub fn resolved_base_quote(&self) -> (String, String) {
        if let (Some(base), Some(quote)) = (&self.base_asset, &self.quote_asset) {
            return (base.clone(), quote.clone());
        }
        parse_base_quote(&self.instrument.symbol, self.asset_class)
    }

    /// Default cash balance when none is supplied (10_000 in the resolved quote asset).
    pub fn default_balances(&self) -> HashMap<Asset, Decimal> {
        let (_, quote) = self.resolved_base_quote();
        let mut balances = HashMap::new();
        balances.insert(Asset::new(quote), Decimal::new(10_000, 0));
        balances
    }

    /// Configured opening balances, falling back to [`Self::default_balances`] when unset.
    pub(crate) fn opening_balances(&self) -> HashMap<Asset, Decimal> {
        if self.balances.is_empty() {
            self.default_balances()
        } else {
            self.balances.clone()
        }
    }
}

/// Split `exchange:symbol`.
pub fn parse_instrument(s: &str) -> Result<InstrumentId, String> {
    let (ex, sym) = s
        .split_once(':')
        .ok_or_else(|| "instrument must be exchange:symbol".to_string())?;
    if ex.is_empty() || sym.is_empty() {
        return Err("empty exchange or symbol".into());
    }
    Ok(InstrumentId::new(ex, sym))
}

/// Infer base/quote from symbol string.
///
/// Forex pairs of at least six characters split as `BASEQUOTE` (e.g. `EURUSD`); every other
/// asset class treats the whole symbol as the base with a USD quote.
pub fn parse_base_quote(symbol: &str, class: AssetClass) -> (String, String) {
    match class {
        AssetClass::Forex if symbol.len() >= 6 => {
            (symbol[..3].to_string(), symbol[3..].to_string())
        }
        _ => (symbol.to_string(), "USD".to_string()),
    }
}

/// Build registry metadata from primary backtest config.
pub fn instrument_meta_from_config(cfg: &BacktestConfig) -> InstrumentMeta {
    let (base, quote) = cfg.resolved_base_quote();
    build_instrument_meta(MetaFields {
        base,
        quote,
        asset_class: cfg.asset_class,
        lot_size: cfg.lot_size,
        tick_size: cfg.tick_size,
        contract_multiplier: cfg.contract_multiplier,
        expiry: cfg.expiry.clone(),
        margin_initial_rate: cfg.margin_initial_rate,
        option: cfg.option.clone(),
        economics: cfg.instrument_economics.clone(),
    })
}

/// Registry metadata for the primary instrument plus every extra instrument.
pub(crate) fn instrument_metas(cfg: &BacktestConfig) -> HashMap<InstrumentId, InstrumentMeta> {
    let mut instruments = HashMap::new();
    instruments.insert(cfg.instrument.clone(), instrument_meta_from_config(cfg));
    instruments.extend(
        cfg.extra_instruments
            .iter()
            .map(|extra| (extra.instrument.clone(), instrument_meta_from_extra(extra))),
    );
    instruments
}

/// Build metadata for an extra registered instrument.
pub fn instrument_meta_from_extra(extra: &ExtraInstrument) -> InstrumentMeta {
    let (base, quote) = parse_base_quote(&extra.instrument.symbol, extra.asset_class);
    build_instrument_meta(MetaFields {
        base,
        quote,
        asset_class: extra.asset_class,
        lot_size: extra.lot_size,
        tick_size: extra.tick_size,
        contract_multiplier: extra.contract_multiplier,
        expiry: extra.expiry.clone(),
        margin_initial_rate: extra.margin_initial_rate,
        option: extra.option.clone(),
        economics: extra.economics.clone(),
    })
}

struct MetaFields {
    base: String,
    quote: String,
    asset_class: AssetClass,
    lot_size: Option<Decimal>,
    tick_size: Option<Decimal>,
    contract_multiplier: Option<Decimal>,
    expiry: Option<String>,
    margin_initial_rate: Option<Decimal>,
    option: OptionEconomics,
    economics: InstrumentEconomics,
}

/// Copy explicit per-instrument derivative economics onto metadata (validated per asset
/// class by [`validate_instruments`]).
fn apply_instrument_economics(meta: &mut InstrumentMeta, economics: &InstrumentEconomics) {
    meta.funding_source = economics.funding_source.clone();
    meta.margin_maintenance_rate = economics.margin_maintenance_rate;
    meta.margin_tiers =
        (!economics.margin_tiers.is_empty()).then(|| economics.margin_tiers.clone());
    meta.liquidation_fee_bps = economics.liquidation_fee_bps;
    meta.future_settlement = economics.futures_settlement;
}

/// Resolve a dated future's expiry instant, mirroring the option machinery: an explicit
/// `expiry_ts` (or `expiry` + `expiry_time_utc`, already combined by TOML parsing) is
/// authoritative; a date-only `YYYY-MM-DD` expiry derives midnight UTC (named
/// [`FUTURE_EXPIRY_MIDNIGHT_MODEL`]; strict economics rejects the derivation). Contract
/// months (`2025-03`) resolve nothing — the row keeps trading, as before this field
/// existed.
fn resolve_future_expiry(
    explicit_ts: Option<time::OffsetDateTime>,
    expiry: Option<&str>,
) -> (Option<time::OffsetDateTime>, Option<&'static str>) {
    if let Some(ts) = explicit_ts {
        return (Some(ts), Some(FUTURE_EXPIRY_EXPLICIT_MODEL));
    }
    let Some(text) = expiry else {
        return (None, None);
    };
    let Ok(format) = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]") else {
        return (None, None);
    };
    match time::Date::parse(text.trim(), &format) {
        Ok(date) => (
            Some(date.midnight().assume_utc()),
            Some(FUTURE_EXPIRY_MIDNIGHT_MODEL),
        ),
        Err(_) => (None, None),
    }
}

fn build_instrument_meta(fields: MetaFields) -> InstrumentMeta {
    match fields.asset_class {
        AssetClass::Future => future_meta(fields),
        AssetClass::Perpetual => perpetual_meta(fields),
        AssetClass::Option => option_instrument_meta(fields),
        AssetClass::Bond => bond_meta(fields),
        _ => spot_meta(fields),
    }
}

/// Dated future: multiplier and tick default to exchange-agnostic values (1 point, 0.25 tick).
fn future_meta(fields: MetaFields) -> InstrumentMeta {
    let mut meta = InstrumentMeta::future(
        fields.base,
        fields.quote,
        fields.contract_multiplier.unwrap_or(Decimal::ONE),
        fields.tick_size.unwrap_or(Decimal::new(25, 2)),
        fields.lot_size,
        fields.expiry,
    );
    meta.margin_initial_rate = fields.margin_initial_rate;
    apply_instrument_economics(&mut meta, &fields.economics);
    let (expiry_ts, expiry_model) =
        resolve_future_expiry(fields.option.expiry_ts, meta.expiry.as_deref());
    meta.future_expiry_ts = expiry_ts;
    meta.future_expiry_model = expiry_model;
    meta
}

/// Perpetual swap: margin defaults to 10% initial when unset (a derived default; strict
/// economics requires the explicit rate, permissive names it in `economic_models`).
fn perpetual_meta(fields: MetaFields) -> InstrumentMeta {
    let mut meta = InstrumentMeta::perpetual(
        fields.base,
        fields.quote,
        fields.contract_multiplier,
        fields.margin_initial_rate.or(Some(Decimal::new(1, 1))),
    );
    apply_instrument_economics(&mut meta, &fields.economics);
    meta
}

/// Provenance recorded on option metadata built from config (TOML or programmatic
/// [`BacktestConfig`] fields).
pub const OPTION_PROVENANCE_TOML: &str = "toml";

/// Listed option: config fields map one-to-one onto the `option_*` metadata columns with no
/// sentinel values; incomplete economics stay `None` and are rejected by
/// [`validate_instruments`] before replay.
fn option_instrument_meta(fields: MetaFields) -> InstrumentMeta {
    let option = fields.option;
    // Legacy `expiry` stays informational; when only `expiry_ts` is configured the date
    // column is derived from it so both views agree.
    let expiry = fields
        .expiry
        .or_else(|| option.expiry_ts.map(|ts| ts.date().to_string()));
    let mut meta = InstrumentMeta::spot(fields.base, fields.quote);
    meta.asset_class = AssetClass::Option;
    meta.contract_multiplier = Some(fields.contract_multiplier.unwrap_or(Decimal::ONE));
    meta.tick_size = Some(fields.tick_size.unwrap_or(Decimal::new(1, 2)));
    meta.expiry = expiry;
    meta.margin_initial_rate = fields.margin_initial_rate;
    meta.option_kind = option.kind;
    meta.option_exercise_style = option.exercise_style;
    meta.option_strike = option.strike;
    meta.option_underlying = option.underlying;
    meta.option_settlement = option.settlement;
    meta.option_deliverable_qty = option.deliverable_qty;
    meta.option_premium_currency = option.premium_currency;
    meta.option_auto_exercise_threshold = option.auto_exercise_threshold;
    meta.option_expiry_ts = option.expiry_ts;
    meta.option_effective_ts = Some(
        option
            .effective_ts
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH),
    );
    meta.option_provenance = Some(OPTION_PROVENANCE_TOML.to_owned());
    meta
}

/// Fixed-income bond: 1000 face, 5% semi-annual coupon defaults.
fn bond_meta(fields: MetaFields) -> InstrumentMeta {
    InstrumentMeta::bond(
        fields.base,
        fields.quote,
        fields.contract_multiplier.unwrap_or(Decimal::from(1000u64)),
        Decimal::new(5, 2),
        2,
        fields.expiry,
    )
}

/// Spot-style classes (crypto/equity/forex/hybrid): base/quote inventory instruments.
///
/// Forex alone defaults a standard 100k lot and one-pip tick; every other class passes the
/// configured sizes through unchanged.
fn spot_meta(fields: MetaFields) -> InstrumentMeta {
    let MetaFields {
        base,
        quote,
        asset_class,
        lot_size,
        tick_size,
        contract_multiplier,
        expiry,
        margin_initial_rate,
        ..
    } = fields;
    let (lot_size, tick_size) = if asset_class == AssetClass::Forex {
        (
            lot_size.or(Some(Decimal::from(100_000u64))),
            tick_size.or(Some(Decimal::new(1, 5))),
        )
    } else {
        (lot_size, tick_size)
    };
    let mut meta = InstrumentMeta::spot(base, quote);
    meta.asset_class = asset_class;
    meta.lot_size = lot_size;
    meta.contract_multiplier = contract_multiplier;
    meta.tick_size = tick_size;
    meta.expiry = expiry.clone();
    meta.margin_initial_rate = margin_initial_rate;
    meta.maturity = expiry;
    meta
}

/// Reject incomplete option economics and shared cash-regime base assets before replay or
/// strategy initialization.
pub fn validate_instruments(
    config: &BacktestConfig,
    instruments: &HashMap<InstrumentId, InstrumentMeta>,
) -> crate::Result<()> {
    validate_distinct_cash_bases(instruments)?;
    validate_economics(config, instruments)?;
    let mut sources = std::collections::HashSet::from([config.instrument.clone()]);
    sources.extend(
        config
            .extra_instruments
            .iter()
            .filter(|extra| extra.data_path.is_some())
            .map(|extra| extra.instrument.clone()),
    );
    for (instrument, meta) in instruments {
        if meta.asset_class != AssetClass::Option {
            continue;
        }
        validate_option_economics(instrument, meta)?;
        let underlying = meta.option_underlying.as_ref().ok_or_else(|| {
            crate::Error::Invalid(format!("option {instrument} requires option_underlying"))
        })?;
        if underlying == instrument || !instruments.contains_key(underlying) {
            return Err(crate::Error::Invalid(format!(
                "option {instrument} underlying {underlying} is not a distinct registered instrument"
            )));
        }
        if !sources.contains(instrument) || !sources.contains(underlying) {
            return Err(crate::Error::Invalid(format!(
                "option {instrument} and underlying {underlying} both require replay data"
            )));
        }
        // Physical delivery moves base inventory and quote cash on the underlying row;
        // margin-regime rows (futures/perps) have no base inventory to deliver.
        if meta.option_settlement == Some(OptionSettlement::Physical)
            && instruments.get(underlying).is_some_and(|u| {
                matches!(u.asset_class, AssetClass::Future | AssetClass::Perpetual)
            })
        {
            return Err(crate::Error::Invalid(format!(
                "option {instrument}: physical settlement requires a cash-regime underlying; \
                 {underlying} is margin-regime (use settlement = \"cash\")"
            )));
        }
    }
    validate_assignment_schedule(config, instruments)
}

/// Per-instrument derivative economics: reject dead configuration on rows whose asset
/// class cannot consume it (both modes), and under `economics = "strict"` reject every
/// derived economic default a run would otherwise consume.
fn validate_economics(
    config: &BacktestConfig,
    instruments: &HashMap<InstrumentId, InstrumentMeta>,
) -> crate::Result<()> {
    let mut rows: Vec<(&InstrumentId, &InstrumentEconomics, bool)> = vec![(
        &config.instrument,
        &config.instrument_economics,
        config.margin_initial_rate.is_some(),
    )];
    rows.extend(config.extra_instruments.iter().map(|extra| {
        (
            &extra.instrument,
            &extra.economics,
            extra.margin_initial_rate.is_some(),
        )
    }));
    for (instrument, economics, margin_initial_explicit) in rows {
        let Some(meta) = instruments.get(instrument) else {
            continue;
        };
        validate_economics_shape(instrument, meta.asset_class, economics)?;
        if config.economics == EconomicsMode::Strict {
            validate_strict_economics(instrument, meta, economics, margin_initial_explicit)?;
        }
    }
    Ok(())
}

/// Class-shape and tier validity checks that apply in both economics modes: economics
/// fields on rows that cannot consume them are dead configuration and fail closed.
fn validate_economics_shape(
    instrument: &InstrumentId,
    asset_class: AssetClass,
    economics: &InstrumentEconomics,
) -> crate::Result<()> {
    let invalid = |message: String| Err(crate::Error::Invalid(message));
    let derivative = matches!(asset_class, AssetClass::Future | AssetClass::Perpetual);
    if economics.funding_source.is_some() && asset_class != AssetClass::Perpetual {
        return invalid(format!(
            "{instrument}: funding_source requires asset_class perp (funding is a perpetual mechanism)"
        ));
    }
    if !derivative
        && (economics.margin_maintenance_rate.is_some()
            || !economics.margin_tiers.is_empty()
            || economics.liquidation_fee_bps.is_some())
    {
        return invalid(format!(
            "{instrument}: margin_maintenance_rate/margin_tiers/liquidation_fee_bps require a \
             margin-regime asset_class (future or perp)"
        ));
    }
    if economics.futures_settlement.is_some() && asset_class != AssetClass::Future {
        return invalid(format!(
            "{instrument}: settlement requires asset_class future (dated futures cash settlement)"
        ));
    }
    if economics.margin_maintenance_rate.is_some() && !economics.margin_tiers.is_empty() {
        return invalid(format!(
            "{instrument}: set either margin_maintenance_rate or margin_tiers, not both \
             (tiers would silently override the flat rate)"
        ));
    }
    if let Some(rate) = economics.margin_maintenance_rate {
        if rate <= Decimal::ZERO || rate > Decimal::ONE {
            return invalid(format!(
                "{instrument}: margin_maintenance_rate must be greater than zero and at most one"
            ));
        }
    }
    if let Some(bps) = economics.liquidation_fee_bps {
        if bps < Decimal::ZERO {
            return invalid(format!(
                "{instrument}: liquidation_fee_bps must be nonnegative"
            ));
        }
    }
    validate_margin_tiers(instrument, &economics.margin_tiers)
}

/// Tiers must be strictly ascending by ceiling with positive ceilings and (0, 1] rates.
/// A notional above the top ceiling is legal at USE (the top rate applies), so no upper
/// bound is enforced here.
fn validate_margin_tiers(instrument: &InstrumentId, tiers: &[MarginTier]) -> crate::Result<()> {
    let invalid = |message: String| Err(crate::Error::Invalid(message));
    let mut previous_ceiling: Option<Decimal> = None;
    for tier in tiers {
        if tier.notional_ceiling <= Decimal::ZERO {
            return invalid(format!(
                "{instrument}: margin_tiers notional_ceiling must be positive"
            ));
        }
        if tier.maintenance_rate <= Decimal::ZERO || tier.maintenance_rate > Decimal::ONE {
            return invalid(format!(
                "{instrument}: margin_tiers maintenance_rate must be greater than zero and at most one"
            ));
        }
        if previous_ceiling.is_some_and(|ceiling| tier.notional_ceiling <= ceiling) {
            return invalid(format!(
                "{instrument}: margin_tiers must be strictly ascending by notional_ceiling"
            ));
        }
        previous_ceiling = Some(tier.notional_ceiling);
    }
    Ok(())
}

/// `economics = "strict"`: hard-error on every derived economic default this row would
/// consume during replay.
fn validate_strict_economics(
    instrument: &InstrumentId,
    meta: &InstrumentMeta,
    economics: &InstrumentEconomics,
    margin_initial_explicit: bool,
) -> crate::Result<()> {
    let invalid = |message: String| Err(crate::Error::Invalid(message));
    let derivative = matches!(meta.asset_class, AssetClass::Future | AssetClass::Perpetual);
    if !derivative {
        return Ok(());
    }
    if meta.asset_class == AssetClass::Perpetual && economics.funding_source.is_none() {
        return invalid(format!(
            "economics = strict: perpetual {instrument} requires funding_source = \
             \"csv:<path>\" (the constant_1bp_8h funding default is disabled)"
        ));
    }
    let initial_explicit = match meta.asset_class {
        // Perpetual metadata injects a derived 10% initial when config leaves it unset,
        // so explicitness comes from the config row, not the meta.
        AssetClass::Perpetual => margin_initial_explicit,
        _ => meta.margin_initial_rate.is_some(),
    };
    if !initial_explicit {
        return invalid(format!(
            "economics = strict: {instrument} requires an explicit margin_initial_rate \
             (the no_margin_rate_legacy fill branch and the perp 10% default are disabled)"
        ));
    }
    if economics.margin_maintenance_rate.is_none() && economics.margin_tiers.is_empty() {
        return invalid(format!(
            "economics = strict: {instrument} requires margin_maintenance_rate or \
             margin_tiers (the derived maintenance_half_initial model is disabled)"
        ));
    }
    if meta.asset_class == AssetClass::Future {
        match meta.future_expiry_model {
            Some(FUTURE_EXPIRY_EXPLICIT_MODEL) => {}
            Some(_) => {
                return invalid(format!(
                    "economics = strict: dated future {instrument} requires the explicit expiry \
                     instant: set expiry_ts = \"RFC3339\" or expiry = \"YYYY-MM-DD\" plus \
                     expiry_time_utc = \"HH:MM:SS\" (the expiry_midnight_utc default is disabled)"
                ))
            }
            None => {
                return invalid(format!(
                    "economics = strict: dated future {instrument} requires an explicit expiry \
                     instant (expiry_ts, or expiry = \"YYYY-MM-DD\" plus expiry_time_utc)"
                ))
            }
        }
        if economics.futures_settlement.is_none() {
            return invalid(format!(
                "economics = strict: dated future {instrument} requires settlement = \"cash\" \
                 (expiry settlement must be named, not defaulted)"
            ));
        }
    }
    Ok(())
}

/// `[[options.assignments]]` rows must target registered American options: European
/// contracts cannot be assigned before expiry, and a row naming a non-option is dead
/// configuration masking an intent mismatch.
fn validate_assignment_schedule(
    config: &BacktestConfig,
    instruments: &HashMap<InstrumentId, InstrumentMeta>,
) -> crate::Result<()> {
    for assignment in &config.options.assignments {
        let meta = instruments.get(&assignment.instrument).ok_or_else(|| {
            crate::Error::Invalid(format!(
                "options.assignments: {} is not a registered instrument",
                assignment.instrument
            ))
        })?;
        if meta.asset_class != AssetClass::Option
            || meta.option_exercise_style != Some(OptionExerciseStyle::American)
        {
            return Err(crate::Error::Invalid(format!(
                "options.assignments: {} must be a registered American option \
                 (early assignment cannot happen on European contracts)",
                assignment.instrument
            )));
        }
    }
    Ok(())
}

/// Fail-closed per-row option economics: every field explicit, nothing inferred.
fn validate_option_economics(
    instrument: &InstrumentId,
    meta: &InstrumentMeta,
) -> crate::Result<()> {
    let invalid = |message: String| Err(crate::Error::Invalid(message));
    if meta.option_kind.is_none() {
        return invalid(format!(
            "option {instrument} requires option_kind (call or put)"
        ));
    }
    if meta.option_exercise_style.is_none() {
        return invalid(format!(
            "option {instrument} requires option_exercise_style (european or american)"
        ));
    }
    if meta
        .option_strike
        .is_none_or(|strike| strike <= Decimal::ZERO)
    {
        return invalid(format!(
            "option {instrument} requires a positive option_strike"
        ));
    }
    if meta
        .contract_multiplier
        .is_none_or(|multiplier| multiplier <= Decimal::ZERO)
    {
        return invalid(format!(
            "option {instrument} requires a positive contract_multiplier"
        ));
    }
    if meta.option_expiry_ts.is_none() {
        return invalid(format!(
            "option {instrument} requires a full expiration instant: set expiry_ts = \"RFC3339\" \
             or a date-only expiry = \"YYYY-MM-DD\" plus expiry_time_utc = \"HH:MM:SS\" \
             (a date alone does not identify the expiry instant)"
        ));
    }
    validate_option_settlement_fields(instrument, meta)?;
    match meta.option_premium_currency.as_ref() {
        None => {
            return invalid(format!(
                "option {instrument} requires option_premium_currency"
            ))
        }
        // The engine settles premiums through the option row's quote balance, so a
        // premium currency differing from the quote asset has no funding path.
        Some(premium) if *premium != meta.quote => {
            return invalid(format!(
                "option {instrument} premium currency {premium} must equal the quote asset {}",
                meta.quote
            ))
        }
        Some(_) => {}
    }
    if meta
        .option_auto_exercise_threshold
        .is_none_or(|threshold| threshold <= Decimal::ZERO)
    {
        return invalid(format!(
            "option {instrument} requires a positive option_auto_exercise_threshold \
             (intrinsic value per unit below which the holder abandons the contract)"
        ));
    }
    Ok(())
}

/// Settlement kind plus its deliverable: physical requires a positive deliverable quantity;
/// cash forbids one (it would be dead configuration masking an intent mismatch).
fn validate_option_settlement_fields(
    instrument: &InstrumentId,
    meta: &InstrumentMeta,
) -> crate::Result<()> {
    match meta.option_settlement {
        None => Err(crate::Error::Invalid(format!(
            "option {instrument} requires option_settlement (cash or physical)"
        ))),
        Some(OptionSettlement::Physical) => {
            if meta
                .option_deliverable_qty
                .is_none_or(|qty| qty <= Decimal::ZERO)
            {
                return Err(crate::Error::Invalid(format!(
                    "option {instrument} with physical settlement requires a positive \
                     option_deliverable_qty (base units of underlying per contract)"
                )));
            }
            Ok(())
        }
        Some(OptionSettlement::Cash) => {
            if meta.option_deliverable_qty.is_some() {
                return Err(crate::Error::Invalid(format!(
                    "option {instrument} with cash settlement must not set \
                     option_deliverable_qty; use settlement = physical for delivery"
                )));
            }
            Ok(())
        }
    }
}

/// Reject registries where two cash-regime rows (asset classes outside Future/Perpetual) share
/// one base asset: for those rows `balances[base]` is the position authority, and a shared base
/// would make two instruments claim the same inventory. Futures/perps are positions-authoritative
/// and may share a base.
fn validate_distinct_cash_bases(
    instruments: &HashMap<InstrumentId, InstrumentMeta>,
) -> crate::Result<()> {
    let mut rows: Vec<(&InstrumentId, &InstrumentMeta)> = instruments
        .iter()
        .filter(|(_, meta)| !matches!(meta.asset_class, AssetClass::Future | AssetClass::Perpetual))
        .collect();
    rows.sort_by_key(|&(instrument, _)| instrument);
    let mut seen: HashMap<&Asset, &InstrumentId> = HashMap::new();
    for (instrument, meta) in rows {
        if let Some(other) = seen.insert(&meta.base, instrument) {
            return Err(crate::Error::Invalid(format!(
                "instruments {other} and {instrument} share base asset {}; cash-regime rows keep base inventory in balances and require distinct base assets",
                meta.base
            )));
        }
    }
    Ok(())
}

/// Fail-closed multi-currency NAV configuration.
///
/// Registries whose instruments quote in more than one asset must name a
/// [`BacktestConfig::reporting_currency`], and every quote↔reporting pair must be bindable from a
/// registered forex row in the returned [`crate::state::FxTable`]. Single-quote registries pass through
/// unchanged (the table is still returned for callers that want it). The runner applies this to
/// runs that sample portfolio-level NAV (multi-instrument replays); single-instrument runs mark
/// only the primary row and never fold across quotes.
pub fn validate_reporting_currency(
    config: &BacktestConfig,
    registry: &crate::instrument::InstrumentRegistry,
) -> crate::Result<crate::state::FxTable> {
    let fx = crate::state::FxTable::from_registry(registry)?;
    let quotes: std::collections::BTreeSet<&Asset> =
        registry.iter().map(|(_, _, meta)| &meta.quote).collect();
    if quotes.len() <= 1 {
        return Ok(fx);
    }
    let Some(reporting) = &config.reporting_currency else {
        return Err(crate::Error::Invalid(
            "multi-currency registry requires reporting_currency".into(),
        ));
    };
    for quote in quotes {
        if !fx.binds(quote, reporting) {
            return Err(crate::Error::Invalid(format!(
                "reporting currency {reporting}: no registered forex instrument binds {quote}<->{reporting}"
            )));
        }
    }
    Ok(fx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_facing_enums() {
        assert_eq!(parse_asset_class("perp"), Ok(AssetClass::Perpetual));
        assert_eq!(parse_asset_class("options"), Ok(AssetClass::Option));
        assert_eq!(parse_asset_class("futures"), Ok(AssetClass::Future));
        assert!(parse_data_format("future").is_err());
        assert!(parse_data_format("unknown").is_err());
        assert_eq!(parse_option_kind("put"), Ok(OptionKind::Put));
    }

    #[test]
    fn option_metadata_requires_registered_underlying() {
        let option = InstrumentId::new("test", "SPY_CALL");
        let underlying = InstrumentId::new("test", "SPY");
        let config = BacktestConfig {
            instrument: option.clone(),
            asset_class: AssetClass::Option,
            option: OptionEconomics {
                kind: Some(OptionKind::Call),
                strike: Some(Decimal::from(100u64)),
                underlying: Some(underlying.clone()),
                exercise_style: Some(OptionExerciseStyle::European),
                settlement: Some(OptionSettlement::Cash),
                deliverable_qty: None,
                premium_currency: Some(Asset::new("USD")),
                auto_exercise_threshold: Some(Decimal::new(1, 2)),
                expiry_ts: Some(time::macros::datetime!(2025-01-17 20:00:00 UTC)),
                effective_ts: None,
            },
            contract_multiplier: Some(Decimal::from(100u64)),
            expiry: Some("2025-01-17".into()),
            ..BacktestConfig::default()
        };
        let option_meta = instrument_meta_from_config(&config);
        assert_eq!(
            option_meta.option_provenance.as_deref(),
            Some(OPTION_PROVENANCE_TOML)
        );
        let mut instruments = HashMap::from([(option.clone(), option_meta)]);
        assert!(validate_instruments(&config, &instruments).is_err());

        instruments.insert(underlying, InstrumentMeta::spot("SPY", "USD"));
        let mut config = config;
        config.extra_instruments.push(ExtraInstrument {
            instrument: InstrumentId::new("test", "SPY"),
            asset_class: AssetClass::Equity,
            lot_size: None,
            tick_size: None,
            contract_multiplier: None,
            expiry: None,
            margin_initial_rate: None,
            option: OptionEconomics::default(),
            economics: InstrumentEconomics::default(),
            data_path: Some(PathBuf::from("spy.csv")),
            data_format: Some(DataFormat::Ohlcv),
        });
        validate_instruments(&config, &instruments).unwrap();

        // Both exercise styles pass metadata validation (American execution shipped).
        instruments.get_mut(&option).unwrap().option_exercise_style =
            Some(OptionExerciseStyle::American);
        validate_instruments(&config, &instruments).unwrap();

        // An assignment schedule row must target a registered American option.
        let mut scheduled = config.clone();
        scheduled
            .options
            .assignments
            .push(crate::execution::ScheduledAssignment {
                instrument: InstrumentId::new("test", "SPY"),
                date: time::macros::date!(2024 - 06 - 03),
                qty: Decimal::ONE,
            });
        let error = validate_instruments(&scheduled, &instruments).unwrap_err();
        assert!(error
            .to_string()
            .contains("must be a registered American option"));
    }
}
