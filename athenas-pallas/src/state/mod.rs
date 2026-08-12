//! Authoritative in-memory book, balances, orders, and positions.

mod account;
pub mod cashflow;
pub mod fx;
mod market;
pub mod oms;
pub mod options;
pub mod short;

pub use crate::instrument::{InstrumentIndex, InstrumentMeta, InstrumentRegistry};
pub use cashflow::{CashFlowKind, CashFlowLedger, CashFlowRecord};
pub use fx::FxTable;
pub use options::{OptionEvent, OptionEventKind, OptionLedger};
pub use short::{BorrowEvent, BorrowEventKind, ShortLedger, ShortRowState};

use self::oms::OrderStore;
use crate::book::MboBook;
use crate::events::StrategyId;
use crate::events::{BookL2Snapshot, FillRecord, RejectionRecord};
use crate::instrument::{Asset, InstrumentId};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::collections::HashMap;
use time::{Date, OffsetDateTime};

/// One forced liquidation, recorded by every forced-liquidation path (derivative
/// mid-price, equity-short maintenance, short-option maintenance) into
/// [`GlobalState::liquidations`]. Futures-expiry settlement is scheduled contract
/// mechanics, not a liquidation, and is deliberately excluded.
#[derive(Clone, Debug, serde::Serialize)]
pub struct LiquidationRecord {
    /// Replay time the forced close was applied.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Instrument force-closed.
    pub instrument: InstrumentId,
    /// Signed position closed (negative = a short was bought back).
    #[serde(with = "rust_decimal::serde::str")]
    pub qty: Decimal,
    /// Mark the close executed at.
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    /// Margin/collateral shortfall that triggered the liquidation (quote units of the
    /// instrument, positive).
    #[serde(with = "rust_decimal::serde::str")]
    pub shortfall: Decimal,
    /// Liquidation penalty charged (zero when no fee model is configured).
    #[serde(with = "rust_decimal::serde::str")]
    pub fee: Decimal,
    /// Named model of the path that forced the close.
    pub model: &'static str,
}

/// Central view updated serially by the engine.
#[derive(Clone, Debug)]
pub struct GlobalState {
    /// Registered instruments and dense indices.
    pub registry: InstrumentRegistry,
    /// Last trade price per instrument row.
    pub last_trade: Vec<Option<(OffsetDateTime, Decimal)>>,
    /// Best bid/ask per row.
    pub l1: Vec<Option<(OffsetDateTime, Decimal, Decimal)>>,
    /// Open orders by id (OMS surface, see [`OrderStore`]).
    pub open_orders: OrderStore,
    /// Free balances.
    pub balances: HashMap<Asset, Decimal>,
    /// Net base position per instrument row (signed) - venue / account **aggregate**.
    pub positions: Vec<Decimal>,
    /// Average entry price for open futures/perpetual positions.
    pub average_entry_price: Vec<Option<Decimal>>,
    /// Attributed net base per `(instrument_row, strategy_id)` when fills carry a [`StrategyId`].
    ///
    /// Sums over strategies may differ from [`Self::positions`] if some fills are untagged or cross-strategy hedges.
    pub strategy_positions: FxHashMap<(usize, StrategyId), Decimal>,
    /// Latest shallow L2 snapshot per row (if subscribed).
    pub l2: Vec<Option<BookL2Snapshot>>,
    /// Reset-aware MBO/L3 reconstruction per row (void-position queue model).
    pub l3: Vec<Option<MboBook>>,
    /// Mark-to-market equity anchor for UTC calendar daily loss (quote asset must match risk rule).
    pub risk_day_anchor: Option<(Date, Decimal)>,
    /// When set, [`Self::refresh_daily_risk_anchor`] uses this quote for equity day rollover (UTC date).
    pub daily_risk_quote: Option<Asset>,
    /// Trading paused (risk/engine).
    pub paused: bool,
    /// Algorithmic trading enabled/disabled (distinct from operator [`Self::paused`]).
    pub trading_state: crate::events::TradingState,
    /// Last bar close per row (fallback for mid).
    pub bar_close: Vec<Option<Decimal>>,
    /// Last bar high per row (intrabar fill checks).
    pub bar_high: Vec<Option<Decimal>>,
    /// Last bar low per row (intrabar fill checks).
    pub bar_low: Vec<Option<Decimal>>,
    /// Latest completed bar volume per row (participation caps).
    pub bar_volume: Vec<Option<Decimal>>,
    /// Fill count for reporting.
    pub fill_count: u64,
    /// Timestamp of the last market event applied.
    pub last_event_ts: Option<OffsetDateTime>,
    /// Fill blotter for JSON export.
    pub fill_log: Vec<FillRecord>,
    /// Rejected order requests retained for strategy feedback and reporting.
    pub rejection_log: Vec<RejectionRecord>,
    /// Forced liquidations across every path (derivative, equity short, short option),
    /// oldest first (reported under the skip-if-empty `liquidations` section).
    pub liquidations: Vec<LiquidationRecord>,
    /// Append-only ledger of non-fill cash movements (funding, coupons, settlements, ...).
    pub cash_flows: CashFlowLedger,
    /// Equity short-borrow side-ledger (inert unless the short-selling policy is active).
    pub short: ShortLedger,
    /// Listed-option settlement ledger (exercise/assignment/worthless-expiry decisions).
    pub options: OptionLedger,
    /// Risk rejection count.
    pub risk_rejection_count: u64,
    /// Execution rejection count.
    pub execution_rejection_count: u64,
    /// Half-spread for synthetic L1 from bar close (basis points).
    pub synthetic_half_spread_bps: Decimal,
    /// Named economic models observed during the run (`key -> model`), collected at the
    /// point of use and reported under `parameters.economic_models` when non-empty.
    pub economic_models: std::collections::BTreeMap<String, String>,
    /// Lazily-built option topology derived solely from the immutable registry (built once
    /// per run on first collateral computation; a cloned state keeps the cache because the
    /// registry it derives from is cloned identically).
    pub(crate) option_topology: std::cell::OnceCell<options::OptionTopology>,
    /// Lazily-built lifecycle plan derived solely from the immutable registry (built once
    /// per run on the first post-bar lifecycle sweep; shared via `Arc` so the sweep can
    /// hold the plan's row metadata while mutating state).
    pub(crate) lifecycle_plan: std::cell::OnceCell<std::sync::Arc<LifecyclePlan>>,
    /// Lazily-built valuation plan derived solely from the immutable registry (built once
    /// per run on the first NAV sample; a cloned state keeps the cache because the
    /// registry it derives from is cloned identically).
    pub(crate) valuation_plan: std::cell::OnceCell<ValuationPlan>,
    /// Lazily-built list of option-row registry indices (ascending registry order) for
    /// analytics passes, derived solely from the immutable registry (built once per run on
    /// first use; shared by the finish-time report and the per-event protocol snapshot).
    pub(crate) analytics_option_rows: std::cell::OnceCell<Vec<usize>>,
}

