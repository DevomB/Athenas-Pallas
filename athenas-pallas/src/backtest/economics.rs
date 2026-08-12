//! Run-level economics: loaded historical funding-rate series, opt-in daily
//! variation-margin settlement for dated futures, and opt-in daily FX financing.
//!
//! Configured sources are loaded once before replay and fail closed if they cannot serve
//! (missing file, unparseable rows, or no observation at-or-before the first use). When
//! nothing is configured, every method here is a cheap no-op and replay behavior is
//! byte-identical to a build without this module.

use rust_decimal::Decimal;
use time::{Date, OffsetDateTime};

use super::config::{BacktestConfig, VariationMarginModel};
use crate::instrument::{AssetClass, InstrumentId, InstrumentMeta, InstrumentRegistry};
use crate::series::values::{last_at_or_before, read_ts_value_csv};
use crate::state::{CashFlowKind, CashFlowRecord, GlobalState};

/// Named constant perp funding default: 1 bp per 8h interval.
pub const PERP_FUNDING_CONSTANT_MODEL: &str = "constant_1bp_8h";

/// Historical perp funding consumed from a `csv:<path>` `ts,rate` series (rate per 8h
/// interval; the boundary consumes the LAST rate at-or-before its instant).
pub const PERP_FUNDING_HISTORICAL_MODEL: &str = "historical_funding_csv";

/// Recorded when futures are present and daily variation margin is NOT configured:
/// open futures positions mark at close with no daily cash settlement.
pub const VARIATION_MARGIN_NONE_MODEL: &str = "mark_at_close_no_daily_settle";

/// FX financing day-count convention: ANNUAL bps rates charged act/360 once per elapsed
/// UTC day against `|position x mid|` notional; long positions pay the long rate, short
/// positions receive the short rate (negative rates flip the direction).
pub const FX_FINANCING_MODEL: &str = "act360_daily";

/// Recorded when FX rows are present and no financing is configured.
pub const FX_FINANCING_NONE_MODEL: &str = "none";

/// Liquidation penalty charged as `liquidation_fee_bps` of liquidated notional.
pub const LIQUIDATION_FEE_MODEL: &str = "liquidation_fee_bps";

/// Simulation model stamped on the blotter row written by dated-futures expiry
/// cash settlement.
pub const FUTURES_EXPIRY_CASH_SIMULATION_MODEL: &str = "futures_expiry_cash";

/// Cash-flow model for the expiry settlement amount (final mark minus average entry).
pub const FUTURES_EXPIRY_MARK_MODEL: &str = "futures_expiry_cash_mark";

/// Recorded when a perpetual row runs on the derived 10% initial-margin default.
pub const PERP_INITIAL_MARGIN_DEFAULT_MODEL: &str = "default_initial_10pct";

/// One loaded `csv:` rate series with its source label.
#[derive(Clone, Debug)]
pub struct DecimalSeries {
    source: String,
    rows: Vec<(OffsetDateTime, Decimal)>,
}

impl DecimalSeries {
    /// Load a `csv:<path>` label into an ascending `(ts, rate)` series; anything the
    /// source cannot serve is an immediate named error.
    fn load(field: &str, label: &str) -> crate::Result<Self> {
        let Some(path) = label.trim().strip_prefix("csv:") else {
            return Err(crate::Error::Invalid(format!(
                "{field}: must be `csv:<path>`, got `{label}`"
            )));
        };
        let rows = read_ts_value_csv(std::path::Path::new(path), |value_text| {
            value_text
                .parse::<Decimal>()
                .map_err(|_| format!("has invalid value `{value_text}`"))
        })
        .map_err(|error| crate::Error::Invalid(format!("{field}: {error}")))?;
        Ok(Self {
            source: label.trim().to_owned(),
            rows,
        })
    }

    /// LAST rate at-or-before `ts` (no lookahead by construction).
    pub fn at_or_before(&self, ts: OffsetDateTime) -> Option<Decimal> {
        last_at_or_before(&self.rows, ts)
    }

    /// Same as [`Self::at_or_before`], failing closed when the series has no observation
    /// yet — an explicitly configured source that cannot serve is always an error.
    pub fn required_at(&self, ts: OffsetDateTime) -> crate::Result<Decimal> {
        self.at_or_before(ts).ok_or_else(|| {
            crate::Error::Invalid(format!("{}: no rate at or before {ts}", self.source))
        })
    }
}

