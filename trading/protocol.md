# Strategy protocol

Newline-delimited JSON on stdin/stdout between `pallas-backtest` and a strategy process.

**Protocol version: 3.** The engine advertises `protocol_version` in `init` and the strategy
must echo it in `ready`; the engine refuses any other version (a `ready` without
`protocol_version` is a v2 SDK and is refused with an error naming both versions). Within v3
the schema evolves **additively**: new OPTIONAL message fields may appear without a version
bump, and strategies must ignore fields they do not understand. Removing or renaming a field,
or changing the meaning of an existing one, requires a new protocol version. Fields below
marked RESERVED are part of the v3 contract but only become active (emitted or accepted)
when the corresponding engine feature ships; their later activation is not a break.

SDK drift is caught by `cargo test -p athenas-pallas --test sdk_protocol_conformance`
(Python always; C++ with `-- --ignored` / cmake). Probes under `trading/_sdk/conformance/`
must parse engine-authored messages and emit `ready`/`intents` that deserialize into the
Rust protocol types. Committed wire lock: `athenas-pallas/tests/fixtures/protocol/wire_v3.json`
(the frozen v2 lock `wire_v2.json` remains for the refusal test).

## Engine -> strategy

**init**
```json
{
  "msg": "init",
  "protocol_version": 3,
  "instruments": [{
    "exchange": "binance",
    "symbol": "BTCUSDT",
    "base": "BTC",
    "quote": "USDT",
    "asset_class": "crypto",
    "lot_size": "0.001",
    "tick_size": "0.01",
    "contract_multiplier": null,
    "expiry": null,
    "margin_initial_rate": null,
    "option_kind": null,
    "option_exercise_style": null,
    "option_strike": null,
    "option_underlying": null
  }],
  "balances": {"USDT": "10000"},
  "config": {"fee_bps": "10"},
  "parameters": {"fast_window": 5, "slow_window": 20}
}
```

`instruments` contains the primary instrument and every configured extra instrument. `parameters`
is the arbitrary JSON-compatible `[strategy_parameters]` TOML table (or repeated CLI
`--param KEY=JSON` values).
Listed options include explicit `option_kind` (`call` or `put`), `option_strike`, and a registered
`option_underlying`; the engine rejects an option handshake when any required economic field is
missing.

**event** (one per market event)
```json
{
  "msg": "event",
  "seq": 1,
  "event": {
    "Market": {
      "Bar": {
        "instrument": {"exchange": "binance", "symbol": "BTCUSDT"},
        "ts": "2025-01-02T14:30:00Z",
        "open": "40000",
        "high": "40100",
        "low": "39900",
        "close": "40050",
        "volume": "125"
      }
    }
  },
  "ctx": {
    "position_qty": "0",
    "mid": "40000",
    "equity": "10000",
    "balances": {"USDT": "10000"},
    "instruments": [{"instrument": {"exchange":"binance","symbol":"BTCUSDT"}, "position_qty":"0", "mid":"40000"}],
    "pending_orders": [{
      "id": "00000000-0000-0000-0000-000000000001",
      "instrument": {"exchange": "binance", "symbol": "BTCUSDT"},
      "side": "Buy",
      "order_type": "Limit",
      "price": "39500",
      "stop_price": null,
      "remaining_qty": "0.5",
      "original_qty": "1",
      "status": "partially_filled",
      "client_order_id": "resting-1",
      "oco_group": null,
      "strategy_id": null,
      "time_in_force": "gtc",
      "reduce_only": false,
      "placed_at": "2025-01-02T14:00:00Z"
    }],
    "fills": [],
    "rejections": []
  }
}
```

`fills` and `rejections` contain updates since the preceding callback. `pending_orders` is the
current working-order snapshot. Each entry carries the engine order `id`, `client_order_id`,
`oco_group`, and (v3) `remaining_qty`, `original_qty`, `status` (`Open` or `partially_filled`
while working; terminal updates use `Filled`/`Canceled`/`Rejected`), `time_in_force`,
`reduce_only`, `placed_at`, and — only after a cancel/replace — `replaces` with the
predecessor's order id.

ACTIVE when the engine's option analytics policy is enabled (`[analytics]` / `--analytics`)
AND its sourced rate/div_yield/vol inputs resolve at the event instant (omitted otherwise;
the activation is additive, not a version break): `analytics_greeks` — an array of
per-option rows `{instrument, model, value, delta, gamma, vega, theta, rho, vol_source,
rate_source}`. `model` is the named pricing model (`black_scholes_merton`, `black_76`, or
`crr_binomial_{steps}`); the numeric fields are JSON numbers (f64; theta per YEAR, rho per
unit rate); `vol_source`/`rate_source` are the provenance labels of the sourced inputs.
These are theoretical reporting/strategy inputs only — engine fills, margin, and settlement
always come from market prices, never from these values.

ACTIVE when the engine's equity short-selling policy is enabled (`[short_selling]` /
`--short-selling`; omitted otherwise): `borrowed_qty` (borrowed shares on the primary
instrument), `restricted_proceeds` (short-sale proceeds held as collateral, account-wide),
`free_collateral` (`quote_free - restricted_proceeds - margin_required` in the primary quote),
and `margin_required` (`reg_t_simple` initial margin reserved by open borrows). All four are
decimal strings and always appear together.

Every market/timer event timestamp is an RFC 3339 string normalized to UTC (`Z`). Exchange session
logic must use that instant with an explicit venue calendar; the engine never treats a naive local
timestamp as New York time.

**finish** (only when `ready.capabilities` contains `finish`)
```json
{"msg":"finish","seq":91,"ctx":{...}}
```