/// Registry-derived per-run valuation plan: the quote-currency buckets NAV sampling folds
/// into, in ascending asset order (the same `BTreeSet` order the per-sample bucket scan
/// used to derive, so FX conversion — and therefore fail-closed error naming — visits
/// buckets in an IDENTICAL order), plus per-row routing so one registry pass fills every
/// bucket instead of one full pass per quote currency.
#[derive(Clone, Debug)]
pub(crate) struct ValuationPlan {
    /// Distinct quote assets, ascending (bucket identity and conversion order).
    pub(crate) bucket_assets: Vec<Asset>,
    /// Dense row -> index into [`Self::bucket_assets`] for the row's quote currency.
    pub(crate) row_bucket: Vec<u32>,
    /// Rows [`GlobalState::portfolio_equity_in`] must skip: cash-regime rows (asset classes
    /// outside Future/Perpetual) whose base is itself a bucket currency — that inventory is
    /// shared cash, already counted in its own bucket (e.g. the base of an FX conversion
    /// row).
    pub(crate) row_skipped_as_shared_cash: Vec<bool>,
    /// Rows [`GlobalState::debug_assert_reconciled`] checks balances-vs-positions on
    /// (ascending): cash-regime rows whose base asset no other cash-regime row shares and
    /// is not itself a registry quote currency (that balance is shared cash, not the row's
    /// position authority).
    pub(crate) reconciled_base_rows: Vec<usize>,
    /// Equity-class rows (ascending): the short-ledger reconciliation sweep's domain.
    pub(crate) equity_rows: Vec<usize>,
}

impl ValuationPlan {
    fn build(registry: &InstrumentRegistry) -> Self {
        let cash_regime = |meta: &InstrumentMeta| {
            !matches!(
                meta.asset_class,
                crate::instrument::AssetClass::Future | crate::instrument::AssetClass::Perpetual
            )
        };
        let quotes: std::collections::BTreeSet<&Asset> =
            registry.iter().map(|(_, _, meta)| &meta.quote).collect();
        let bucket_assets: Vec<Asset> = quotes.into_iter().cloned().collect();
        let bucket_of = |asset: &Asset| bucket_assets.binary_search(asset);
        let mut base_row_counts: FxHashMap<&Asset, usize> = FxHashMap::default();
        for (_, _, meta) in registry.iter() {
            if cash_regime(meta) {
                *base_row_counts.entry(&meta.base).or_insert(0) += 1;
            }
        }
        let mut row_bucket = Vec::with_capacity(registry.len());
        let mut row_skipped_as_shared_cash = Vec::with_capacity(registry.len());
        let mut reconciled_base_rows = Vec::new();
        let mut equity_rows = Vec::new();
        for (ix, _, meta) in registry.iter() {
            let bucket = bucket_of(&meta.quote).expect("every quote asset is a bucket");
            row_bucket.push(u32::try_from(bucket).expect("bucket count fits u32"));
            let base_is_bucket = bucket_of(&meta.base).is_ok();
            row_skipped_as_shared_cash.push(cash_regime(meta) && base_is_bucket);
            if cash_regime(meta) && base_row_counts.get(&meta.base) == Some(&1) && !base_is_bucket {
                reconciled_base_rows.push(ix.0);
            }
            if meta.asset_class == crate::instrument::AssetClass::Equity {
                equity_rows.push(ix.0);
            }
        }
        Self {
            bucket_assets,
            row_bucket,
            row_skipped_as_shared_cash,
            reconciled_base_rows,
            equity_rows,
        }
    }
}

