//! Synchronous backtest driver.

use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::config::{
    instrument_meta_from_config, instrument_metas, validate_instruments,
    validate_reporting_currency, validate_risk_settings, BacktestConfig, DataFormat, DayExpiryMode,
};
use super::corp_actions::{CorpActionKind, CorpActionLedger};
use super::economics::EconomicsRuntime;
use super::lifecycle::{
    apply_bar_lifecycle_with_economics, apply_short_lifecycle, SHORT_LIQUIDATION_SIMULATION_MODEL,
};
use super::merge::merge_sources_iter;
use super::report::{
    finalize_report, report_costs, report_data, report_final_positions, report_pending_orders,
    AnalyticsReport, BacktestParameters, BacktestReport, OptionsReport, ReportDetails, RiskReport,
    ShortSellingReport,
};
use super::source_loader::{load_all_sources, load_source, resolve_format};
use crate::engine::risk::{
    MaxDailyLossQuote, MaxGrossExposure, MaxPositionSize, PauseCheck, ReduceOnlyCheck, RiskEngine,
    ShortMarginCheck,
};
use crate::engine::{
    collect_replay_bar_intents_sync, collect_replay_event_intents_sync, dispatch_replay_sync,
    finalize_strategy_sync, poll_replay_market_instrument_sync,
    process_pending_intents_for_instrument_sync,
};
use crate::events::{EquityPoint, OrderId, OrderIntentSource, OrderType, Side, TimeInForce};
use crate::events::{Event, MarketEvent, OrderIntent};
use crate::execution::{
    FeeSchedule, PaperConfig, PaperExecution, ParticipationModel, SyncExecutionGateway,
};
use crate::instrument::calendar::{is_session_open, SessionFilter};
use crate::instrument::roll::apply_due_rolls_validated;
use crate::instrument::Asset;
use crate::instrument::{DatedFuturesRollPolicy, ExchangeId, InstrumentId, RollLedger, Symbol};
use crate::metrics::{
    defined_risk_structures, greeks_exposure, stress_scenarios, ExposureTracker, RollingMetrics,
};
use crate::series::bar::{default_tick_size, BarSeries, BarSeriesSource};
use crate::series::interval::periods_per_year_from_interval_for_class;
use crate::state::{FxTable, GlobalState, InstrumentRegistry};
use crate::strategy::{BuyAndHold, Strategy};

/// Orchestrates one replay run.
pub struct BacktestRunner;

impl BacktestRunner {
    /// Run with the built-in buy-and-hold strategy.
    pub fn run_buy_and_hold(cfg: &BacktestConfig) -> crate::Result<BacktestReport> {
        Self::run_buy_and_hold_with_cancel(cfg, None)
    }

    /// Buy-and-hold with optional cooperative cancel (checked every 1024 bars).
    pub fn run_buy_and_hold_with_cancel(
        cfg: &BacktestConfig,
        cancel: Option<Arc<AtomicBool>>,
    ) -> crate::Result<BacktestReport> {
        let meta = instrument_meta_from_config(cfg);
        let qty = cfg.buy_and_hold_qty.unwrap_or_else(|| {
            meta.lot_size.unwrap_or_else(|| {
                if meta.asset_class == crate::instrument::AssetClass::Crypto {
                    Decimal::new(1, 2)
                } else {
                    Decimal::ONE
                }
            })
        });
        let mut strategy = BuyAndHold::new(cfg.instrument.clone(), qty);
        Self::run_with_strategy_with_cancel(cfg, &mut strategy, cancel)
    }

    /// Run with any in-process or external strategy.
    pub fn run_with_strategy<S: Strategy>(
        cfg: &BacktestConfig,
        strategy: &mut S,
    ) -> crate::Result<BacktestReport> {
        Self::run_with_strategy_with_cancel(cfg, strategy, None)
    }

    /// Run with optional cooperative cancel (checked every 1024 bars).
    pub fn run_with_strategy_with_cancel<S: Strategy>(
        cfg: &BacktestConfig,
        strategy: &mut S,
        cancel: Option<Arc<AtomicBool>>,
    ) -> crate::Result<BacktestReport> {
        let mut run = ReplayRun::new(cfg)?;
        if run.can_borrow_bars(strategy) {
            if let Some(series) = run.series.take() {
                run.replay_bars(series, strategy, cancel.as_ref())?;
            }
        } else {
            let series = run.series.take();
            if run.multi_instrument {
                let mut sources = load_all_sources(
                    cfg,
                    run.exchange.clone(),
                    run.symbol.clone(),
                    run.format,
                    series,
                )?;
                run.replay_events(merge_sources_iter(&mut sources), strategy, cancel.as_ref())?;
            } else {
                let mut source = load_source(
                    cfg,
                    run.exchange.clone(),
                    run.symbol.clone(),
                    run.format,
                    series,
                )?;
                run.replay_events(
                    std::iter::from_fn(|| source.next_event()),
                    strategy,
                    cancel.as_ref(),
                )?;
            }
        }
        run.finish_strategy(strategy)?;
        let analytics = run.analytics_report()?;
        let risk = run.risk_report(analytics.as_ref())?;
        Ok(run.finish(strategy.diagnostics(), analytics, risk))
    }
}

