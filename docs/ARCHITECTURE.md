# Athena's Pallas Architecture

Event-driven **backtest** engine with a single synchronous replay loop. External C++/Python strategies attach via newline-delimited JSON.

```mermaid
flowchart LR
  subgraph ingest
    CSV[CSV / pbar / JSONL]
  end
  subgraph engine
    EV[Event stream]
    ST[GlobalState]
    STG[Strategy]
    RK[Risk checks]
    EX[FillEngine / PaperExecution]
  end
  CSV --> EV
  EV --> ST
  ST --> STG
  STG --> RK
  RK --> EX
  EX --> ST
  ST --> MET[Metrics / results]
```

## Layers

| Layer | Crate path | Role |
|-------|------------|------|
| Data | `series/` (`bar.rs`, `source.rs`, `interval.rs`, `values.rs` shared `ts,value` CSV series), `backtest/sources/`, `backtest/source_loader.rs`, `data/` (Databento) | Load canonical OHLCV/pbar data, FX L1 quotes, and economic input series |
| Replay | `backtest/runner.rs`, `backtest/merge.rs`, `backtest/lifecycle.rs`, `engine/` | Deterministic historical event stream, streaming k-way source merge, lifecycle hooks (funding, coupons, expiry, rolls, variation margin) |
| Config | `backtest/config/` (TOML file + CLI resolver; CLI overrides TOML), `backtest/economics.rs` (permissive/strict mode, named economic models) | One validated `BacktestConfig`; strict mode hard-errors on derived economic defaults |
| State | `state/` (`account`, `market`, `oms`, `cashflow` `CashFlowLedger`, `fx` `FxTable`, `short` `ShortLedger`, `options` ledger) | Balances, positions, L1/L2/L3, working orders, named cash flows, FX, borrows, option settlements |
| Events | `events/` (`market`, `order`, `intent`, `account`, `error`, `control`, `metadata`) | Typed event, order-lifecycle, and error vocabulary |
| Execution | `execution/fills/` (price discovery, quantize, settlement, transitions), `execution/sync_paper.rs`, `execution/short_policy.rs`, `execution/options_policy.rs` | Simulated fills (partial fills, TIF, cancel/replace, deterministic latency/ids), margin-aware cash flows, short-selling and options policies |
| Strategy | `strategy/`, `trading/` | In-process trait or external JSON-line subprocess (protocol v3); strategy folders are auto-detected |
| Risk | `engine/risk.rs` | Position limits, pause, daily loss, short margin, gross-exposure checks |
| Analytics | `analytics/` (BSM, Black-76, CRR, IV, parity, vol surface, sourced inputs) | Reporting-only option valuation; a layering guard keeps it out of execution/engine/state |
| Results | `backtest/report.rs`, `backtest/capsule.rs`, `metrics/` (`performance`, `ledger`, `positions`, `risk`, `research`, `options_analytics`) | Performance summary, JSON report (risk/research/options/analytics sections), reproducibility capsule with aux-input hashes |

## Backtest Flow

1. Load `BacktestConfig` from TOML or CLI flags (explicit CLI flags override TOML); strict economics validation runs before replay.
2. Build `InstrumentRegistry` from the primary symbol plus `[[instruments]]` extras; option/derivative metadata is validated fail-closed.
3. Resolve strategy names/paths through `backtest::strategy_resolver`.
4. Load OHLCV from `.pbar` or streamed CSV.
5. For multi-instrument runs, stream-merge sources with `merge_sources_iter`.
6. For each event: update state, call strategy, run risk checks, simulate fills, apply lifecycle hooks (funding, borrow accrual, corporate actions, rolls, expiry/exercise, variation margin), and record equity.
7. Accounting: every non-fill cash movement is a named `CashFlowLedger` entry; reconciliation asserts balances == initial + fills + ledger.
8. Summarize with trade ledger stats, optional risk-free Sharpe/Sortino, and the opt-in `[risk]` (exposure, stress, liquidations) and `[research]` (CAGR/vol/Calmar/VaR/ES, cost and side attribution) report sections.

## Strategy Layout

New strategies should live directly under `trading/<strategy_name>/`.

```text
trading/
  _sdk/
    python/
    cpp/
  simple_sma/
    strategy.py
  simple_sma_cpp/
    CMakeLists.txt
    main.cpp
```

The resolver detects CMake C++ directories, Python directories/files, and compiled binaries.

## CLI Tools

| Binary | Crate | Purpose |
|--------|-------|---------|
| `pallas-backtest` | `athenas-pallas` | Run backtest from TOML/flags |
| `pallas-resample` | `athenas-pallas-tools` | Offline bar aggregation |
| `pallas-sweep` | `athenas-pallas-tools` | Grid search over TOML parameters |
| `pallas-walkforward` | `athenas-pallas-tools` | Locked train/test parameter evaluation |

See [PERFORMANCE.md](PERFORMANCE.md) for hot-path details and benchmark commands.