/// Registry-derived per-run lifecycle plan: the rows the post-bar lifecycle sweep must
/// visit — Future / Perpetual (margin liquidation, funding, expiry), Bond (coupons), and
/// Option (expiry) — in ascending registry order, with each row's metadata cloned once per
/// run instead of once per row per bar. Rows of every other asset class are provably
/// no-ops for the sweep (no liquidation check, no scheduled cash flow) and are excluded.
#[derive(Clone, Debug)]
pub(crate) struct LifecyclePlan {
    /// `(registry index, row metadata)` pairs, ascending by index (the sweep's scan order).
    pub(crate) rows: Vec<(usize, InstrumentMeta)>,
}

impl LifecyclePlan {
    fn build(registry: &InstrumentRegistry) -> Self {
        let rows = registry
            .iter()
            .filter(|(_, _, meta)| {
                matches!(
                    meta.asset_class,
                    crate::instrument::AssetClass::Future
                        | crate::instrument::AssetClass::Perpetual
                        | crate::instrument::AssetClass::Bond
                        | crate::instrument::AssetClass::Option
                )
            })
            .map(|(ix, _, meta)| (ix.0, meta.clone()))
            .collect();
        Self { rows }
    }
}

impl GlobalState {
    /// New state from a registry and optional initial balances.
    pub fn new(registry: InstrumentRegistry, initial_balances: HashMap<Asset, Decimal>) -> Self {
        let n = registry.len();
        Self {
            registry,
            last_trade: vec![None; n],
            l1: vec![None; n],
            open_orders: OrderStore::new(),
            balances: initial_balances,
            positions: vec![Decimal::ZERO; n],
            average_entry_price: vec![None; n],
            strategy_positions: FxHashMap::default(),
            l2: vec![None; n],
            l3: vec![None; n],
            risk_day_anchor: None,
            daily_risk_quote: None,
            paused: false,
            trading_state: crate::events::TradingState::Enabled,
            bar_close: vec![None; n],
            bar_high: vec![None; n],
            bar_low: vec![None; n],
            bar_volume: vec![None; n],
            fill_count: 0,
            last_event_ts: None,
            fill_log: Vec::new(),
            rejection_log: Vec::new(),
            liquidations: Vec::new(),
            cash_flows: CashFlowLedger::default(),
            short: ShortLedger::new(n),
            options: OptionLedger::default(),
            risk_rejection_count: 0,
            execution_rejection_count: 0,
            synthetic_half_spread_bps: Decimal::from(5u64),
            economic_models: std::collections::BTreeMap::new(),
            option_topology: std::cell::OnceCell::new(),
            lifecycle_plan: std::cell::OnceCell::new(),
            valuation_plan: std::cell::OnceCell::new(),
            analytics_option_rows: std::cell::OnceCell::new(),
        }
    }

    /// The run's valuation plan, built on first use from the immutable registry. Returns a
    /// plain borrow (unlike [`Self::lifecycle_plan`]'s `Arc`) because every consumer reads
    /// through `&self` without mutating state while holding the plan.
    pub(crate) fn valuation_plan(&self) -> &ValuationPlan {
        self.valuation_plan
            .get_or_init(|| ValuationPlan::build(&self.registry))
    }

    /// Registry indices of option rows in ascending registry order (the exact rows — and
    /// order — the per-pass `registry.iter()` filter used to re-derive), built once per
    /// run from the immutable registry for analytics passes.
    pub(crate) fn analytics_option_rows(&self) -> &[usize] {
        self.analytics_option_rows.get_or_init(|| {
            self.registry
                .iter()
                .filter(|(_, _, meta)| meta.asset_class == crate::instrument::AssetClass::Option)
                .map(|(ix, _, _)| ix.0)
                .collect()
        })
    }

    /// The run's lifecycle plan, built on first use from the immutable registry. Returns a
    /// shared handle so callers can iterate the plan while mutating this state.
    pub(crate) fn lifecycle_plan(&self) -> std::sync::Arc<LifecyclePlan> {
        self.lifecycle_plan
            .get_or_init(|| std::sync::Arc::new(LifecyclePlan::build(&self.registry)))
            .clone()
    }

    /// Record that `model` produced values for `key` during this run.
    ///
    /// A key already holding a different model keeps both, comma-joined in sorted order,
    /// so a mixed run (e.g. one perp on historical funding, another on the constant
    /// default) never hides a model that was actually used.
    pub fn record_economic_model(&mut self, key: &str, model: &str) {
        match self.economic_models.get_mut(key) {
            None => {
                self.economic_models
                    .insert(key.to_owned(), model.to_owned());
            }
            Some(existing) => {
                if existing.split(',').any(|entry| entry == model) {
                    return;
                }
                let mut entries: Vec<&str> = existing.split(',').collect();
                entries.push(model);
                entries.sort_unstable();
                *existing = entries.join(",");
            }
        }
    }

