//! Typed TOML loading for [`BacktestConfig`].

use std::path::{Path, PathBuf};

use rust_decimal::Decimal;
use serde::Deserialize;

use super::{
    parse_asset_class, parse_data_format, parse_day_expiry, parse_oco_trigger, parse_option_kind,
    BacktestConfig, ExtraInstrument,
};
use crate::backtest::corp_actions::{CorpAction, CorpActionKind};
use crate::execution::{BorrowRecall, BorrowTerms, ShortMarginModel};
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
    base_asset: Option<String>,
    quote_asset: Option<String>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorpActionConfig {
    id: String,
    /// `exchange:symbol`
    instrument: String,
    /// `YYYY-MM-DD`
    ex_date: String,
    #[serde(flatten)]
    kind: CorpActionKindConfig,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CorpActionKindConfig {
    CashDividend {
        amount_per_share: DecimalValue,
    },
    Split {
        numerator: DecimalValue,
        denominator: DecimalValue,
    },
    SpecialCash {
        amount_per_share: DecimalValue,
    },
    StockDividend {
        shares_per_share: DecimalValue,
    },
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
    data: Option<String>,
    data_format: Option<String>,
}

#[derive(Deserialize)]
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
        if let Some(instrument) = self.instrument {
            instrument.apply(config)?;
        }
        if let Some(run) = self.backtest {
            run.apply(config, base_dir)?;
        }
        if let Some(value) = fee_bps {
            config.fee_bps = value;
        }
        if let Some(value) = slippage_bps {
            config.slippage_bps = value;
        }
        if let Some(rows) = self.balances {
            config.balances = parse_balances(rows)?;
        }
        if let Some(rows) = self.instruments {
            config.extra_instruments = rows
                .into_iter()
                .map(|row| row.parse(base_dir))
                .collect::<crate::Result<_>>()?;
        }
        if let Some(parameters) = self.strategy_parameters {
            config.strategy_parameters = parameters;
        }
        if let Some(rows) = self.corp_actions {
            config.corp_actions = rows
                .into_iter()
                .map(CorpActionConfig::parse)
                .collect::<crate::Result<_>>()?;
        }
        if let Some(policy) = self.roll_policy {
            policy.validate()?;
            config.roll_policy = Some(policy);
        }
        if let Some(orders) = self.orders {
            orders.apply(config)?;
        }
        if let Some(short_selling) = self.short_selling {
            short_selling.apply(config)?;
        }
        Ok(())
    }
}

impl InstrumentConfig {
    fn apply(self, config: &mut BacktestConfig) -> crate::Result<()> {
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
        apply_option_economics(
            config,
            self.option_kind,
            self.option_strike,
            self.option_underlying,
        )?;
        if self.base_asset.is_some() {
            config.base_asset = self.base_asset;
        }
        if self.quote_asset.is_some() {
            config.quote_asset = self.quote_asset;
        }
        Ok(())
    }
}

/// Parsed option right/strike/underlying; completeness is enforced later by instrument
/// validation, not here.
fn apply_option_economics(
    config: &mut BacktestConfig,
    kind: Option<String>,
    strike: Option<DecimalValue>,
    underlying: Option<String>,
) -> crate::Result<()> {
    if let Some(value) = kind {
        config.option_kind = Some(parse_option_kind(&value).map_err(crate::Error::Invalid)?);
    }
    if let Some(value) = strike {
        config.option_strike = Some(value.positive("instrument.option_strike")?);
    }
    if let Some(value) = underlying {
        config.option_underlying =
            Some(super::parse_instrument(&value).map_err(crate::Error::Invalid)?);
    }
    Ok(())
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
        let kind = match self.kind {
            CorpActionKindConfig::CashDividend { amount_per_share } => {
                CorpActionKind::CashDividend {
                    amount_per_share: amount_per_share.positive("corp_actions.amount_per_share")?,
                }
            }
            CorpActionKindConfig::Split {
                numerator,
                denominator,
            } => CorpActionKind::Split {
                numerator: numerator.positive("corp_actions.numerator")?,
                denominator: denominator.positive("corp_actions.denominator")?,
            },
            CorpActionKindConfig::SpecialCash { amount_per_share } => CorpActionKind::SpecialCash {
                amount_per_share: amount_per_share.positive("corp_actions.amount_per_share")?,
            },
            CorpActionKindConfig::StockDividend { shares_per_share } => {
                CorpActionKind::StockDividend {
                    shares_per_share: shares_per_share.positive("corp_actions.shares_per_share")?,
                }
            }
        };
        Ok(CorpAction {
            id: self.id,
            instrument,
            ex_date,
            kind,
        })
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
            option_kind: self
                .option_kind
                .map(|value| parse_option_kind(&value).map_err(crate::Error::Invalid))
                .transpose()?,
            option_strike: parse_positive(self.option_strike, "instruments.option_strike")?,
            option_underlying: self
                .option_underlying
                .map(|value| super::parse_instrument(&value).map_err(crate::Error::Invalid))
                .transpose()?,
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