/// Economics state carried across the replay loop.
pub struct EconomicsRuntime {
    /// Loaded funding series per dense registry row (`None` = constant default).
    funding: Vec<Option<DecimalSeries>>,
    /// Opt-in daily futures variation margin.
    variation_margin: Option<VariationMarginModel>,
    /// Last UTC date variation margin settled (first observation only arms the clock).
    variation_last_date: Option<Date>,
    /// Opt-in FX financing `(long_rate, short_rate)` series.
    fx_financing: Option<(DecimalSeries, DecimalSeries)>,
    /// Last UTC date FX financing charged (first observation only arms the clock).
    fx_last_date: Option<Date>,
}

impl EconomicsRuntime {
    /// Runtime with nothing configured: every hook is a no-op (legacy behavior).
    ///
    /// Allocation-free regardless of `_rows`: [`Self::funding_series`] treats rows beyond
    /// the funding table as unconfigured, so the empty table serves any registry size and
    /// per-call construction (e.g. [`crate::backtest::lifecycle::apply_bar_lifecycle`])
    /// costs nothing.
    pub fn disabled(_rows: usize) -> Self {
        Self {
            funding: Vec::new(),
            variation_margin: None,
            variation_last_date: None,
            fx_financing: None,
            fx_last_date: None,
        }
    }

    /// Load every configured source for this run; a source that cannot serve fails the
    /// run in both economics modes.
    pub fn from_config(cfg: &BacktestConfig, registry: &InstrumentRegistry) -> crate::Result<Self> {
        let mut funding = Vec::with_capacity(registry.len());
        for (_, id, meta) in registry.iter() {
            funding.push(match &meta.funding_source {
                Some(label) => Some(DecimalSeries::load(&format!("{id} funding_source"), label)?),
                None => None,
            });
        }
        let fx_financing = match &cfg.fx_financing {
            Some(sources) => Some((
                DecimalSeries::load("fx.financing.long_rate_source", &sources.long_rate_source)?,
                DecimalSeries::load("fx.financing.short_rate_source", &sources.short_rate_source)?,
            )),
            None => None,
        };
        Ok(Self {
            funding,
            variation_margin: cfg.futures_variation_margin,
            variation_last_date: None,
            fx_financing,
            fx_last_date: None,
        })
    }

    /// Funding series for one registry row, when configured.
    pub fn funding_series(&self, ix: usize) -> Option<&DecimalSeries> {
        self.funding.get(ix).and_then(Option::as_ref)
    }

    /// Record the run-level economic models that are decided by registry shape and
    /// config presence (dynamic per-use models are recorded at their point of use).
    pub fn record_run_models(&self, cfg: &BacktestConfig, state: &mut GlobalState) {
        let mut explicit_initial: std::collections::BTreeSet<&InstrumentId> =
            std::collections::BTreeSet::new();
        if cfg.margin_initial_rate.is_some() {
            explicit_initial.insert(&cfg.instrument);
        }
        explicit_initial.extend(
            cfg.extra_instruments
                .iter()
                .filter(|extra| extra.margin_initial_rate.is_some())
                .map(|extra| &extra.instrument),
        );
        let mut has_future = false;
        let mut has_forex = false;
        let mut recordings: Vec<(&'static str, &'static str)> = Vec::new();
        for (_, id, meta) in state.registry.iter() {
            match meta.asset_class {
                AssetClass::Future => {
                    has_future = true;
                    if meta.future_expiry_model
                        == Some(crate::instrument::FUTURE_EXPIRY_MIDNIGHT_MODEL)
                    {
                        recordings.push((
                            "futures_expiry_time",
                            crate::instrument::FUTURE_EXPIRY_MIDNIGHT_MODEL,
                        ));
                    }
                    if meta.future_expiry_ts.is_some() && meta.future_settlement.is_none() {
                        // Settlement kind defaulted to cash rather than configured.
                        recordings
                            .push(("futures_settlement", FUTURES_EXPIRY_CASH_SIMULATION_MODEL));
                    }
                }
                AssetClass::Forex => has_forex = true,
                AssetClass::Perpetual if !explicit_initial.contains(id) => {
                    recordings.push(("perp_initial_margin", PERP_INITIAL_MARGIN_DEFAULT_MODEL));
                }
                _ => {}
            }
        }
        if has_future {
            recordings.push((
                "variation_margin",
                self.variation_margin
                    .map_or(VARIATION_MARGIN_NONE_MODEL, |model| model.name()),
            ));
        }
        if has_forex {
            recordings.push((
                "fx_financing",
                if self.fx_financing.is_some() {
                    FX_FINANCING_MODEL
                } else {
                    FX_FINANCING_NONE_MODEL
                },
            ));
        }
        for (key, model) in recordings {
            state.record_economic_model(key, model);
        }
    }