    /// Drain recorded fills (for report generation).
    pub fn take_fill_log(&mut self) -> Vec<FillRecord> {
        std::mem::take(&mut self.fill_log)
    }

    /// Refresh UTC-day equity anchor for [`crate::engine::risk::MaxDailyLossQuote`] after rollover or first tick.
    pub fn refresh_daily_risk_anchor(&mut self, now: OffsetDateTime) {
        let Some(ref quote) = self.daily_risk_quote else {
            return;
        };
        let today = now.date();
        match self.risk_day_anchor {
            None => {
                self.risk_day_anchor = Some((today, self.mark_equity_quote(quote)));
            }
            Some((day, _)) if day != today => {
                self.risk_day_anchor = Some((today, self.mark_equity_quote(quote)));
            }
            _ => {}
        }
    }

    /// Mark-to-market equity in `quote` using mids (open positions valued at [`Self::mid_or_last`]).
    pub fn mark_equity_quote(&self, quote: &crate::instrument::Asset) -> Decimal {
        self.portfolio_equity_for_quote(quote)
    }

    /// Increment a free balance (coupons, funding, etc.).
    pub fn apply_balance_delta(&mut self, asset: &Asset, delta: Decimal) {
        let entry = self.balances.entry(asset.clone()).or_insert(Decimal::ZERO);
        *entry += delta;
    }

    /// Apply one non-fill cash movement: move the balance and append the ledger record.
    pub fn apply_cash_flow(&mut self, record: CashFlowRecord) {
        let asset = record.asset.clone();
        self.apply_balance_delta(&asset, record.amount);
        self.cash_flows.push(record);
    }

    /// Portfolio mark-to-market in one quote currency (avoids double-counting shared cash).
    pub fn portfolio_equity_for_quote(&self, quote: &Asset) -> Decimal {
        let mut quote_cash_added = false;
        let mut total = Decimal::ZERO;
        for (ix, _, meta) in self.registry.iter() {
            if meta.quote != *quote {
                continue;
            }
            if !quote_cash_added {
                total += self.balances.get(quote).copied().unwrap_or(Decimal::ZERO);
                quote_cash_added = true;
            }
            let mid = self.mid_or_last_ix(ix.0).unwrap_or(Decimal::ZERO);
            total += self.position_value(ix.0, meta, mid);
        }
        if !quote_cash_added {
            total += self.balances.get(quote).copied().unwrap_or(Decimal::ZERO);
        }
        total
    }

    /// Total portfolio equity for a single-quote registry.
    ///
    /// Numbers in different quote currencies are unlike units, so this must never fold across
    /// quotes: multi-quote runs use [`Self::portfolio_equity_in`] with an explicit reporting
    /// currency instead. Debug builds assert the registry has at most one quote asset.
    pub fn portfolio_equity(&self) -> Decimal {
        let plan = self.valuation_plan();
        debug_assert!(
            plan.bucket_assets.len() <= 1,
            "portfolio_equity sums unlike quote units; multi-quote registries must use portfolio_equity_in"
        );
        plan.bucket_assets
            .iter()
            .map(|quote| self.portfolio_equity_for_quote(quote))
            .fold(Decimal::ZERO, |a, b| a + b)
    }

    /// Portfolio equity in `reporting`, converting each quote-currency bucket at current FX mids.
    ///
    /// Fail-closed: a bucket with non-zero equity whose quote has no bound rate in `fx` is an
    /// error naming the pair. Every asset is counted exactly once: quote-currency cash in its own
    /// bucket, cash-regime holdings via their instrument mid unless the base is itself a bucket
    /// currency (already counted as cash — e.g. the base of an FX conversion row), and margin
    /// rows via unrealized PnL.
    pub fn portfolio_equity_in(&self, reporting: &Asset, fx: &FxTable) -> crate::Result<Decimal> {
        // One registry pass routes every row to its quote bucket through the run's
        // valuation plan (buckets seeded with their cash first, rows added in registry
        // order — the same per-bucket addition order as the former one-pass-per-quote
        // scan), then buckets convert in ascending asset order so a missing rate names
        // the same first pair it always did.
        let plan = self.valuation_plan();
        let mut buckets: Vec<Decimal> = plan
            .bucket_assets
            .iter()
            .map(|asset| self.balances.get(asset).copied().unwrap_or(Decimal::ZERO))
            .collect();
        for (ix, _, meta) in self.registry.iter() {
            if plan.row_skipped_as_shared_cash[ix.0] {
                continue;
            }
            let mid = self.mid_or_last_ix(ix.0).unwrap_or(Decimal::ZERO);
            buckets[plan.row_bucket[ix.0] as usize] += self.position_value(ix.0, meta, mid);
        }
        let mut total = Decimal::ZERO;
        for (bucket, quote) in buckets.iter().zip(&plan.bucket_assets) {
            if bucket.is_zero() {
                continue;
            }
            let rate = fx.rate(self, quote, reporting).ok_or_else(|| {
                crate::Error::Invalid(format!(
                    "portfolio equity in {reporting}: no FX rate for {quote}->{reporting}"
                ))
            })?;
            total += *bucket * rate;
        }
        Ok(total)
    }

