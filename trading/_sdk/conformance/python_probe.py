"""Protocol probe: exercise the Python SDK against engine-authored wire messages."""

from __future__ import annotations

import sys
from pathlib import Path

SDK = Path(__file__).resolve().parents[1] / "python"
sys.path.insert(0, str(SDK))

from pallas_strategy import (  # noqa: E402
    Ctx,
    PROTOCOL_VERSION,
    bar_from_event,
    cancel_intent,
    exercise_intent,
    is_partially_filled,
    order_intent,
    replace_intent,
    run,
)


def on_init(msg: dict) -> None:
    if msg.get("msg") != "init":
        raise RuntimeError(f"expected init, got {msg.get('msg')}")
    if msg.get("protocol_version") != PROTOCOL_VERSION:
        raise RuntimeError(
            f"expected protocol_version {PROTOCOL_VERSION}, "
            f"got {msg.get('protocol_version')}"
        )
    instruments = msg.get("instruments") or []
    if not instruments:
        raise RuntimeError("init.instruments must be non-empty")
    if "parameters" not in msg:
        raise RuntimeError("init.parameters missing")


def on_event(ctx: Ctx, event: dict) -> dict:
    for field in (
        "position_qty",
        "equity",
        "balances",
        "instruments",
        "pending_orders",
        "fills",
        "rejections",
    ):
        if getattr(ctx, field, None) is None and field != "mid":
            raise RuntimeError(f"ctx.{field} missing")
    if not ctx.instruments:
        raise RuntimeError("ctx.instruments empty")
    if not ctx.pending_orders:
        raise RuntimeError("ctx.pending_orders empty in conformance snapshot")
    pending = ctx.pending_orders[0]
    for field in (
        "id",
        "remaining_qty",
        "original_qty",
        "status",
        "time_in_force",
        "reduce_only",
        "placed_at",
    ):
        if field not in pending:
            raise RuntimeError(f"pending order missing {field}")
    if not is_partially_filled(pending):
        raise RuntimeError(f"expected partially_filled status, got {pending['status']}")
    bar = bar_from_event(event)
    if bar is None:
        raise RuntimeError("expected Market.Bar event")
    if ctx.borrowed_qty is not None:
        # Activated v3 short-selling account fields must arrive together and parse as
        # decimal strings.
        for name in ("restricted_proceeds", "free_collateral", "margin_required"):
            if getattr(ctx, name) is None:
                raise RuntimeError(f"short ctx missing {name}")
        if float(ctx.borrowed_qty) <= 0.0:
            raise RuntimeError(f"expected positive borrowed_qty, got {ctx.borrowed_qty}")
        float(ctx.restricted_proceeds)
        float(ctx.free_collateral)
        float(ctx.margin_required)
    instrument = ctx.instrument or {
        "exchange": ctx.instruments[0]["exchange"],
        "symbol": ctx.instruments[0]["symbol"],
    }
    order = order_intent(
        {"exchange": instrument["exchange"], "symbol": instrument["symbol"]},
        "Buy",
        "StopLimit",
        "0.01",
        price="40100",
        stop_price="40000",
        time_in_force="day",
        reduce_only=True,
        strategy_id="conformance",
        client_order_id="probe-1",
        oco_group="bracket-1",
        leg_group="probe-legs",
    )
    return {
        "intents": [
            order,
            cancel_intent(client_order_id="stale-2"),
            replace_intent(
                target_client_order_id=pending["client_order_id"],
                qty="0.02",
                price="40200",
            ),
            # Activated v3 exercise intent: one contract of a long American option.
            exercise_intent({"exchange": "cboe", "symbol": "SPY_C500"}, "1"),
        ],
        "cancel_order_ids": [],
        "cancel_client_order_ids": ["stale-1"],
        "cancel_all": False,
        "flatten": False,
        "diagnostics": {"sdk": "python", "bar_close": bar.close},
    }


def on_finish(ctx: Ctx) -> dict:
    if ctx.position_qty is None:
        raise RuntimeError("finish ctx.position_qty missing")
    return {"intents": [], "flatten": True, "diagnostics": {"sdk": "python", "finish": True}}


if __name__ == "__main__":
    run(on_event, on_init=on_init, on_finish=on_finish)
