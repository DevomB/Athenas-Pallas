//! Typed TOML loading for [`BacktestConfig`].

use std::path::{Path, PathBuf};

use rust_decimal::Decimal;
use serde::Deserialize;

use super::{
    parse_asset_class, parse_data_format, parse_day_expiry, parse_economics_mode,
    parse_oco_trigger, parse_option_exercise_style, parse_option_kind, parse_option_settlement,
    BacktestConfig, ExtraInstrument, FxFinancingSources, InstrumentEconomics, OptionEconomics,
    VariationMarginModel,
};
use crate::backtest::corp_actions::{CorpAction, CorpActionKind};
use crate::execution::{
    BorrowRecall, BorrowTerms, ExerciseShortfallPolicy, ScheduledAssignment, ShortMarginModel,
};
use crate::instrument::{Asset, InstrumentId};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    instrument: Option<InstrumentConfig>,
    backtest: Option<RunConfig>,
    balances: Option<Vec<BalanceConfig>>,
    instruments: Option<Vec<ExtraInstrumentConfig>>,
    strategy_parameters: Option<std::collections::HashMap<String, serde_json::Value>>,
    fee_bps: Option<DecimalValue>,
    slippage_bps: Option<DecimalValue>,
    corp_actions: Option<Vec<CorpActionConfig>>,
    roll_policy: Option<crate::instrument::DatedFuturesRollPolicy>,
    orders: Option<OrdersConfig>,
    short_selling: Option<ShortSellingConfig>,
    options: Option<OptionsConfig>,
    analytics: Option<AnalyticsFileConfig>,
    /// Top-level `economics = "permissive" | "strict"`.
    economics: Option<String>,
    futures: Option<FuturesFileConfig>,
    fx: Option<FxFileConfig>,
    risk: Option<RiskFileConfig>,
    research: Option<ResearchFileConfig>,
}

/// `[research]` table: research metrics/attribution report sections.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ResearchFileConfig {
    /// Emit the research metrics and attribution sections (default false for shape
    /// stability).
    metrics: Option<bool>,
}

/// `[risk]` table: risk report toggle, gross-exposure cap, stress scenarios.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RiskFileConfig {
    /// Emit the streaming `risk` report section (default false for shape stability).
    report: Option<bool>,
    /// Projected gross-exposure cap in reporting-currency units.
    max_gross_exposure: Option<DecimalValue>,
    /// `[[risk.stress]]` scenario rows.
    stress: Option<Vec<StressScenarioConfig>>,
}

/// One `[[risk.stress]]` row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StressScenarioConfig {
    name: String,
    spot_shift_pct: DecimalValue,
    vol_shift_abs: Option<f64>,
}

impl RiskFileConfig {
    fn apply(self, config: &mut BacktestConfig) -> crate::Result<()> {
        if let Some(value) = self.report {
            config.risk.report = value;
        }
        if let Some(value) = self.max_gross_exposure {
            config.risk.max_gross_exposure = Some(value.positive("risk.max_gross_exposure")?);
        }
        if let Some(rows) = self.stress {
            config.risk.stress = rows
                .into_iter()
                .map(|row| {
                    Ok(crate::metrics::StressScenario {
                        spot_shift_pct: row.spot_shift_pct.parse("risk.stress.spot_shift_pct")?,
                        vol_shift_abs: row.vol_shift_abs,
                        name: row.name,
                    })
                })
                .collect::<crate::Result<_>>()?;
        }
        super::validate_risk_settings(config)
    }
}

/// `[futures]` table: run-level dated-futures policies.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FuturesFileConfig {
    /// Only `daily_mark_settlement` is supported; any other value is an error.
    variation_margin: Option<String>,
}

/// `[fx]` table: run-level FX policies.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FxFileConfig {
    financing: Option<FxFinancingFileConfig>,
}

/// `[fx.financing]`: both sources are required together (rates are ANNUAL bps, act/360).
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FxFinancingFileConfig {
    long_rate_source: Option<String>,
    short_rate_source: Option<String>,
}

impl FxFinancingFileConfig {
    fn parse(self, base_dir: Option<&Path>) -> crate::Result<FxFinancingSources> {
        let (Some(long), Some(short)) = (self.long_rate_source, self.short_rate_source) else {
            return Err(invalid(
                "fx.financing",
                "requires long_rate_source and short_rate_source together \
                 (a lone rate is dead configuration)",
            ));
        };
        Ok(FxFinancingSources {
            long_rate_source: resolve_csv_source_label(
                "fx.financing.long_rate_source",
                &long,
                base_dir,
            )?,
            short_rate_source: resolve_csv_source_label(
                "fx.financing.short_rate_source",
                &short,
                base_dir,
            )?,
        })
    }
}

/// One `margin_tiers` row: `{ notional_ceiling, maintenance_rate }`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarginTierConfig {
    notional_ceiling: DecimalValue,
    maintenance_rate: DecimalValue,
}

/// Validate a `csv:<path>` source label and resolve its path against `base_dir`.
fn resolve_csv_source_label(
    field: &str,
    value: &str,
    base_dir: Option<&Path>,
) -> crate::Result<String> {
    let Some(path) = value.trim().strip_prefix("csv:") else {
        return Err(invalid(
            field,
            &format!("must be `csv:<path>`, got `{value}`"),
        ));
    };
    if path.is_empty() {
        return Err(invalid(field, "must name a csv path after `csv:`"));
    }
    Ok(format!("csv:{}", resolve_path(base_dir, path).display()))
}

/// `[analytics]` table: option analytics policy plus its sourced inputs (reporting only).
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AnalyticsFileConfig {
    enabled: Option<bool>,
    /// Only `crr_binomial` is supported; any other value is an error.
    american_model: Option<String>,
    crr_steps: Option<u32>,
    iv_tol: Option<f64>,
    iv_max_iter: Option<u32>,
    /// Only `linear_strike_nearest_expiry` is supported; any other value is an error.
    surface_interpolation: Option<String>,
    rate: Option<SourcedInputConfig>,
    div_yield: Option<SourcedInputConfig>,
    vol: Option<SourcedInputConfig>,
}

/// One sourced analytics input: an inline `{ value, source }` constant, or a `{ csv }`
/// `ts,value` series (the engine reads the LAST row at-or-before each evaluation ts).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourcedInputConfig {
    value: Option<DecimalValue>,
    source: Option<String>,
    csv: Option<String>,
}

impl SourcedInputConfig {
    /// Fail closed on every partial form: a value without a source, a source without a
    /// value, or a csv mixed with either.
    fn parse(
        self,
        field: &str,
        base_dir: Option<&Path>,
    ) -> crate::Result<crate::analytics::InputSource> {
        use crate::analytics::{AnalyticsConfig, InputSource};
        let named = |error: crate::analytics::InputError| crate::Error::Invalid(error.to_string());
        match (self.value, self.source, self.csv) {
            (Some(value), Some(source), None) => {
                InputSource::constant(field, value.finite_f64(field)?, &source).map_err(named)
            }
            (None, None, Some(csv)) => {
                let path = AnalyticsConfig::resolve_csv_path(base_dir, &csv);
                InputSource::from_csv_path(field, &path).map_err(named)
            }
            _ => Err(invalid(
                field,
                "must be either { value = ..., source = \"...\" } or { csv = \"path\" }",
            )),
        }
    }
}

