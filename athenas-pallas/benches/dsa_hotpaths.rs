//! Scaling baselines for the engine routines whose cost grows with registry size, pending
//! intents, open orders, fill-log length, or book depth.
//!
//! Every bench drives a PUBLIC entry point; where the underlying routine is crate-private
//! the nearest public caller is timed instead and the group's doc comment names exactly
//! what the measurement includes. Fixture construction always happens outside the timed
//! closure (`iter_batched` clones when the routine mutates its inputs).

use athenas_pallas::backtest::lifecycle::{apply_bar_lifecycle, apply_short_lifecycle};
use athenas_pallas::events::{
    AccountEvent, ControlEvent, Event, MarketEvent, OpenOrder, OrderId, OrderIntent,
    OrderIntentSource, OrderStatus, OrderType, Side, TimeInForce,
};
use athenas_pallas::execution::{
    BorrowTerms, OptionsPolicy, PaperConfig, PaperExecution, ShortOptionMarginModel,
    ShortSellingPolicy, SyncExecutionGateway,
};
use athenas_pallas::instrument::{
    apply_due_rolls, Asset, AssetClass, DatedContractLeg, DatedFuturesRollPolicy, InstrumentId,
    InstrumentMeta, InstrumentRegistry, OptionContractMeta, OptionExerciseStyle, OptionKind,
    OptionSettlement, RollLedger, RollTransition,
};
use athenas_pallas::metrics::ExposureTracker;
use athenas_pallas::risk::{MaxGrossExposure, RiskEngine};
use athenas_pallas::state::{FxTable, GlobalState};
use athenas_pallas::strategy::{protocol::snapshot_from, NoopStrategy};
use athenas_pallas::{
    dispatch_event_sync, dispatch_replay_sync, BookSide, MboAction, MboBook, MboEvent, MboFlags,
};
use criterion::{black_box, criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion};
use rust_decimal::Decimal;
use std::collections::HashMap;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const NOW: OffsetDateTime = datetime!(2024-06-03 15:00:00 UTC);
const EXPIRY: OffsetDateTime = datetime!(2024-09-20 20:00:00 UTC);
const DAY_CLOSE: OffsetDateTime = datetime!(2024-06-03 21:00:00 UTC);
const NEXT_DAY_CLOSE: OffsetDateTime = datetime!(2024-06-04 21:00:00 UTC);
const FUNDING_TS: OffsetDateTime = datetime!(2024-06-03 08:00:00 UTC);

fn id(symbol: &str) -> InstrumentId {
    InstrumentId::new("bench", symbol)
}

fn usd() -> Asset {
    Asset::new("USD")
}

fn dec(value: i64) -> Decimal {
    Decimal::from(value)
}

fn mark(state: &mut GlobalState, instrument: &InstrumentId, mid: Decimal) {
    let ix = state.registry.index_of(instrument).expect("registered").0;
    state.l1[ix] = Some((NOW, mid, mid));
}

fn equity_meta(base: &str) -> InstrumentMeta {
    let mut meta = InstrumentMeta::spot(base, "USD");
    meta.asset_class = AssetClass::Equity;
    meta
}

fn forex_meta(base: &str, quote: &str) -> InstrumentMeta {
    let mut meta = InstrumentMeta::spot(base, quote);
    meta.asset_class = AssetClass::Forex;
    meta
}

fn option_contract(kind: OptionKind, strike: i64, expiry_ts: OffsetDateTime) -> OptionContractMeta {
    OptionContractMeta {
        contract_multiplier: dec(100),
        tick_size: Decimal::new(1, 2),
        margin_initial_rate: None,
        expiry: "2024-09-20".into(),
        expiry_ts,
        exercise_style: OptionExerciseStyle::European,
        settlement: OptionSettlement::Cash,
        deliverable_qty: None,
        premium_currency: usd(),
        auto_exercise_threshold: Decimal::new(1, 2),
        kind,
        strike: dec(strike),
        underlying: id("SPY"),
        effective_ts: OffsetDateTime::UNIX_EPOCH,
        provenance: "bench".into(),
    }
}

fn intent(
    instrument: InstrumentId,
    side: Side,
    order_type: OrderType,
    qty: Decimal,
) -> OrderIntent {
    OrderIntent {
        instrument,
        side,
        order_type,
        price: None,
        stop_price: None,
        qty,
        client_order_id: None,
        oco_group: None,
        source: OrderIntentSource::User,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    }
}

