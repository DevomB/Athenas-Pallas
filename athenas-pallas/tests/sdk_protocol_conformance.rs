//! Python/C++ SDK strategy-protocol conformance against the Rust wire types.
//!
//! Engine-authored messages are serialized with serde; SDK probe processes must answer with
//! `ready`/`intents` JSON that deserializes into the same Rust protocol structs. Field renames or
//! enum-string drift fail here before a silent golden-metric coincidence can hide them.

use athenas_pallas::events::{Event, MarketEvent};
use athenas_pallas::events::{OrderType, Side};
use athenas_pallas::instrument::InstrumentId;
use athenas_pallas::strategy::protocol::{
    intents_to_orders, EventMsg, FinishMsg, InitMsg, InstrumentInfo, InstrumentSnapshot,
    IntentsMsg, ReadyMsg, ShutdownMsg, StrategySnapshot, PROTOCOL_VERSION,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use time::macros::datetime;

fn conformance_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("trading")
        .join("_sdk")
        .join("conformance")
}

fn python_exe() -> String {
    std::env::var("PYTHON").unwrap_or_else(|_| "python".into())
}

fn sample_init() -> InitMsg {
    InitMsg {
        msg: "init".into(),
        protocol_version: PROTOCOL_VERSION,
        instruments: vec![InstrumentInfo {
            exchange: "binance".into(),
            symbol: "BTCUSDT".into(),
            base: "BTC".into(),
            quote: "USDT".into(),
            asset_class: "crypto".into(),
            lot_size: Some("0.001".into()),
            tick_size: Some("0.01".into()),
            contract_multiplier: None,
            expiry: None,
            margin_initial_rate: None,
            option_kind: None,
            option_exercise_style: None,
            option_strike: None,
            option_underlying: None,
        }],
        balances: HashMap::from([("USDT".into(), "10000".into())]),
        config: HashMap::from([("fee_bps".into(), "10".into())]),
        parameters: HashMap::from([("window".into(), serde_json::json!(20))]),
    }
}

fn sample_snapshot() -> StrategySnapshot {
    let instrument = InstrumentId::new("binance", "BTCUSDT");
    StrategySnapshot {
        position_qty: "0".into(),
        mid: Some("40000".into()),
        equity: "10000".into(),
        balances: HashMap::from([("USDT".into(), "10000".into())]),
        instruments: vec![InstrumentSnapshot {
            instrument: instrument.clone(),
            position_qty: "0".into(),
            mid: Some("40000".into()),
        }],
        pending_orders: Vec::new(),
        fills: Vec::new(),
        rejections: Vec::new(),
    }
}

fn sample_event(seq: u64) -> EventMsg {
    EventMsg {
        msg: "event".into(),
        seq,
        event: Event::Market(MarketEvent::Bar {
            instrument: InstrumentId::new("binance", "BTCUSDT"),
            ts: datetime!(2025-01-02 14:30:00 UTC),
            open: Decimal::from(40_000),
            high: Decimal::from(40_100),
            low: Decimal::from(39_900),
            close: Decimal::from(40_050),
            volume: Decimal::from(125),
        }),
        ctx: sample_snapshot(),
    }
}

fn sample_finish(seq: u64) -> FinishMsg {
    FinishMsg {
        msg: "finish".into(),
        seq,
        ctx: sample_snapshot(),
    }
}

fn assert_probe_intents(intents: &IntentsMsg, seq: u64) {
    assert_eq!(intents.msg, "intents");
    assert_eq!(intents.seq, seq);
    assert_eq!(intents.intents.len(), 1);
    let intent = &intents.intents[0];
    assert_eq!(intent.instrument, InstrumentId::new("binance", "BTCUSDT"));
    assert_eq!(intent.side, Side::Buy);
    assert_eq!(intent.order_type, OrderType::StopLimit);
    assert_eq!(intent.qty, "0.01");
    assert_eq!(intent.price.as_deref(), Some("40100"));
    assert_eq!(intent.stop_price.as_deref(), Some("40000"));
    assert_eq!(intent.strategy_id.as_deref(), Some("conformance"));
    assert_eq!(intent.client_order_id.as_deref(), Some("probe-1"));
    assert_eq!(intent.oco_group.as_deref(), Some("bracket-1"));
    assert_eq!(intents.cancel_client_order_ids, vec!["stale-1".to_string()]);
    assert!(!intents.cancel_all);
    assert!(!intents.flatten);
    assert!(intents.diagnostics.contains_key("sdk"));

    let orders = intents_to_orders(intents.intents.clone()).expect("intents_to_orders");
    assert_eq!(orders[0].stop_price, Some(Decimal::from(40_000)));
    assert_eq!(orders[0].price, Some(Decimal::from(40_100)));
}