struct ReplayRun<'a> {
    cfg: &'a BacktestConfig,
    session: SessionFilter,
    state: GlobalState,
    risk: RiskEngine,
    execution: PaperExecution,
    exchange: ExchangeId,
    symbol: Symbol,
    format: DataFormat,
    series: Option<BarSeries>,
    multi_instrument: bool,
    periods_per_year: f64,
    equity: Vec<EquityPoint>,
    metrics: RollingMetrics,
    intents: Vec<OrderIntent>,
    /// Deferred-execution latency queue: slot 0 releases at the next bar open, the back slot
    /// collects intents emitted on the current bar (`latency_bars + 1` slots; a single slot
    /// is the classic next-bar-open contract).
    pending_bar_intents: VecDeque<Vec<OrderIntent>>,
    ready_intents: Vec<OrderIntent>,
    /// Last UTC date swept for Day-order expiry.
    day_expiry_swept: Option<time::Date>,
    primary_ix: usize,
    processed_events: u64,
    first_event_ts: Option<time::OffsetDateTime>,
    last_event_ts: Option<time::OffsetDateTime>,
    first_fill_event: Option<u64>,
    first_fill_ts: Option<time::OffsetDateTime>,
    started: Instant,
    corp_actions: CorpActionLedger,
    roll_policy: Option<DatedFuturesRollPolicy>,
    roll_ledger: RollLedger,
    rolls_applied_through: usize,
    /// `Some` only for multi-quote registries: reporting currency plus the bound FX table.
    reporting_fx: Option<(Asset, FxTable)>,
    /// Risk-section currency plus FX table, resolved when any `[risk]` feature is active.
    risk_fx: Option<(Asset, FxTable)>,
    /// Streaming exposure tracker (`[risk] report = true` only; zero cost when off).
    exposure: Option<ExposureTracker>,
    /// True when tracker equity must fold across quotes itself (multi-quote registry whose
    /// equity samples come from the single-instrument primary-row path).
    risk_equity_needs_fold: bool,
    /// Loaded economics sources plus the daily settlement clocks.
    economics: EconomicsRuntime,
}

impl<'a> ReplayRun<'a> {
    fn new(cfg: &'a BacktestConfig) -> crate::Result<Self> {
        let meta = instrument_meta_from_config(cfg);
        let instruments = instrument_metas(cfg);
        validate_instruments(cfg, &instruments)?;
        let mut state = GlobalState::new(
            InstrumentRegistry::from_instruments(instruments),
            cfg.opening_balances(),
        );
        let primary_ix = state
            .registry
            .index_of(&cfg.instrument)
            .expect("primary instrument was inserted")
            .0;
        state.synthetic_half_spread_bps = cfg.half_spread_bps;
        if cfg.short_selling.enabled {
            let model = &cfg.short_selling.margin_model;
            state
                .short
                .activate(model.name(), model.initial_pct(), model.maintenance_pct());
        }
        let multi_instrument = cfg.extra_instruments.iter().any(|e| e.data_path.is_some());
        let reporting_fx = resolve_reporting_fx(cfg, &state.registry, multi_instrument)?;
        let risk = configure_risk(cfg, &meta, &mut state)?;
        let risk_runtime = RiskRuntime::resolve(cfg, &state.registry, reporting_fx.is_some())?;
        let format = resolve_format(&cfg.data_path, cfg.data_format)?;
        let series = load_bar_series(cfg, format)?;
        let periods_per_year = resolve_periods_per_year(cfg, series.as_ref());
        let capacity = series.as_ref().map_or(1, BarSeries::len);
        let mut corp_actions = CorpActionLedger::new();
        corp_actions.schedule(cfg.corp_actions.iter().cloned());
        validate_run_policies(cfg, &state)?;
        let economics = load_economics(cfg, &mut state)?;
        Ok(Self {
            cfg,
            session: cfg
                .session_filter
                .as_deref()
                .map(SessionFilter::parse)
                .unwrap_or_default(),
            state,
            risk,
            execution: PaperExecution::new(paper_config_from_backtest(cfg)?),
            exchange: ExchangeId::new(cfg.instrument.exchange.as_str()),
            symbol: Symbol::new(cfg.instrument.symbol.as_str()),
            format,
            series,
            multi_instrument,
            periods_per_year,
            equity: if cfg.record_equity_curve {
                Vec::with_capacity(capacity)
            } else {
                Vec::new()
            },
            metrics: RollingMetrics::new(),
            intents: Vec::with_capacity(4),
            pending_bar_intents: (0..=cfg.latency_bars)
                .map(|_| Vec::with_capacity(4))
                .collect(),
            ready_intents: Vec::with_capacity(4),
            day_expiry_swept: None,
            primary_ix,
            processed_events: 0,
            first_event_ts: None,
            last_event_ts: None,
            first_fill_event: None,
            first_fill_ts: None,
            started: Instant::now(),
            corp_actions,
            roll_policy: cfg.roll_policy.clone(),
            roll_ledger: RollLedger::default(),
            rolls_applied_through: 0,
            reporting_fx,
            risk_fx: risk_runtime.fx,
            exposure: risk_runtime.tracker,
            risk_equity_needs_fold: risk_runtime.equity_needs_fold,
            economics,
        })
    }

    fn can_borrow_bars(&self, strategy: &impl Strategy) -> bool {
        strategy.uses_tick_replay() && self.format == DataFormat::Ohlcv && !self.multi_instrument
    }

