# Changelog

## 5.0.1

### Performance

- Short-option collateral classification runs over a run-scoped option topology instead of
  scanning the whole registry per short row (92–94% faster at 1,000 option rows; economics
  proven byte-identical against the previous algorithm across randomized registries).
- Deferred-intent latency slots are per-instrument queues released in O(released) with the
  finish-report order reconstructed by submission sequence (multi-instrument replays 40–57%
  faster end to end).
- Flatten and cancel-all no longer deep-clone `GlobalState` per position; idle roll checks
  cost a timestamp compare instead of a policy clone and revalidation.
- Bar lifecycle and equity-short accrual iterate precomputed relevant-row plans instead of
  cloning every instrument's metadata each bar; `ShortLedger` maintains its restricted total
  and active-borrow set incrementally with a same-day accrual fast path.
- Multi-currency NAV folds the registry once into quote buckets regardless of quote count,
  and exposure sampling fuses its registry passes while preserving exact fail-closed error
  precedence; `FxTable` lookups no longer build tuple keys.
- Per-event protocol greeks reuse a run-scoped analytics plan and a per-row valuation memo;
  CRR pricing fills its up-power table with one `powi` per exponent (bit-identical results,
  9–11x faster greeks) and reuses lattice buffers.
- Same-price/same-side order-size decreases in the MBO book mutate in place (O(1)); stress
  scenarios reuse each option's base valuation; debug reconciliation uses precomputed
  registry topology.
- New `dsa_hotpaths` Criterion bench suite covering collateral, deferred release, NAV
  sampling, lifecycle, rolls, flatten, intent gates, book operations, and snapshots.

### Added

- `metrics::{AnalyticsSnapshotPlan, analytics_greeks_snapshot_planned}` — run-scoped planned
  entry for the per-event analytics snapshot (existing wrappers unchanged).

## 5.0.0

### Breaking

- Strategy wire protocol v3 (`PROTOCOL_VERSION = 3`): `ready` must echo `protocol_version`;
  the engine refuses v2 clients with an error naming both versions
  ("strategy speaks protocol 2; engine requires 3 — update trading/_sdk"). Order intents accept
  optional `time_in_force` (`gtc`/`day`/`ioc`/`fok`) and `reduce_only`; new `kind: "cancel"` and
  `kind: "replace"` intents map to the engine's cancel and atomic cancel/replace paths (replace
  successors inherit unoverridden fields and carry `replaces` lineage). Snapshots expose
  per-order `remaining_qty`, `status` (incl. `partially_filled`), `time_in_force`,
  `reduce_only`, and `placed_at`. RESERVED for the options phase and rejected until then:
  `exercise` intents and `leg_group` (both since ACTIVATED additively by the options entries
  below); reserved account fields are documented in `trading/protocol.md` with an
  additive-evolution policy so later activation is not a break.
  Python/C++ SDKs (version echo, tif/reduce-only parameters, cancel/replace helpers,
  partial-fill status helpers) and both conformance probes updated; wire lock `wire_v3.json`
  added while `wire_v2.json` stays frozen for the refusal test. SMA golden metrics unchanged.
- Config precedence: `--config` TOML now composes with the CLI — every explicitly-passed flag
  overrides the TOML value instead of most flags being silently discarded (`--fee-bps`,
  `--slippage-bps`, `--half-spread-bps`, `--asset-class`, `--instrument`, `--data-format`,
  `--python` join the previously composed flags; their `Args` fields are now `Option` so
  explicit use is detectable, and the no-TOML defaults are unchanged). Setting
  `fee_bps`/`slippage_bps` at both the TOML document root and `[backtest]` with different
  values is now a hard config error naming both locations (`[backtest]` is the canonical
  scope); equal values are accepted, and root-only/`[backtest]`-only forms keep working.

### Added