fn drive_probe(mut child: std::process::Child) {
    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut writer = BufWriter::new(stdin);
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();

    let init = sample_init();
    writeln!(writer, "{}", serde_json::to_string(&init).unwrap()).unwrap();
    writer.flush().unwrap();

    line.clear();
    reader.read_line(&mut line).expect("ready line");
    let ready: ReadyMsg = serde_json::from_str(line.trim()).expect("ready json");
    assert_eq!(ready.msg, "ready");
    assert!(
        ready.capabilities.iter().any(|c| c == "finish"),
        "SDK must advertise finish capability; got {:?}",
        ready.capabilities
    );

    let event = sample_event(1);
    writeln!(writer, "{}", serde_json::to_string(&event).unwrap()).unwrap();
    writer.flush().unwrap();

    line.clear();
    reader.read_line(&mut line).expect("event intents line");
    let intents: IntentsMsg = serde_json::from_str(line.trim()).expect("intents json");
    assert_probe_intents(&intents, 1);

    let finish = sample_finish(2);
    writeln!(writer, "{}", serde_json::to_string(&finish).unwrap()).unwrap();
    writer.flush().unwrap();

    line.clear();
    reader.read_line(&mut line).expect("finish intents line");
    let finish_intents: IntentsMsg =
        serde_json::from_str(line.trim()).expect("finish intents json");
    assert_eq!(finish_intents.msg, "intents");
    assert_eq!(finish_intents.seq, 2);
    assert!(finish_intents.flatten);
    assert!(finish_intents.intents.is_empty());

    let shutdown = ShutdownMsg {
        msg: "shutdown".into(),
    };
    writeln!(writer, "{}", serde_json::to_string(&shutdown).unwrap()).unwrap();
    writer.flush().unwrap();
    drop(writer);

    let status = child.wait().expect("wait probe");
    assert!(status.success(), "probe exited with {status}");
}

#[test]
fn rust_wire_fixture_matches_protocol_version() {
    let init = sample_init();
    let value = serde_json::to_value(&init).unwrap();
    assert_eq!(value["msg"], "init");
    assert_eq!(value["protocol_version"], PROTOCOL_VERSION);
    assert!(!value["instruments"].as_array().unwrap().is_empty());
    assert!(value["parameters"]["window"].as_i64().unwrap() == 20);

    let event = serde_json::to_value(sample_event(7)).unwrap();
    assert_eq!(event["msg"], "event");
    assert_eq!(event["seq"], 7);
    assert_eq!(
        event["event"]["Market"]["Bar"]["ts"],
        "2025-01-02T14:30:00Z"
    );
    for key in [
        "position_qty",
        "mid",
        "equity",
        "balances",
        "instruments",
        "pending_orders",
        "fills",
        "rejections",
    ] {
        assert!(event["ctx"].get(key).is_some(), "ctx missing {key}");
    }

    let ready = ReadyMsg {
        msg: "ready".into(),
        capabilities: vec!["finish".into()],
    };
    assert_eq!(
        serde_json::to_value(&ready).unwrap(),
        serde_json::json!({"msg": "ready", "capabilities": ["finish"]})
    );

    let golden: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/protocol/wire_v2.json")).unwrap();
    assert_eq!(golden["protocol_version"], PROTOCOL_VERSION);
    assert_eq!(
        golden["init"]["protocol_version"],
        serde_json::json!(PROTOCOL_VERSION)
    );
    assert_eq!(
        serde_json::to_value(&init).unwrap(),
        golden["init"],
        "InitMsg serde drifted from committed wire_v2.json"
    );
    assert_eq!(
        serde_json::to_value(sample_event(1)).unwrap(),
        golden["event"],
        "EventMsg serde drifted from committed wire_v2.json"
    );
    assert_eq!(
        serde_json::to_value(sample_finish(2)).unwrap(),
        golden["finish"],
        "FinishMsg serde drifted from committed wire_v2.json"
    );
}

#[test]
fn python_sdk_conforms_to_rust_protocol() {
    let script = conformance_root().join("python_probe.py");
    assert!(script.is_file(), "missing {}", script.display());

    let child = Command::new(python_exe())
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn python probe");
    drive_probe(child);
}

#[test]
#[ignore = "requires cmake"]
fn cpp_sdk_conforms_to_rust_protocol() {
    let dir = conformance_root().join("cpp_probe");
    if !dir.join("CMakeLists.txt").is_file() {
        panic!("C++ conformance probe missing at {}", dir.display());
    }
    let binary = athenas_pallas::backtest::build_cpp_strategy(&dir).expect("cmake build");
    let child = Command::new(&binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn cpp probe");
    drive_probe(child);
}
