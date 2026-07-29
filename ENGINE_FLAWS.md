# Remaining Engine Gaps

This file tracks only limitations that still exist in the current engine. Resolved items are
removed rather than retained as a historical checklist. Git history records the completed work.

## Databento acquisition

### DB-5: Continuous/parent symbology wiring

Dated futures roll policies and an auditable close/open roll ledger exist
(`DatedFuturesRollPolicy` / `RollLedger`) and are applied during replay when
`BacktestConfig.roll_policy` / TOML `[roll_policy]` is set. Continuous and parent Databento
symbology remain rejected at fetch until a path binds vendor continuous symbols to an explicit
engine policy and materializes dated legs through that ledger.

**Done when:** a continuous/parent request with a configured policy materializes dated legs, emits
the same close/open ledger as the two-contract fixture, and never presents a vendor-implied roll as
an ordinary price series.

### DB-6: Listed options beyond European cash settlement

Local replay supports typed call/put metadata, linked underlying data, signed multi-leg positions,
and deterministic European cash settlement. Databento option definitions are rejected because
their normalized definition record does not establish exercise style.

American exercise, physical assignment, corporate-action-adjusted deliverables, OPRA chain
acquisition, Greeks, and implied-volatility analytics remain unsupported.

**Done when:** exercise style and settlement terms come from a verified source, American and
physical-assignment cash flows have deterministic fixtures, and OPRA replay passes the complete
option suite.

### DB-8: MBO/L3 reconstruction

Trades, BBO/MBP-1, and MBP-10 are normalized replay inputs. MBP-10 market fills are bounded by the
displayed snapshot, labeled as L2 simulation, and deplete residual displayed size until the next
book event. Queue position and market impact remain unsupported on the L2 path.

MBO/L3 reconstruction is available via `MarketEvent::BookMbo` and `book::MboBook`. Clear,
snapshot batches, sequence gaps, and `maybe_bad_book` wipe the book and void simulated queue
claims. Aggressive L3 fills stamp `simulation_model = "void_position"` and never claim FIFO
rank for simulated resting orders.

Databento `--schema mbo` fetch/cache materializes normalized `BookMbo` JSONL (same atomic
manifest rules as other event schemas). Reconstructing a trustworthy book still requires a
complete ordered MBO stream from a clear or snapshot boundary; partial day slices without a
reset remain unsafe to treat as a live book.

## Research workflow

### Generic feature cache

No generic `(strategy, parameters, bars)` feature cache is provided. External strategies do not
share a stable feature ABI, so strategy names and parameters are insufficient to prove two cached
features are equivalent. `pallas-resample` provides explicit immutable bar materialization, and
`pallas-sweep` provides bounded parallel catalog execution.

Add a generic cache only after feature identity, versioning, dependencies, and invalidation are
part of a stable protocol.

## Products awaiting a concrete source contract

- Databento spot FX remains gated on capability inspection finding a real historical product.
- Perpetuals require historical funding, mark, and index data.
- Crypto spot requires a venue-specific historical adapter.
- Bonds require coupon, accrual, call, and settlement conventions.
- OTC products require product-specific curves and quote contracts.

None of these may be advertised through a generic asset-class label without reproducible source
data, typed economics, cash-flow tests, and source attribution in reports.

## Research-proxy warning

OHLCV proxies for tick, book, options-volatility, or cross-asset studies remain proxies. A passing
backtest does not make them a replication of the source paper. Strategies that require unavailable
MBO, option-surface, or second-leg data must continue to label the approximation or fail closed.