- Walk-forward purge, provenance seeds, and benchmark-relative metrics
  (`pallas-walkforward` / `pallas-sweep`). Per-fold `purge_days` (schedule TOML;
  `--purge-days` sets the default for folds that omit it; default 0): the train slice now
  ends at `effective_train_end = min(train_end, test_start - embargo_days - purge_days)` —
  the embargo validation (`test_start >= train_end + embargo_days`) is unchanged and purge
  composes on top by trimming the TRAIN side; the exact algebra is recorded verbatim in
  provenance (`window_algebra`, with `purge_days` and `train_effective_end`, emitted only
  when a fold purges so no-purge provenance stays byte-identical), and a purge that
  empties the train window is a named validation error. Optional `seed: u64`
  (walkforward schedule TOML + `--seed`; sweep TOML top-level `seed` + `--seed`; CLI wins)
  is recorded in the walkforward provenance JSON and as a `# seed = N` comment above the
  sweep CSV header — a PROVENANCE STAMP ONLY: the engine replay is deterministic and
  consumes no randomness; the seed exists for future stochastic components. Walkforward
  `benchmark = { data = "path.csv" }` (schedule TOML; loaded through the same OHLCV
  reader; a missing file or an empty test-window slice fails closed) computes the per-fold
  close-to-close benchmark return over the locked test window and reports `excess_return
  = test pnl_pct - benchmark_return` as ONE TRAILING fold-CSV column (column-prefix
  compatible; benchmark-less outputs stay byte-identical) plus
  `benchmark_return`/`excess_return` in provenance under the named
  `excess_return_close_to_close` methodology — alpha/beta/tracking error are intentionally
  omitted (they need per-period strategy/benchmark alignment this tool does not build).
  Failed test runs never carry a fabricated excess, and a regression test pins that failed
  training runs are never selected as winners (`select_winner` skips error rows and
  hard-errors when every row failed).