    /// Debug-build invariant: `balances[base]` matches `positions[ix]` for every cash-regime row
    /// (asset classes outside Future/Perpetual) whose base asset no other cash-regime row shares.
    ///
    /// Cash-regime rows keep base inventory in `balances`, so the two views must agree after
    /// every settlement point. Rows whose base is itself a registry quote currency are exempt:
    /// that balance is shared cash (see [`Self::portfolio_equity_in`]), not the row's position
    /// authority. Compiled out of release builds.
    pub fn debug_assert_reconciled(&self) {
        if !cfg!(debug_assertions) {
            return;
        }
        // WHICH rows to check is pure registry topology, precomputed once per run on the
        // valuation plan (instead of rebuilding a quote set and base-uniqueness map on
        // every call); the assertions themselves still read live balances/positions.
        let plan = self.valuation_plan();
        for &row in &plan.reconciled_base_rows {
            let ix = crate::instrument::InstrumentIndex(row);
            let id = self.registry.id(ix).expect("planned row is registered");
            let meta = self.registry.meta(ix).expect("planned row has metadata");
            let balance = self
                .balances
                .get(&meta.base)
                .copied()
                .unwrap_or(Decimal::ZERO);
            assert_eq!(
                balance, self.positions[row],
                "unreconciled {id}: balances[{}] != positions[{}]",
                meta.base, row
            );
        }
        if self.short.is_active() {
            for &row in &plan.equity_rows {
                let ix = crate::instrument::InstrumentIndex(row);
                let id = self.registry.id(ix).expect("planned row is registered");
                let expected = (-self.positions[row]).max(Decimal::ZERO);
                assert_eq!(
                    self.short.borrowed_qty(row),
                    expected,
                    "unreconciled short ledger {id}: borrowed_qty != max(-positions[{}], 0)",
                    row
                );
            }
        }
    }

    fn position_exposure(meta: &InstrumentMeta, base: Decimal, mid: Decimal) -> Decimal {
        match meta.asset_class {
            crate::instrument::AssetClass::Future
            | crate::instrument::AssetClass::Perpetual
            | crate::instrument::AssetClass::Option => {
                let mult = meta.contract_multiplier.unwrap_or(Decimal::ONE);
                base * mid * mult
            }
            _ => base * mid,
        }
    }

    fn position_value(&self, ix: usize, meta: &InstrumentMeta, mid: Decimal) -> Decimal {
        if matches!(
            meta.asset_class,
            crate::instrument::AssetClass::Future | crate::instrument::AssetClass::Perpetual
        ) {
            let entry = self.average_entry_price[ix].unwrap_or(mid);
            let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
            return (mid - entry) * self.positions[ix] * multiplier;
        }
        let base = self
            .balances
            .get(&meta.base)
            .copied()
            .unwrap_or(Decimal::ZERO);
        Self::position_exposure(meta, base, mid)
    }

    /// Mid price or last trade fallback.
    pub fn mid_or_last(&self, inst: &InstrumentId) -> Option<Decimal> {
        let ix = self.ix_of(inst)?;
        if let Some(Some((_, bid, ask))) = self.l1.get(ix) {
            Some((*bid + *ask) / Decimal::from(2u64))
        } else if let Some(Some((_, p))) = self.last_trade.get(ix) {
            Some(*p)
        } else {
            self.bar_close.get(ix).and_then(|c| *c)
        }
    }

    /// Net base position for an instrument (zero if unregistered).
    pub fn position_qty(&self, inst: &InstrumentId) -> Decimal {
        self.ix_of(inst)
            .and_then(|ix| self.positions.get(ix).copied())
            .unwrap_or(Decimal::ZERO)
    }

    /// Attributed net base position for a sub-strategy on an instrument.
    pub fn strategy_position_qty(&self, inst: &InstrumentId, strategy_id: &StrategyId) -> Decimal {
        let Some(ix) = self.ix_of(inst) else {
            return Decimal::ZERO;
        };
        self.strategy_positions
            .get(&(ix, strategy_id.clone()))
            .copied()
            .unwrap_or(Decimal::ZERO)
    }

    /// Mid price for a dense instrument row (no hash lookup).
    pub fn mid_or_last_ix(&self, ix: usize) -> Option<Decimal> {
        if let Some(Some((_, bid, ask))) = self.l1.get(ix) {
            Some((*bid + *ask) / Decimal::from(2u64))
        } else if let Some(Some((_, p))) = self.last_trade.get(ix) {
            Some(*p)
        } else {
            self.bar_close.get(ix).and_then(|c| *c)
        }
    }