    /// UTC-day-rollover economics: futures variation margin, then FX financing.
    /// Idempotent per day; the first observed day only arms the clocks.
    pub fn apply_daily(
        &mut self,
        state: &mut GlobalState,
        ts: OffsetDateTime,
    ) -> crate::Result<()> {
        self.apply_variation_margin(state, ts);
        self.apply_fx_financing(state, ts)
    }

    /// `daily_mark_settlement`: at each UTC-day rollover, realize
    /// `(settle_mark - average_entry) x position x multiplier` per open dated-futures
    /// position to quote cash via [`CashFlowKind::FuturesSettlement`] and reset the
    /// average entry price to the settle mark. Because the entry price IS the previous
    /// settle mark after the first settlement, each settlement realizes exactly the mark
    /// move since the last one, and mark-to-market equity is conserved at the settlement
    /// instant (cash gains what unrealized PnL loses). The settle mark is the current mark
    /// at the first lifecycle point of the new day — for daily bars, that day's close.
    fn apply_variation_margin(&mut self, state: &mut GlobalState, ts: OffsetDateTime) {
        if self.variation_margin.is_none() {
            return;
        }
        let today = ts.date();
        match self.variation_last_date {
            None => {
                self.variation_last_date = Some(today);
                return;
            }
            Some(prev) if prev < today => self.variation_last_date = Some(today),
            Some(_) => return,
        }
        let rows: Vec<(usize, InstrumentId, InstrumentMeta)> = state
            .registry
            .iter()
            .filter(|(_, _, meta)| meta.asset_class == AssetClass::Future)
            .map(|(ix, id, meta)| (ix.0, id.clone(), meta.clone()))
            .collect();
        let model = self
            .variation_margin
            .expect("checked configured above")
            .name();
        for (ix, id, meta) in rows {
            let position = state.positions[ix];
            if position.is_zero() {
                continue;
            }
            let Some(mid) = state.mid_or_last_ix(ix) else {
                continue;
            };
            let entry = state.average_entry_price[ix].unwrap_or(mid);
            let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
            let amount = (mid - entry) * position * multiplier;
            if !amount.is_zero() {
                state.apply_cash_flow(CashFlowRecord {
                    ts,
                    kind: CashFlowKind::FuturesSettlement,
                    instrument: Some(id),
                    asset: meta.quote.clone(),
                    amount,
                    model,
                });
            }
            state.average_entry_price[ix] = Some(mid);
        }
    }

