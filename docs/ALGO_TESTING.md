# Algorithm testing guide

See the [README](../README.md) for install and quickstart. This page is the longer copy-paste flow.

## 1. Add data

Files in `data/` are local only (gitignored). Export or copy your market-history CSVs there before running a backtest.

Optional Databento OHLCV cache/export:

```bash
cargo run --release -p athenas-pallas --features databento --bin pallas-backtest -- \
  --provider databento \
  --dataset EQUS.MINI \
  --symbol AAPL \
  --schema ohlcv-1d \
  --start 01-01-2025 \
  --end 02-01-2025 \
  --instrument databento:AAPL \
  --initial-balance USD:10000 \
  --yes
```

Set `DATABENTO_API_KEY` before fetching uncached data. Add `--estimate-only` to validate the
entitled schema/date range and save a read-only `*.inspect.json` capability/cost result without
downloading market data. The provider path writes a CSV cache under `data/databento/`, then uses
the same backtest replay path as local files; a paid fetch also writes a versioned
`*.manifest.json`, and the engine reuses the cache only while the request fields and SHA-256
still match. `--adjustment` materializes a separate factor-bound adjusted CSV;
`--import-definitions` persists point-in-time contract economics for dated derivatives; event
schemas (`trades`, `mbp-1`, `mbp-10`, `mbo`, `status`, `imbalance`, `statistics`) cache
normalized JSONL replay inputs. The supported-product matrix and hard limits are in
[`DATABENTO_ENGINE_LIMITS.md`](../DATABENTO_ENGINE_LIMITS.md).

## 2. Backtest (built-in buy-and-hold)

Buy-and-hold uses one configured lot by default; pass `--buy-and-hold-qty` (or set
`backtest.buy_and_hold_qty`) when a different quantity is intended. Bar-close signals are eligible
on the next market update, never against the high/low of the submission bar.

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- \
  --data athenas-pallas/tests/fixtures/data/EXAMPLE_1d.csv \
  --instrument test:EXAMPLE \
  --initial-balance USD:10000
```

Equity OHLCV from a local export:

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- \
  --data data/AAPL_live.csv \
  --data-format ohlcv \
  --instrument csv:AAPL \
  --asset-class equity \
  --initial-balance USD:10000
```

## 3. Python strategy

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- \
  --data athenas-pallas/tests/fixtures/data/EXAMPLE_1d.csv \
  --instrument test:EXAMPLE \
  --initial-balance USD:10000 \
  --strategy simple_sma \
  --output target/report.json
```

Crypto-shaped fixture (explicit base/quote):

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- \
  --data athenas-pallas/tests/fixtures/data/BTCUSDT_1d.csv \
  --instrument test:BTCUSDT \
  --asset-class crypto \
  --initial-balance USDT:10000 \
  --strategy simple_sma \
  --output target/report.json
```

## 4. TOML config

```bash
cp examples/backtest.toml backtest.toml
# edit [backtest].data to your CSV
cargo run --release -p athenas-pallas --bin pallas-backtest -- --config backtest.toml
```

## 5. Sweep, walk-forward evaluation, and resample

These live in the separate tools crate:

```bash
cargo build --release -p athenas-pallas-tools

# Parameter grid from TOML (see examples/sweep.toml)
cargo run --release -p athenas-pallas-tools --bin pallas-sweep -- \
  --config backtest.toml --sweep examples/sweep.toml -o target/sweep.csv

# Strategy catalog (see examples/catalog.toml), with bounded parallel workers
cargo run --release -p athenas-pallas-tools --bin pallas-sweep -- \
  --config backtest.toml --catalog examples/catalog.toml --jobs 4 -o target/catalog.csv

# Lock the best training parameters before evaluating each held-out window
cargo run --release -p athenas-pallas-tools --bin pallas-walkforward -- \
  --config backtest.toml --sweep examples/sweep.toml \
  --schedule examples/walkforward.toml -o target/walkforward.csv \
  --provenance target/walkforward.json

# Resample bars offline
cargo run --release -p athenas-pallas-tools --bin pallas-resample -- \
  --input data/BTCUSDT_1m.csv --to 30m -o data/BTCUSDT_30m.csv

# Build UTC-aligned bars from a normalized single-instrument trade cache
cargo run --release -p athenas-pallas-tools --bin pallas-resample -- \
  --from trades-jsonl --input data/ESM6_trades.jsonl --to 1m -o data/ESM6_1m.csv
```

Catalog paths are resolved relative to the catalog file. Each `parameters` table is merged over
the base config's `[strategy_parameters]`. The CSV retains one row per strategy in manifest order,
including failures; the command exits nonzero after all rows finish if any backtest failed.

Walk-forward folds use half-open train/test windows, validate any requested embargo, and record the
locked parameters and source-window paths in the optional provenance report.

Use `pallas-resample` to materialize a coarser immutable input before sweeping computationally
heavy research estimators. A generic engine feature cache is intentionally not provided: external
strategies do not yet share a stable feature ABI, so the engine cannot safely identify equivalent
features from strategy name and parameters alone.

Trade resampling leaves the event cache untouched and writes `<output>.policy.json` with the
instrument, UTC bucket alignment, OHLC selection, volume rule, and empty-bucket policy. It rejects
mixed-instrument, non-trade, and out-of-order inputs rather than silently constructing ambiguous
bars.

## 6. JSONL event replay

Replay an existing JSONL recording via `read_events_jsonl` and `replay_events_sync` for deterministic strategy debugging without reloading CSV.

## 7. Golden tests (CI)

```bash
cargo test -p athenas-pallas
cargo test -p athenas-pallas --test sdk_protocol_conformance
cargo test -p athenas-pallas --test external_strategy_golden -- --ignored
cargo test -p athenas-pallas --test cpp_strategy_golden -- --ignored
cargo test -p athenas-pallas --test sdk_protocol_conformance -- --ignored
```

Fixtures: `athenas-pallas/tests/fixtures/`. Protocol wire lock:
`athenas-pallas/tests/fixtures/protocol/wire_v2.json`. SDK probes live under
`trading/_sdk/conformance/`.