    /// Mark-to-market equity for one instrument row.
    pub fn mark_to_market_equity_ix(&self, ix: usize) -> Option<Decimal> {
        let mid = self.mid_or_last_ix(ix)?;
        let meta = self.registry.meta(InstrumentIndex(ix))?;
        let quote = self
            .balances
            .get(&meta.quote)
            .copied()
            .unwrap_or(Decimal::ZERO);
        Some(quote + self.position_value(ix, meta, mid))
    }

    /// Mark-to-market equity in quote using mid or last trade.
    pub fn mark_to_market_equity(&self, inst: &InstrumentId) -> Option<Decimal> {
        let ix = self.ix_of(inst)?;
        self.mark_to_market_equity_ix(ix)
    }

    /// Owned deep clone of the full account state, including the accumulated fill,
    /// rejection, and cash-flow logs — cost grows with the blotter, so this is intended
    /// for external callers that need an owned copy, not for engine hot paths (those
    /// borrow `&GlobalState` directly).
    pub fn snapshot(&self) -> GlobalState {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::AccountEvent;
    use crate::events::{OrderId, Side, StrategyId};
    use crate::instrument::Asset;
    use rust_decimal::Decimal;
    use std::collections::HashMap;

    #[test]
    fn apply_bar_uses_configured_synthetic_spread() {
        let i = crate::instrument::InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let reg = InstrumentRegistry::from_instruments(inst);
        let mut state = GlobalState::new(reg, HashMap::new());
        let tick = crate::series::bar::default_tick_size();
        let bar = crate::series::bar::Bar {
            ts_unix_nanos: time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64,
            open_ticks: 9_900_000_000,
            high_ticks: 10_200_000_000,
            low_ticks: 9_800_000_000,
            close_ticks: 10_000_000_000,
            volume_lots: 1,
        };
        state.apply_bar(0, &bar, tick, Decimal::from(100u64));
        let (_, bid, ask) = state.l1[0].unwrap();
        assert_eq!(bid, Decimal::new(99, 0));
        assert_eq!(ask, Decimal::new(101, 0));
    }

    #[test]
    fn mark_equity_includes_cash() {
        let i = crate::instrument::InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USDT".into()), Decimal::from(1000u64));
        let reg = InstrumentRegistry::from_instruments(inst);
        let s = GlobalState::new(reg, bal);
        assert_eq!(
            s.mark_equity_quote(&Asset("USDT".into())),
            Decimal::from(1000u64)
        );
    }

    #[test]
    fn strategy_positions_from_tagged_fills() {
        let i = crate::instrument::InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USDT".into()), Decimal::from(1000u64));
        let reg = InstrumentRegistry::from_instruments(inst);
        let mut st = GlobalState::new(reg, bal);
        let sid_a = StrategyId::new("momentum");
        let sid_b = StrategyId::new("mean_rev");
        st.apply_account(&AccountEvent::Fill {
            order_id: OrderId::new_v4(),
            instrument: i.clone(),
            side: Side::Buy,
            price: Decimal::from(50u64),
            qty: Decimal::new(1, 1),
            fee: Decimal::ZERO,
            fee_asset: Asset("USDT".into()),
            client_order_id: None,
            oco_group: None,
            strategy_id: Some(sid_a.clone()),
            simulation_model: None,
            fee_schedule: None,
            participation_model: None,
            leg_group: None,
        });
        st.apply_account(&AccountEvent::Fill {
            order_id: OrderId::new_v4(),
            instrument: i.clone(),
            side: Side::Sell,
            price: Decimal::from(50u64),
            qty: Decimal::new(5, 2),
            fee: Decimal::ZERO,
            fee_asset: Asset("USDT".into()),
            client_order_id: None,
            oco_group: None,
            strategy_id: Some(sid_b.clone()),
            simulation_model: None,
            fee_schedule: None,
            participation_model: None,
            leg_group: None,
        });
        assert_eq!(st.position_qty(&i), Decimal::new(5, 2));
        assert_eq!(st.strategy_position_qty(&i, &sid_a), Decimal::new(1, 1));
        assert_eq!(st.strategy_position_qty(&i, &sid_b), -Decimal::new(5, 2));
    }

    fn forex_meta(base: &str, quote: &str) -> InstrumentMeta {
        let mut meta = InstrumentMeta::spot(base, quote);
        meta.asset_class = crate::instrument::AssetClass::Forex;
        meta
    }

    fn mark(state: &mut GlobalState, ix: usize, mid: Decimal) {
        state.l1[ix] = Some((time::OffsetDateTime::UNIX_EPOCH, mid, mid));
    }

    /// Buckets fold cash + cash-regime rows + margin-row PnL, skip rows whose base is a
    /// bucket currency (shared cash), and convert in ascending bucket order.
    #[test]
    fn multi_quote_equity_in_hand_computed_buckets() {
        let mut perp = InstrumentMeta::perpetual("P", "USD", Some(Decimal::from(2u64)), None);
        perp.margin_maintenance_rate = Some(Decimal::new(5, 2));
        let instruments = HashMap::from([
            (
                crate::instrument::InstrumentId::new("test", "AAAUSD"),
                InstrumentMeta::spot("AAA", "USD"),
            ),
            (
                crate::instrument::InstrumentId::new("test", "BBBEUR"),
                InstrumentMeta::spot("BBB", "EUR"),
            ),
            (
                crate::instrument::InstrumentId::new("fx", "EURUSD"),
                forex_meta("EUR", "USD"),
            ),
            (crate::instrument::InstrumentId::new("test", "PERP"), perp),
        ]);
        let balances = HashMap::from([
            (Asset("USD".into()), Decimal::from(1000u64)),
            (Asset("EUR".into()), Decimal::from(200u64)),
            (Asset("AAA".into()), Decimal::from(10u64)),
            (Asset("BBB".into()), Decimal::from(5u64)),
        ]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, balances);
        let ix_of = |exchange: &str, symbol: &str| {
            state
                .registry
                .index_of(&crate::instrument::InstrumentId::new(exchange, symbol))
                .unwrap()
                .0
        };
        let (aaa, bbb, eurusd, perp_ix) = (
            ix_of("test", "AAAUSD"),
            ix_of("test", "BBBEUR"),
            ix_of("fx", "EURUSD"),
            ix_of("test", "PERP"),
        );
        mark(&mut state, aaa, Decimal::from(100u64));
        mark(&mut state, bbb, Decimal::from(20u64));
        mark(&mut state, eurusd, Decimal::new(125, 2));
        mark(&mut state, perp_ix, Decimal::from(100u64));
        state.positions[perp_ix] = Decimal::from(3u64);
        state.average_entry_price[perp_ix] = Some(Decimal::from(90u64));
        let fx = FxTable::from_registry(&state.registry).unwrap();
        // EUR bucket: 200 cash + 5 x 20 BBB = 300 -> x1.25 = 375 USD. USD bucket: 1000
        // cash + 10 x 100 AAA + (100-90) x 3 x 2 perp PnL = 2060; the EURUSD row itself
        // is skipped (base EUR is a bucket currency — already counted as cash).
        assert_eq!(
            state
                .portfolio_equity_in(&Asset("USD".into()), &fx)
                .unwrap(),
            Decimal::from(2435u64)
        );
        let plan = state.valuation_plan();
        assert_eq!(
            plan.bucket_assets,
            vec![Asset("EUR".into()), Asset("USD".into())],
            "buckets ascend by asset code"
        );
        assert!(plan.row_skipped_as_shared_cash[eurusd]);
        assert!(!plan.row_skipped_as_shared_cash[aaa]);
        assert!(!plan.row_skipped_as_shared_cash[perp_ix]);
    }

    /// From-scratch recomputation of the reconciliation topology with the original
    /// per-call predicates: (checkable unique-base cash-regime rows, equity rows).
    fn recomputed_reconciliation_facts(state: &GlobalState) -> (Vec<usize>, Vec<usize>) {
        let cash_regime = |meta: &InstrumentMeta| {
            !matches!(
                meta.asset_class,
                crate::instrument::AssetClass::Future | crate::instrument::AssetClass::Perpetual
            )
        };
        let quotes: std::collections::BTreeSet<&Asset> = state
            .registry
            .iter()
            .map(|(_, _, meta)| &meta.quote)
            .collect();
        let mut base_rows: HashMap<&Asset, usize> = HashMap::new();
        for (_, _, meta) in state.registry.iter() {
            if cash_regime(meta) {
                *base_rows.entry(&meta.base).or_insert(0) += 1;
            }
        }
        let reconciled = state
            .registry
            .iter()
            .filter(|(_, _, meta)| {
                cash_regime(meta)
                    && base_rows.get(&meta.base) == Some(&1)
                    && !quotes.contains(&meta.base)
            })
            .map(|(ix, _, _)| ix.0)
            .collect();
        let equity = state
            .registry
            .iter()
            .filter(|(_, _, meta)| meta.asset_class == crate::instrument::AssetClass::Equity)
            .map(|(ix, _, _)| ix.0)
            .collect();
        (reconciled, equity)
    }

    /// The plan's precomputed reconciliation topology matches a from-scratch recomputation
    /// of the original per-call predicates on a mixed registry (forex + equities sharing a
    /// base + unique-base rows + perp).
    #[test]
    fn valuation_plan_reconciliation_facts_match_recomputation() {
        let mut perp = InstrumentMeta::perpetual("P", "USD", Some(Decimal::from(2u64)), None);
        perp.margin_maintenance_rate = Some(Decimal::new(5, 2));
        let equity = |base: &str, quote: &str| {
            let mut meta = InstrumentMeta::spot(base, quote);
            meta.asset_class = crate::instrument::AssetClass::Equity;
            meta
        };
        let instruments = HashMap::from([
            // AAA is a unique cash-regime base; the two BBB rows share theirs.
            (
                crate::instrument::InstrumentId::new("test", "AAAUSD"),
                equity("AAA", "USD"),
            ),
            (
                crate::instrument::InstrumentId::new("test", "BBBUSD"),
                equity("BBB", "USD"),
            ),
            (
                crate::instrument::InstrumentId::new("test", "BBBEUR"),
                equity("BBB", "EUR"),
            ),
            (
                crate::instrument::InstrumentId::new("fx", "EURUSD"),
                forex_meta("EUR", "USD"),
            ),
            (crate::instrument::InstrumentId::new("test", "PERP"), perp),
        ]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let state = GlobalState::new(registry, HashMap::new());
        let plan = state.valuation_plan();
        let (expected_reconciled, expected_equity) = recomputed_reconciliation_facts(&state);
        assert_eq!(plan.reconciled_base_rows, expected_reconciled);
        assert_eq!(plan.equity_rows, expected_equity);
        // Sanity on the fixture: AAA (unique base, not a quote) is checked; the shared-base
        // BBB rows, the EURUSD row (base EUR is a quote), and the perp are not.
        let ix_of = |exchange: &str, symbol: &str| {
            state
                .registry
                .index_of(&crate::instrument::InstrumentId::new(exchange, symbol))
                .unwrap()
                .0
        };
        assert_eq!(plan.reconciled_base_rows, vec![ix_of("test", "AAAUSD")]);
        assert_eq!(plan.equity_rows.len(), 3);
    }

    /// The precomputed-topology reconciliation still panics in debug builds on an injected
    /// balance-vs-position violation (never weakened by the plan reuse).
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "unreconciled")]
    fn debug_assert_reconciled_panics_on_injected_violation() {
        let mut equity = InstrumentMeta::spot("AAA", "USD");
        equity.asset_class = crate::instrument::AssetClass::Equity;
        let instruments = HashMap::from([(
            crate::instrument::InstrumentId::new("test", "AAAUSD"),
            equity,
        )]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, HashMap::new());
        // Position without the matching AAA balance: unreconciled by construction.
        state.positions[0] = Decimal::ONE;
        state.debug_assert_reconciled();
    }