    /// `act360_daily` FX financing: once per elapsed UTC day, each open FX position moves
    /// `rate_bps / 10_000 / 360 x |position x mid| x days` of quote cash via
    /// [`CashFlowKind::FinancingFx`]. Longs pay the long rate (debit for a positive
    /// rate); shorts receive the short rate (credit for a positive rate); negative rates
    /// flip the direction. Rates are ANNUAL bps resolved LAST-at-or-before the rollover
    /// instant; a series with no observation yet fails the run.
    fn apply_fx_financing(
        &mut self,
        state: &mut GlobalState,
        ts: OffsetDateTime,
    ) -> crate::Result<()> {
        let Some((long_rates, short_rates)) = &self.fx_financing else {
            return Ok(());
        };
        let today = ts.date();
        let days = match self.fx_last_date {
            None => {
                self.fx_last_date = Some(today);
                return Ok(());
            }
            Some(prev) if prev < today => {
                self.fx_last_date = Some(today);
                (today - prev).whole_days()
            }
            Some(_) => return Ok(()),
        };
        if days <= 0 {
            return Ok(());
        }
        let rows: Vec<(usize, InstrumentId, InstrumentMeta)> = state
            .registry
            .iter()
            .filter(|(_, _, meta)| meta.asset_class == AssetClass::Forex)
            .map(|(ix, id, meta)| (ix.0, id.clone(), meta.clone()))
            .collect();
        for (ix, id, meta) in rows {
            let position = state.positions[ix];
            if position.is_zero() {
                continue;
            }
            let Some(mid) = state.mid_or_last_ix(ix) else {
                continue;
            };
            let notional = position.abs() * mid;
            let (rates, sign) = if position > Decimal::ZERO {
                (long_rates, -Decimal::ONE)
            } else {
                (short_rates, Decimal::ONE)
            };
            let rate_bps = rates.required_at(ts)?;
            let amount = sign
                * (rate_bps / Decimal::from(10_000u64) / Decimal::from(360u64))
                * notional
                * Decimal::from(days);
            if amount.is_zero() {
                continue;
            }
            state.apply_cash_flow(CashFlowRecord {
                ts,
                kind: CashFlowKind::FinancingFx,
                instrument: Some(id),
                asset: meta.quote.clone(),
                amount,
                model: FX_FINANCING_MODEL,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::{Asset, InstrumentRegistry};
    use std::collections::HashMap;
    use time::macros::datetime;

    fn fx_state(position: Decimal, mid: Decimal) -> (GlobalState, usize) {
        let id = InstrumentId::new("test", "EURUSD");
        let mut meta = InstrumentMeta::spot("EUR", "USD");
        meta.asset_class = AssetClass::Forex;
        let registry = InstrumentRegistry::from_instruments(HashMap::from([(id, meta)]));
        let mut state = GlobalState::new(
            registry,
            HashMap::from([(Asset::new("USD"), Decimal::from(10_000u64))]),
        );
        state.positions[0] = position;
        state.l1[0] = Some((datetime!(2024-01-01 00:00:00 UTC), mid, mid));
        (state, 0)
    }

    fn series(rate_bps: Decimal) -> DecimalSeries {
        DecimalSeries {
            source: "csv:test".into(),
            rows: vec![(datetime!(2024-01-01 00:00:00 UTC), rate_bps)],
        }
    }

    #[test]
    fn fx_financing_signs_by_side() {
        // 3600 annual bps = 0.36/360 = 0.001 per day. Long 2 @ 1.25 -> notional 2.5,
        // daily 0.0025 debit; short receives the short rate instead.
        for (position, expected) in [
            (Decimal::from(2u64), Decimal::new(-25, 4)),
            (Decimal::from(-2i64), Decimal::new(25, 4)),
        ] {
            let (mut state, _) = fx_state(position, Decimal::new(125, 2));
            let mut runtime = EconomicsRuntime::disabled(1);
            runtime.fx_financing = Some((
                series(Decimal::from(3600u64)),
                series(Decimal::from(3600u64)),
            ));
            runtime
                .apply_daily(&mut state, datetime!(2024-01-01 12:00:00 UTC))
                .unwrap();
            assert!(state.cash_flows.is_empty(), "first day only arms the clock");
            runtime
                .apply_daily(&mut state, datetime!(2024-01-02 12:00:00 UTC))
                .unwrap();
            let flows = state.cash_flows.records();
            assert_eq!(flows.len(), 1);
            assert_eq!(flows[0].kind, CashFlowKind::FinancingFx);
            assert_eq!(flows[0].model, FX_FINANCING_MODEL);
            assert_eq!(flows[0].amount, expected);
        }
    }

    #[test]
    fn fx_financing_fails_closed_before_first_observation() {
        let (mut state, _) = fx_state(Decimal::ONE, Decimal::new(125, 2));
        let mut runtime = EconomicsRuntime::disabled(1);
        let late = DecimalSeries {
            source: "csv:late".into(),
            rows: vec![(datetime!(2024-06-01 00:00:00 UTC), Decimal::from(100u64))],
        };
        runtime.fx_financing = Some((late.clone(), late));
        runtime
            .apply_daily(&mut state, datetime!(2024-01-01 12:00:00 UTC))
            .unwrap();
        let error = runtime
            .apply_daily(&mut state, datetime!(2024-01-02 12:00:00 UTC))
            .unwrap_err();
        assert!(
            error.to_string().contains("no rate at or before"),
            "{error}"
        );
    }
}
