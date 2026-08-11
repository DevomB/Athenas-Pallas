# Local market data (gitignored)

This folder is your workspace for local market-history files. Nothing here is committed to the repo.

## Add bars

Export or copy a CSV into this directory, then point `pallas-backtest --data` or `[backtest].data` in your TOML at that file.

Databento caches contain the raw OHLCV values returned by its market-data schema, converted only
from fixed-point integers to decimal text. `raw_symbol` selects input symbology and does not
imply adjusted prices. Split-adjusted or total-return-adjusted series are materialized
separately with `--adjustment`; the raw cache is never overwritten (see the README's Market
Data section).

## Resample offline

Aggregate a finer CSV to a coarser interval (tools crate):

```bash
cargo run --release -p athenas-pallas-tools --bin pallas-resample -- \
  --input data/BTCUSDT_1m.csv --to 30m -o data/BTCUSDT_30m.csv
```

## CSV schemas by asset class

### Crypto / generic OHLCV (`DataFormat::Ohlcv`)

Used by most crypto and generic OHLCV backtests.

| Column  | Type    | Description                          |
|---------|---------|--------------------------------------|
| `ts`    | string  | RFC3339 or `YYYY-MM-DD HH:MM:SS`     |
| `open`  | decimal | Bar open                             |
| `high`  | decimal | Bar high                             |
| `low`   | decimal | Bar low                              |
| `close` | decimal | Bar close                            |
| `volume`| decimal | Base or quote volume (venue-specific)|

Example:

```csv
ts,open,high,low,close,volume
2024-01-01T00:00:00Z,40000,40100,39900,40050,12.5
```

Set `asset_class = "crypto"`. For Sharpe annualization, set `bar_interval = "1h"` or enable `auto_periods_per_year = true` in TOML. Set explicit `base_asset` / `quote_asset` when the symbol does not encode them (e.g. `BTC` / `USDT`).

### Equities (`DataFormat::Ohlcv`)

Use the canonical OHLCV columns above.

Set `asset_class = "equity"`. Optional `session_filter = "equity_rth"` filters to US regular hours if you import intraday bars.

Equity short selling is off by default and configured per run, not per CSV: the `[short_selling]`
table (margin model `reg_t_simple`, per-symbol `[[short_selling.borrow]]` rates/availability/recalls)
is documented in [`examples/backtest.toml`](../examples/backtest.toml). Missing borrow economics
fail closed.

### Forex (`DataFormat::Fx`)

L1 quote snapshots (not OHLCV). Used for spread-aware FX replay.

| Column      | Type    | Description        |
|-------------|---------|--------------------|
| `timestamp` | string  | RFC3339            |
| `bid`       | decimal | Bid                |
| `ask`       | decimal | Ask                |

Set `asset_class = "forex"`. Optional `session_filter = "forex_245"` for Sunday–Friday FX hours.

Opt-in FX financing (`[fx.financing]`: paired long/short ANNUAL-bps rate CSVs, act/360 per
elapsed UTC day) is documented in [`examples/backtest.toml`](../examples/backtest.toml).

**Free FX data (manual export):** Dukascopy Historical Data Export, TrueFX (historical tick/quote CSV), or broker exports.

### Bonds (`AssetClass::Bond`)

Bond economics use config metadata; CSV can match OHLCV layout for price history.

| Config field | Example | Role |
|--------------|---------|------|
| `asset_class` | `"bond"` | Enables coupon schedule in replay |
| `coupon_rate` | `0.05` | Set via bond meta defaults in TOML (5% annual) |
| `face_value` | `1000` | Par value per unit |
| `expiry` / maturity | `2030-06-01` | Maturity for option-style expiry hooks |

Coupons are applied on scheduled dates during replay (`backtest/lifecycle.rs`). **Yield/duration reporting is not yet implemented.**

### Futures (`AssetClass::Future`)

Same columns as OHLCV. Contract economics come from config, not the CSV.

Required TOML instrument fields:

- `contract_multiplier` (e.g. `50` for ES)
- `tick_size` (e.g. `0.25`)
- `margin_initial_rate` when margin enforcement is required (e.g. `0.10`)
- optional `lot_size`, `expiry`

Per-instrument derivative economics (flat fields beside the above; all shown with syntax in
[`examples/backtest.toml`](../examples/backtest.toml)):

