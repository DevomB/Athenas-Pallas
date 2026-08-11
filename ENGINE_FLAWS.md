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

### DB-8: Queue position and market impact

L2 (MBP-10) and L3 (`void_position` MBO reconstruction) fill paths exist — see
`DATABENTO_ENGINE_LIMITS.md` for the supported matrix. What remains unsupported: queue-position
claims, market impact, and treating a partial-day MBO slice without a clear/snapshot boundary
as a trustworthy book.

**Done when:** a complete ordered MBO stream plus a validated queue model produce fills with an
auditable queue-rank claim, or the limitation is permanently documented as out of scope.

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
- Perpetuals: a historical funding-rate input now exists (per-instrument
  `funding_source = "csv:<path>"`, `ts,rate` rows at a rate per 8h interval, consumed at the
  00/08/16 UTC boundaries; `economics = "strict"` refuses the constant default). What remains:
  funding settles against the replay mid — venue mark/index price series distinct from the traded
  price are not modeled — and maintenance tiers cover only the configured notional
  `margin_tiers`, not venue tier schedules keyed on position side, leverage bracket, or
  cross/isolated mode.
- Crypto spot requires a venue-specific historical adapter.
- Bonds require coupon, accrual, call, and settlement conventions.
- OTC products require product-specific curves and quote contracts.

None of these may be advertised through a generic asset-class label without reproducible source
data, typed economics, cash-flow tests, and source attribution in reports.

## Research-proxy warning

OHLCV proxies for tick, book, options-volatility, or cross-asset studies remain proxies. A passing
backtest does not make them a replication of the source paper. Strategies that require unavailable
MBO, option-surface, or second-leg data must continue to label the approximation or fail closed.
