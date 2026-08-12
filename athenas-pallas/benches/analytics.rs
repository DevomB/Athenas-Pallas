//! Analytics throughput: IV solves per second and surface build cost.
//!
//! Numbers are reported, not gated — analytics runs off the replay hot path (finish-time
//! reporting only), so these benches exist to keep solver regressions visible.

use athenas_pallas::analytics::{
    bsm_price, crr_greeks, implied_vol_bsm, year_fraction, AnalyticsConfig, BsmInputs, CrrInputs,
    InputSource, IvParams, SurfaceQuote, VolSurface,
};
use athenas_pallas::instrument::{
    Asset, InstrumentId, InstrumentMeta, InstrumentRegistry, OptionContractMeta,
    OptionExerciseStyle, OptionKind, OptionSettlement,
};
use athenas_pallas::metrics::{
    analytics_greeks_snapshot, analytics_greeks_snapshot_planned, AnalyticsSnapshotPlan,
};
use athenas_pallas::state::GlobalState;
use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion};
use rust_decimal::Decimal;
use std::collections::HashMap;
use time::macros::datetime;
use time::OffsetDateTime;

/// 1000 (strike, price) pairs generated from a known smile, reused by both benches.
fn quote_grid() -> Vec<(f64, f64)> {
    (0..1000)
        .map(|index| {
            let strike = 60.0 + 0.08 * index as f64; // 60..140
            let vol = 0.18 + 0.1 * ((strike - 100.0) / 100.0).powi(2);
            let price = bsm_price(
                OptionKind::Call,
                &BsmInputs {
                    spot: 100.0,
                    strike,
                    t_years: 0.25,
                    rate: 0.05,
                    div_yield: 0.01,
                    vol,
                },
            )
            .unwrap();
            (strike, price)
        })
        .collect()
}

fn bench_iv_solves(c: &mut Criterion) {
    let grid = quote_grid();
    let params = IvParams::default();
    c.bench_function("iv_solve_1000", |b| {
        b.iter(|| {
            for (strike, price) in &grid {
                let inputs = BsmInputs {
                    spot: 100.0,
                    strike: *strike,
                    t_years: 0.25,
                    rate: 0.05,
                    div_yield: 0.01,
                    vol: f64::NAN, // solver-owned
                };
                let vol = implied_vol_bsm(OptionKind::Call, &inputs, *price, &params).unwrap();
                black_box(vol);
            }
        });
    });
}

fn bench_surface_build(c: &mut Criterion) {
    let observed = datetime!(2024-06-03 15:00:00 UTC);
    let expiry = datetime!(2024-09-20 20:00:00 UTC);
    let t_years = year_fraction(observed, expiry);
    let quotes: Vec<SurfaceQuote> = (0..1000)
        .map(|index| {
            let strike = 60.0 + 0.08 * index as f64;
            let vol = 0.18 + 0.1 * ((strike - 100.0) / 100.0).powi(2);
            let price = bsm_price(
                OptionKind::Call,
                &BsmInputs {
                    spot: 100.0,
                    strike,
                    t_years,
                    rate: 0.05,
                    div_yield: 0.01,
                    vol,
                },
            )
            .unwrap();
            SurfaceQuote {
                expiry_ts: expiry,
                strike: Decimal::try_from(strike).unwrap(),
                kind: OptionKind::Call,
                price,
            }
        })
        .collect();
    let ctx = athenas_pallas::analytics::surface::SurfaceContext {
        spot: 100.0,
        rate: 0.05,
        div_yield: 0.01,
        iv: IvParams::default(),
    };
    c.bench_function("surface_build_1000_quotes", |b| {
        b.iter(|| {
            let surface = VolSurface::from_quotes(
                InstrumentId::new("test", "SPY"),
                observed,
                black_box(&quotes),
                &ctx,
            )
            .unwrap();
            black_box(surface.len());
        });
    });
}