- Research metrics, cost and side attribution, and capsule input hashes. New `[research]
  metrics = true` gate (CLI `--research-metrics`; DEFAULT FALSE so default report shapes —
  and the golden fixtures hashed into reproducibility capsules — stay byte-stable) emits
  three skip-if-none report sections, every value beside its stable methodology name:
  `research_metrics` with CAGR (`cagr_calendar_days`: `(last/first)^(365/days) - 1` over
  the fractional calendar-day span between the first and last equity samples), annualized
  volatility (`ann_vol_sqrt_t`: sample stdev of per-period returns x
  `sqrt(periods_per_year)`), Calmar (`calmar_cagr_over_max_dd`; `None` when the drawdown
  is zero — never infinity), and historical VaR/ES at 0.95 and 0.99 over the full return
  sample (`historical_var` / `historical_es`: sort returns ascending, `k = ceil((1 -
  confidence) x n)` clamped to >= 1 with an epsilon guard, VaR = negated k-th worst
  return, ES = negated mean of the k tail returns; empty when `record_equity_curve =
  false` — streaming accumulators cannot honestly produce empirical quantiles, while
  CAGR/vol/Calmar stream from `RollingMetrics`, which now tracks first/last sample
  timestamps). `cost_attribution` (`fill_fees_plus_cash_flow_ledger`) aggregates BOTH cost
  substrates — fill fees live on `FillRecord::fee`, never in the cash-flow ledger — as
  fees by instrument x strategy plus `CashFlowLedger` amounts by kind x instrument, with
  exact Decimal conservation identities documented on the type and pinned by test:
  `total_fill_fees` == the fee-row sum == the report's `total_fees`; `cash_flow_credits -
  cash_flow_debits` == the signed cash-row sum == the ledger's signed sum; `total_cost =
  total_fill_fees + cash_flow_debits - cash_flow_credits`. `attribution`
  (`avg_cost_side_before_fill`) reruns the shared average-cost engine per (instrument,
  strategy) sub-book and splits realized PnL long vs short by the position sign BEFORE
  each closing fill (a reversal books its realized portion against the old side), rows
  `{instrument, strategy_id?, side, realized_pnl, closed_qty}`; the row sum partitions the
  per-sub-book ledger total exactly (tested). The reproducibility capsule gains
  skip-if-empty `economic_models` (a copy of the report's `parameters.economic_models` —
  single source), `reporting_currency` (closing the P0 deferral), and
  `auxiliary_input_hashes` `{role, path, sha256}` for EVERY path-configured economic input
  enumerated from the run config — per-instrument perp `funding_source` CSVs (primary then
  extras), `[fx.financing]` long/short rate CSVs, and `[analytics]` rate/div_yield/vol CSV
  series — hashed via the shared `sha256_file` at capsule time (a missing file is skipped;
  the run already fails closed at load when a configured source cannot serve). Two
  identical runs produce identical capsules including aux hashes; touching an input CSV
  changes only its hash entry (tested). Default runs are byte-identical (golden-gated).
  New `tests/research_metrics.rs` covers all of the above with hand-computed numbers.
- Portfolio accounting and risk reporting. `[risk] report = true` (CLI `--risk-report`;
  DEFAULT FALSE so default report shapes stay byte-stable) turns on a streaming
  `ExposureTracker` sampled at every equity-record point (RollingMetrics pattern: running
  LAST + per-metric MAX, constant memory, zero cost when off) and emits a skip-if-none
  `risk` report section `{ currency, last, peak }` with gross/net exposure, leverage,
  concentration, working-order exposure (`|remaining x limit-or-mark x multiplier|` over
  open orders), initial/maintenance margin, restricted collateral, and collateral
  utilization — EVERY number in ONE declared currency (multi-quote registries require
  `reporting_currency` and convert at current FX mids, fail-closed on unbound pairs).
  Margin numbers reuse the engine's named models (futures/perp `margin_required` /
  `maintenance_margin`, equity-short `reg_t_simple`, short-option
  `premium_plus_pct_underlying` via the shared collateral classification — never a
  re-derivation). When `[analytics]` is enabled and valid, the section adds per-underlying
  position-weighted delta/gamma/vega sums (`greeks: { status: "ok", per_underlying }`;
  otherwise `status: "unavailable"` with the exact analytics failure), plus
  `defined_risk_structures` reported straight from the P3 collateral classification
  (vertical / covered_call / cash_secured_put with qty, max_loss, and margin relief vs the
  naked requirement). `[[risk.stress]] { name, spot_shift_pct, vol_shift_abs? }` runs
  deterministic FINISH-TIME revaluation of the final portfolio: linear rows at the shifted
  mid, option rows through the P4 models when analytics is enabled+valid (vol shift
  applies) else at intrinsic under the shifted spot with `intrinsic_only` noted per row —
  reported as `{ name, pnl, equity_after, model_notes }`. Every forced-liquidation path
  (derivative `mid_price_liquidation`, equity-short `short_liquidation`, short-option
  `short_option_liquidation`; futures expiry is scheduled settlement, NOT a liquidation)
  now appends a unified `LiquidationRecord { ts, instrument, qty, price, shortfall, fee,
  model }` on `GlobalState` and the report gains a skip-if-empty `liquidations` section.
  New `MaxGrossExposure` risk check (`[risk] max_gross_exposure`, reporting-currency
  units): at intent time, projected gross exposure INCLUDING working orders and the intent
  rejects on breach (engine-sourced closes bypass), sharing the tracker's exposure
  arithmetic so gate and report always agree. `RollingMetrics` now tracks the max-drawdown
  episode (peak/trough/recovery timestamps; ties keep the FIRST deepest episode, recovery
  = first sample at-or-above the episode peak): `max_drawdown_duration_days` and
  `max_drawdown_recovery_days` are computed on every run but EMITTED only when
  `[risk] report = true` — golden report stability is worth more than two always-on
  fields, so default shapes stay byte-identical (`RollingMetrics::record` now takes the
  sample timestamp). The active risk section records
  `parameters.economic_models.risk_currency` naming its currency.
- Strict economics mode plus derivative economics hardening: historical perp funding,
  maintenance tiers, liquidation fees, dated-futures expiry settlement, opt-in daily
  variation margin, and opt-in FX financing. Top-level `economics = "permissive" | "strict"`
  (TOML + `--economics`; permissive default): strict HARD-ERRORS at validation on every
  derived economic default a run would consume — perps without an explicit `funding_source`,
  derivative rows without an explicit `margin_initial_rate` (the legacy no-margin fill
  branch) or riding the derived maintenance = 0.5 x initial fallback, and dated futures
  without an explicit expiry instant + named `settlement = "cash"` (`physical` is a named
  unsupported error). Permissive keeps current behavior but COLLECTS every derived model
  used into a new skip-if-empty report section `parameters.economic_models`
  (`perp_funding -> constant_1bp_8h`, `maintenance_margin -> maintenance_half_initial`,
  `margin_check -> no_margin_rate_legacy`, `futures_expiry_time -> expiry_midnight_utc`,
  `variation_margin -> mark_at_close_no_daily_settle`, `fx_financing -> none`, ...).
  Historical perp funding: per-instrument `funding_source = "csv:<path>"` (`ts,rate` rows,
  rate PER 8H INTERVAL) — each 00/08/16 UTC boundary consumes the LAST rate at-or-before its
  instant (model `historical_funding_csv`); a configured source that cannot serve fails the
  run in both modes. Maintenance margin gains named precedence via
  `instrument::maintenance_margin`: `margin_tiers` (`{ notional_ceiling, maintenance_rate }`
  rows, smallest-ceiling-first, first ceiling >= |notional| applies, above the top ceiling
  the top rate applies) over an explicit flat `margin_maintenance_rate` over the derived
  half-initial fallback; `liquidation_fee_bps` charges a
  `CashFlowKind::LiquidationFee` penalty once per forced liquidation. Dated futures with a
  resolved expiry instant (`expiry_ts`, `expiry` + `expiry_time_utc`, or permissive
  date-only midnight UTC) cash-settle at the first event at-or-after expiry THROUGH THE FILL
  PATH (blotter `futures_expiry_cash`, cash flow `FuturesSettlement` /
  `futures_expiry_cash_mark`) and reject new orders from that instant ("instrument expired
  ..."); scheduled rolls before expiry are unaffected. `[futures] variation_margin =
  "daily_mark_settlement"` realizes the mark move since the previous settle to quote cash at
  each UTC-day rollover and resets the average entry to the settle mark (equity conserved at
  the settlement instant, asserted by test). `[fx.financing]` takes `long_rate_source` +
  `short_rate_source` together (ANNUAL bps CSVs, `act360_daily`: rate/10_000/360 x
  |position x mid| per elapsed UTC day via `CashFlowKind::FinancingFx`; absent = none). The
  shared `ts,value` CSV reader moved to `series/values.rs` (domain layer) and
  `analytics/inputs.rs` now consumes it — one parser, no duplication. New
  `tests/derivatives_hardening.rs` covers all of the above with hand-computed cash flows;
  default runs are byte-identical (golden-gated).

- Option analytics: BSM/Black-76/CRR pricing, implied volatility, put-call parity, and a
  quote-driven vol surface — execution-independent by construction. New engine-layer
  `athenas-pallas/src/analytics/` module (f64 throughout; Decimal settlement untouched;
  imports instrument/events only, and a layering-guard test walks `src/` asserting no
  `crate::analytics` import under `execution/`, `engine/`, or `state/`): A&S 7.1.26
  `norm_cdf`/`norm_pdf` (documented 1.5e-7 max error, tested to 1e-7), BSM and Black-76
  (caller supplies the forward) price + delta/gamma/vega/theta/rho (theta per YEAR), CRR
  binomial American pricing (steps 1..=2000, default 200, model name
  `crr_binomial_{steps}`), implied vol via bracketed bisection [1e-4, 5.0] + Newton polish
  (tol 1e-8, max_iter 100, typed `OutOfBounds`/`NoConvergence`/`ArbitrageViolation`
  errors), spot/forward parity checks (`ParityReport{holds, lhs, rhs, deviation}`), and a
  `VolSurface` keyed `(expiry_ts, strike, kind)` under the one named
  `linear_strike_nearest_expiry` policy (NO extrapolation — typed error). All model inputs
  are SOURCED (`SourcedF64{value, source}`): the new `[analytics]` TOML table (disabled by
  default; `--analytics` on the CLI) takes rate/div_yield/vol as inline
  `{ value, source }` or `{ csv }` `ts,value` series resolved last-at-or-before each
  evaluation instant, and missing sources fail closed with named errors — never a default.
  Integration is REPORTING ONLY, evaluated once at replay finish: a skip-if-none
  `analytics` report section with per-option rows `{instrument, model, value, delta,
  gamma, vega, theta, rho, vol_source, rate_source}` plus recorded (never silent)
  per-row failures, and the reserved v3 `analytics_greeks` snapshot block is ACTIVATED for
  external strategies when enabled and resolvable (additive per `trading/protocol.md`, no
  version bump; conformance probes cover it). New `benches/analytics.rs` criterion bench
  (1000 IV solves, 1000-quote surface build; reported, not gated). No new dependencies;
  theoretical values never feed fills, margin, or settlement.

- Short-option margin, covered/secured structures, and NAMED multi-leg policies. The margin
  regime is now a three-way split (`Cash` | `FuturesStyle` | `PremiumStyle`): options keep
  premium cash-regime settlement, but sells beyond inventory require the configured
  `[options] short_margin_model = "premium_plus_pct_underlying"` (simplified broker-style,
  NOT regulation-exact: initial = premium + `max(a x U x mult - OTM_amount, b x U x mult)`
  per contract, explicit `short_margin_a`/`short_margin_b` defaulting 0.20/0.10; missing
  model keeps short options REJECTED, fail closed). Maintenance = the same formula
  recomputed at current marks; breaches force-cover through the fill path
  (`short_option_liquidation`, ordered `largest_shortfall_first`). Deterministic structural
  collateral (greedy, registry order, no double-cover): covered calls reserve the
  deliverable underlying (`covered_underlying`; reserved shares cannot be sold out from
  under the call), cash-secured puts restrict `strike x deliverable x contracts` of free
  cash the way P2 restricted proceeds work (`cash_secured_strike`; cash stays in balances,
  buying power shrinks), and defined-risk verticals (same underlying + expiry + kind) carry
  `max_loss_of_structure` = strike-diff x mult x qty. Multi-leg `leg_group` is ACTIVATED on
  v3 order intents (plus optional `net_limit`): `multi_leg = "legs_sequential_same_bar"`
  (default; per-leg fills/fees, group id stamped on every `FillRecord`) or
  `"all_or_none_net_debit"` (whole-group pre-check at submission: every leg marked and net
  debit within the smallest declared `net_limit`, else ALL legs rejected with one record per
  leg) — never a synthetic combined instrument. Reports gain a skip-if-absent `options`
  section (margin model + params, exercise/assignment/worthless counts and records,
  multi-leg policy, leg groups seen); SDK `order_intent` helpers accept
  `leg_group`/`net_limit` and both conformance probes carry a multi-leg case.

- Executable listed options: exercise, assignment, worthless expiry, and cash/physical
  settlement. Expiry settlement keys off the exact `expiry_ts` instant (first event at or
  after it) instead of a date compare, and orders on expired option rows are rejected at
  placement ("instrument expired ...", one compare per placement). At expiry, longs
  auto-exercise iff intrinsic >= the explicit `auto_exercise_threshold`, else expire
  worthless (`option_expired_worthless` blotter row, zero cash, ledger event — no
  zero-amount cash-flow noise); shorts are assigned by the mirrored decision. Cash
  settlement pays `intrinsic x qty x multiplier` through the cash-flow ledger (named
  `european_cash_intrinsic` / `american_cash_intrinsic` per style) with per-leg
  `option_exercise_cash` / `option_assignment_cash` blotter rows; physical settlement moves
  `deliverable_qty x contracts` of the underlying at the strike by synthesizing underlying
  fills through the normal fill path (`option_exercise_physical` /
  `option_assignment_physical`), preserving cash-regime invariants, with the named
  `exercise_shortfall = "cash_settle_intrinsic"` fallback (config, default) when the
  delivery leg cannot be funded or sourced — never a silent failure. American contracts are
  fully executable: the v3 `exercise` intent is ACTIVATED (long American early exercise;
  invalid requests are hard errors) and early assignment of shorts happens only via the
  explicit `[[options.assignments]]` TOML schedule (no behavioral model; missing schedule =
  never early-assigned). New `[options]` TOML table (`exercise_shortfall`, assignments);
  every settlement decision is recorded in a new `GlobalState::options` ledger. SDKs gain
  `exercise_intent` helpers (Python + C++), conformance probes exercise an American option,
  and `trading/protocol.md` documents the activation (additive, no version bump).

- Complete fail-closed option contract metadata: `OptionContractMeta` now carries explicit
  `settlement` (`cash`/`physical`, no default), `deliverable_qty` (required iff physical),
  `premium_currency` (validated equal to the option row's quote asset),
  `auto_exercise_threshold` (explicit positive intrinsic-per-unit), a full `expiry_ts`
  instant, and `effective_ts`/`provenance` point-in-time columns (`toml` for TOML-configured
  contracts; Unix-epoch `effective_ts` = statically configured). All fields mirror onto
  `InstrumentMeta` `option_*` columns and the flat TOML surface (`option_settlement`,
  `option_deliverable_qty`, `option_premium_currency`, `option_auto_exercise_threshold`,
  `option_exercise_style`, `expiry_ts = "RFC3339"` or legacy date-only `expiry` plus the new
  `expiry_time_utc = "HH:MM:SS"` — a date alone is now a config error for options with an
  actionable message). `validate_instruments` fails closed per field; both `european` and
  `american` are accepted at the metadata level while American EXECUTION stays gated behind
  a clear error until the exercise/assignment paths ship. Config-level option economics move
  into a nested `BacktestConfig::option` / `ExtraInstrument::option` (`OptionEconomics`)
  block; the Databento definitions path still rejects options (exercise style absent from
  definitions). No behavioral change for non-option runs (golden report byte-identical).

- Real equity short selling behind an off-by-default policy (`[short_selling]` TOML table,
  `--short-selling` CLI flag): shorts stay cash-regime (negative `balances[base]` is the
  borrowed-share liability) with a `ShortLedger` side-vector on `GlobalState` tracking
  `borrowed_qty`, restricted short-sale proceeds, and accrued borrow cost. Named economics
  throughout: `reg_t_simple` margin model (simplified, not regulation-exact; initial 0.50 /
  maintenance 0.30 by default) gates both order intents (`ShortMarginCheck`, replacing
  `RejectShort` only when enabled, and including working sell-order exposure) and fills
  (borrow availability + free-collateral check in settlement; restricted proceeds reduce
  buying power). Missing economics fail closed: no borrow entry and no explicit
  `general_collateral_rate_bps` fallback rejects the short. Lifecycle: daily borrow accrual
  (`act360_daily_close`, `CashFlowKind::BorrowFee`), maintenance-breach forced covers
  through the fill path (`short_liquidation`, ordered largest-shortfall-first), and lender
  recalls executed as `OrderIntentSource::ForcedBuyIn` market buys (exempt from
  pause/daily-loss gates like `Flatten`). Shorts pay dividends via the existing signed
  corporate-action path. Reports gain a skip-if-absent `short_selling` section (model,
  rates, borrow events, total borrow cost, dividends paid short, forced buy-ins,
  liquidation count) and parameter echoes; protocol v3 activates the reserved
  `borrowed_qty` / `restricted_proceeds` / `free_collateral` / `margin_required` snapshot
  fields while the policy is on (additive, no version bump; Python SDK `Ctx` extended and
  conformance probes updated). Disabled runs are byte-identical to the previous engine.

### Removed

- `instrument::pricing::should_exercise_european` (exercise decisions now compare intrinsic
  against the explicit per-contract `auto_exercise_threshold`) and the
  `OPTION_EXPIRY_SIMULATION_MODEL` (`option_expiry_cash`) blotter label, replaced by the
  per-leg `option_exercise_cash` / `option_assignment_cash` models.
- Dead public API with no callers: `risk::TradingDisabledCheck` (the
  `TradingState::Disabled` gate lives in engine dispatch), `strategy::CompositeStrategy`,
  `metrics::summarize_with_fills` (use `summarize_with_fills_and_rf`),
  `OrderStore::{pollable_ids, orders_for_instrument}` (candidate pruning is internal;
  working-order queries remain via `working_orders`/`instrument_order_count`),
  `MboBook::queue_model` (use `book::VOID_POSITION_SIMULATION_MODEL`), and
  `instrument::pricing::position_notional` (internal to margin helpers).
- `BookSide::taken_by(Side)` is the single owner of the aggressor-to-book-side mapping.

## 4.0.0

### Features / correctness

- Python/C++ strategy-protocol conformance suite: Rust-authored wire fixtures plus SDK probes
  under `trading/_sdk/conformance/`, locked by `sdk_protocol_conformance` (C++ gated on cmake).

### Breaking cleanup

- Consolidated execution on `PaperExecution` and risk checks on `RiskEngine`.
- Removed the disconnected Barter-style configuration/index API, generic batch replay wrappers,
  and the non-replayable `pallas-merge` binary.
- Replaced the vendored C++ JSON header with a protocol-specific standard-library SDK.
- Removed Yahoo and futures-specific CSV compatibility; canonical OHLCV/pbar is the local replay
  contract, while futures economics remain instrument-metadata driven.
- Removed the unused `TradingSummary` facade; reports and metric summaries are the maintained
  output APIs.
- Removed uncalled result-persistence wrappers and the duplicate serial replay forwarder; callers
  use `BacktestReport::write_json` and `replay_events_sync` directly.

### Performance

- Borrowed replay events: `ReplayEvent<'a>` + `Strategy::on_replay_event` remove the per-bar
  `Event::Market(Bar)` allocation and `InstrumentId` clone from the hottest tick-replay loop.
