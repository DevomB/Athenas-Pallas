"""Protocol probe: exercise the Python SDK against engine-authored wire messages."""

from __future__ import annotations

import sys
from pathlib import Path

SDK = Path(__file__).resolve().parents[1] / "python"
sys.path.insert(0, str(SDK))

from pallas_strategy import Ctx, bar_from_event, run  # noqa: E402


def on_init(msg: dict) -> None:
    if msg.get("msg") != "init":
        raise RuntimeError(f"expected init, got {msg.get('msg')}")
    if msg.get("protocol_version") != 2:
        raise RuntimeError(f"expected protocol_version 2, got {msg.get('protocol_version')}")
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
    bar = bar_from_event(event)
    if bar is None:
        raise RuntimeError("expected Market.Bar event")
    instrument = ctx.instrument or {
        "exchange": ctx.instruments[0]["exchange"],
        "symbol": ctx.instruments[0]["symbol"],
    }
    return {
        "intents": [
            {
                "instrument": {
                    "exchange": instrument["exchange"],
                    "symbol": instrument["symbol"],
                },
                "side": "Buy",
                "order_type": "StopLimit",
                "qty": "0.01",
                "price": "40100",
                "stop_price": "40000",
                "strategy_id": "conformance",
                "client_order_id": "probe-1",
                "oco_group": "bracket-1",
            }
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