The strategy must answer with an `intents` response. Returning `"flatten": true` cancels all
working orders and market-closes every final position before the report is built.

**shutdown**
```json
{"msg":"shutdown"}
```

## Strategy -> engine

**ready** (once after init)
```json
{"msg":"ready","protocol_version":3,"capabilities":["finish"]}
```

`protocol_version` is mandatory from v3 on; the engine refuses a mismatch (or its absence) with
`strategy speaks protocol N; engine requires 3 — update trading/_sdk`. Omit the `finish`
capability when the strategy does not need a final callback.

**intents** (response to each event; `seq` must match)
```json
{
  "msg": "intents",
  "seq": 1,
  "intents": [
    {
      "instrument": {"exchange": "binance", "symbol": "BTCUSDT"},
      "side": "Buy",
      "order_type": "StopMarket",
      "qty": "0.01",
      "stop_price": "39000",
      "strategy_id": "sleeve_a",
      "client_order_id": "order-1",
      "oco_group": "bracket-42",
      "time_in_force": "gtc",
      "reduce_only": false
    },
    {"kind": "cancel", "client_order_id": "old-order"},
    {"kind": "replace", "target_client_order_id": "order-1", "price": "39500", "qty": "0.02"}
  ],
  "cancel_order_ids": [],
  "cancel_client_order_ids": ["old-order"],
  "cancel_all": false,
  "flatten": false,
  "diagnostics": {
    "warmup_bars_remaining": 42,
    "session_invalid_days": 1,
    "gate_open_rate": 0.18
  }
}
```

Each `intents` entry is one of four kinds, discriminated by the optional `kind` field:

- **order** (default when `kind` is absent, or `"kind": "order"`) — an order placement.
  Decimal fields are strings. `side` is `Buy` or `Sell`. `order_type` is `Market`, `Limit`,
  `StopMarket`, or `StopLimit`. Limit/stop-limit orders may include `price`; stop orders include
  `stop_price`. v3 optional fields, defaulted so simple strategies stay simple:
  - `time_in_force`: `"gtc"` (default), `"day"`, `"ioc"`, or `"fok"`.
  - `reduce_only`: boolean, default `false`; the fill may only shrink the absolute position.
  - `leg_group` (string, ACTIVE; formerly reserved — additive activation, no version bump):
    multi-leg structure id shared by sibling legs. There is never a synthetic combined
    instrument: each leg fills and accounts per-leg, and the group id is stamped onto every
    resulting fill for attribution. The engine's `[options] multi_leg` policy governs
    execution: `legs_sequential_same_bar` (default) fills each leg independently at its own
    market; `all_or_none_net_debit` pre-checks the whole group at submission (every leg must
    carry a current mark and the group's net debit at those marks must fit within the
    smallest `net_limit` any leg declares) and rejects ALL legs with one rejection record
    per leg on failure.
  - `net_limit` (decimal string): optional net-debit cap for the leg group under
    `all_or_none_net_debit`; requires `leg_group` (a `net_limit` without one is rejected).
- **cancel** — `{"kind": "cancel", "order_id": ...}` or
  `{"kind": "cancel", "client_order_id": ...}` (exactly one). Targets one working order by
  engine UUID or strategy-owned id; equivalent to the top-level `cancel_order_ids` /
  `cancel_client_order_ids` fields, which remain supported.
- **replace** — `{"kind": "replace", "target_order_id": ... | "target_client_order_id": ...,
  "qty"?, "price"?, "stop_price"?}` (exactly one target). Atomically cancels the target and
  places a successor that inherits every unoverridden field (side, order type, client id, OCO
  group, time-in-force, reduce-only, strategy id; `qty` defaults to the target's remaining
  quantity). The successor's order updates carry `replaces` lineage back to the canceled order.
  An unknown or ambiguous target is a protocol error.
- **exercise** — `{"kind": "exercise", "instrument": ..., "qty": ...}` (ACTIVE; formerly
  reserved — its activation is additive within v3, no version bump): exercise `qty`
  contracts of a **long American** option position immediately. The engine validates the
  request when applying it and fails the run with a clear error on a European contract, an
  expired contract (state time at or past `expiry_ts`), a long position smaller than
  `qty`, or an unpriceable underlying. Settlement follows the contract's declared terms:
  cash pays intrinsic (`american_cash_intrinsic` cash-flow model), physical moves the
  deliverable underlying at the strike (`option_exercise_physical` fills), with the named
  `cash_settle_intrinsic` fallback when the delivery leg cannot be funded or sourced.
  Early **assignment** of short American options happens only via the engine-side
  `[[options.assignments]]` TOML schedule — there is no behavioral assignment model, and
  shorts without a schedule are never assigned before expiry (at-expiry assignment is
  automatic and mirrors the holder's threshold decision).

Orders sharing a non-null `oco_group` are one-cancels-other siblings: the first fill cancels the
remaining working siblings.

`diagnostics` is an optional JSON object. The engine retains the latest value for each key and
writes the result to `strategy_diagnostics` in the final report. Use it for warmup progress,
session-invalid counts, gate-open rates, and numerical-abort flags; it is observability only and
does not alter order handling. The engine also reports `first_fill_event` and `first_fill_ts`, so a
long warmup can be distinguished from a strategy that warmed up but never produced a fill.

For OHLCV replay, a strategy sees a completed bar before submitting its response. Those orders are
therefore held until the next market update for their instrument; market orders execute from the
next bar open using the configured synthetic half-spread and slippage. Orders left without a future
market update are serialized as `pending_orders` in the final report rather than filled against the
submission bar.