- Instrument-scoped passive fills: `OrderStore` keeps per-instrument **price-indexed** books
  (`BTreeMap` by limit/stop price per side) and `pollable_ids` so the paper gateway visits only
  orders whose cross/trigger could be satisfied by the current L1 or bar high/low
  (`O(log m + k)`), not every resting order on the instrument.
- Streaming run metrics: with `record_equity_curve = false` the summary is computed from O(1)
  `RollingMetrics` (Welford + drawdown) instead of materializing a `Vec<EquityPoint>`.
- `BarSeries::infer_periods_per_year` derives annualization from median bar spacing without
  allocating a full `Vec<OffsetDateTime>` at startup.
- `FxHashMap` (rustc-hash) for the trusted internal registry `by_id` and `strategy_positions` maps;
  `SmallVec<[AccountEvent; 4]>` for the sync paper-gateway fill buffers, converting to `Vec` only
  when building owned report data.
- Added `instrument::ticks` (`PriceTicks`/`QtyLots` i64 newtypes) for exact, allocation-free
  tick/lot arithmetic with Decimal round-trip and notional-equivalence tests; paper `notional()`
  uses the integer path when price and quantity are on-grid.

### Features / correctness

- Removed bar lookahead: orders emitted from a completed OHLCV bar wait for the next market update;
  next-open execution now honors `half_spread_bps`, and unexecuted final-bar orders remain visible.