impl AnalyticsFileConfig {
    fn apply(self, config: &mut BacktestConfig, base_dir: Option<&Path>) -> crate::Result<()> {
        let analytics = &mut config.analytics;
        if let Some(value) = self.enabled {
            analytics.enabled = value;
        }
        if let Some(value) = self.american_model {
            analytics.american_model = value;
        }
        if let Some(value) = self.crr_steps {
            analytics.crr_steps = value;
        }
        if let Some(value) = self.iv_tol {
            analytics.iv_tol = value;
        }
        if let Some(value) = self.iv_max_iter {
            analytics.iv_max_iter = value;
        }
        if let Some(value) = self.surface_interpolation {
            analytics.surface_interpolation = value;
        }
        if let Some(input) = self.rate {
            analytics.rate = Some(input.parse("analytics.rate", base_dir)?);
        }
        if let Some(input) = self.div_yield {
            analytics.div_yield = Some(input.parse("analytics.div_yield", base_dir)?);
        }
        if let Some(input) = self.vol {
            analytics.vol = Some(input.parse("analytics.vol", base_dir)?);
        }
        config
            .analytics
            .validate()
            .map_err(|error| crate::Error::Invalid(error.to_string()))
    }
}

/// `[options]` table: listed-option run policies.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OptionsConfig {
    /// Only `cash_settle_intrinsic` is supported; any other value is an error.
    exercise_shortfall: Option<String>,
    /// Explicit early-assignment schedule (`[[options.assignments]]`).
    assignments: Option<Vec<AssignmentConfig>>,
    /// Only `premium_plus_pct_underlying` is supported; omitting it keeps short options
    /// rejected (fail closed).
    short_margin_model: Option<String>,
    /// `a` parameter of the short-option margin model (default `0.20`).
    short_margin_a: Option<DecimalValue>,
    /// `b` parameter of the short-option margin model (default `0.10`).
    short_margin_b: Option<DecimalValue>,
    /// `legs_sequential_same_bar` (default) or `all_or_none_net_debit`.
    multi_leg: Option<String>,
}

/// One `[[options.assignments]]` row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignmentConfig {
    /// `exchange:symbol`
    instrument: String,
    /// `YYYY-MM-DD`
    date: String,
    qty: DecimalValue,
}

impl OptionsConfig {
    fn apply(self, config: &mut BacktestConfig) -> crate::Result<()> {
        if let Some(value) = self.exercise_shortfall {
            config.options.exercise_shortfall = ExerciseShortfallPolicy::parse(&value)
                .map_err(|error| invalid("options.exercise_shortfall", &error))?;
        }
        if let Some(rows) = self.assignments {
            config.options.assignments = rows
                .into_iter()
                .map(|row| {
                    Ok(ScheduledAssignment {
                        instrument: super::parse_instrument(&row.instrument)
                            .map_err(crate::Error::Invalid)?,
                        date: parse_config_date("options.assignments.date", &row.date)?,
                        qty: row.qty.positive("options.assignments.qty")?,
                    })
                })
                .collect::<crate::Result<_>>()?;
        }
        apply_short_option_margin(
            config,
            self.short_margin_model,
            self.short_margin_a,
            self.short_margin_b,
        )?;
        if let Some(value) = self.multi_leg.as_deref() {
            config.options.multi_leg = crate::execution::MultiLegPolicy::parse(value)
                .map_err(|error| invalid("options.multi_leg", &error))?;
        }
        Ok(())
    }
}

/// Short-option margin model plus its explicit `a`/`b` parameters; parameters without a
/// named model are dead configuration and fail closed.
fn apply_short_option_margin(
    config: &mut BacktestConfig,
    model: Option<String>,
    a: Option<DecimalValue>,
    b: Option<DecimalValue>,
) -> crate::Result<()> {
    let Some(model) = model else {
        if a.is_some() || b.is_some() {
            return Err(invalid(
                "options.short_margin_a/b",
                "require options.short_margin_model = \"premium_plus_pct_underlying\"",
            ));
        }
        return Ok(());
    };
    if !model
        .trim()
        .eq_ignore_ascii_case("premium_plus_pct_underlying")
    {
        return Err(invalid(
            "options.short_margin_model",
            &format!("unsupported `{model}`; only premium_plus_pct_underlying is supported"),
        ));
    }
    let defaults = crate::execution::ShortOptionMarginModel::default();
    let a = match a {
        Some(value) => value.rate("options.short_margin_a")?,
        None => defaults.a(),
    };
    let b = match b {
        Some(value) => value.rate("options.short_margin_b")?,
        None => defaults.b(),
    };
    config.options.short_margin =
        Some(crate::execution::ShortOptionMarginModel::PremiumPlusPctUnderlying { a, b });
    Ok(())
}

/// `[short_selling]` table: equity short-selling policy (fails closed on missing economics).
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ShortSellingConfig {
    enabled: Option<bool>,
    /// Only `reg_t_simple` is supported; any other value is an error.
    margin_model: Option<String>,
    initial_pct: Option<DecimalValue>,
    maintenance_pct: Option<DecimalValue>,
    /// Optional fallback borrow rate for symbols without a `[[short_selling.borrow]]`
    /// entry; omitting it means unknown symbols fail closed.
    general_collateral_rate_bps: Option<DecimalValue>,
    borrow: Option<Vec<BorrowTermsConfig>>,
}

/// One `[[short_selling.borrow]]` row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BorrowTermsConfig {
    /// `exchange:symbol`
    instrument: String,
    available_qty: Option<DecimalValue>,
    annual_rate_bps: DecimalValue,
    #[serde(default)]
    recalls: Vec<BorrowRecallConfig>,
}

/// One scheduled lender recall inside a borrow row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BorrowRecallConfig {
    /// `YYYY-MM-DD`
    date: String,
    qty: DecimalValue,
}

impl ShortSellingConfig {
    fn apply(self, config: &mut BacktestConfig) -> crate::Result<()> {
        let policy = &mut config.short_selling;
        if let Some(value) = self.enabled {
            policy.enabled = value;
        }
        if let Some(model) = self.margin_model {
            if !model.trim().eq_ignore_ascii_case("reg_t_simple") {
                return Err(invalid(
                    "short_selling.margin_model",
                    &format!("unsupported `{model}`; only reg_t_simple is supported"),
                ));
            }
        }
        let ShortMarginModel::RegTSimple {
            initial_pct,
            maintenance_pct,
        } = &mut policy.margin_model;
        if let Some(value) = self.initial_pct {
            *initial_pct = value.rate("short_selling.initial_pct")?;
        }
        if let Some(value) = self.maintenance_pct {
            *maintenance_pct = value.rate("short_selling.maintenance_pct")?;
        }
        if let Some(value) = self.general_collateral_rate_bps {
            policy.general_collateral = Some(BorrowTerms {
                available_qty: None,
                annual_rate_bps: value.nonnegative("short_selling.general_collateral_rate_bps")?,
                recalls: Vec::new(),
            });
        }
        if let Some(rows) = self.borrow {
            for row in rows {
                let instrument =
                    super::parse_instrument(&row.instrument).map_err(crate::Error::Invalid)?;
                let recalls = row
                    .recalls
                    .into_iter()
                    .map(|recall| {
                        Ok(BorrowRecall {
                            date: parse_config_date(
                                "short_selling.borrow.recalls.date",
                                &recall.date,
                            )?,
                            qty: recall.qty.positive("short_selling.borrow.recalls.qty")?,
                        })
                    })
                    .collect::<crate::Result<Vec<_>>>()?;
                policy.borrow.insert(
                    instrument,
                    BorrowTerms {
                        available_qty: parse_positive(
                            row.available_qty,
                            "short_selling.borrow.available_qty",
                        )?,
                        annual_rate_bps: row
                            .annual_rate_bps
                            .nonnegative("short_selling.borrow.annual_rate_bps")?,
                        recalls,
                    },
                );
            }
        }
        Ok(())
    }
}