    fn replay_bars<S: Strategy>(
        &mut self,
        series: BarSeries,
        strategy: &mut S,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> crate::Result<()> {
        let tick = series.tick_size();
        let mut source = BarSeriesSource::new(series, self.exchange.clone(), self.symbol.clone());
        let mut bar_ix = 0;
        let instrument = self.cfg.instrument.clone();
        while let Some((bar, ts)) = source.next_bar() {
            if !self.accept(ts, &mut bar_ix, cancel)? {
                continue;
            }
            self.track_event(ts);
            self.expire_day_orders(ts)?;
            self.state
                .apply_bar_open(self.primary_ix, &bar, tick, self.cfg.half_spread_bps);
            self.open_bar_pending(&instrument);
            self.advance_latency();
            self.state
                .apply_bar(self.primary_ix, &bar, tick, self.cfg.half_spread_bps);
            self.state.refresh_daily_risk_anchor(ts);
            let event = source.bar_to_replay_event(&bar, ts);
            poll_replay_market_instrument_sync(&mut self.state, &self.execution, &instrument)?;
            collect_replay_bar_intents_sync(
                &mut self.state,
                strategy,
                &self.risk,
                &self.execution,
                &event,
                &mut self.intents,
                self.pending_bar_intents
                    .back_mut()
                    .expect("latency queue keeps latency_bars + 1 slots"),
            )?;
            self.settle_bar(ts)?;
        }
        Ok(())
    }

    fn replay_events<S: Strategy>(
        &mut self,
        events: impl Iterator<Item = Event>,
        strategy: &mut S,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> crate::Result<()> {
        let mut event_ix = 0;
        for event in events {
            let ts = event_ts(&event);
            if !self.accept(ts, &mut event_ix, cancel)? {
                continue;
            }
            self.track_event(ts);
            self.expire_day_orders(ts)?;
            if let Event::Market(MarketEvent::Bar {
                instrument, open, ..
            }) = &event
            {
                self.state.apply_bar_event_open(instrument, ts, *open);
                self.open_bar_pending(instrument);
                self.advance_latency();
                if let Event::Market(market) = &event {
                    self.state.apply_market(market);
                }
                self.state.refresh_daily_risk_anchor(ts);
                poll_replay_market_instrument_sync(&mut self.state, &self.execution, instrument)?;
                collect_replay_event_intents_sync(
                    &mut self.state,
                    strategy,
                    &self.risk,
                    &self.execution,
                    &event,
                    &mut self.intents,
                    self.pending_bar_intents
                        .back_mut()
                        .expect("latency queue keeps latency_bars + 1 slots"),
                )?;
                self.settle_bar(ts)?;
                continue;
            }
            if let Event::Market(ref market) = event {
                self.state.apply_market(market);
                self.state.refresh_daily_risk_anchor(ts);
                if let Some(instrument) = event.instrument() {
                    self.open_bar_pending(instrument);
                }
            }
            dispatch_replay_sync(
                &mut self.state,
                strategy,
                &self.risk,
                &self.execution,
                event,
                &mut self.intents,
            )?;
            self.apply_due_rolls(ts)?;
            // Non-bar streams (e.g. FX L1 replay) never reach `settle_bar`, so the
            // daily economics step (variation margin, FX financing) runs here; the
            // per-day clocks make it idempotent across both paths.
            self.economics.apply_daily(&mut self.state, ts)?;
            self.record_equity(ts)?;
        }
        Ok(())
    }

    /// Release due prior-bar orders for `instrument` (latency slot 0) against its just-opened
    /// bar.
    fn open_bar_pending(&mut self, instrument: &InstrumentId) {
        process_pending_intents_for_instrument_sync(
            &mut self.state,
            &self.risk,
            &self.execution,
            instrument,
            self.pending_bar_intents
                .front_mut()
                .expect("latency queue keeps latency_bars + 1 slots"),
            &mut self.ready_intents,
        );
    }

    /// Rotate the latency queue at bar open: the released front slot cycles to the back while
    /// any unreleased intents (other instruments) stay eligible at the new front. A single
    /// slot (latency 0) never rotates, preserving the classic next-bar-open contract.
    fn advance_latency(&mut self) {
        if self.pending_bar_intents.len() <= 1 {
            return;
        }
        let mut leftovers = self
            .pending_bar_intents
            .pop_front()
            .expect("latency queue is non-empty");
        let front = self
            .pending_bar_intents
            .front_mut()
            .expect("latency queue keeps latency_bars + 1 slots");
        // Oldest first: unreleased leftovers precede the newly promoted slot.
        leftovers.append(front);
        std::mem::swap(&mut leftovers, front);
        self.pending_bar_intents.push_back(leftovers);
    }

    /// Cancel Day orders placed on an earlier trading day before the new day's events can
    /// fill them.
    ///
    /// `day_utc` compares UTC dates directly. `day_session` requires a session filter, so
    /// only in-session events reach this sweep and the first bar of the next session day is
    /// the expiry point; both modes therefore compare accepted-event UTC dates.
    fn expire_day_orders(&mut self, ts: time::OffsetDateTime) -> crate::Result<()> {
        let today = ts.date();
        if self.day_expiry_swept == Some(today) {
            return Ok(());
        }
        self.day_expiry_swept = Some(today);
        if self.state.open_orders.is_empty() {
            return Ok(());
        }
        let mut expired: Vec<OrderId> = self
            .state
            .open_orders
            .values()
            .filter(|order| {
                order.time_in_force == TimeInForce::Day && order.placed_at.date() < today
            })
            .map(|order| order.id.clone())
            .collect();
        expired.sort_by_key(|order_id| order_id.0);
        for order_id in expired {
            let events = self.execution.cancel(&self.state, order_id)?;
            for event in events {
                self.state.apply_account(&event);
            }
        }
        Ok(())
    }

    /// Post-bar settlement shared by both replay loops: corporate actions, dated-futures
    /// rolls, lifecycle expiry, the debug reconciliation check, and the equity sample.
    fn settle_bar(&mut self, ts: time::OffsetDateTime) -> crate::Result<()> {
        self.corp_actions.apply_due(&mut self.state, ts);
        self.apply_due_rolls(ts)?;
        apply_bar_lifecycle_with_economics(
            &mut self.state,
            ts,
            &self.cfg.options,
            &mut self.economics,
        )?;
        if self.cfg.short_selling.enabled {
            apply_short_lifecycle(&mut self.state, ts, &self.cfg.short_selling);
            self.apply_short_recalls(ts);
        }
        self.state.debug_assert_reconciled();
        self.record_equity(ts)
    }

    /// Lender recalls: on each UTC day, recalls due since the previous sweep synthesize
    /// [`OrderIntentSource::ForcedBuyIn`] market buys covering `min(recalled, borrowed)`,
    /// executed through the standard risk/execution path (rejections are recorded like any
    /// other intent). Rows are visited in registry order for determinism.
    fn apply_short_recalls(&mut self, ts: time::OffsetDateTime) {
        let today = ts.date();
        let prev = self.state.short.last_recall_sweep();
        if prev == Some(today) {
            return;
        }
        self.state.short.set_recall_sweep(today);
        for (ix, intent) in self.collect_recall_buyins(ts, prev) {
            let instrument = intent.instrument.clone();
            let borrowed_before = self.state.short.borrowed_qty(ix);
            let mut pending = vec![intent];
            process_pending_intents_for_instrument_sync(
                &mut self.state,
                &self.risk,
                &self.execution,
                &instrument,
                &mut pending,
                &mut self.ready_intents,
            );
            let covered = borrowed_before - self.state.short.borrowed_qty(ix);
            if covered > Decimal::ZERO {
                self.state.short.record(
                    ts,
                    instrument,
                    crate::state::BorrowEventKind::ForcedBuyIn,
                    covered,
                    "recall_forced_buyin",
                );
            }
        }
    }

    /// Recalls newly due since `prev` (registry order): each records a `Recall` event and,
    /// when a borrow is open, yields a `ForcedBuyIn` market intent for `min(due, borrowed)`.
    fn collect_recall_buyins(
        &mut self,
        ts: time::OffsetDateTime,
        prev: Option<time::Date>,
    ) -> Vec<(usize, OrderIntent)> {
        let today = ts.date();
        let policy = &self.cfg.short_selling;
        let equity_rows: Vec<(usize, InstrumentId)> = self
            .state
            .registry
            .iter()
            .filter(|(_, _, meta)| meta.asset_class == crate::instrument::AssetClass::Equity)
            .map(|(ix, id, _)| (ix.0, id.clone()))
            .collect();
        let mut buyins: Vec<(usize, OrderIntent)> = Vec::new();
        for (ix, id) in equity_rows {
            let Some(terms) = policy.terms_for(&id) else {
                continue;
            };
            let due: Decimal = terms
                .recalls
                .iter()
                .filter(|recall| {
                    recall.date <= today && prev.is_none_or(|swept| recall.date > swept)
                })
                .map(|recall| recall.qty)
                .sum();
            if due <= Decimal::ZERO {
                continue;
            }
            self.state.short.record(
                ts,
                id.clone(),
                crate::state::BorrowEventKind::Recall,
                due,
                "borrow_recall",
            );
            let cover = due.min(self.state.short.borrowed_qty(ix));
            if cover <= Decimal::ZERO {
                continue;
            }
            buyins.push((
                ix,
                OrderIntent {
                    instrument: id,
                    side: Side::Buy,
                    order_type: OrderType::Market,
                    price: None,
                    stop_price: None,
                    qty: cover,
                    client_order_id: None,
                    oco_group: None,
                    source: OrderIntentSource::ForcedBuyIn,
                    time_in_force: TimeInForce::Gtc,
                    reduce_only: false,
                    strategy_id: None,
                    leg_group: None,
                    net_limit: None,
                },
            ));
        }
        buyins
    }

    fn apply_due_rolls(&mut self, ts: time::OffsetDateTime) -> crate::Result<()> {
        // Cheap early-out before any clone/alloc: on the vast majority of events no
        // transition is due (the cursor also counts flat skips, so it always points at
        // the next unconsidered transition).
        let Some(policy) = self.roll_policy.as_ref() else {
            return Ok(());
        };
        let Some(transition) = policy.transitions.get(self.rolls_applied_through) else {
            return Ok(());
        };
        if ts < transition.roll_at {
            return Ok(());
        }
        // Rare path: at least one roll is due. Mark only the legs of the due transitions.
        let policy = policy.clone();
        let mut marks: HashMap<InstrumentId, Option<Decimal>> = HashMap::new();
        for transition in policy.transitions[self.rolls_applied_through..]
            .iter()
            .take_while(|transition| ts >= transition.roll_at)
        {
            for leg in [&transition.from, &transition.to] {
                if !marks.contains_key(leg) {
                    marks.insert(leg.clone(), self.state.mid_or_last(leg));
                }
            }
        }
        // The policy was validated by `validate_roll_policy` at construction.
        apply_due_rolls_validated(
            &mut self.state,
            &mut self.roll_ledger,
            &policy,
            &mut self.rolls_applied_through,
            ts,
            |id| marks.get(id).copied().flatten(),
        )?;
        Ok(())
    }

    fn track_event(&mut self, ts: time::OffsetDateTime) {
        self.processed_events += 1;
        self.first_event_ts.get_or_insert(ts);
        self.last_event_ts = Some(ts);
    }

    fn finish_strategy<S: Strategy>(&mut self, strategy: &mut S) -> crate::Result<()> {
        let (changed, cancel_deferred) = finalize_strategy_sync(
            &mut self.state,
            strategy,
            &self.risk,
            &self.execution,
            &mut self.intents,
        )?;
        if cancel_deferred {
            for slot in &mut self.pending_bar_intents {
                slot.clear();
            }
        }
        if changed {
            if let Some(ts) = self.last_event_ts {
                self.record_equity(ts)?;
            }
        }
        Ok(())
    }

    fn accept(
        &self,
        ts: time::OffsetDateTime,
        event_ix: &mut u64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> crate::Result<bool> {
        if !is_session_open(self.session, ts) {
            return Ok(false);
        }
        *event_ix += 1;
        if *event_ix % 64 == 0 {
            if let Some(hook) = &self.cfg.on_progress {
                hook(&format!("processed {event_ix} bars"));
            }
            if cancelled(cancel) {
                return Err(crate::Error::Cancelled);
            }
        }
        Ok(true)
    }

    fn record_equity(&mut self, ts: time::OffsetDateTime) -> crate::Result<()> {
        if self.first_fill_event.is_none() && !self.state.fill_log.is_empty() {
            self.first_fill_event = Some(self.processed_events);
            self.first_fill_ts = Some(ts);
        }
        let equity = record_equity(
            &self.state,
            self.multi_instrument,
            self.primary_ix,
            self.reporting_fx.as_ref(),
        )?;
        let Some(equity) = equity else {
            return Ok(());
        };
        self.metrics.record(ts, equity, self.periods_per_year);
        let tracker_equity = match (&self.exposure, self.risk_equity_needs_fold) {
            (None, _) => None,
            (Some(_), false) => Some(equity),
            (Some(_), true) => {
                let (currency, fx) = self
                    .risk_fx
                    .as_ref()
                    .expect("exposure tracker requires resolved risk currency");
                Some(self.state.portfolio_equity_in(currency, fx)?)
            }
        };
        if let (Some(tracker), Some(tracker_equity)) = (self.exposure.as_mut(), tracker_equity) {
            tracker.record(&self.state, tracker_equity)?;
        }
        if self.cfg.record_equity_curve {
            self.equity.push(EquityPoint {
                ts,
                equity_quote: equity,
            });
        }
        Ok(())
    }

    /// Option analytics evaluated ONCE at replay finish (v1 contract: the last accepted
    /// event instant; per-sample greeks are a later phase). `None` when disabled, when no
    /// events were accepted, or when no option rows are registered. REPORTING ONLY —
    /// theoretical values never feed execution, which has already completed by this point.
    fn analytics_report(&self) -> crate::Result<Option<AnalyticsReport>> {
        let (Some(ts), true) = (self.last_event_ts, self.cfg.analytics.enabled) else {
            return Ok(None);
        };
        let analytics = crate::metrics::option_analytics(&self.state, &self.cfg.analytics, ts)?;
        Ok(analytics.map(|analytics| AnalyticsReport {
            evaluated_ts: ts,
            rows: analytics.rows,
            failures: analytics.failures,
        }))
    }

    /// Build the report `risk` section plus its `risk_currency` economic-model entry.
    ///
    /// `None` (section omitted) unless `[risk] report = true` or stress scenarios are
    /// configured. The greeks block appears only when option rows are registered; the
    /// defined-risk block requires the short-option margin model that classification runs
    /// under; stress revalues the FINAL portfolio at the last accepted event instant.
    fn risk_report(
        &mut self,
        analytics: Option<&AnalyticsReport>,
    ) -> crate::Result<Option<RiskReport>> {
        let stress_configured = !self.cfg.risk.stress.is_empty();
        if !self.cfg.risk.report && !stress_configured {
            return Ok(None);
        }
        let (currency, fx) = self
            .risk_fx
            .clone()
            .expect("risk_fx is resolved whenever a risk feature is active");
        self.state
            .record_economic_model("risk_currency", &currency.to_string());
        let has_options = self
            .state
            .registry
            .iter()
            .any(|(_, _, meta)| meta.asset_class == crate::instrument::AssetClass::Option);
        let greeks = (self.cfg.risk.report && has_options).then(|| {
            greeks_exposure(
                &self.state,
                self.cfg.analytics.enabled,
                analytics.map(|report| report.rows.as_slice()),
                analytics.map_or(&[][..], |report| report.failures.as_slice()),
            )
        });
        let structures = if self.cfg.risk.report {
            self.cfg
                .options
                .short_margin
                .map(|model| defined_risk_structures(&self.state, &model))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let stress = if stress_configured {
            let base_equity = self.final_equity_in(&currency, &fx)?;
            stress_scenarios(
                &self.state,
                &self.cfg.risk.stress,
                &self.cfg.analytics,
                self.last_event_ts,
                &currency,
                &fx,
                base_equity,
            )?
        } else {
            Vec::new()
        };
        Ok(Some(RiskReport {
            currency: currency.to_string(),
            last: self
                .exposure
                .as_ref()
                .and_then(|tracker| tracker.last_metrics()),
            peak: self
                .exposure
                .as_ref()
                .and_then(|tracker| tracker.peak_metrics()),
            greeks,
            defined_risk_structures: structures,
            stress,
        }))
    }

    /// Final portfolio equity in the risk currency (multi-quote registries fold through
    /// FX; single-quote registries reuse the equity-sample path).
    fn final_equity_in(&self, currency: &Asset, fx: &FxTable) -> crate::Result<Decimal> {
        if registry_quote_count(&self.state.registry) > 1 {
            self.state.portfolio_equity_in(currency, fx)
        } else {
            record_equity(
                &self.state,
                self.multi_instrument,
                self.primary_ix,
                self.reporting_fx.as_ref(),
            )
            .map(|equity| equity.unwrap_or(Decimal::ZERO))
        }
    }

    fn finish(
        mut self,
        strategy_diagnostics: serde_json::Map<String, serde_json::Value>,
        analytics: Option<AnalyticsReport>,
        risk: Option<RiskReport>,
    ) -> BacktestReport {
        let fills = self.state.take_fill_log();
        let (total_fees, turnover) = report_costs(&fills, &self.state);
        let short_selling = short_selling_report(
            self.cfg,
            &self.state,
            &fills,
            self.corp_actions.settlements(),
        );
        let options = options_report(self.cfg, &self.state, &fills);
        let deferred: Vec<OrderIntent> =
            self.pending_bar_intents.iter().flatten().cloned().collect();
        let mut parameters = BacktestParameters::from_config(self.cfg);
        parameters.economic_models = self.state.economic_models.clone();
        let details = ReportDetails {
            parameters,
            data: report_data(
                self.cfg,
                self.format,
                self.processed_events,
                self.first_event_ts,
                self.last_event_ts,
            ),
            fills,
            total_fees: total_fees.to_string(),
            turnover: turnover.to_string(),
            risk_rejection_count: self.state.risk_rejection_count,
            execution_rejection_count: self.state.execution_rejection_count,
            rejections: self.state.rejection_log.clone(),
            pending_orders: report_pending_orders(&self.state, &deferred),
            final_positions: report_final_positions(&self.state),
            first_fill_event: self.first_fill_event,
            first_fill_ts: self.first_fill_ts,
            strategy_diagnostics,
            corp_action_settlements: self.corp_actions.settlements().to_vec(),
            roll_ledger: self.roll_ledger.clone(),
            cash_flows: self.state.cash_flows.records().to_vec(),
            short_selling,
            options,
            analytics,
            risk,
            liquidations: self.state.liquidations.clone(),
        };
        finalize_report(
            self.cfg,
            self.equity,
            &self.metrics,
            self.periods_per_year,
            details,
            self.started,
        )
    }
}

/// Build the `short_selling` report section: named model and rates, borrow-event ledger,
/// total borrow cost, dividends paid while short, forced buy-in and liquidation counts.
/// `None` (omitted from the report) when the policy is disabled.
fn short_selling_report(
    cfg: &BacktestConfig,
    state: &GlobalState,
    fills: &[crate::events::FillRecord],
    settlements: &[super::corp_actions::CorpActionSettlement],
) -> Option<ShortSellingReport> {
    if !cfg.short_selling.enabled {
        return None;
    }
    let model = &cfg.short_selling.margin_model;
    let dividends_paid_short: Decimal = settlements
        .iter()
        .filter(|settlement| {
            settlement.position_before < Decimal::ZERO
                && matches!(
                    settlement.kind,
                    CorpActionKind::CashDividend { .. } | CorpActionKind::SpecialCash { .. }
                )
        })
        .map(|settlement| -settlement.cash_delta)
        .sum();
    let forced_buyins = state
        .short
        .events
        .iter()
        .filter(|event| event.kind == crate::state::BorrowEventKind::ForcedBuyIn)
        .count();
    let liquidations = fills
        .iter()
        .filter(|fill| fill.simulation_model.as_deref() == Some(SHORT_LIQUIDATION_SIMULATION_MODEL))
        .count();
    Some(ShortSellingReport {
        margin_model: model.name().into(),
        initial_pct: model.initial_pct().to_string(),
        maintenance_pct: model.maintenance_pct().to_string(),
        total_borrow_cost: state.short.total_borrow_cost().to_string(),
        dividends_paid_short: dividends_paid_short.to_string(),
        forced_buyins,
        liquidations,
        borrow_events: state.short.events.clone(),
    })
}

/// Build the `options` report section: margin model plus parameters, settlement decision
/// counts and records, multi-leg policy, and the leg groups seen on fills. `None` (omitted
/// from the report) when no option rows are registered.
fn options_report(
    cfg: &BacktestConfig,
    state: &GlobalState,
    fills: &[crate::events::FillRecord],
) -> Option<OptionsReport> {
    use crate::state::OptionEventKind;
    let has_options = state
        .registry
        .iter()
        .any(|(_, _, meta)| meta.asset_class == crate::instrument::AssetClass::Option);
    if !has_options {
        return None;
    }
    let count = |kind: OptionEventKind| {
        state
            .options
            .events
            .iter()
            .filter(|event| event.kind == kind)
            .count()
    };
    let mut leg_groups: Vec<String> = Vec::new();
    for fill in fills {
        if let Some(group) = &fill.leg_group {
            if !leg_groups.iter().any(|seen| seen == group) {
                leg_groups.push(group.clone());
            }
        }
    }
    let short_option_liquidations = fills
        .iter()
        .filter(|fill| {
            fill.simulation_model.as_deref()
                == Some(crate::state::options::SHORT_OPTION_LIQUIDATION_SIMULATION_MODEL)
        })
        .count();
    Some(OptionsReport {
        short_margin_model: cfg
            .options
            .short_margin
            .map(|model| model.name().to_owned()),
        short_margin_a: cfg.options.short_margin.map(|model| model.a().to_string()),
        short_margin_b: cfg.options.short_margin.map(|model| model.b().to_string()),
        exercise_shortfall: cfg.options.exercise_shortfall.name().to_owned(),
        multi_leg: cfg.options.multi_leg.name().to_owned(),
        exercises: count(OptionEventKind::Exercise),
        assignments: count(OptionEventKind::Assignment),
        worthless_expiries: count(OptionEventKind::WorthlessExpiry),
        early_exercises: count(OptionEventKind::EarlyExercise),
        scheduled_assignments: count(OptionEventKind::ScheduledAssignment),
        short_option_liquidations,
        events: state.options.events.clone(),
        leg_groups,
    })
}

/// Load every configured economics source before replay (fail closed in both modes) and
/// record the run-shape economic models up front (variation margin, fx financing, derived
/// defaults); per-use models are recorded at their point of use.
fn load_economics(
    cfg: &BacktestConfig,
    state: &mut GlobalState,
) -> crate::Result<EconomicsRuntime> {
    let economics = EconomicsRuntime::from_config(cfg, &state.registry)?;
    economics.record_run_models(cfg, state);
    Ok(economics)
}

/// Fail closed on every run-policy misconfiguration before replay: order lifecycle, roll
/// policy legs, `[analytics]` sourced inputs (a missing input is a named config error,
/// never a defaulted number), and `[risk]` settings.
fn validate_run_policies(cfg: &BacktestConfig, state: &GlobalState) -> crate::Result<()> {
    validate_order_policies(cfg)?;
    validate_roll_policy(cfg, state)?;
    cfg.analytics
        .validate()
        .map_err(|error| crate::Error::Invalid(format!("analytics: {error}")))?;
    validate_risk_settings(cfg)
}

/// Reject order-lifecycle policies whose prerequisites are missing.
fn validate_order_policies(cfg: &BacktestConfig) -> crate::Result<()> {
    if cfg.day_expiry == DayExpiryMode::DaySession && cfg.session_filter.is_none() {
        return Err(crate::Error::Invalid(
            "day_expiry = day_session requires a session_filter".into(),
        ));
    }
    Ok(())
}

/// Reject roll policies naming legs that are not registered for this run.
fn validate_roll_policy(cfg: &BacktestConfig, state: &GlobalState) -> crate::Result<()> {
    let Some(policy) = &cfg.roll_policy else {
        return Ok(());
    };
    policy.validate()?;
    for leg in &policy.legs {
        if state.registry.index_of(&leg.instrument).is_none() {
            return Err(crate::Error::Invalid(format!(
                "dated futures roll '{}': leg {} is not registered; add it via --instrument / [[instruments]]",
                policy.root, leg.instrument
            )));
        }
    }
    Ok(())
}

fn paper_config_from_backtest(cfg: &BacktestConfig) -> crate::Result<PaperConfig> {
    let fee_schedule = match cfg.fee_schedule.trim().to_ascii_lowercase().as_str() {
        "" | "flat_bps" | "flat" => FeeSchedule::flat_bps(cfg.fee_bps),
        "maker_taker_bps" | "maker_taker" => {
            let maker = cfg.maker_fee_bps.unwrap_or(Decimal::ZERO);
            let taker = cfg.taker_fee_bps.unwrap_or(cfg.fee_bps);
            FeeSchedule::maker_taker_bps(maker, taker)
        }
        other => {
            return Err(crate::Error::Invalid(format!(
                "unsupported fee_schedule '{other}'; use flat_bps or maker_taker_bps"
            )))
        }
    };
    let participation = match cfg.max_bar_participation {
        Some(fraction) => ParticipationModel::max_bar(fraction)?,
        None => ParticipationModel::Unlimited,
    };
    Ok(PaperConfig {
        fee_bps: cfg.fee_bps,
        market_slippage_bps: cfg.slippage_bps,
        fee_schedule: Some(fee_schedule),
        participation,
        oco_trigger: cfg.oco_trigger,
        short_selling: cfg.short_selling.clone(),
        options: cfg.options.clone(),
        ..PaperConfig::default()
    })
}

/// Reporting currency plus bound FX table for runs that sample portfolio-level NAV.
///
/// Only multi-instrument replays fold per-quote equities, so they must fail closed on
/// multi-quote registries without a reporting currency and bound FX pairs. Single-instrument
/// runs mark the primary row only and never fold across quotes, so they stay untouched.
fn resolve_reporting_fx(
    cfg: &BacktestConfig,
    registry: &InstrumentRegistry,
    multi_instrument: bool,
) -> crate::Result<Option<(Asset, FxTable)>> {
    if !multi_instrument {
        return Ok(None);
    }
    let fx = validate_reporting_currency(cfg, registry)?;
    let distinct_quotes = registry
        .iter()
        .map(|(_, _, meta)| &meta.quote)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    Ok((distinct_quotes > 1).then(|| {
        let reporting = cfg
            .reporting_currency
            .clone()
            .expect("multi-quote registries were validated to name a reporting currency");
        (reporting, fx)
    }))
}

/// Resolved `[risk]` runtime pieces: section currency + FX, the optional tracker, and
/// whether tracker equity must fold across quotes itself.
struct RiskRuntime {
    fx: Option<(Asset, FxTable)>,
    tracker: Option<ExposureTracker>,
    equity_needs_fold: bool,
}

impl RiskRuntime {
    /// Resolve the risk currency/FX when any `[risk]` feature is active and build the
    /// exposure tracker when the report is enabled (zero cost otherwise).
    fn resolve(
        cfg: &BacktestConfig,
        registry: &InstrumentRegistry,
        has_reporting_fx: bool,
    ) -> crate::Result<Self> {
        let risk_active = cfg.risk.report || !cfg.risk.stress.is_empty();
        let fx = if risk_active {
            Some(resolve_risk_currency(cfg, registry)?)
        } else {
            None
        };
        let tracker = cfg.risk.report.then(|| {
            let (currency, table) = fx
                .clone()
                .expect("risk_fx is resolved whenever a risk feature is active");
            ExposureTracker::new(currency, table, cfg.options.short_margin)
        });
        let equity_needs_fold =
            fx.is_some() && !has_reporting_fx && registry_quote_count(registry) > 1;
        Ok(Self {
            fx,
            tracker,
            equity_needs_fold,
        })
    }
}

/// Distinct quote assets across the registry.
fn registry_quote_count(registry: &InstrumentRegistry) -> usize {
    registry
        .iter()
        .map(|(_, _, meta)| &meta.quote)
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// Risk-feature currency plus bound FX table: multi-quote registries require a configured
/// `reporting_currency` with bindable pairs (fail-closed); single-quote registries use
/// their one quote asset and need no FX.
fn resolve_risk_currency(
    cfg: &BacktestConfig,
    registry: &InstrumentRegistry,
) -> crate::Result<(Asset, FxTable)> {
    let fx = validate_reporting_currency(cfg, registry)?;
    let quotes: std::collections::BTreeSet<&Asset> =
        registry.iter().map(|(_, _, meta)| &meta.quote).collect();
    let currency = if quotes.len() > 1 {
        cfg.reporting_currency
            .clone()
            .expect("multi-quote registries were validated to name a reporting currency")
    } else {
        quotes
            .into_iter()
            .next()
            .cloned()
            .expect("registry always holds the primary instrument")
    };
    Ok((currency, fx))
}

fn configure_risk(
    cfg: &BacktestConfig,
    meta: &crate::instrument::InstrumentMeta,
    state: &mut GlobalState,
) -> crate::Result<RiskEngine> {
    // With the short-selling policy enabled, the blanket `RejectShort` is swapped for the
    // named `reg_t_simple` initial-margin gate; disabled runs keep the default engine (and
    // its rejection message) untouched.
    let mut risk = if cfg.short_selling.enabled {
        RiskEngine::new(vec![
            Box::new(PauseCheck),
            Box::new(ShortMarginCheck {
                initial_pct: cfg.short_selling.margin_model.initial_pct(),
            }),
            Box::new(ReduceOnlyCheck),
        ])
    } else {
        RiskEngine::default()
    };
    if let Some(max_abs) = cfg.max_position_abs {
        risk = risk.with_max_position(MaxPositionSize {
            instrument: cfg.instrument.clone(),
            max_abs,
        });
    }
    if let Some(max_loss) = cfg.max_daily_loss_quote {
        let quote = meta.quote.clone();
        state.daily_risk_quote = Some(quote.clone());
        risk = risk.with_max_daily_loss(MaxDailyLossQuote { quote, max_loss });
    }
    if let Some(limit) = cfg.risk.max_gross_exposure {
        let (currency, fx) = resolve_risk_currency(cfg, &state.registry)?;
        risk = risk.with_max_gross_exposure(MaxGrossExposure {
            limit,
            currency,
            fx,
        });
    }
    Ok(risk.with_multi_leg(cfg.options.multi_leg))
}

fn load_bar_series(cfg: &BacktestConfig, format: DataFormat) -> crate::Result<Option<BarSeries>> {
    if format == DataFormat::Ohlcv {
        BarSeries::from_csv_path_or_pbar(&cfg.data_path, default_tick_size())
            .map(Some)
            .map_err(crate::Error::Io)
    } else {
        Ok(None)
    }
}

fn cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|f| f.load(Ordering::Relaxed))
}

fn resolve_periods_per_year(cfg: &BacktestConfig, series: Option<&BarSeries>) -> f64 {
    if !cfg.auto_periods_per_year {
        return cfg.periods_per_year;
    }
    if let Some(iv) = &cfg.bar_interval {
        return periods_per_year_from_interval_for_class(iv, cfg.asset_class);
    }
    if let Some(series) = series {
        if series.len() >= 2 {
            return series.infer_periods_per_year(cfg.asset_class);
        }
    }
    cfg.periods_per_year
}

/// One NAV sample: multi-quote registries convert into the reporting currency (fail-closed on a
/// missing rate); single-quote registries keep the existing fast paths byte-for-byte.
fn record_equity(
    state: &GlobalState,
    multi: bool,
    primary_ix: usize,
    reporting_fx: Option<&(Asset, FxTable)>,
) -> crate::Result<Option<Decimal>> {
    if let Some((reporting, fx)) = reporting_fx {
        return state.portfolio_equity_in(reporting, fx).map(Some);
    }
    if multi {
        Ok(Some(state.portfolio_equity()))
    } else {
        Ok(state.mark_to_market_equity_ix(primary_ix))
    }
}

fn event_ts(ev: &Event) -> time::OffsetDateTime {
    ev.timestamp_or_now()
}
