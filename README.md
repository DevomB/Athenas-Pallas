# Athena's Pallas

[![CI](https://github.com/DevomB/Athenas-Pallas/actions/workflows/ci.yml/badge.svg)](https://github.com/DevomB/Athenas-Pallas/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/athenas-pallas.svg)](https://crates.io/crates/athenas-pallas)
[![docs.rs](https://img.shields.io/docsrs/athenas-pallas)](https://docs.rs/athenas-pallas)
[![license](https://img.shields.io/crates/l/athenas-pallas.svg)](#license)

Event-driven algorithmic **backtesting** in Rust. Replay CSV or pbar history, run in-process or external C++/Python strategies, and export performance reports.

- Sync CSV replay hot path (sub-microsecond/bar amortized for a noop strategy; ~0.43–0.60 us/bar depending on host — see [benchmarks](docs/benchmarks.txt))
- Python and C++ strategies over newline JSON ([protocol](trading/protocol.md))
- Local CSV, pbar, FX L1, and futures bar workflows

Current installed surface:

- Workspace crates: `athenas-pallas` and `athenas-pallas-tools`
- Rust binaries: `pallas-backtest`, `pallas-resample`, `pallas-sweep`, and `pallas-walkforward`
- Cargo features on `athenas-pallas`: `default`, `databento`, and `tracing-full`
- Market data ingestion: local CSV/pbar/JSONL files by default, plus optional Databento OHLCV,
  trades, MBP-1, MBP-10, status, imbalance, and statistics caches behind `--features databento`.
  There is no installed Alpha Vantage, Binance-live, or generic fetch package in this checkout.

## Install

**Requirements:** Rust 1.85+, Python 3 for Python strategies, CMake/g++ for C++ strategies.

```bash
git clone https://github.com/DevomB/Athenas-Pallas.git
cd Athenas-Pallas   # or Backtesting-Engine if that is your repo folder name
cargo build --release -p athenas-pallas
```

Run the test suite:

```bash
cargo test -p athenas-pallas
```

## Quick Demo

Built-in buy-and-hold over the committed EXAMPLE fixture:

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- --data athenas-pallas/tests/fixtures/data/EXAMPLE_1d.csv --instrument test:EXAMPLE --initial-balance USD:10000
```

The built-in strategy uses one configured instrument lot by default (one share for ordinary
equities). Override it explicitly with `--buy-and-hold-qty QTY`.

Direct strategy-name resolution:

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- --data athenas-pallas/tests/fixtures/data/EXAMPLE_1d.csv --instrument test:EXAMPLE --initial-balance USD:10000 --strategy simple_sma
```

External strategies receive arbitrary initialization parameters via repeated
`--param KEY=JSON` arguments or the `[strategy_parameters]` TOML table. JSON reports include the
effective parameters, source/time-range metadata, RFC3339 timestamps, fees, turnover, rejection
counts/details, pending orders and client ids, and final positions.

Or use the helper scripts:

```bash
./scripts/run_sma_backtest.sh    # Unix
./scripts/run_sma_backtest.ps1   # Windows
```

## Strategy Layout

Strategies live directly under `trading/<strategy_name>/`. The engine detects the runtime from the files inside the folder:

```text
trading/
  _sdk/
    python/pallas_strategy.py
    cpp/pallas_strategy.hpp
  simple_sma/
    strategy.py
  simple_sma_cpp/
    CMakeLists.txt
    main.cpp
  pfe_fisher_cpp/
    CMakeLists.txt
    main.cpp
    backtest.toml
```

Detection order:

1. Directory with `CMakeLists.txt`: build with CMake and run the compiled binary.
2. Directory with `strategy.py` or `main.py`: run with the configured Python executable.
3. `.py` file: run with Python.
4. Other file path: run as a binary.

Python children receive a platform-correct `PYTHONPATH` containing the strategy directory plus any
existing `_common/python` and `_sdk/python` directories beside the strategy tree. A catalog strategy
can therefore run directly from its source checkout:

```powershell
cargo run --release -p athenas-pallas --bin pallas-backtest -- `
  --data data\ES.csv --instrument cme:ES `
  --strategy "..\trading-algos\opening_range_rth"
```

Running a source strategy directly avoids copying shared `_common` code. If a strategy is deployed
by copying it into `trading/`, copy its matching `_common/python` directory too; the engine discovers
both layouts automatically and preserves any user-supplied `PYTHONPATH` entries.

The dependency-free Python SDK also exposes validated `Bar`/`bar_from_event`, `log_return`,
`RollingSma`, `Ema`, `Garch11`, `PageCusum`, `ann_vol_from_returns`, and
`vol_target_weight` primitives. More specialized catalog estimators remain catalog code rather
than becoming an engine API accidentally.

For CMake strategies, use the SDK path supplied by the engine instead of assuming a particular
checkout layout:

```cmake
set(PALLAS_CPP_SDK "${CMAKE_CURRENT_SOURCE_DIR}/../_sdk/cpp" CACHE PATH "Pallas C++ SDK")
target_include_directories(my_strategy PRIVATE "${PALLAS_CPP_SDK}")
```

`pallas-backtest` passes `PALLAS_CPP_SDK` both as a CMake cache variable and an environment
variable, so the same strategy directory builds inside this repo or directly from a sibling
research catalog.

## Market Data

Put local CSV exports into `data/` (gitignored local workspace), then point the backtest at the file:

```bash
cargo run --release -p athenas-pallas --bin pallas-backtest -- --data data/AAPL_live.csv --data-format ohlcv --instrument csv:AAPL --asset-class equity --initial-balance USD:10000
```

Copy [`examples/backtest.toml`](examples/backtest.toml) to `backtest.toml` and point `[backtest].data` at your file.

The core backtest path remains provider-neutral: `pallas-backtest` replays documented local CSV/pbar files. With the optional `databento` feature, the CLI can fetch Databento OHLCV data into `data/databento/*.csv` and then run the same CSV replay path:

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

Set `DATABENTO_API_KEY` in the repo-root `.env` before fetching uncached data. Use
`--estimate-only` for read-only inspection: the engine queries the account-entitled dataset/schema
range, rejects unavailable schemas or dates, checks whether point-in-time definitions are
advertised, estimates the exact request cost, and writes `*.inspect.json` beside the planned cache
without downloading market data.

Databento cache export preserves the raw OHLCV values returned by the selected market-data schema;
the engine only converts Databento fixed-point integers to decimal CSV text. Add
`--adjustment split-adjusted` or `--adjustment total-return-adjusted` to keep that raw cache and
separately materialize a factor-bound adjusted CSV. Pending factors are retained but not applied,
rescinded factors remove the matching active factor, and shareholder option 1 is selected
explicitly. `raw_symbol` refers to input symbology rather than adjusted prices.

Every paid fetch writes a versioned `*.manifest.json` beside the CSV with the exact dataset,
symbol, symbology, schema, UTC range, retrieval time, row count, raw SHA-256, client compatibility
line, and explicit `raw` adjustment mode. Cache reuse requires both a matching manifest and a
matching checksum; legacy, partial, or modified cache files are fetched again instead of being
treated as complete. Backtest reports link the manifest from `data.sources[].manifest_path`.
Adjusted manifests additionally bind the raw checksum, complete factor response, selected policy,
and derived checksum; reports expose the policy at `data.sources[].adjustment_mode`.

Add `--import-definitions` for dated futures/options. The cost inspection then includes the
definition request, the typed point-in-time records are saved beside the raw cache, and the selected
raw symbol supplies tick size, round lot, multiplier, currency, expiration, and explicit
call/put/strike/underlying metadata. Missing economic fields and ambiguous parent symbols fail
instead of receiving guessed defaults.

Non-bar Databento schemas are persisted as replayable JSONL. Trade and MBP-1 events drive the
existing trade/quote execution state; every event retains dataset, publisher id, instrument id,
receive time, and sequence where the schema supplies it. MBP-10 is exposed as a ten-level snapshot,
and status/imbalance records are first-class strategy events. Market orders against an MBP-10
snapshot use displayed-level VWAP and reject quantities larger than the residual displayed side;
fills label their `simulation_model`. Displayed size is depleted across orders until the next
book snapshot; no queue position is claimed on the L2 path. MBO/L3 reconstruction is available for
normalized `BookMbo` events (including Databento `--schema mbo` JSONL caches): clears, snapshot
batches, sequence gaps, and bad-book flags reset the book and void simulated queue claims.
Aggressive L3 fills stamp `void_position` and do not claim FIFO rank. Start MBO replay from a
clear or snapshot boundary.

`--schema statistics` retains official settlement, open-interest, volume, and other statistic
records separately from trade-built bars. The engine rejects `continuous` and `parent` input
symbology for Databento fetch because vendor continuous symbols are not yet bound to an explicit
`DatedFuturesRollPolicy` / `RollLedger` materialization path. Request dated raw symbols and
configure `[roll_policy]` in TOML (or `BacktestConfig.roll_policy`) so close/open rolls are
engine-owned and auditable—not a hidden vendor price series.

The local listed-option lifecycle is cash-settled European exercise against a separately replayed
underlying. Databento option definitions are rejected because the definition schema does not
identify exercise style; OPRA/American-option replay is not advertised as supported.

## Project Layout

| Path | Purpose |
|------|---------|
| `athenas-pallas/` | Rust backtest engine and `pallas-backtest` CLI |
| `tools/athenas-pallas-tools/` | Optional utilities: sweep, walk-forward evaluation, and resample |
| `trading/` | Direct Python/C++ strategy folders plus shared SDKs in `_sdk/` |
| `data/` | Your local CSVs (empty in git) |
| `athenas-pallas/tests/fixtures/` | CI / golden test data only |

## Examples

```bash
cargo run -p athenas-pallas --example backtest_csv
```

## CLI Tools

Parameter sweeps, walk-forward evaluation, and CSV utilities live in a separate workspace crate:

```bash
cargo build --release -p athenas-pallas-tools
cargo run --release -p athenas-pallas-tools --bin pallas-sweep -- --help
cargo run --release -p athenas-pallas-tools --bin pallas-walkforward -- --help
cargo run --release -p athenas-pallas-tools --bin pallas-resample -- --help
```

## Benchmarks

```bash
cargo bench -p athenas-pallas --bench backtest_hotpath
```

See [`docs/OPTIMIZATION_AUDIT.md`](docs/OPTIMIZATION_AUDIT.md) for the ranked Rust optimization backlog.

## License

MIT OR Apache-2.0.