- Trade ledgers track average-cost positions per instrument and allocate opening and closing fees;
  reports now include effective parameters, data metadata, total fees, turnover, structured
  rejections, pending/client/OCO order details, final positions, and RFC3339 timestamps.
- Derivative fill records carry the configured contract multiplier, and realized trade-ledger PnL
  applies it exactly once.
- Sharpe/Sortino annualization uses asset-class trading hours for intraday bars and trading-day
  counts for daily equity and FX bars.
- External protocol v2 sends full multi-instrument metadata and arbitrary strategy parameters,
  reports fills/rejections/working orders, and supports cancel-by-id, OCO groups, and a final
  flatten callback while retaining a single-instrument initialization helper.
- Built-in buy-and-hold resolves quantity from explicit config or instrument lot semantics instead
  of assuming fractional shares.
- Per-strategy realized PnL section in the backtest report (`StrategyPnlRow`), attributed via the
  new `FillRecord.strategy_id`.
- NYSE-style equity holiday calendar wired into `SessionFilter::EquityRth` (fixed + floating
  holidays with weekend-observance rules and Good Friday via Computus).
- Maintenance margin + liquidation: leveraged futures/perps are force-closed at mid when
  mark-to-market equity falls below `maintenance_margin_required`; perpetual funding now settles on
  the standard 00:00/08:00/16:00 UTC schedule instead of every bar.