- `funding_source = "csv:<path>"` — historical perp funding (`ts,rate` rows, rate per 8h
  interval, consumed last-at-or-before each 00/08/16 UTC boundary). Perps without it use the
  constant default in permissive mode; `economics = "strict"` refuses the default.
- `margin_maintenance_rate` (flat) OR `margin_tiers` (`{ notional_ceiling, maintenance_rate }`
  rows, ascending ceilings) — maintenance margin; omitting both derives half the initial rate
  (named in the report, refused in strict mode).
- `liquidation_fee_bps` — penalty cash flow charged once per forced liquidation.
- Dated futures expiry settlement: a resolved expiry instant (`expiry_ts`, or `expiry` +
  `expiry_time_utc`) cash-settles the position at the first event at-or-after expiry and
  rejects later orders; `settlement = "cash"` is the only supported mode (`physical` is a
  named unsupported error). Strict mode requires the explicit instant and settlement name.
- Run-level `[futures] variation_margin = "daily_mark_settlement"` — opt-in daily variation
  margin: realizes the mark move to cash at each UTC-day rollover and resets average entry.

Set `asset_class = "future"`, `data_format = "ohlcv"`.

Futures and perpetual positions are signed: `Sell` can open a short and `Buy` covers it. The
engine tracks average entry, realizes PnL only on the closing quantity, and marks open exposure
from unrealized PnL times the contract multiplier. Margin is a constraint rather than a cash debit;
closing a position does not charge margin a second time. If `margin_initial_rate` is omitted, the
legacy no-margin-check behavior is retained, so vendor definitions should supply the rate before a
run is treated as leverage-realistic.

### Listed options (`AssetClass::Option`)

Option replay requires price history for the option and its linked underlying (registered under
`[[instruments]]`). Contract economics are complete and fail closed — nothing is inferred from a
symbol, and a missing field rejects the run before replay. Per option row:

| TOML field | Value | Role |
|------------|-------|------|
| `option_kind` | `"call"` / `"put"` | Contract right |
| `option_strike` | positive decimal | Strike |
| `option_underlying` | `"exchange:symbol"` | Linked underlying (must be registered, not self) |
| `option_exercise_style` | `"european"` / `"american"` | American enables early exercise/assignment |
| `option_settlement` | `"cash"` / `"physical"` | No default |
| `option_deliverable_qty` | positive decimal | Required iff physical: underlying units per contract |
| `option_premium_currency` | e.g. `"USD"` | Must equal the option row's quote asset |
| `option_auto_exercise_threshold` | positive decimal | Intrinsic per unit below which expiry is worthless |
| `expiry_ts` | RFC3339 | Exact expiry instant (or `expiry` date + `expiry_time_utc`) |
| `contract_multiplier` | e.g. `100` | Premium/settlement multiplier |

At `expiry_ts`, longs auto-exercise iff intrinsic meets the threshold (shorts are assigned by the
mirrored decision), else the position expires worthless. Cash settlement pays intrinsic through
the cash-flow ledger; physical settlement moves `deliverable_qty x contracts` of the underlying
at the strike through the normal fill path, with the named `cash_settle_intrinsic` fallback when
the delivery leg cannot be funded or sourced. American longs can exercise early via the protocol
`exercise` intent; early assignment of American shorts happens only via the explicit
`[[options.assignments]]` schedule (no behavioral model — no schedule means no early assignment).
Short options, covered calls, cash-secured puts, verticals, and multi-leg `leg_group` policies
are configured under `[options]` (see [`examples/backtest.toml`](../examples/backtest.toml)).
Theoretical pricing/greeks/IV live in the reporting-only `[analytics]` module; OPRA/Databento
option acquisition remains unsupported.

## Backtest config hints

```toml
[instrument]
exchange = "test"
symbol = "EXAMPLE"
asset_class = "equity"
base_asset = "EXAMPLE"
quote_asset = "USD"

[backtest]
data = "data/EXAMPLE_1d.csv"
data_format = "ohlcv"
bar_interval = "1d"
auto_periods_per_year = true
session_filter = "none"   # or equity_rth, forex_245, cme_equity_index

[[balances]]
asset = "USD"
amount = "10000"
```