/// `crr_greeks` at the config-default and maximum step counts: price plus finite-difference
/// greeks means several full O(steps^2) tree builds per call.
fn bench_crr_greeks(c: &mut Criterion) {
    let mut group = c.benchmark_group("crr_greeks");
    group.sample_size(10);
    for &steps in &[200u32, 2000] {
        let inputs = CrrInputs {
            spot: 100.0,
            strike: 100.0,
            t_years: 0.25,
            rate: 0.05,
            div_yield: 0.01,
            vol: 0.2,
            steps,
        };
        group.bench_with_input(BenchmarkId::from_parameter(steps), &inputs, |b, inputs| {
            b.iter(|| black_box(crr_greeks(OptionKind::Put, black_box(inputs)).unwrap()));
        });
    }
    group.finish();
}

/// Registry with one marked underlying and `n_options` European cash-settled option rows.
fn option_rows_state(n_options: usize, now: OffsetDateTime) -> GlobalState {
    let underlying = InstrumentId::new("bench", "SPY");
    let expiry = datetime!(2024-09-20 20:00:00 UTC);
    let mut instruments = HashMap::from([(underlying.clone(), InstrumentMeta::spot("SPY", "USD"))]);
    for index in 0..n_options {
        let symbol = format!("OPT{index:04}");
        let contract = OptionContractMeta {
            contract_multiplier: Decimal::from(100u64),
            tick_size: Decimal::new(1, 2),
            margin_initial_rate: None,
            expiry: "2024-09-20".into(),
            expiry_ts: expiry,
            exercise_style: OptionExerciseStyle::European,
            settlement: OptionSettlement::Cash,
            deliverable_qty: None,
            premium_currency: Asset::new("USD"),
            auto_exercise_threshold: Decimal::new(1, 2),
            kind: OptionKind::Call,
            strike: Decimal::from(80 + (index % 40) as u64),
            underlying: underlying.clone(),
            effective_ts: OffsetDateTime::UNIX_EPOCH,
            provenance: "bench".into(),
        };
        instruments.insert(
            InstrumentId::new("bench", &symbol),
            InstrumentMeta::option_meta(symbol.as_str(), "USD", contract),
        );
    }
    let mut state = GlobalState::new(
        InstrumentRegistry::from_instruments(instruments),
        HashMap::new(),
    );
    let ix = state.registry.index_of(&underlying).unwrap().0;
    state.l1[ix] = Some((now, Decimal::from(100u64), Decimal::from(100u64)));
    state
}

/// `metrics::analytics_greeks_snapshot` (public wrapper over `option_analytics`) valuing
/// every registered European option row with constant sourced inputs — the per-snapshot
/// analytics cost at event cadence.
fn bench_analytics_event(c: &mut Criterion) {
    let now = datetime!(2024-06-03 15:00:00 UTC);
    let config = AnalyticsConfig {
        enabled: true,
        rate: Some(InputSource::constant("analytics.rate", 0.05, "constant").unwrap()),
        div_yield: Some(InputSource::constant("analytics.div_yield", 0.01, "constant").unwrap()),
        vol: Some(InputSource::constant("analytics.vol", 0.2, "constant").unwrap()),
        ..AnalyticsConfig::default()
    };
    let mut group = c.benchmark_group("analytics_event");
    for &n_options in &[10usize, 500] {
        let state = option_rows_state(n_options, now);
        group.bench_function(BenchmarkId::new("european_rows", n_options), |b| {
            b.iter(|| {
                let rows = analytics_greeks_snapshot(black_box(&state), &config, now)
                    .expect("valued rows");
                black_box(rows.len());
            });
        });
        // The run-scoped adapter path when nothing changed between events (same instant,
        // same mids): every row comes from the valuation memo instead of the model.
        group.bench_function(BenchmarkId::new("memo_hit_rows", n_options), |b| {
            let mut plan = AnalyticsSnapshotPlan::default();
            analytics_greeks_snapshot_planned(&state, &config, now, &mut plan)
                .expect("valued rows");
            b.iter(|| {
                let rows =
                    analytics_greeks_snapshot_planned(black_box(&state), &config, now, &mut plan)
                        .expect("valued rows");
                black_box(rows.len());
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_iv_solves,
    bench_surface_build,
    bench_crr_greeks,
    bench_analytics_event
);
criterion_main!(benches);