- `% equity` position sizer helper across the Rust (`strategy::sizing`), Python, and C++ SDKs.

### Infra / cleanup

- Consolidated five duplicated event-timestamp helpers into `Event::timestamp()`,
  `Event::timestamp_or_now()`, and `Event::timestamp_unix_nanos()`. Replay paths now use the
  `Option`-returning form so account/control events no longer trigger accidental wall-clock
  (`now_utc`) reads in the hot loop.
- Cleared the last compiler deprecation (`time::format_description::parse` -> `parse_borrowed`) and
  made `cargo clippy --all-targets -- -D warnings` pass.
- CI: removed stale non-workspace jobs and the non-existent `data-fetch` feature check; current CI
  covers fmt, clippy, `athenas-pallas` tests, tools build, Python/C++ strategy golden tests,
  examples, workspace tests, dependency caching via `Swatinem/rust-cache`, and a benchmark
  regression gate comparing `noop_100k_amortized` against a committed ceiling
  (`docs/bench_baseline.json`).
- Refreshed `docs/benchmarks.txt` and the README/PERFORMANCE per-bar claim to be host-qualified.

## 3.1.0

- Derivatives coverage: option/perpetual/bond metadata in the registry and `IndexedInstruments`;
  futures fee notional uses `contract_multiplier`; initial margin via `margin_required`; perp
  funding and bond-coupon lifecycle hooks; European option exercise at expiry.
