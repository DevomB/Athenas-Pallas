//! External strategy IPC failure modes.

mod common;

use athenas_pallas::backtest::{
    run_external_backtest, BacktestConfig, BacktestRunner, DataFormat, ExtraInstrument,
};
use athenas_pallas::instrument::Asset;
use athenas_pallas::instrument::{AssetClass, InstrumentMeta};
use athenas_pallas::strategy::ExternalStrategy;
use common::write_temp_script;
use rust_decimal::Decimal;
use std::collections::HashMap;

fn cfg() -> BacktestConfig {
    let instrument = common::crypto_fixture_instrument();
    let mut balances = HashMap::new();
    balances.insert(Asset("USDT".into()), Decimal::new(10_000, 0));
    BacktestConfig {
        data_path: common::fixture("BTCUSDT_1d.csv"),
        data_format: DataFormat::Ohlcv,
        instrument,
        asset_class: AssetClass::Crypto,
        base_asset: Some("BTC".into()),
        quote_asset: Some("USDT".into()),
        balances,
        fee_bps: Decimal::from(10u64),
        slippage_bps: Decimal::from(5u64),
        periods_per_year: 252.0,
        python_exe: "python".into(),
        ..BacktestConfig::default()
    }
}

#[test]
fn python_stub_returns_intent_on_first_bar() {
    let script = write_temp_script(
        "pallas_stub_strategy.py",
        r#"
import json, sys
msg = json.loads(sys.stdin.readline())
assert msg["msg"] == "init"
sys.stdout.write(json.dumps({"msg": "ready", "protocol_version": 3}) + "\n")
sys.stdout.flush()
while True:
    line = sys.stdin.readline()
    if not line:
        break
    m = json.loads(line)
    if m.get("msg") == "shutdown":
        break
    if m.get("msg") != "event":
        continue
    intents = [{
        "instrument": {"exchange": "test", "symbol": "BTCUSDT"},
        "side": "Buy",
        "order_type": "Market",
        "qty": "0.01"
    }]
    sys.stdout.write(json.dumps({"msg": "intents", "seq": m["seq"], "intents": intents}) + "\n")
    sys.stdout.flush()
"#,
    );

    let c = cfg();
    let meta = InstrumentMeta::spot("BTC", "USDT");
    let mut ext = ExternalStrategy::spawn_python(&script, "python").expect("spawn");
    ext.handshake(c.instrument.clone(), &meta, &c.balances, c.fee_bps)
        .expect("handshake");
    let report = BacktestRunner::run_with_strategy(&c, &mut ext).expect("run");
    ext.take_error().expect("protocol");
    assert!(report.fill_count >= 1);
}

#[test]
fn child_exit_on_init_is_error() {
    let script = write_temp_script("pallas_crash.py", "import sys; sys.exit(1)");
    let mut ext = ExternalStrategy::spawn_python(&script, "python").expect("spawn");
    let c = cfg();
    let meta = InstrumentMeta::spot("BTC", "USDT");
    let handshake = ext.handshake(c.instrument.clone(), &meta, &c.balances, c.fee_bps);
    assert!(handshake.is_err());
}

#[test]
fn no_ready_within_timeout_is_error() {
    let script = write_temp_script(
        "pallas_slow.py",
        r#"
import time
time.sleep(30)
"#,
    );
    let mut ext = ExternalStrategy::spawn_python(&script, "python").expect("spawn");
    let c = cfg();
    let meta = InstrumentMeta::spot("BTC", "USDT");
    let handshake = ext.handshake(c.instrument.clone(), &meta, &c.balances, c.fee_bps);
    assert!(handshake.is_err());
    let msg = handshake.unwrap_err().to_string();
    assert!(msg.contains("timeout") || msg.contains("exited"));
}