fn resting_limit(
    venue_id: u64,
    instrument: InstrumentId,
    qty: Decimal,
    price: Decimal,
) -> OpenOrder {
    OpenOrder {
        id: OrderId::from_venue_u64(venue_id),
        instrument,
        side: Side::Buy,
        order_type: OrderType::Limit,
        price: Some(price),
        stop_price: None,
        remaining_qty: qty,
        original_qty: qty,
        status: OrderStatus::Open,
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        replaces: None,
        placed_at: OffsetDateTime::UNIX_EPOCH,
        leg_group: None,
    }
}

fn fill_event(instrument: InstrumentId, side: Side, price: Decimal, qty: Decimal) -> AccountEvent {
    AccountEvent::Fill {
        order_id: OrderId::new_v4(),
        instrument,
        side,
        price,
        qty,
        fee: Decimal::ZERO,
        fee_asset: usd(),
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        simulation_model: None,
        fee_schedule: None,
        participation_model: None,
        leg_group: None,
    }
}

/// Registry of `n_options` option rows on one underlying, shorts on every other row.
///
/// `dense`: one (underlying, expiry, kind) group holding every strike. `sparse`: every row
/// its own group (per-row expiry, alternating kind).
fn option_chain_state(n_options: usize, dense: bool) -> GlobalState {
    let mut instruments = HashMap::from([(id("SPY"), InstrumentMeta::spot("SPY", "USD"))]);
    let mut symbols = Vec::with_capacity(n_options);
    for index in 0..n_options {
        let symbol = format!("OPT{index:04}");
        let (kind, expiry_ts) = if dense {
            (OptionKind::Call, EXPIRY)
        } else {
            let kind = if index % 2 == 0 {
                OptionKind::Call
            } else {
                OptionKind::Put
            };
            (kind, EXPIRY + Duration::days(index as i64))
        };
        let strike = 80 + (index % 40) as i64;
        instruments.insert(
            id(&symbol),
            InstrumentMeta::option_meta(
                symbol.as_str(),
                "USD",
                option_contract(kind, strike, expiry_ts),
            ),
        );
        symbols.push(symbol);
    }
    let balances = HashMap::from([(usd(), dec(100_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    mark(&mut state, &id("SPY"), dec(100));
    for (index, symbol) in symbols.iter().enumerate() {
        mark(&mut state, &id(symbol), dec(5));
        if index % 2 == 1 {
            let ix = state.registry.index_of(&id(symbol)).expect("option row").0;
            state.positions[ix] = Decimal::NEGATIVE_ONE;
        }
    }
    state
}

/// `ExposureTracker::record` — one full exposure/margin sample: position + working-order
/// exposure passes plus the short-option collateral computation (the tracker's `margins`
/// step). `compute_option_collateral` itself is crate-private; this is its public
/// per-sample driver, so the number covers collateral + NAV-style row scans together.
fn bench_tracker_sample(c: &mut Criterion) {
    let mut group = c.benchmark_group("tracker_sample");
    for &n_options in &[10usize, 100, 1000] {
        for dense in [false, true] {
            let state = option_chain_state(n_options, dense);
            let fx = FxTable::from_registry(&state.registry).expect("fx");
            let mut tracker =
                ExposureTracker::new(usd(), fx, Some(ShortOptionMarginModel::default()));
            let equity = dec(100_000_000);
            let label = if dense { "dense" } else { "sparse" };
            group.bench_with_input(BenchmarkId::new(label, n_options), &n_options, |b, _| {
                b.iter(|| tracker.record(black_box(&state), equity).expect("sample"));
            });
        }
    }
    group.finish();
}

/// `PaperExecution::place_market` for a naked short-option sell with a short-option margin
/// model configured — the public path through `check_balance_for_fill`, which runs the
/// crate-private option collateral computation (current + projected) per attempt.
fn bench_collateral_sell_gate(c: &mut Criterion) {
    let mut group = c.benchmark_group("collateral");
    for &n_options in &[10usize, 100, 1000] {
        for dense in [false, true] {
            let state = option_chain_state(n_options, dense);
            let exec = PaperExecution::new(PaperConfig {
                options: OptionsPolicy {
                    short_margin: Some(ShortOptionMarginModel::default()),
                    ..OptionsPolicy::default()
                },
                ..PaperConfig::default()
            });
            let sell = intent(id("OPT0000"), Side::Sell, OrderType::Market, Decimal::ONE);
            let label = if dense {
                "short_option_sell_gate/dense"
            } else {
                "short_option_sell_gate/sparse"
            };
            group.bench_with_input(BenchmarkId::new(label, n_options), &n_options, |b, _| {
                b.iter(|| {
                    black_box(exec.place_market(black_box(&state), &sell).expect("fill"));
                });
            });
        }
    }
    group.finish();
}

fn spot_universe(n_inst: usize) -> (GlobalState, Vec<InstrumentId>) {
    let mut instruments = HashMap::new();
    let mut ids = Vec::with_capacity(n_inst);
    for index in 0..n_inst {
        let symbol = format!("SYM{index:04}");
        instruments.insert(id(&symbol), InstrumentMeta::spot(symbol.as_str(), "USD"));
        ids.push(id(&symbol));
    }
    instruments.insert(id("IDLE"), InstrumentMeta::spot("IDLE", "USD"));
    let balances = HashMap::from([(usd(), dec(1_000_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    for instrument in ids.iter().chain(std::iter::once(&id("IDLE"))) {
        mark(&mut state, instrument, dec(100));
    }
    (state, ids)
}

fn pending_intents(ids: &[InstrumentId], n_pending: usize) -> Vec<OrderIntent> {
    (0..n_pending)
        .map(|index| {
            let mut order = intent(
                ids[index % ids.len()].clone(),
                Side::Buy,
                OrderType::Limit,
                Decimal::ONE,
            );
            order.price = Some(Decimal::ONE);
            order
        })
        .collect()
}

fn bar_event(instrument: InstrumentId) -> Event {
    Event::Market(MarketEvent::Bar {
        instrument,
        ts: NOW,
        open: dec(100),
        high: dec(100),
        low: dec(100),
        close: dec(100),
        volume: dec(100),
    })
}

/// `dispatch_replay_sync` over a bar with a prefilled pending-intents vec — the public
/// caller of the crate-private per-instrument pending release routine (reverse scan with
/// `Vec::remove`). Matching targets also execute the released limit orders; the `absent`
/// target isolates the pure scan cost.
fn bench_deferred_release(c: &mut Criterion) {
    let mut group = c.benchmark_group("deferred_release");
    group.sample_size(10);
    for &n_pending in &[100usize, 10_000] {
        for &n_inst in &[1usize, 10, 100] {
            let (state, ids) = spot_universe(n_inst);
            let pending = pending_intents(&ids, n_pending);
            let risk = RiskEngine::default();
            let exec = PaperExecution::new(PaperConfig::default());
            let targets: &[(&str, InstrumentId)] = &if n_inst == 1 {
                vec![("first", ids[0].clone()), ("absent", id("IDLE"))]
            } else {
                vec![
                    ("first", ids[0].clone()),
                    ("middle", ids[n_inst / 2].clone()),
                    ("last", ids[n_inst - 1].clone()),
                    ("absent", id("IDLE")),
                ]
            };
            for (label, target) in targets {
                let name = format!("p{n_pending}_i{n_inst}");
                group.bench_with_input(BenchmarkId::new(name, label), target, |b, target| {
                    b.iter_batched(
                        || (state.clone(), pending.clone(), bar_event(target.clone())),
                        |(mut state, mut pending, event)| {
                            let mut strategy = NoopStrategy;
                            dispatch_replay_sync(
                                &mut state,
                                &mut strategy,
                                &risk,
                                &exec,
                                event,
                                &mut pending,
                            )
                            .expect("dispatch");
                            black_box(pending.len());
                        },
                        BatchSize::LargeInput,
                    );
                });
            }
        }
    }
    group.finish();
}

/// Per-bar strategy for the runner-wheel bench: `n_intents` tiny market buys for the
/// bar's own instrument on every bar event.
struct EmitPerBarStrategy {
    n_intents: usize,
}

impl athenas_pallas::strategy::Strategy for EmitPerBarStrategy {
    fn on_event(
        &mut self,
        _ctx: &athenas_pallas::strategy::StrategyContext<'_>,
        event: &Event,
        out: &mut Vec<OrderIntent>,
    ) {
        if let Event::Market(MarketEvent::Bar { instrument, .. }) = event {
            for _ in 0..self.n_intents {
                out.push(intent(
                    instrument.clone(),
                    Side::Buy,
                    OrderType::Market,
                    Decimal::new(1, 3),
                ));
            }
        }
    }
}

/// End-to-end `BacktestRunner` multi-instrument replay driving the runner's PRIVATE
/// latency wheel (submission, per-bar release, rotation): `n_inst` daily OHLCV sources x
/// 50 days, 25 market intents per bar, at latency 0 (single slot) and latency 1
/// (rotation + cross-instrument leftovers). Complements `deferred_release`, which drives
/// the public caller-vec path (`dispatch_replay_sync`) that does not use the wheel.
fn bench_wheel_runner(c: &mut Criterion) {
    use athenas_pallas::backtest::{BacktestConfig, BacktestRunner, DataFormat, ExtraInstrument};
    let mut group = c.benchmark_group("deferred_wheel");
    group.sample_size(10);
    let days = 50u32;
    let dir = std::env::temp_dir().join("pallas_bench_deferred_wheel");
    std::fs::create_dir_all(&dir).expect("bench temp dir");
    for &n_inst in &[10usize, 40] {
        let mut paths = Vec::with_capacity(n_inst);
        for index in 0..n_inst {
            let path = dir.join(format!("W{index:03}.csv"));
            let mut body = String::from("ts,open,high,low,close,volume\n");
            for day in 0..days {
                body.push_str(&format!(
                    "2024-{:02}-{:02} 00:00:00,100,101,99,100,1000000\n",
                    1 + day / 28,
                    1 + day % 28
                ));
            }
            std::fs::write(&path, body).expect("write bench csv");
            paths.push(path);
        }
        let extras: Vec<ExtraInstrument> = (1..n_inst)
            .map(|index| ExtraInstrument {
                instrument: InstrumentId::new("bench", format!("W{index:03}")),
                asset_class: AssetClass::Equity,
                lot_size: None,
                tick_size: None,
                contract_multiplier: None,
                expiry: None,
                margin_initial_rate: None,
                option: Default::default(),
                economics: Default::default(),
                data_path: Some(paths[index].clone()),
                data_format: Some(DataFormat::Ohlcv),
            })
            .collect();
        for latency in [0u32, 1] {
            let cfg = BacktestConfig {
                data_path: paths[0].clone(),
                data_format: DataFormat::Ohlcv,
                instrument: InstrumentId::new("bench", "W000"),
                asset_class: AssetClass::Equity,
                base_asset: Some("W000".into()),
                quote_asset: Some("USD".into()),
                balances: HashMap::from([(usd(), dec(1_000_000_000))]),
                extra_instruments: extras.clone(),
                record_equity_curve: false,
                latency_bars: latency,
                ..BacktestConfig::default()
            };
            let name = format!("run_i{n_inst}_lat{latency}");
            group.bench_function(BenchmarkId::new("runner", name), |b| {
                b.iter(|| {
                    let mut strategy = EmitPerBarStrategy { n_intents: 25 };
                    let report = BacktestRunner::run_with_strategy(black_box(&cfg), &mut strategy)
                        .expect("run");
                    black_box(report.fill_count);
                });
            });
        }
    }
    group.finish();
}

/// 1000-row registry spread across `n_quotes` quote currencies (FX conversion row per
/// non-USD quote) with `n_options` option rows mixed in.
fn multi_quote_state(n_quotes: usize, n_options: usize) -> (GlobalState, FxTable) {
    let mut instruments = HashMap::new();
    let mut balances = HashMap::from([(usd(), dec(1_000_000))]);
    for quote in 1..n_quotes {
        let base = format!("C{quote:02}");
        instruments.insert(id(&format!("{base}USD")), forex_meta(&base, "USD"));
        balances.insert(Asset::new(base.as_str()), dec(1000));
    }
    for index in 0..n_options {
        let symbol = format!("OPT{index:04}");
        instruments.insert(
            id(&symbol),
            InstrumentMeta::option_meta(
                symbol.as_str(),
                "USD",
                option_contract(OptionKind::Call, 100, EXPIRY),
            ),
        );
    }
    let n_equities = 1000 - (n_quotes - 1) - n_options;
    for index in 0..n_equities {
        let base = format!("SYM{index:04}");
        let quote_ix = index % n_quotes;
        let quote = if quote_ix == 0 {
            "USD".to_owned()
        } else {
            format!("C{quote_ix:02}")
        };
        let mut meta = InstrumentMeta::spot(base.as_str(), quote.as_str());
        meta.asset_class = AssetClass::Equity;
        instruments.insert(id(&base), meta);
        if index < 200 {
            balances.insert(Asset::new(base.as_str()), dec(5));
        }
    }
    instruments.insert(id("SPY"), InstrumentMeta::spot("SPY", "USD"));
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    let ids: Vec<InstrumentId> = state.registry.iter().map(|(_, id, _)| id.clone()).collect();
    for (row, instrument) in ids.iter().enumerate() {
        let meta = state.registry.meta_by_id(instrument).expect("meta");
        let mid = match meta.asset_class {
            AssetClass::Forex => Decimal::new(125, 2),
            AssetClass::Option => dec(5),
            _ => dec(100),
        };
        state.l1[row] = Some((NOW, mid, mid));
    }
    let fx = FxTable::from_registry(&state.registry).expect("fx");
    (state, fx)
}

/// `GlobalState::portfolio_equity_in` — the NAV sample used for equity-curve and tracker
/// points: a quote-bucket pass over the full registry per quote currency.
fn bench_nav_sample(c: &mut Criterion) {
    let mut group = c.benchmark_group("nav_sample");
    for &n_quotes in &[1usize, 10, 50] {
        for &n_options in &[0usize, 500] {
            let (state, fx) = multi_quote_state(n_quotes, n_options);
            let reporting = usd();
            let name = format!("q{n_quotes}_opt{n_options}");
            group.bench_function(BenchmarkId::new("portfolio_equity_in", name), |b| {
                b.iter(|| {
                    black_box(
                        state
                            .portfolio_equity_in(black_box(&reporting), &fx)
                            .expect("nav"),
                    );
                });
            });
        }
    }
    group.finish();
}

fn perp_universe(n_perps: usize) -> GlobalState {
    let mut instruments = HashMap::new();
    let mut perp_ids = Vec::with_capacity(n_perps);
    for index in 0..n_perps {
        let base = format!("PERP{index:04}");
        let mut meta = InstrumentMeta::perpetual(
            base.as_str(),
            "USD",
            Some(Decimal::ONE),
            Some(Decimal::new(1, 1)),
        );
        meta.margin_maintenance_rate = Some(Decimal::new(5, 2));
        instruments.insert(id(&base), meta);
        perp_ids.push(id(&base));
    }
    for index in n_perps..1000 {
        let base = format!("EQ{index:04}");
        instruments.insert(id(&base), equity_meta(&base));
    }
    let balances = HashMap::from([(usd(), dec(1_000_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    let ids: Vec<InstrumentId> = state.registry.iter().map(|(_, id, _)| id.clone()).collect();
    for instrument in &ids {
        mark(&mut state, instrument, dec(100));
    }
    for instrument in &perp_ids {
        let ix = state.registry.index_of(instrument).expect("perp").0;
        state.positions[ix] = Decimal::ONE;
        state.average_entry_price[ix] = Some(dec(100));
    }
    state
}

/// `apply_bar_lifecycle` over a 1000-row registry: full-registry meta-clone scan plus
/// per-row liquidation checks. Off-boundary timestamps measure the pure scan; the funding
/// boundary adds perp funding cash flows (state cloned per iteration there).
fn bench_lifecycle_bar(c: &mut Criterion) {
    let mut group = c.benchmark_group("lifecycle_bar");
    let policy = OptionsPolicy::default();
    for &n_perps in &[0usize, 1, 10, 500] {
        let mut state = perp_universe(n_perps);
        group.bench_function(BenchmarkId::new("scan_1000rows_perps", n_perps), |b| {
            b.iter(|| apply_bar_lifecycle(black_box(&mut state), NOW, &policy));
        });
    }
    group.sample_size(20);
    for &n_perps in &[10usize, 500] {
        let state = perp_universe(n_perps);
        group.bench_function(BenchmarkId::new("funding_boundary_perps", n_perps), |b| {
            b.iter_batched(
                || state.clone(),
                |mut state| apply_bar_lifecycle(&mut state, FUNDING_TS, &policy),
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

fn short_universe(n_shorts: usize) -> (GlobalState, ShortSellingPolicy) {
    let mut instruments = HashMap::new();
    for index in 0..1000 {
        let base = format!("EQ{index:04}");
        instruments.insert(id(&base), equity_meta(&base));
    }
    let balances = HashMap::from([(usd(), dec(1_000_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state
        .short
        .activate("reg_t_simple", Decimal::new(5, 1), Decimal::new(3, 1));
    state.last_event_ts = Some(NOW);
    let ids: Vec<InstrumentId> = state.registry.iter().map(|(_, id, _)| id.clone()).collect();
    for instrument in &ids {
        mark(&mut state, instrument, dec(100));
    }
    for instrument in ids.iter().take(n_shorts) {
        state.apply_account(&fill_event(
            instrument.clone(),
            Side::Sell,
            dec(100),
            dec(10),
        ));
    }
    let policy = ShortSellingPolicy {
        enabled: true,
        general_collateral: Some(BorrowTerms {
            available_qty: None,
            annual_rate_bps: dec(50),
            recalls: Vec::new(),
        }),
        ..ShortSellingPolicy::default()
    };
    // Seed every borrow row's accrual clock so the rollover bench accrues exactly one day.
    apply_short_lifecycle(&mut state, DAY_CLOSE, &policy);
    (state, policy)
}

/// `apply_short_lifecycle` over 1000 equity rows with `n_shorts` active borrows: the
/// day-rollover point accrues one borrow-fee day per row (cloned state per iteration);
/// the same-day point repeats the already-swept timestamp (accrual short-circuits, the
/// registry scan and maintenance sweep still run).
fn bench_short_lifecycle(c: &mut Criterion) {
    let mut group = c.benchmark_group("short_lifecycle");
    group.sample_size(20);
    for &n_shorts in &[0usize, 1, 10, 500] {
        let (state, policy) = short_universe(n_shorts);
        group.bench_function(BenchmarkId::new("day_rollover_borrows", n_shorts), |b| {
            b.iter_batched(
                || state.clone(),
                |mut state| apply_short_lifecycle(&mut state, NEXT_DAY_CLOSE, &policy),
                BatchSize::LargeInput,
            );
        });
    }
    let (mut state, policy) = short_universe(500);
    group.bench_function(BenchmarkId::new("same_day_borrows", 500), |b| {
        b.iter(|| apply_short_lifecycle(black_box(&mut state), DAY_CLOSE, &policy));
    });
    group.finish();
}

/// 24 dated futures with a 23-transition roll chain starting at `first_roll`; the front
/// leg carries a position of 5.
fn roll_universe(first_roll: OffsetDateTime) -> (GlobalState, DatedFuturesRollPolicy) {
    let mut instruments = HashMap::new();
    let mut legs = Vec::with_capacity(24);
    for index in 0..24 {
        let base = format!("FUT{index:02}");
        instruments.insert(
            id(&base),
            InstrumentMeta::future(
                base.as_str(),
                "USD",
                Decimal::ONE,
                Decimal::new(1, 2),
                None,
                None,
            ),
        );
        legs.push(DatedContractLeg {
            instrument: id(&base),
            contract_multiplier: Decimal::ONE,
            expiry: None,
        });
    }
    let transitions = (0..23)
        .map(|index| RollTransition {
            roll_at: first_roll + Duration::minutes(index),
            from: id(&format!("FUT{index:02}")),
            to: id(&format!("FUT{:02}", index + 1)),
        })
        .collect();
    let policy = DatedFuturesRollPolicy {
        root: "FUT".into(),
        legs,
        transitions,
    };
    let balances = HashMap::from([(usd(), dec(1_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    let ids: Vec<InstrumentId> = state.registry.iter().map(|(_, id, _)| id.clone()).collect();
    for instrument in &ids {
        mark(&mut state, instrument, dec(100));
    }
    let front = state.registry.index_of(&id("FUT00")).expect("front").0;
    state.positions[front] = dec(5);
    state.average_entry_price[front] = Some(dec(100));
    (state, policy)
}

/// Due-roll handling with a 24-leg/23-transition policy: the idle point (no transition
/// due) measures the per-bar cost the runner now pays — the cheap next-transition
/// due-check that guards `apply_due_rolls`, mirroring `ReplayRun::apply_due_rolls` —
/// while the due points measure one-roll and three-roll catch-up execution through the
/// public (validating) entry point.
fn bench_roll_idle(c: &mut Criterion) {
    let mut group = c.benchmark_group("roll_idle");
    let far_future = datetime!(2030-01-01 00:00:00 UTC);
    let (mut idle_state, idle_policy) = roll_universe(far_future);
    let mut ledger = RollLedger::default();
    let mut applied = 0usize;
    group.bench_function("idle_call_24legs", |b| {
        b.iter(|| {
            let due = idle_policy
                .transitions
                .get(applied)
                .is_some_and(|transition| NOW >= transition.roll_at);
            let rolled = if due {
                apply_due_rolls(
                    black_box(&mut idle_state),
                    &mut ledger,
                    &idle_policy,
                    &mut applied,
                    NOW,
                    |_| Some(dec(100)),
                )
                .expect("idle")
            } else {
                0
            };
            black_box(rolled);
        });
    });
    let due_start = datetime!(2024-06-04 00:00:00 UTC);
    let (due_state, due_policy) = roll_universe(due_start);
    for (label, catch_up) in [("due_single", 0i64), ("due_catchup_3", 2)] {
        let ts = due_start + Duration::minutes(catch_up);
        group.bench_function(label, |b| {
            b.iter_batched(
                || (due_state.clone(), RollLedger::default(), 0usize),
                |(mut state, mut ledger, mut applied)| {
                    let rolled = apply_due_rolls(
                        &mut state,
                        &mut ledger,
                        &due_policy,
                        &mut applied,
                        ts,
                        |_| Some(dec(100)),
                    )
                    .expect("roll");
                    black_box(rolled);
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

/// 100 spot rows + one churn row whose alternating fills grow `fill_log` to `n_fills`;
/// positions of one unit on the first `n_pos` rows.
fn flatten_universe(n_pos: usize, n_fills: usize) -> GlobalState {
    let mut instruments = HashMap::from([(id("CHURN"), InstrumentMeta::spot("CHURN", "USD"))]);
    let mut position_ids = Vec::with_capacity(n_pos);
    for index in 0..100 {
        let base = format!("POS{index:03}");
        instruments.insert(id(&base), InstrumentMeta::spot(base.as_str(), "USD"));
        if index < n_pos {
            position_ids.push((id(&base), Asset::new(base.as_str())));
        }
    }
    let balances = HashMap::from([(usd(), dec(1_000_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    let ids: Vec<InstrumentId> = state.registry.iter().map(|(_, id, _)| id.clone()).collect();
    for instrument in &ids {
        mark(&mut state, instrument, dec(100));
    }
    for index in 0..n_fills {
        let side = if index % 2 == 0 {
            Side::Buy
        } else {
            Side::Sell
        };
        state.apply_account(&fill_event(id("CHURN"), side, dec(100), Decimal::ONE));
    }
    for (instrument, base) in &position_ids {
        let ix = state.registry.index_of(instrument).expect("pos row").0;
        state.positions[ix] = Decimal::ONE;
        state.balances.insert(base.clone(), Decimal::ONE);
    }
    state
}

/// `dispatch_event_sync(ControlEvent::Flatten)`: cancel-all plus one market close per
/// nonzero position, borrowing live state (no per-position `GlobalState::snapshot()`
/// clone) — so the cost scales with positions, independent of accumulated fill-log size.
/// The `snapshot_clone_grown_10k_fills` point keeps tracking the cost of the owned
/// `snapshot()` copy the control path no longer takes.
fn bench_flatten(c: &mut Criterion) {
    let mut group = c.benchmark_group("flatten");
    group.sample_size(10);
    let risk = RiskEngine::default();
    let exec = PaperExecution::new(PaperConfig::default());
    for &n_pos in &[1usize, 10, 100] {
        for &n_fills in &[0usize, 10_000] {
            let state = flatten_universe(n_pos, n_fills);
            let name = format!("pos{n_pos}_fills{n_fills}");
            group.bench_function(BenchmarkId::new("control_flatten", name), |b| {
                b.iter_batched(
                    || state.clone(),
                    |mut state| {
                        let mut strategy = NoopStrategy;
                        let mut intents = Vec::new();
                        dispatch_event_sync(
                            &mut state,
                            &mut strategy,
                            &risk,
                            &exec,
                            Event::Control(ControlEvent::Flatten),
                            &mut intents,
                        )
                        .expect("flatten");
                        black_box(state.fill_count);
                    },
                    BatchSize::LargeInput,
                );
            });
        }
    }
    let grown = flatten_universe(1, 10_000);
    group.bench_function("snapshot_clone_grown_10k_fills", |b| {
        b.iter(|| black_box(grown.snapshot()));
    });
    group.finish();
}

/// 1000-row equity state with `n_orders` resting limit orders and the gross-exposure cap
/// configured.
fn gate_state(n_orders: usize) -> (GlobalState, RiskEngine, OrderIntent) {
    let mut instruments = HashMap::new();
    for index in 0..1000 {
        let base = format!("EQ{index:04}");
        instruments.insert(id(&base), equity_meta(&base));
    }
    let balances = HashMap::from([(usd(), dec(1_000_000))]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    state.last_event_ts = Some(NOW);
    let ids: Vec<InstrumentId> = state.registry.iter().map(|(_, id, _)| id.clone()).collect();
    for instrument in &ids {
        mark(&mut state, instrument, dec(100));
    }
    for (row, instrument) in ids.iter().enumerate().take(100) {
        state.positions[row] = Decimal::ONE;
        let meta = state.registry.meta_by_id(instrument).expect("meta").clone();
        state.balances.insert(meta.base, Decimal::ONE);
    }
    for order in 0..n_orders {
        state.open_orders.apply_order_update(resting_limit(
            order as u64 + 1,
            ids[order % ids.len()].clone(),
            Decimal::ONE,
            dec(90),
        ));
    }
    let fx = FxTable::from_registry(&state.registry).expect("fx");
    let risk = RiskEngine::default().with_max_gross_exposure(MaxGrossExposure {
        limit: dec(1_000_000_000),
        currency: usd(),
        fx,
    });
    let buy = intent(ids[0].clone(), Side::Buy, OrderType::Market, Decimal::ONE);
    (state, risk, buy)
}

/// `RiskEngine::validate` with the gross-exposure cap configured: full position-exposure
/// pass over 1000 rows plus a working-order pass over every open order, per intent.
fn bench_intent_gate(c: &mut Criterion) {
    let mut group = c.benchmark_group("intent_gate");
    for &n_orders in &[10usize, 1000] {
        let (state, risk, buy) = gate_state(n_orders);
        group.bench_function(BenchmarkId::new("max_gross_orders", n_orders), |b| {
            b.iter(|| risk.validate(black_box(&state), &buy).expect("accepted"));
        });
    }
    group.finish();
}

fn mbo(action: MboAction, order_id: u64, size: Decimal, sequence: u64) -> MboEvent {
    MboEvent {
        instrument: id("FUT00"),
        ts: NOW,
        order_id,
        price: dec(100),
        size,
        action,
        side: Some(BookSide::Bid),
        sequence: Some(sequence),
        flags: MboFlags::default(),
    }
}

fn level_book(n_orders: u64) -> MboBook {
    let mut book = MboBook::new();
    let mut clear = mbo(MboAction::Clear, 0, Decimal::ZERO, 0);
    clear.side = None;
    book.apply(&clear).expect("clear");
    for order in 1..=n_orders {
        book.apply(&mbo(MboAction::Add, order, dec(2), order))
            .expect("add");
    }
    book
}

/// `MboBook::apply` cancel and modify-size-decrease of the middle order in a single price
/// level: both walk the level's FIFO queue by linear scan.
fn bench_mbo_modify_cancel(c: &mut Criterion) {
    let mut group = c.benchmark_group("mbo_modify_cancel");
    for &n_orders in &[10u64, 1000] {
        let book = level_book(n_orders);
        let middle = n_orders / 2;
        let cancel = mbo(MboAction::Cancel, middle, Decimal::ZERO, n_orders + 1);
        let modify = mbo(MboAction::Modify, middle, Decimal::ONE, n_orders + 1);
        for (label, event) in [
            ("cancel_middle", &cancel),
            ("modify_decrease_middle", &modify),
        ] {
            group.bench_with_input(BenchmarkId::new(label, n_orders), event, |b, event| {
                b.iter_batched(
                    || book.clone(),
                    |mut book| book.apply(event).expect("apply"),
                    BatchSize::SmallInput,
                );
            });
        }
    }
    group.finish();
}

/// `strategy::protocol::snapshot_from` build cost over the full registry, and the
/// `serde_json` serialization of the built snapshot (the external-strategy IPC payload).
fn bench_external_snapshot(c: &mut Criterion) {
    let mut group = c.benchmark_group("external_snapshot");
    for &n_inst in &[10usize, 1000] {
        let (state, ids) = spot_universe(n_inst);
        group.bench_function(BenchmarkId::new("build", n_inst), |b| {
            b.iter(|| black_box(snapshot_from(black_box(&state), &ids[0], 0, 0)));
        });
        let snapshot = snapshot_from(&state, &ids[0], 0, 0);
        group.bench_function(BenchmarkId::new("serialize_json", n_inst), |b| {
            b.iter(|| black_box(serde_json::to_string(&snapshot).expect("json")));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_tracker_sample,
    bench_collateral_sell_gate,
    bench_deferred_release,
    bench_wheel_runner,
    bench_nav_sample,
    bench_lifecycle_bar,
    bench_short_lifecycle,
    bench_roll_idle,
    bench_flatten,
    bench_intent_gate,
    bench_mbo_modify_cancel,
    bench_external_snapshot
);
criterion_main!(benches);