/// `[orders]` table: order-lifecycle policies.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OrdersConfig {
    latency_bars: Option<u32>,
    oco_trigger: Option<String>,
    day_expiry: Option<String>,
}

impl OrdersConfig {
    fn apply(self, config: &mut BacktestConfig) -> crate::Result<()> {
        if let Some(value) = self.latency_bars {
            config.latency_bars = value;
        }
        if let Some(value) = self.oco_trigger {
            config.oco_trigger = parse_oco_trigger(&value).map_err(crate::Error::Invalid)?;
        }
        if let Some(value) = self.day_expiry {
            config.day_expiry = parse_day_expiry(&value).map_err(crate::Error::Invalid)?;
        }
        Ok(())
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InstrumentConfig {
    exchange: Option<String>,
    symbol: Option<String>,
    asset_class: Option<String>,
    lot_size: Option<DecimalValue>,
    tick_size: Option<DecimalValue>,
    contract_multiplier: Option<DecimalValue>,
    expiry: Option<String>,
    option_kind: Option<String>,
    option_strike: Option<DecimalValue>,
    option_underlying: Option<String>,
    option_exercise_style: Option<String>,
    option_settlement: Option<String>,
    option_deliverable_qty: Option<DecimalValue>,
    option_premium_currency: Option<String>,
    option_auto_exercise_threshold: Option<DecimalValue>,
    expiry_ts: Option<String>,
    expiry_time_utc: Option<String>,
    option_effective_ts: Option<String>,
    base_asset: Option<String>,
    quote_asset: Option<String>,
    funding_source: Option<String>,
    margin_maintenance_rate: Option<DecimalValue>,
    margin_tiers: Option<Vec<MarginTierConfig>>,
    liquidation_fee_bps: Option<DecimalValue>,
    /// Dated-futures settlement kind; only `cash` is supported (`physical` is a named
    /// config error).
    settlement: Option<String>,
}

/// Flat per-instrument derivative-economics fields shared by `[instrument]` and
/// `[[instruments]]` rows (per-instrument, matching how every other instrument economic is
/// configured; there is deliberately no global `[perp]` scope).
#[derive(Default)]
struct InstrumentEconomicsConfig {
    funding_source: Option<String>,
    margin_maintenance_rate: Option<DecimalValue>,
    margin_tiers: Option<Vec<MarginTierConfig>>,
    liquidation_fee_bps: Option<DecimalValue>,
    settlement: Option<String>,
}

impl InstrumentEconomicsConfig {
    /// Parse into typed [`InstrumentEconomics`]; `scope` names the TOML table in errors.
    fn parse(self, scope: &str, base_dir: Option<&Path>) -> crate::Result<InstrumentEconomics> {
        Ok(InstrumentEconomics {
            funding_source: self
                .funding_source
                .map(|value| {
                    resolve_csv_source_label(&format!("{scope}.funding_source"), &value, base_dir)
                })
                .transpose()?,
            margin_maintenance_rate: self
                .margin_maintenance_rate
                .map(|value| value.rate(&format!("{scope}.margin_maintenance_rate")))
                .transpose()?,
            margin_tiers: self
                .margin_tiers
                .unwrap_or_default()
                .into_iter()
                .map(|tier| {
                    Ok(crate::instrument::MarginTier {
                        notional_ceiling: tier
                            .notional_ceiling
                            .positive(&format!("{scope}.margin_tiers.notional_ceiling"))?,
                        maintenance_rate: tier
                            .maintenance_rate
                            .rate(&format!("{scope}.margin_tiers.maintenance_rate"))?,
                    })
                })
                .collect::<crate::Result<_>>()?,
            liquidation_fee_bps: self
                .liquidation_fee_bps
                .map(|value| value.nonnegative(&format!("{scope}.liquidation_fee_bps")))
                .transpose()?,
            futures_settlement: self
                .settlement
                .map(|value| {
                    crate::instrument::FuturesSettlement::parse(&value)
                        .map_err(|error| invalid(&format!("{scope}.settlement"), &error))
                })
                .transpose()?,
        })
    }
}

/// Flat option fields shared by `[instrument]` and `[[instruments]]` rows (collected out of
/// each table's serde struct because `deny_unknown_fields` forbids `flatten`).
///
/// Everything is explicit; the exact expiry instant comes from `expiry_ts = "RFC3339"` or
/// the legacy date-only `expiry` combined with `expiry_time_utc = "HH:MM:SS"`. A date alone
/// is rejected later by instrument validation.
#[derive(Default)]
struct OptionEconomicsConfig {
    option_kind: Option<String>,
    option_strike: Option<DecimalValue>,
    option_underlying: Option<String>,
    option_exercise_style: Option<String>,
    option_settlement: Option<String>,
    option_deliverable_qty: Option<DecimalValue>,
    option_premium_currency: Option<String>,
    option_auto_exercise_threshold: Option<DecimalValue>,
    /// Full RFC 3339 expiration instant (e.g. `2024-06-21T20:00:00Z`).
    expiry_ts: Option<String>,
    /// UTC expiry time-of-day combined with the date-only `expiry` field.
    expiry_time_utc: Option<String>,
    /// RFC 3339 instant this metadata snapshot became effective (defaults to the Unix
    /// epoch: statically configured for the whole run).
    option_effective_ts: Option<String>,
}

impl OptionEconomicsConfig {
    /// Parse into typed [`OptionEconomics`]; `scope` names the TOML table in errors.
    fn parse(self, scope: &str, expiry: Option<&str>) -> crate::Result<OptionEconomics> {
        let expiry_ts = resolve_expiry_ts(scope, self.expiry_ts, expiry, self.expiry_time_utc)?;
        Ok(OptionEconomics {
            kind: self
                .option_kind
                .map(|value| parse_option_kind(&value).map_err(crate::Error::Invalid))
                .transpose()?,
            strike: parse_positive(self.option_strike, &format!("{scope}.option_strike"))?,
            underlying: self
                .option_underlying
                .map(|value| super::parse_instrument(&value).map_err(crate::Error::Invalid))
                .transpose()?,
            exercise_style: self
                .option_exercise_style
                .map(|value| parse_option_exercise_style(&value).map_err(crate::Error::Invalid))
                .transpose()?,
            settlement: self
                .option_settlement
                .map(|value| parse_option_settlement(&value).map_err(crate::Error::Invalid))
                .transpose()?,
            deliverable_qty: parse_positive(
                self.option_deliverable_qty,
                &format!("{scope}.option_deliverable_qty"),
            )?,
            premium_currency: self
                .option_premium_currency
                .map(|value| {
                    let value = value.trim();
                    if value.is_empty() {
                        return Err(invalid(
                            &format!("{scope}.option_premium_currency"),
                            "must not be empty",
                        ));
                    }
                    Ok(Asset::new(value))
                })
                .transpose()?,
            auto_exercise_threshold: parse_positive(
                self.option_auto_exercise_threshold,
                &format!("{scope}.option_auto_exercise_threshold"),
            )?,
            expiry_ts,
            effective_ts: self
                .option_effective_ts
                .map(|value| parse_config_datetime(&format!("{scope}.option_effective_ts"), &value))
                .transpose()?,
        })
    }
}

/// Resolve the exact expiration instant from `expiry_ts`, or the date-only `expiry`
/// combined with `expiry_time_utc`. Setting both forms is a hard error (one source of
/// truth); a lone `expiry_time_utc` without a date is likewise rejected here.
fn resolve_expiry_ts(
    scope: &str,
    expiry_ts: Option<String>,
    expiry: Option<&str>,
    expiry_time_utc: Option<String>,
) -> crate::Result<Option<time::OffsetDateTime>> {
    match (expiry_ts, expiry_time_utc) {
        (Some(_), Some(_)) => Err(invalid(
            &format!("{scope}.expiry_ts"),
            "conflicts with expiry_time_utc; set expiry_ts alone or expiry plus expiry_time_utc",
        )),
        (Some(value), None) => {
            parse_config_datetime(&format!("{scope}.expiry_ts"), &value).map(Some)
        }
        (None, Some(time_of_day)) => {
            let Some(date) = expiry else {
                return Err(invalid(
                    &format!("{scope}.expiry_time_utc"),
                    "requires the date-only expiry field alongside it",
                ));
            };
            let date = parse_config_date(&format!("{scope}.expiry"), date)?;
            let format = time::format_description::parse_borrowed::<2>("[hour]:[minute]:[second]")
                .map_err(|error| crate::Error::Invalid(error.to_string()))?;
            let time_of_day = time::Time::parse(time_of_day.trim(), &format).map_err(|error| {
                invalid(
                    &format!("{scope}.expiry_time_utc"),
                    &format!("must be HH:MM:SS: {error}"),
                )
            })?;
            Ok(Some(date.with_time(time_of_day).assume_utc()))
        }
        (None, None) => Ok(None),
    }
}

/// Parse an RFC 3339 instant from config text.
fn parse_config_datetime(field: &str, value: &str) -> crate::Result<time::OffsetDateTime> {
    time::OffsetDateTime::parse(value.trim(), &time::format_description::well_known::Rfc3339)
        .map_err(|error| {
            invalid(
                field,
                &format!("must be RFC 3339 (e.g. 2024-06-21T20:00:00Z), got `{value}`: {error}"),
            )
        })
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunConfig {
    data: Option<String>,
    data_format: Option<String>,
    fee_bps: Option<DecimalValue>,
    slippage_bps: Option<DecimalValue>,
    half_spread_bps: Option<DecimalValue>,
    buy_and_hold_qty: Option<DecimalValue>,
    periods_per_year: Option<f64>,
    bar_interval: Option<String>,
    session_filter: Option<String>,
    auto_periods_per_year: Option<bool>,
    output: Option<String>,
    strategy: Option<String>,
    python: Option<String>,
    record_equity_curve: Option<bool>,
    risk_free_annual: Option<f64>,
    max_position_abs: Option<DecimalValue>,
    max_daily_loss_quote: Option<DecimalValue>,
    margin_initial_rate: Option<DecimalValue>,
    fee_schedule: Option<String>,
    maker_fee_bps: Option<DecimalValue>,
    taker_fee_bps: Option<DecimalValue>,
    max_bar_participation: Option<DecimalValue>,
    reporting_currency: Option<String>,
}

/// `[[corp_actions]]` row. The per-`type` payload fields are declared flat because serde
/// does not support `deny_unknown_fields` together with `flatten`; [`CorpActionConfig::parse`]
/// enforces that exactly the fields belonging to the declared `type` are present.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorpActionConfig {
    id: String,
    /// `exchange:symbol`
    instrument: String,
    /// `YYYY-MM-DD`
    ex_date: String,
    /// `cash_dividend`, `split`, `special_cash`, or `stock_dividend`.
    #[serde(rename = "type")]
    kind: String,
    amount_per_share: Option<DecimalValue>,
    numerator: Option<DecimalValue>,
    denominator: Option<DecimalValue>,
    shares_per_share: Option<DecimalValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BalanceConfig {
    asset: String,
    amount: DecimalValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExtraInstrumentConfig {
    exchange: String,
    symbol: String,
    #[serde(default = "default_asset_class")]
    asset_class: String,
    lot_size: Option<DecimalValue>,
    tick_size: Option<DecimalValue>,
    contract_multiplier: Option<DecimalValue>,
    expiry: Option<String>,
    margin_initial_rate: Option<DecimalValue>,
    option_kind: Option<String>,
    option_strike: Option<DecimalValue>,
    option_underlying: Option<String>,
    option_exercise_style: Option<String>,
    option_settlement: Option<String>,
    option_deliverable_qty: Option<DecimalValue>,
    option_premium_currency: Option<String>,
    option_auto_exercise_threshold: Option<DecimalValue>,
    expiry_ts: Option<String>,
    expiry_time_utc: Option<String>,
    option_effective_ts: Option<String>,
    funding_source: Option<String>,
    margin_maintenance_rate: Option<DecimalValue>,
    margin_tiers: Option<Vec<MarginTierConfig>>,
    liquidation_fee_bps: Option<DecimalValue>,
    settlement: Option<String>,
    data: Option<String>,
    data_format: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum DecimalValue {
    String(String),
    Integer(i64),
    Float(f64),
}

impl DecimalValue {
    fn parse(self, field: &str) -> crate::Result<Decimal> {
        let value = match self {
            Self::String(value) => value,
            Self::Integer(value) => value.to_string(),
            Self::Float(value) if value.is_finite() => value.to_string(),
            Self::Float(_) => return Err(invalid(field, "must be finite")),
        };
        value
            .parse()
            .map_err(|_| invalid(field, &format!("invalid decimal `{value}`")))
    }

    fn nonnegative(self, field: &str) -> crate::Result<Decimal> {
        let value = self.parse(field)?;
        if value < Decimal::ZERO {
            return Err(invalid(field, "must be nonnegative"));
        }
        Ok(value)
    }

    fn positive(self, field: &str) -> crate::Result<Decimal> {
        let value = self.parse(field)?;
        if value <= Decimal::ZERO {
            return Err(invalid(field, "must be positive"));
        }
        Ok(value)
    }

    /// Finite `f64` view for analytics inputs (string, integer, or float forms).
    fn finite_f64(self, field: &str) -> crate::Result<f64> {
        let value = match self {
            Self::String(value) => value
                .trim()
                .parse::<f64>()
                .map_err(|_| invalid(field, &format!("invalid number `{value}`")))?,
            Self::Integer(value) => value as f64,
            Self::Float(value) => value,
        };
        if !value.is_finite() {
            return Err(invalid(field, "must be finite"));
        }
        Ok(value)
    }

    fn rate(self, field: &str) -> crate::Result<Decimal> {
        let value = self.parse(field)?;
        if value <= Decimal::ZERO || value > Decimal::ONE {
            return Err(invalid(field, "must be greater than zero and at most one"));
        }
        Ok(value)
    }
}

impl BacktestConfig {
    /// Load settings from a TOML file into a new config.
    pub fn load_toml(path: &Path) -> crate::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::load_toml_text(&text, path.parent())
    }

    /// Load settings from TOML text, resolving relative paths against `base_dir`.
    pub fn load_toml_text(text: &str, base_dir: Option<&Path>) -> crate::Result<Self> {
        let mut config = Self::default();
        config.apply_toml_text(text, base_dir)?;
        Ok(config)
    }

    /// Merge TOML values into this config.
    pub fn apply_toml(&mut self, path: &Path) -> crate::Result<()> {
        let text = std::fs::read_to_string(path)?;
        self.apply_toml_text(&text, path.parent())
    }

    /// Merge TOML text, resolving relative paths against `base_dir`.
    pub fn apply_toml_text(&mut self, text: &str, base_dir: Option<&Path>) -> crate::Result<()> {
        let file: FileConfig =
            toml::from_str(text).map_err(|error| crate::Error::Invalid(error.to_string()))?;
        file.apply(self, base_dir)
    }
}

impl FileConfig {
    fn apply(mut self, config: &mut BacktestConfig, base_dir: Option<&Path>) -> crate::Result<()> {
        let fee_bps = resolve_dual_scope(
            "fee_bps",
            self.fee_bps.take(),
            self.backtest.as_mut().and_then(|run| run.fee_bps.take()),
        )?;
        let slippage_bps = resolve_dual_scope(
            "slippage_bps",
            self.slippage_bps.take(),
            self.backtest
                .as_mut()
                .and_then(|run| run.slippage_bps.take()),
        )?;
        if let Some(instrument) = self.instrument.take() {
            instrument.apply(config, base_dir)?;
        }
        if let Some(run) = self.backtest.take() {
            run.apply(config, base_dir)?;
        }
        if let Some(value) = fee_bps {
            config.fee_bps = value;
        }
        if let Some(value) = slippage_bps {
            config.slippage_bps = value;
        }
        if let Some(rows) = self.balances.take() {
            config.balances = parse_balances(rows)?;
        }
        if let Some(rows) = self.instruments.take() {
            config.extra_instruments = rows
                .into_iter()
                .map(|row| row.parse(base_dir))
                .collect::<crate::Result<_>>()?;
        }
        if let Some(parameters) = self.strategy_parameters.take() {
            config.strategy_parameters = parameters;
        }
        if let Some(rows) = self.corp_actions.take() {
            config.corp_actions = rows
                .into_iter()
                .map(CorpActionConfig::parse)
                .collect::<crate::Result<_>>()?;
        }
        if let Some(policy) = self.roll_policy.take() {
            policy.validate()?;
            config.roll_policy = Some(policy);
        }
        self.apply_policies(config, base_dir)
    }

    /// Run-policy tables: order lifecycle, short selling, options, analytics, economics
    /// mode, futures/fx policies, risk, and research reporting.
    fn apply_policies(
        &mut self,
        config: &mut BacktestConfig,
        base_dir: Option<&Path>,
    ) -> crate::Result<()> {
        if let Some(orders) = self.orders.take() {
            orders.apply(config)?;
        }
        if let Some(short_selling) = self.short_selling.take() {
            short_selling.apply(config)?;
        }
        if let Some(options) = self.options.take() {
            options.apply(config)?;
        }
        if let Some(analytics) = self.analytics.take() {
            analytics.apply(config, base_dir)?;
        }
        if let Some(value) = self.economics.take() {
            config.economics = parse_economics_mode(&value).map_err(crate::Error::Invalid)?;
        }
        if let Some(futures) = self.futures.take() {
            if let Some(value) = futures.variation_margin {
                config.futures_variation_margin =
                    Some(VariationMarginModel::parse(&value).map_err(crate::Error::Invalid)?);
            }
        }
        if let Some(fx) = self.fx.take() {
            if let Some(financing) = fx.financing {
                config.fx_financing = Some(financing.parse(base_dir)?);
            }
        }
        if let Some(risk) = self.risk.take() {
            risk.apply(config)?;
        }
        if let Some(research) = self.research.take() {
            if let Some(value) = research.metrics {
                config.research.metrics = value;
            }
        }
        Ok(())
    }
}

impl InstrumentConfig {
    fn apply(self, config: &mut BacktestConfig, base_dir: Option<&Path>) -> crate::Result<()> {
        match (self.exchange, self.symbol) {
            (Some(exchange), Some(symbol)) => {
                config.instrument = InstrumentId::new(exchange, symbol);
            }
            (None, None) => {}
            _ => {
                return Err(invalid(
                    "instrument",
                    "exchange and symbol must be set together",
                ))
            }
        }
        if let Some(value) = self.asset_class {
            config.asset_class = parse_asset_class(&value).map_err(crate::Error::Invalid)?;
        }
        if let Some(value) = self.lot_size {
            config.lot_size = Some(value.positive("instrument.lot_size")?);
        }
        if let Some(value) = self.tick_size {
            config.tick_size = Some(value.positive("instrument.tick_size")?);
        }
        if let Some(value) = self.contract_multiplier {
            config.contract_multiplier = Some(value.positive("instrument.contract_multiplier")?);
        }
        if self.expiry.is_some() {
            config.expiry = self.expiry;
        }
        let option = OptionEconomicsConfig {
            option_kind: self.option_kind,
            option_strike: self.option_strike,
            option_underlying: self.option_underlying,
            option_exercise_style: self.option_exercise_style,
            option_settlement: self.option_settlement,
            option_deliverable_qty: self.option_deliverable_qty,
            option_premium_currency: self.option_premium_currency,
            option_auto_exercise_threshold: self.option_auto_exercise_threshold,
            expiry_ts: self.expiry_ts,
            expiry_time_utc: self.expiry_time_utc,
            option_effective_ts: self.option_effective_ts,
        }
        .parse("instrument", config.expiry.as_deref())?;
        config.option.merge_from(option);
        let economics = InstrumentEconomicsConfig {
            funding_source: self.funding_source,
            margin_maintenance_rate: self.margin_maintenance_rate,
            margin_tiers: self.margin_tiers,
            liquidation_fee_bps: self.liquidation_fee_bps,
            settlement: self.settlement,
        }
        .parse("instrument", base_dir)?;
        // Field-wise merge, mirroring how scalar TOML settings compose across files.
        let target = &mut config.instrument_economics;
        if economics.funding_source.is_some() {
            target.funding_source = economics.funding_source;
        }
        if economics.margin_maintenance_rate.is_some() {
            target.margin_maintenance_rate = economics.margin_maintenance_rate;
        }
        if !economics.margin_tiers.is_empty() {
            target.margin_tiers = economics.margin_tiers;
        }
        if economics.liquidation_fee_bps.is_some() {
            target.liquidation_fee_bps = economics.liquidation_fee_bps;
        }
        if economics.futures_settlement.is_some() {
            target.futures_settlement = economics.futures_settlement;
        }
        if self.base_asset.is_some() {
            config.base_asset = self.base_asset;
        }
        if self.quote_asset.is_some() {
            config.quote_asset = self.quote_asset;
        }
        Ok(())
    }
}

impl RunConfig {
    fn apply(mut self, config: &mut BacktestConfig, base_dir: Option<&Path>) -> crate::Result<()> {
        apply_timing(config, &self)?;
        if let Some(path) = self.data.take() {
            config.data_path = resolve_path(base_dir, &path);
        }
        if let Some(value) = self.data_format.take() {
            config.data_format = parse_data_format(&value).map_err(crate::Error::Invalid)?;
        }
        apply_costs(
            config,
            self.fee_bps.take(),
            self.slippage_bps.take(),
            self.half_spread_bps.take(),
        )?;
        if let Some(value) = self.buy_and_hold_qty.take() {
            config.buy_and_hold_qty = Some(value.positive("backtest.buy_and_hold_qty")?);
        }
        apply_paths(
            config,
            base_dir,
            self.output.take(),
            self.strategy.take(),
            self.python.take(),
        );
        if let Some(value) = self.record_equity_curve {
            config.record_equity_curve = value;
        }
        if let Some(value) = self.reporting_currency.take() {
            let value = value.trim();
            if value.is_empty() {
                return Err(invalid("backtest.reporting_currency", "must not be empty"));
            }
            config.reporting_currency = Some(Asset::new(value));
        }
        self.apply_risk_limits(config)?;
        self.apply_fee_schedule(config)?;
        Ok(())
    }

    /// Range-checked risk knobs: risk-free rate, position/loss caps, margin rate.
    fn apply_risk_limits(&mut self, config: &mut BacktestConfig) -> crate::Result<()> {
        if let Some(value) = self.risk_free_annual {
            if !value.is_finite() {
                return Err(invalid("backtest.risk_free_annual", "must be finite"));
            }
            config.risk_free_annual = value;
        }
        if let Some(value) = self.max_position_abs.take() {
            config.max_position_abs = Some(value.positive("backtest.max_position_abs")?);
        }
        if let Some(value) = self.max_daily_loss_quote.take() {
            config.max_daily_loss_quote = Some(value.positive("backtest.max_daily_loss_quote")?);
        }
        if let Some(value) = self.margin_initial_rate.take() {
            config.margin_initial_rate = Some(value.rate("backtest.margin_initial_rate")?);
        }
        Ok(())
    }

    /// Named fee schedule plus maker/taker rates and the bar-participation cap.
    fn apply_fee_schedule(&mut self, config: &mut BacktestConfig) -> crate::Result<()> {
        if let Some(value) = self.fee_schedule.take() {
            config.fee_schedule = value;
        }
        if let Some(value) = self.maker_fee_bps.take() {
            config.maker_fee_bps = Some(value.nonnegative("backtest.maker_fee_bps")?);
        }
        if let Some(value) = self.taker_fee_bps.take() {
            config.taker_fee_bps = Some(value.nonnegative("backtest.taker_fee_bps")?);
        }
        if let Some(value) = self.max_bar_participation.take() {
            config.max_bar_participation = Some(value.positive("backtest.max_bar_participation")?);
        }
        Ok(())
    }
}

impl CorpActionConfig {
    fn parse(self) -> crate::Result<CorpAction> {
        let instrument =
            super::parse_instrument(&self.instrument).map_err(crate::Error::Invalid)?;
        let ex_date = parse_ex_date(&self.ex_date)?;
        let kind = match self.kind.as_str() {
            "cash_dividend" => CorpActionKind::CashDividend {
                amount_per_share: self
                    .require_field(&self.amount_per_share, "amount_per_share")?
                    .positive("corp_actions.amount_per_share")?,
            },
            "split" => CorpActionKind::Split {
                numerator: self
                    .require_field(&self.numerator, "numerator")?
                    .positive("corp_actions.numerator")?,
                denominator: self
                    .require_field(&self.denominator, "denominator")?
                    .positive("corp_actions.denominator")?,
            },
            "special_cash" => CorpActionKind::SpecialCash {
                amount_per_share: self
                    .require_field(&self.amount_per_share, "amount_per_share")?
                    .positive("corp_actions.amount_per_share")?,
            },
            "stock_dividend" => CorpActionKind::StockDividend {
                shares_per_share: self
                    .require_field(&self.shares_per_share, "shares_per_share")?
                    .positive("corp_actions.shares_per_share")?,
            },
            other => {
                return Err(crate::Error::Invalid(format!(
                    "corp_actions.type `{other}` is not supported; use cash_dividend, split, \
                     special_cash, or stock_dividend"
                )))
            }
        };
        self.reject_foreign_fields()?;
        Ok(CorpAction {
            id: self.id,
            instrument,
            ex_date,
            kind,
        })
    }

    fn require_field(
        &self,
        value: &Option<DecimalValue>,
        name: &str,
    ) -> crate::Result<DecimalValue> {
        value.clone().ok_or_else(|| {
            crate::Error::Invalid(format!(
                "corp_actions.{name} is required for type `{}`",
                self.kind
            ))
        })
    }

    /// Reject payload fields that do not belong to the declared `type` (the strictness
    /// `deny_unknown_fields` cannot provide across the flat payload columns).
    fn reject_foreign_fields(&self) -> crate::Result<()> {
        let allowed: &[&str] = match self.kind.as_str() {
            "cash_dividend" | "special_cash" => &["amount_per_share"],
            "split" => &["numerator", "denominator"],
            "stock_dividend" => &["shares_per_share"],
            _ => &[],
        };
        for (name, present) in [
            ("amount_per_share", self.amount_per_share.is_some()),
            ("numerator", self.numerator.is_some()),
            ("denominator", self.denominator.is_some()),
            ("shares_per_share", self.shares_per_share.is_some()),
        ] {
            if present && !allowed.contains(&name) {
                return Err(crate::Error::Invalid(format!(
                    "corp_actions.{name} does not apply to type `{}`",
                    self.kind
                )));
            }
        }
        Ok(())
    }
}

fn parse_ex_date(value: &str) -> crate::Result<time::Date> {
    parse_config_date("corp_actions.ex_date", value)
}

fn parse_config_date(field: &str, value: &str) -> crate::Result<time::Date> {
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")
        .map_err(|error| crate::Error::Invalid(error.to_string()))?;
    time::Date::parse(value.trim(), &format).map_err(|error| {
        crate::Error::Invalid(format!(
            "{field} must be YYYY-MM-DD (got `{value}`): {error}"
        ))
    })
}

impl ExtraInstrumentConfig {
    fn parse(self, base_dir: Option<&Path>) -> crate::Result<ExtraInstrument> {
        let option = OptionEconomicsConfig {
            option_kind: self.option_kind,
            option_strike: self.option_strike,
            option_underlying: self.option_underlying,
            option_exercise_style: self.option_exercise_style,
            option_settlement: self.option_settlement,
            option_deliverable_qty: self.option_deliverable_qty,
            option_premium_currency: self.option_premium_currency,
            option_auto_exercise_threshold: self.option_auto_exercise_threshold,
            expiry_ts: self.expiry_ts,
            expiry_time_utc: self.expiry_time_utc,
            option_effective_ts: self.option_effective_ts,
        }
        .parse("instruments", self.expiry.as_deref())?;
        let economics = InstrumentEconomicsConfig {
            funding_source: self.funding_source,
            margin_maintenance_rate: self.margin_maintenance_rate,
            margin_tiers: self.margin_tiers,
            liquidation_fee_bps: self.liquidation_fee_bps,
            settlement: self.settlement,
        }
        .parse("instruments", base_dir)?;
        Ok(ExtraInstrument {
            instrument: InstrumentId::new(self.exchange, self.symbol),
            asset_class: parse_asset_class(&self.asset_class).map_err(crate::Error::Invalid)?,
            lot_size: parse_positive(self.lot_size, "instruments.lot_size")?,
            tick_size: parse_positive(self.tick_size, "instruments.tick_size")?,
            contract_multiplier: parse_positive(
                self.contract_multiplier,
                "instruments.contract_multiplier",
            )?,
            expiry: self.expiry,
            margin_initial_rate: self
                .margin_initial_rate
                .map(|value| value.rate("instruments.margin_initial_rate"))
                .transpose()?,
            option,
            economics,
            data_path: self.data.map(|path| resolve_path(base_dir, &path)),
            data_format: self
                .data_format
                .map(|value| parse_data_format(&value).map_err(crate::Error::Invalid))
                .transpose()?,
        })
    }
}

fn apply_costs(
    config: &mut BacktestConfig,
    fee: Option<DecimalValue>,
    slippage: Option<DecimalValue>,
    spread: Option<DecimalValue>,
) -> crate::Result<()> {
    if let Some(value) = fee {
        config.fee_bps = value.nonnegative("backtest.fee_bps")?;
    }
    if let Some(value) = slippage {
        config.slippage_bps = value.nonnegative("backtest.slippage_bps")?;
    }
    if let Some(value) = spread {
        config.half_spread_bps = value.nonnegative("backtest.half_spread_bps")?;
    }
    Ok(())
}

/// `fee_bps`/`slippage_bps` are accepted at the document root and under `[backtest]` (the
/// canonical scope). Equal values coexist; different values are a hard config error instead
/// of one scope silently winning.
fn resolve_dual_scope(
    name: &str,
    root: Option<DecimalValue>,
    scoped: Option<DecimalValue>,
) -> crate::Result<Option<Decimal>> {
    let root = root.map(|value| value.nonnegative(name)).transpose()?;
    let scoped = scoped
        .map(|value| value.nonnegative(&format!("backtest.{name}")))
        .transpose()?;
    match (root, scoped) {
        (Some(root), Some(scoped)) if root != scoped => Err(crate::Error::Invalid(format!(
            "conflicting {name}: document root sets {root} but [backtest].{name} sets {scoped}; \
             set it once under [backtest] (the canonical scope)"
        ))),
        (root, scoped) => Ok(scoped.or(root)),
    }
}

fn apply_timing(config: &mut BacktestConfig, run: &RunConfig) -> crate::Result<()> {
    if let Some(value) = run.periods_per_year {
        if !value.is_finite() || value <= 0.0 {
            return Err(invalid(
                "backtest.periods_per_year",
                "must be positive and finite",
            ));
        }
        config.periods_per_year = value;
        config.auto_periods_per_year = false;
    }
    if let Some(value) = &run.bar_interval {
        config.bar_interval = Some(value.clone());
    }
    if let Some(value) = &run.session_filter {
        config.session_filter = Some(value.clone());
    }
    if let Some(value) = run.auto_periods_per_year {
        config.auto_periods_per_year = value;
    }
    Ok(())
}

fn apply_paths(
    config: &mut BacktestConfig,
    base_dir: Option<&Path>,
    output: Option<String>,
    strategy: Option<String>,
    python: Option<String>,
) {
    if let Some(path) = output {
        config.output_path = Some(resolve_path(base_dir, &path));
    }
    if let Some(path) = strategy {
        config.strategy_path = Some(resolve_path(base_dir, &path));
    }
    if let Some(value) = python {
        config.python_exe = value;
    }
}

fn parse_balances(
    rows: Vec<BalanceConfig>,
) -> crate::Result<std::collections::HashMap<Asset, Decimal>> {
    rows.into_iter()
        .map(|row| {
            let amount = row.amount.nonnegative("balances.amount")?;
            Ok((Asset::new(row.asset), amount))
        })
        .collect()
}

fn parse_positive(value: Option<DecimalValue>, field: &str) -> crate::Result<Option<Decimal>> {
    value.map(|value| value.positive(field)).transpose()
}

fn resolve_path(base_dir: Option<&Path>, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else if let Some(base) = base_dir {
        base.join(path)
    } else {
        path
    }
}

fn invalid(field: &str, message: &str) -> crate::Error {
    crate::Error::Invalid(format!("{field} {message}"))
}

fn default_asset_class() -> String {
    "crypto".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_fields() {
        let error = toml::from_str::<FileConfig>("[backtest]\nfeee_bps = 1")
            .err()
            .expect("unknown field should fail");
        assert!(error.to_string().contains("feee_bps"));
    }

    #[test]
    fn rejects_invalid_decimal() {
        let value = DecimalValue::String("ten".into());
        assert!(value.parse("fee_bps").is_err());
    }

    #[test]
    fn corp_action_rows_parse_for_every_type() {
        let config = BacktestConfig::load_toml_text(
            r#"
            [[corp_actions]]
            id = "div-1"
            instrument = "test:EXAMPLE"
            ex_date = "2024-03-15"
            type = "cash_dividend"
            amount_per_share = "0.25"

            [[corp_actions]]
            id = "split-1"
            instrument = "test:EXAMPLE"
            ex_date = "2024-06-01"
            type = "split"
            numerator = "2"
            denominator = "1"

            [[corp_actions]]
            id = "special-1"
            instrument = "test:EXAMPLE"
            ex_date = "2024-07-01"
            type = "special_cash"
            amount_per_share = "1.50"

            [[corp_actions]]
            id = "stockdiv-1"
            instrument = "test:EXAMPLE"
            ex_date = "2024-08-01"
            type = "stock_dividend"
            shares_per_share = "0.1"
            "#,
            None,
        )
        .unwrap();
        assert_eq!(config.corp_actions.len(), 4);
        assert!(matches!(
            config.corp_actions[1].kind,
            CorpActionKind::Split { .. }
        ));
    }

    #[test]
    fn corp_action_rejects_missing_payload_and_foreign_fields() {
        let missing = BacktestConfig::load_toml_text(
            "[[corp_actions]]\nid = \"x\"\ninstrument = \"test:EXAMPLE\"\n\
             ex_date = \"2024-03-15\"\ntype = \"split\"\nnumerator = \"2\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("denominator"), "{missing}");

        let foreign = BacktestConfig::load_toml_text(
            "[[corp_actions]]\nid = \"x\"\ninstrument = \"test:EXAMPLE\"\n\
             ex_date = \"2024-03-15\"\ntype = \"split\"\nnumerator = \"2\"\n\
             denominator = \"1\"\namount_per_share = \"0.25\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(foreign.contains("amount_per_share"), "{foreign}");

        let unknown_type = BacktestConfig::load_toml_text(
            "[[corp_actions]]\nid = \"x\"\ninstrument = \"test:EXAMPLE\"\n\
             ex_date = \"2024-03-15\"\ntype = \"merger\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(unknown_type.contains("merger"), "{unknown_type}");
    }

    #[test]
    fn reporting_currency_parses_and_rejects_empty() {
        let config =
            BacktestConfig::load_toml_text("[backtest]\nreporting_currency = \"USD\"\n", None)
                .unwrap();
        assert_eq!(config.reporting_currency, Some(Asset::new("USD")));

        let error =
            BacktestConfig::load_toml_text("[backtest]\nreporting_currency = \" \"\n", None)
                .unwrap_err()
                .to_string();
        assert!(error.contains("reporting_currency"), "{error}");
    }

    #[test]
    fn orders_table_parses_lifecycle_policies() {
        let config = BacktestConfig::load_toml_text(
            "[orders]\nlatency_bars = 2\noco_trigger = \"first_fill\"\nday_expiry = \"day_session\"\n",
            None,
        )
        .unwrap();
        assert_eq!(config.latency_bars, 2);
        assert_eq!(config.oco_trigger, crate::execution::OcoTrigger::FirstFill);
        assert_eq!(config.day_expiry, super::super::DayExpiryMode::DaySession);

        let error = BacktestConfig::load_toml_text("[orders]\noco_trigger = \"any\"\n", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("oco_trigger"), "{error}");
    }

    #[test]
    fn short_selling_table_parses_policy_and_fails_closed_on_unknown_model() {
        let config = BacktestConfig::load_toml_text(
            concat!(
                "[short_selling]\n",
                "enabled = true\n",
                "margin_model = \"reg_t_simple\"\n",
                "initial_pct = \"0.5\"\n",
                "maintenance_pct = \"0.3\"\n",
                "general_collateral_rate_bps = \"50\"\n",
                "[[short_selling.borrow]]\n",
                "instrument = \"XNAS:AAPL\"\n",
                "available_qty = \"10000\"\n",
                "annual_rate_bps = \"30\"\n",
                "recalls = [{ date = \"2024-03-15\", qty = \"5000\" }]\n",
            ),
            None,
        )
        .unwrap();
        let policy = &config.short_selling;
        assert!(policy.enabled);
        assert_eq!(policy.margin_model.name(), "reg_t_simple");
        assert_eq!(policy.margin_model.initial_pct(), Decimal::new(5, 1));
        assert_eq!(policy.margin_model.maintenance_pct(), Decimal::new(3, 1));
        assert_eq!(
            policy.general_collateral.as_ref().unwrap().annual_rate_bps,
            Decimal::from(50u64)
        );
        let terms = policy
            .borrow
            .get(&InstrumentId::new("XNAS", "AAPL"))
            .unwrap();
        assert_eq!(terms.available_qty, Some(Decimal::from(10_000u64)));
        assert_eq!(terms.annual_rate_bps, Decimal::from(30u64));
        assert_eq!(terms.recalls.len(), 1);
        assert_eq!(terms.recalls[0].date, time::macros::date!(2024 - 03 - 15));
        assert_eq!(terms.recalls[0].qty, Decimal::from(5_000u64));

        // Defaults stay disabled with no fallback: missing economics fail closed.
        let default_config = BacktestConfig::load_toml_text("", None).unwrap();
        assert!(!default_config.short_selling.enabled);
        assert!(default_config.short_selling.general_collateral.is_none());

        let error = BacktestConfig::load_toml_text(
            "[short_selling]\nmargin_model = \"portfolio_margin\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("only reg_t_simple is supported"), "{error}");

        let error = BacktestConfig::load_toml_text(
            "[short_selling]\n[[short_selling.borrow]]\ninstrument = \"XNAS:AAPL\"\nannual_rate_bps = \"30\"\nrecalls = [{ date = \"03/15/2024\", qty = \"1\" }]\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("must be YYYY-MM-DD"), "{error}");
    }

    #[test]
    fn option_economics_parse_from_toml_with_explicit_expiry_instant() {
        let config = BacktestConfig::load_toml_text(
            concat!(
                "[instrument]\n",
                "exchange = \"test\"\n",
                "symbol = \"SPY_C500\"\n",
                "asset_class = \"option\"\n",
                "contract_multiplier = \"100\"\n",
                "option_kind = \"call\"\n",
                "option_strike = \"500\"\n",
                "option_underlying = \"test:SPY\"\n",
                "option_exercise_style = \"european\"\n",
                "option_settlement = \"physical\"\n",
                "option_deliverable_qty = \"100\"\n",
                "option_premium_currency = \"USD\"\n",
                "option_auto_exercise_threshold = \"0.01\"\n",
                "expiry_ts = \"2024-06-21T20:00:00Z\"\n",
            ),
            None,
        )
        .unwrap();
        let option = &config.option;
        assert_eq!(option.kind, Some(crate::instrument::OptionKind::Call));
        assert_eq!(option.strike, Some(Decimal::from(500u64)));
        assert_eq!(option.underlying, Some(InstrumentId::new("test", "SPY")));
        assert_eq!(
            option.exercise_style,
            Some(crate::instrument::OptionExerciseStyle::European)
        );
        assert_eq!(
            option.settlement,
            Some(crate::instrument::OptionSettlement::Physical)
        );
        assert_eq!(option.deliverable_qty, Some(Decimal::from(100u64)));
        assert_eq!(option.premium_currency, Some(Asset::new("USD")));
        assert_eq!(option.auto_exercise_threshold, Some(Decimal::new(1, 2)));
        assert_eq!(
            option.expiry_ts,
            Some(time::macros::datetime!(2024-06-21 20:00:00 UTC))
        );

        // Legacy date-only expiry combines with the required expiry_time_utc.
        let combined = BacktestConfig::load_toml_text(
            "[instrument]\nexpiry = \"2024-06-21\"\nexpiry_time_utc = \"20:00:00\"\n",
            None,
        )
        .unwrap();
        assert_eq!(
            combined.option.expiry_ts,
            Some(time::macros::datetime!(2024-06-21 20:00:00 UTC))
        );

        let conflicting = BacktestConfig::load_toml_text(
            "[instrument]\nexpiry_ts = \"2024-06-21T20:00:00Z\"\nexpiry_time_utc = \"20:00:00\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            conflicting.contains("conflicts with expiry_time_utc"),
            "{conflicting}"
        );

        let dangling_time =
            BacktestConfig::load_toml_text("[instrument]\nexpiry_time_utc = \"20:00:00\"\n", None)
                .unwrap_err()
                .to_string();
        assert!(
            dangling_time.contains("requires the date-only expiry"),
            "{dangling_time}"
        );

        let bad_style = BacktestConfig::load_toml_text(
            "[instrument]\noption_exercise_style = \"bermudan\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(bad_style.contains("european or american"), "{bad_style}");
    }

    #[test]
    fn analytics_table_parses_sourced_inputs_and_fails_closed() {
        let config = BacktestConfig::load_toml_text(
            concat!(
                "[analytics]\n",
                "enabled = true\n",
                "crr_steps = 500\n",
                "rate = { value = \"0.05\", source = \"manual:fomc-2024\" }\n",
                "div_yield = { value = 0.0, source = \"manual:none\" }\n",
                "vol = { value = 0.2, source = \"manual:desk\" }\n",
            ),
            None,
        )
        .unwrap();
        let analytics = &config.analytics;
        assert!(analytics.enabled);
        assert_eq!(analytics.crr_steps, 500);
        assert_eq!(analytics.american_model, "crr_binomial");
        assert_eq!(
            analytics.surface_interpolation,
            "linear_strike_nearest_expiry"
        );
        let rate = analytics
            .rate
            .as_ref()
            .unwrap()
            .resolve_at(time::OffsetDateTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(rate.value, 0.05);
        assert_eq!(rate.source, "manual:fomc-2024");

        // Defaults stay disabled with no inputs configured.
        let defaults = BacktestConfig::load_toml_text("", None).unwrap();
        assert!(!defaults.analytics.enabled);
        assert!(defaults.analytics.rate.is_none());

        // Enabled without a sourced rate fails closed at load with a named error.
        let error = BacktestConfig::load_toml_text("[analytics]\nenabled = true\n", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("analytics.rate"), "{error}");

        // A value without a source label is dead provenance and fails closed.
        let error =
            BacktestConfig::load_toml_text("[analytics]\nrate = { value = \"0.05\" }\n", None)
                .unwrap_err()
                .to_string();
        assert!(error.contains("analytics.rate"), "{error}");
        assert!(error.contains("source"), "{error}");

        // A missing CSV fails closed at load, not at first evaluation.
        let error = BacktestConfig::load_toml_text(
            "[analytics]\nrate = { csv = \"definitely/missing.csv\" }\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("cannot read"), "{error}");

        // Unsupported names are hard errors, never silently ignored.
        let error = BacktestConfig::load_toml_text(
            "[analytics]\nsurface_interpolation = \"cubic_spline\"\n",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("linear_strike_nearest_expiry"), "{error}");
    }

    #[test]
    fn toml_text_resolves_paths_from_supplied_directory() {
        let base = Path::new("catalog");
        let config = BacktestConfig::load_toml_text(
            "[backtest]\ndata = \"bars.csv\"\nstrategy = \"strategy.py\"\n",
            Some(base),
        )
        .unwrap();

        assert_eq!(config.data_path, base.join("bars.csv"));
        assert_eq!(
            config.strategy_path.as_deref(),
            Some(base.join("strategy.py").as_path())
        );
    }
}