- Multi-instrument backtests through `[[instruments]]` config plus a streaming k-way source merge;
  canonical OHLCV and FX L1 sources; `pallas-resample` and `pallas-sweep` CLIs.
- Reporting: risk-free-adjusted Sharpe/Sortino, trade ledger (win rate, profit factor,
  position-closing fills), and automatic periods-per-year inference from bar spacing.

## 3.0.0

- Single-crate backtest path: `pallas-backtest` CLI, sync `dispatch_event_sync`, `BarSeries`,
  `ExternalStrategy` (Python/C++ newline-JSON IPC).
- Inlined `pallas-instrument` into `athenas-pallas`; removed `pallas-data`, `pallas-execution`, and
  `pallas-macro` from the workspace.
- Test fixtures under `athenas-pallas/tests/fixtures/`; `data/` is a gitignored local data
  workspace.
- Python SMA proof strategy in `trading/` with a golden integration test.
- Removed the Tauri desktop app; workflows are CLI/Rust-only.

## 2.0.0

- Split workspace into `pallas-instrument`, `pallas-integration`, `pallas-data`,
  `pallas-execution`, `pallas-macro`, and `athenas-pallas` (core engine).
- Barter-style `SystemConfig`, `IndexedInstruments`, `SystemBuilder`, audit replica,
  `EngineFeedMode::Iterator`, and `InstrumentFilter::None`.
- Multi-venue public data connectors and `StreamBuilder` /
  `init_indexed_multi_exchange_market_stream`.
- `MockExchange` / `ExecutionClient` in `pallas-execution`.
