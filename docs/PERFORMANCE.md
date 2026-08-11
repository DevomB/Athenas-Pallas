# Performance Characteristics

This document explains how the backtest hot path is optimized and how to reproduce benchmark numbers.

## Design Goals

- Single-threaded synchronous replay for deterministic backtests.
- Cache-friendly OHLCV storage via fixed-point ticks in a contiguous `Vec<Bar>`.
- Dense instrument indices: positions and L1 state live in `Vec` rows, not per-tick `HashMap` lookups.
- Streaming I/O for CSV load, preview, and multi-source merge paths.
- Preallocated reusable buffers in replay loops, execution event emission, and order-trigger candidate collection.

## `repr(C) Bar` Layout

Each OHLCV bar is stored as i64 ticks in `athenas-pallas/src/series/bar.rs`.

| Field | Type | Role |
|-------|------|------|
| `ts_unix_nanos` | `i64` | UTC timestamp |
| `open/high/low/close_ticks` | `i64` | Price scaled by `1 / tick_size` |
| `volume_lots` | `i64` | Volume in lot units |

Default `tick_size = 1e-8`. Decimal conversion happens at CSV load and JSON/report boundaries. Fills, fees, and margin checks still use `Decimal`.

## Hot Path

When `Strategy::uses_tick_replay()` is true and data is OHLCV:

1. `BarSeries::from_csv_path_or_pbar` loads a binary `.pbar` cache or streams CSV through `csv::Reader<BufReader<File>>`.
2. The replay loop calls `apply_bar`, strategy dispatch, risk checks, paper fills, and lifecycle hooks.
3. Intent buffers are reused with `Vec::with_capacity(4)`.
4. Paper fill events stay in `SmallVec<[AccountEvent; 4]>`; balance updates are appended directly without a temporary `Vec`.
5. Resting-order polling uses per-instrument price indices and a small inline candidate buffer before running exact fill rules.

For multi-instrument backtests, `merge_sources_iter` performs a streaming k-way merge over a `BinaryHeap`, holding only one pending event per source instead of materializing the entire merged event stream.

## Binary `.pbar` Cache

First CSV load can write a `.pbar` sidecar through `backtest/pbar.rs`. Subsequent loads read the binary file directly. This uses standard file I/O today; memory mapping should only be added if benchmarks show `.pbar` read time is a real bottleneck.

## Benchmarks

Run Criterion:

```bash
cargo bench -p athenas-pallas --bench backtest_hotpath
```

Per-host measurements live in `docs/benchmarks.txt`; amortized noop replay has ranged from
~0.4 to ~1.4 us/bar across the hosts recorded there. The numbers are not comparable across
hosts — re-run on the target host before quoting absolute figures, and use the committed
Criterion baseline for regression comparison.

CI compares `noop_100k_amortized` against a ceiling in `docs/bench_baseline.json`.

## Large-run throughput

Use the Criterion bench above for repeatable numbers. For peak RSS on a long CSV replay, use platform tools such as `/usr/bin/time -v` on Linux while running `pallas-backtest` against a large local file.

## Open Backlog (benchmark first, then implement)

Each item is adopted only if a Criterion case on a realistic workload shows a measurable win.

- i64 tick math through fills and fees (partial: `instrument::ticks` fast path exists for
  on-grid notional; Decimal remains the off-grid and reporting path).
- Optional mmap or zero-copy `.pbar` reads (checked casts over the `repr(C)` bar layout);
  only worthwhile if cold-start reads of large caches dominate.
- Benchmarked alternatives to the `BTreeMap` resting-order levels if dense books warrant it.
- Dense `AssetIndex` for balances/strategy attribution instead of string-keyed maps,
  measured on a many-instrument, fill-heavy replay.
- Faster CSV-to-tick ingestion for very large imports (specialized integer field parsing).
- Consolidated per-instrument last-bar state (one `Vec<LastBarState>` instead of parallel
  `Vec<Option<...>>` columns) for cache locality in `mid_or_last_ix`.
- Enum-backed dispatch for hot built-in strategies if indirect-call overhead is visible in
  ultra-light replays.
- 10M-bar stress run with peak-RSS measurement to document large-run behavior.

Two standing constraints: keep the sync dispatch path snapshot-free (gateway traits borrow
`GlobalState`; never clone it per event), and keep external-strategy JSON serialization out of
the in-process strategy path (`ReplayEvent<'_>` stays borrowed).

## Scope

This engine optimizes research throughput and local decision overhead. It intentionally does not claim exchange co-location latency, kernel bypass, or L2 queue-position simulation.
