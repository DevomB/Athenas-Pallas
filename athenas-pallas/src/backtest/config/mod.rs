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
    Asset, AssetClass, InstrumentId, InstrumentMeta, OptionContractMeta, OptionExerciseStyle,
    OptionKind,
};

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
    /// Explicit option right.
    pub option_kind: Option<OptionKind>,
    /// Explicit option strike.
    pub option_strike: Option<Decimal>,
    /// Linked option underlying.
    pub option_underlying: Option<InstrumentId>,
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
    pub option_kind: Option<OptionKind>,
    pub option_strike: Option<Decimal>,
    pub option_underlying: Option<InstrumentId>,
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
            option_kind: None,
            option_strike: None,
            option_underlying: None,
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
        option_kind: cfg.option_kind,
        option_strike: cfg.option_strike,
        option_underlying: cfg.option_underlying.clone(),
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
        option_kind: extra.option_kind,
        option_strike: extra.option_strike,
        option_underlying: extra.option_underlying.clone(),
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
    option_kind: Option<OptionKind>,
    option_strike: Option<Decimal>,
    option_underlying: Option<InstrumentId>,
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
    meta
}

/// Perpetual swap: margin defaults to 10% initial when unset.
fn perpetual_meta(fields: MetaFields) -> InstrumentMeta {
    InstrumentMeta::perpetual(
        fields.base,
        fields.quote,
        fields.contract_multiplier,
        fields.margin_initial_rate.or(Some(Decimal::new(1, 1))),
    )
}

/// Listed option: incomplete economics default to sentinel values rejected later by
/// [`validate_instruments`].
fn option_instrument_meta(fields: MetaFields) -> InstrumentMeta {
    InstrumentMeta::option_meta(
        fields.base,
        fields.quote,
        OptionContractMeta {
            contract_multiplier: fields.contract_multiplier.unwrap_or(Decimal::ONE),
            tick_size: fields.tick_size.unwrap_or(Decimal::new(1, 2)),
            margin_initial_rate: fields.margin_initial_rate,
            expiry: fields.expiry.unwrap_or_default(),
            exercise_style: OptionExerciseStyle::European,
            kind: fields.option_kind.unwrap_or(OptionKind::Call),
            strike: fields.option_strike.unwrap_or(Decimal::ZERO),
            underlying: fields
                .option_underlying
                .unwrap_or_else(|| InstrumentId::new("", "")),
        },
    )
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
    InstrumentMeta {
        base: Asset::new(base),
        quote: Asset::new(quote),
        asset_class,
        lot_size,
        contract_multiplier,
        tick_size,
        expiry: expiry.clone(),
        margin_initial_rate,
        face_value: None,
        coupon_rate: None,
        coupon_payments_per_year: None,
        maturity: expiry,
        option_kind: None,
        option_exercise_style: None,
        option_strike: None,
        option_underlying: None,
    }
}

/// Reject incomplete option economics and shared cash-regime base assets before replay or
/// strategy initialization.
pub fn validate_instruments(
    config: &BacktestConfig,
    instruments: &HashMap<InstrumentId, InstrumentMeta>,
) -> crate::Result<()> {
    validate_distinct_cash_bases(instruments)?;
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
        if meta.option_kind.is_none()
            || meta.option_exercise_style != Some(OptionExerciseStyle::European)
            || meta
                .option_strike
                .is_none_or(|strike| strike <= Decimal::ZERO)
            || meta
                .contract_multiplier
                .is_none_or(|multiplier| multiplier <= Decimal::ZERO)
            || meta.expiry.as_deref().is_none_or(str::is_empty)
        {
            return Err(crate::Error::Invalid(format!(
                "option {instrument} requires European exercise style, option_kind, positive option_strike, contract_multiplier, and expiry"
            )));
        }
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
    }
    Ok(())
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
/// registered forex row in the returned [`FxTable`]. Single-quote registries pass through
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
            option_kind: Some(OptionKind::Call),
            option_strike: Some(Decimal::from(100u64)),
            option_underlying: Some(underlying.clone()),
            contract_multiplier: Some(Decimal::from(100u64)),
            expiry: Some("2025-01-17".into()),
            ..BacktestConfig::default()
        };
        let option_meta = instrument_meta_from_config(&config);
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
            option_kind: None,
            option_strike: None,
            option_underlying: None,
            data_path: Some(PathBuf::from("spy.csv")),
            data_format: Some(DataFormat::Ohlcv),
        });
        validate_instruments(&config, &instruments).unwrap();

        instruments.get_mut(&option).unwrap().option_exercise_style =
            Some(OptionExerciseStyle::American);
        let error = validate_instruments(&config, &instruments).unwrap_err();
        assert!(error.to_string().contains("European exercise style"));
    }
}
