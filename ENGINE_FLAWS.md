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

### DB-6: Databento/OPRA option acquisition

Local replay now supports the full explicit option contract: fail-closed metadata (settlement,
deliverable, premium currency, auto-exercise threshold, exact `expiry_ts`), cash AND physical
exercise/assignment, American style via explicit exercise intents plus the scheduled
`[[options.assignments]]` early-assignment table, short-option margin, covered/secured
structures, multi-leg policies, and reporting-only Greeks/IV through `[analytics]`.

What remains is the ACQUISITION side: Databento option definitions are still rejected because
their normalized definition record does not establish exercise style, so OPRA chain acquisition
is unsupported and every option contract must be configured explicitly in TOML.
Corporate-action-adjusted deliverables are also not modeled.

**Done when:** exercise style and settlement terms come from a verified vendor source and OPRA
replay passes the complete option suite without hand-written contract TOML.

### DB-8: Queue position and market impact

L2 (MBP-10) and L3 (`void_position` MBO reconstruction) fill paths exist — see
`DATABENTO_ENGINE_LIMITS.md` for the supported matrix. What remains unsupported: queue-position
claims, market impact, and treating a partial-day MBO slice without a clear/snapshot boundary
as a trustworthy book.

**Done when:** a complete ordered MBO stream plus a validated queue model produce fills with an
auditable queue-rank claim, or the limitation is permanently documented as out of scope.

## Config surface

### TOML `[[corp_actions]]` rows do not parse

`CorpActionConfig` combines `#[serde(deny_unknown_fields)]` with a `#[serde(flatten)]`
internally-tagged kind — a combination serde does not support — so every TOML row fails with
"unknown field `type`". No test covers the TOML form (integration tests build `CorpAction`
values in Rust, which works). Corporate actions are therefore Rust-API-only today.

**Done when:** a TOML round-trip test parses all four kinds (`cash_dividend`, `split`,
`special_cash`, `stock_dividend`) and the flatten/deny conflict is resolved without losing
unknown-field rejection.

### `pallas-sweep` overrides conflict with `[backtest]`-scoped fields

Sweep rows overlay their overrides at the TOML document root. Since the config-precedence
hardening made a root-vs-`[backtest]` disagreement on `fee_bps`/`slippage_bps` a hard error,
a sweep that overrides either field against a base config that sets it under `[backtest]`
(as `examples/backtest.toml` does) fails with the conflict error instead of sweeping. The
sweep unit tests use a base config without `[backtest]` fee fields and so miss it.

**Done when:** sweep overrides target the canonical `[backtest]` scope (or replace the root
copy) and a test sweeps `fee_bps` over a base config that sets `[backtest].fee_bps`.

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
