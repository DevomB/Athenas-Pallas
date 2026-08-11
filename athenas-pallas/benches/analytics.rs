//! Analytics throughput: IV solves per second and surface build cost.
//!
//! Numbers are reported, not gated — analytics runs off the replay hot path (finish-time
//! reporting only), so these benches exist to keep solver regressions visible.

use athenas_pallas::analytics::{
    bsm_price, implied_vol_bsm, year_fraction, BsmInputs, IvParams, SurfaceQuote, VolSurface,
};
use athenas_pallas::instrument::{InstrumentId, OptionKind};
use criterion::{black_box, criterion_group, criterion_main, Criterion};
use rust_decimal::Decimal;
use time::macros::datetime;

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

criterion_group!(benches, bench_iv_solves, bench_surface_build);
criterion_main!(benches);