/// Scenario: v3 handshake context checks, one tagged entry order with diagnostics, flatten on
/// the finish message.
const PROTOCOL_V3_SCRIPT: &str = r#"
import json, sys
init = json.loads(sys.stdin.readline())
assert init["protocol_version"] == 3
assert init["parameters"]["window"] == 20
assert {item["symbol"] for item in init["instruments"]} == {"BTCUSDT", "AAPL"}
sys.stdout.write(json.dumps({"msg": "ready", "protocol_version": 3, "capabilities": ["finish"]}) + "\n")
sys.stdout.flush()
placed = False
saw_fill = False
while True:
    message = json.loads(sys.stdin.readline())
    if message["msg"] == "shutdown":
        break
    if message["msg"] == "event":
        ctx = message["ctx"]
        assert "pending_orders" in ctx and len(ctx["instruments"]) == 2
        if ctx["fills"]:
            saw_fill = saw_fill or ctx["fills"][0].get("client_order_id") == "entry-1"
        intents = []
        if not placed:
            placed = True
            intents = [{
                "instrument": {"exchange": "test", "symbol": "BTCUSDT"},
                "side": "Buy",
                "order_type": "Market",
                "qty": "0.01",
                "client_order_id": "entry-1"
            }]
        sys.stdout.write(json.dumps({
            "msg": "intents",
            "seq": message["seq"],
            "intents": intents,
            "diagnostics": {
                "warmup_bars_remaining": 0,
                "session_invalid_days": 2,
                "gate_open_rate": 0.25
            }
        }) + "\n")
        sys.stdout.flush()
    elif message["msg"] == "finish":
        assert saw_fill
        sys.stdout.write(json.dumps({
            "msg": "intents", "seq": message["seq"], "intents": [], "flatten": True
        }) + "\n")
        sys.stdout.flush()
"#;

/// Registered-but-unreplayed equity leg so the handshake carries two instruments.
fn equity_extra_aapl() -> ExtraInstrument {
    ExtraInstrument {
        instrument: athenas_pallas::instrument::InstrumentId::new("nasdaq", "AAPL"),
        asset_class: AssetClass::Equity,
        lot_size: Some(Decimal::ONE),
        tick_size: Some(Decimal::new(1, 2)),
        contract_multiplier: None,
        expiry: None,
        margin_initial_rate: None,
        option_kind: None,
        option_strike: None,
        option_underlying: None,
        data_path: None,
        data_format: None,
    }
}

#[test]
fn versioned_protocol_reports_fills_and_flattens_on_finish() {
    let script = write_temp_script("pallas_protocol_v3.py", PROTOCOL_V3_SCRIPT);
    let mut config = cfg();
    config
        .strategy_parameters
        .insert("window".into(), 20.into());
    config.extra_instruments.push(equity_extra_aapl());

    let report = run_external_backtest(&config, &script).expect("versioned protocol run");

    assert_eq!(report.fill_count, 2);
    assert!(report.first_fill_event.is_some());
    assert!(report.first_fill_ts.is_some());
    assert_eq!(report.strategy_diagnostics["warmup_bars_remaining"], 0);
    assert_eq!(report.strategy_diagnostics["session_invalid_days"], 2);
    assert_eq!(report.strategy_diagnostics["gate_open_rate"], 0.25);
    assert_eq!(
        report
            .final_positions
            .iter()
            .find(|position| position.instrument == config.instrument)
            .unwrap()
            .qty,
        "0.00"
    );
}

#[test]
fn external_strategy_can_inspect_and_cancel_pending_by_client_id() {
    let script = write_temp_script(
        "pallas_cancel_pending.py",
        r#"
import json, sys
json.loads(sys.stdin.readline())
sys.stdout.write(json.dumps({"msg": "ready", "protocol_version": 3}) + "\n")
sys.stdout.flush()
placed = False
canceled = False
while True:
    message = json.loads(sys.stdin.readline())
    if message["msg"] == "shutdown":
        break
    if message["msg"] != "event":
        continue
    response = {"msg": "intents", "seq": message["seq"], "intents": []}
    pending = message["ctx"].get("pending_orders", [])
    if pending and not canceled:
        assert pending[0]["client_order_id"] == "resting-1"
        response["cancel_client_order_ids"] = ["resting-1"]
        canceled = True
    elif not placed:
        response["intents"] = [{
            "instrument": {"exchange": "test", "symbol": "BTCUSDT"},
            "side": "Buy",
            "order_type": "Limit",
            "qty": "0.01",
            "price": "1",
            "client_order_id": "resting-1"
        }]
        placed = True
    sys.stdout.write(json.dumps(response) + "\n")
    sys.stdout.flush()
"#,
    );

    let config = cfg();
    let meta = InstrumentMeta::spot("BTC", "USDT");
    let mut strategy = ExternalStrategy::spawn_python(&script, "python").expect("spawn");
    strategy
        .handshake(
            config.instrument.clone(),
            &meta,
            &config.balances,
            config.fee_bps,
        )
        .expect("handshake");

    let report = BacktestRunner::run_with_strategy(&config, &mut strategy).expect("run");
    strategy.take_error().expect("protocol");

    assert_eq!(report.fill_count, 0);
    assert!(report.pending_orders.is_empty());
}