    /// The short-ledger arm of the precomputed reconciliation also still panics on an
    /// injected borrowed-vs-position violation.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "unreconciled short ledger")]
    fn debug_assert_reconciled_panics_on_short_ledger_violation() {
        let mut equity = InstrumentMeta::spot("AAA", "USD");
        equity.asset_class = crate::instrument::AssetClass::Equity;
        let instruments = HashMap::from([(
            crate::instrument::InstrumentId::new("test", "AAAUSD"),
            equity,
        )]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(
            registry,
            HashMap::from([(Asset("AAA".into()), Decimal::NEGATIVE_ONE)]),
        );
        state
            .short
            .activate("reg_t_simple", Decimal::new(5, 1), Decimal::new(3, 1));
        // Short position with no borrow recorded in the ledger.
        state.positions[0] = Decimal::NEGATIVE_ONE;
        state.debug_assert_reconciled();
    }

    /// Fail-closed error naming visits buckets in ascending order: with two unbindable
    /// non-zero buckets the LOWER asset code is named; zeroing it shifts to the next.
    #[test]
    fn missing_fx_error_names_first_nonzero_bucket_ascending() {
        let instruments = HashMap::from([
            (
                crate::instrument::InstrumentId::new("test", "BBBEUR"),
                InstrumentMeta::spot("BBB", "EUR"),
            ),
            (
                crate::instrument::InstrumentId::new("test", "CCCGBP"),
                InstrumentMeta::spot("CCC", "GBP"),
            ),
        ]);
        let balances = HashMap::from([
            (Asset("EUR".into()), Decimal::from(100u64)),
            (Asset("GBP".into()), Decimal::from(50u64)),
        ]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, balances);
        let fx = FxTable::default();
        let usd = Asset("USD".into());
        let error = state
            .portfolio_equity_in(&usd, &fx)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no FX rate for EUR->USD"), "{error}");
        state.balances.insert(Asset("EUR".into()), Decimal::ZERO);
        let error = state
            .portfolio_equity_in(&usd, &fx)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no FX rate for GBP->USD"), "{error}");
    }

    /// Single-quote fast path: the plan's lone bucket routes straight to
    /// `portfolio_equity_for_quote` with no per-call quote-set allocation.
    #[test]
    fn single_quote_portfolio_equity_matches_for_quote() {
        let i = crate::instrument::InstrumentId::new("test", "BTCUSDT");
        let instruments = HashMap::from([(
            i.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        )]);
        let balances = HashMap::from([
            (Asset("USDT".into()), Decimal::from(1000u64)),
            (Asset("BTC".into()), Decimal::new(5, 1)),
        ]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, balances);
        mark(&mut state, 0, Decimal::from(200u64));
        assert_eq!(
            state.portfolio_equity(),
            state.portfolio_equity_for_quote(&Asset("USDT".into()))
        );
        assert_eq!(state.portfolio_equity(), Decimal::from(1100u64));
    }
}