#[test]
fn v2_ready_without_version_is_refused() {
    let script = write_temp_script(
        "pallas_v2_client.py",
        r#"
import json, sys
json.loads(sys.stdin.readline())
sys.stdout.write(json.dumps({"msg": "ready", "capabilities": ["finish"]}) + "\n")
sys.stdout.flush()
"#,
    );
    let mut ext = ExternalStrategy::spawn_python(&script, "python").expect("spawn");
    let c = cfg();
    let meta = InstrumentMeta::spot("BTC", "USDT");
    let error = ext
        .handshake(c.instrument.clone(), &meta, &c.balances, c.fee_bps)
        .unwrap_err()
        .to_string();
    assert!(error.contains("strategy speaks protocol 2"), "{error}");
    assert!(error.contains("engine requires 3"), "{error}");
    assert!(error.contains("update trading/_sdk"), "{error}");
}

/// v3 `kind: replace` and `kind: cancel` intents drive the engine's cancel/replace paths:
/// the replaced order keeps its client id at the new price, and the follow-up cancel by
/// client id removes the successor.
#[test]
fn replace_and_cancel_intent_kinds_flow_through_engine() {
    let script = write_temp_script(
        "pallas_replace_kind.py",
        r#"
import json, sys
json.loads(sys.stdin.readline())
sys.stdout.write(json.dumps({"msg": "ready", "protocol_version": 3}) + "\n")
sys.stdout.flush()
phase = "place"
while True:
    message = json.loads(sys.stdin.readline())
    if message["msg"] == "shutdown":
        break
    if message["msg"] != "event":
        continue
    pending = message["ctx"].get("pending_orders", [])
    intents = []
    if phase == "place":
        intents = [{
            "instrument": {"exchange": "test", "symbol": "BTCUSDT"},
            "side": "Buy",
            "order_type": "Limit",
            "qty": "0.02",
            "price": "1",
            "client_order_id": "resting-1"
        }]
        phase = "await_pending"
    elif phase == "await_pending" and pending:
        assert pending[0]["price"] == "1"
        intents = [{
            "kind": "replace",
            "target_client_order_id": "resting-1",
            "price": "2",
            "qty": "0.01"
        }]
        phase = "await_replaced"
    elif phase == "await_replaced" and pending and pending[0]["price"] == "2":
        assert pending[0]["remaining_qty"] == "0.01"
        assert pending[0]["client_order_id"] == "resting-1"
        assert pending[0].get("replaces") is not None
        intents = [{"kind": "cancel", "client_order_id": "resting-1"}]
        phase = "await_cancel"
    sys.stdout.write(json.dumps({"msg": "intents", "seq": message["seq"], "intents": intents}) + "\n")
    sys.stdout.flush()
"#,
    );

    let config = cfg();
    let meta = InstrumentMeta::spot("BTC", "USDT");
    let mut strategy = ExternalStrategy::spawn_python(&script, "python").expect("spawn");
    strategy
        .handshake(
            config.instrument.clone(),
            &meta,
            &config.balances,
            config.fee_bps,
        )
        .expect("handshake");

    let report = BacktestRunner::run_with_strategy(&config, &mut strategy).expect("run");
    strategy.take_error().expect("protocol");

    assert_eq!(report.fill_count, 0);
    assert!(report.pending_orders.is_empty());
}
