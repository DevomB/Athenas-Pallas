//! Python/C++ SDK strategy-protocol conformance against the Rust wire types.
//!
//! Engine-authored messages are serialized with serde; SDK probe processes must answer with
//! `ready`/`intents` JSON that deserializes into the same Rust protocol structs. Field renames or
//! enum-string drift fail here before a silent golden-metric coincidence can hide them.

use athenas_pallas::events::{
    ClientOrderId, OpenOrder, OrderId, OrderStatus, OrderType, Side, TimeInForce,
};
use athenas_pallas::events::{Event, MarketEvent};
use athenas_pallas::instrument::InstrumentId;
use athenas_pallas::strategy::protocol::{
    intents_to_orders, require_protocol_version, ActionJson, EventMsg, FinishMsg, InitMsg,
    InstrumentInfo, InstrumentSnapshot, IntentsMsg, ReadyMsg, ShutdownMsg, StrategySnapshot,
    PROTOCOL_VERSION,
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

/// Partially filled working order locking the v3 per-order snapshot fields
/// (`remaining_qty`, `status`, `time_in_force`, `reduce_only`, `placed_at`).
fn sample_open_order() -> OpenOrder {
    OpenOrder {
        id: OrderId::from_venue_u64(1),
        instrument: InstrumentId::new("binance", "BTCUSDT"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        price: Some(Decimal::from(39_500)),
        stop_price: None,
        remaining_qty: Decimal::new(5, 1),
        original_qty: Decimal::ONE,
        status: OrderStatus::PartiallyFilled,
        client_order_id: Some(ClientOrderId("resting-1".into())),
        oco_group: None,
        strategy_id: None,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        replaces: None,
        placed_at: datetime!(2025-01-02 14:00:00 UTC),
        leg_group: None,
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
        pending_orders: vec![sample_open_order()],
        fills: Vec::new(),
        rejections: Vec::new(),
        borrowed_qty: None,
        restricted_proceeds: None,
        free_collateral: None,
        margin_required: None,
        analytics_greeks: None,
    }
}

/// Snapshot with the v3 reserved short-selling account fields active (emitted only while
/// the short-selling policy is enabled; their activation is additive, no version bump).
fn sample_short_snapshot() -> StrategySnapshot {
    StrategySnapshot {
        position_qty: "-10".into(),
        borrowed_qty: Some("10".into()),
        restricted_proceeds: Some("1000".into()),
        free_collateral: Some("450".into()),
        margin_required: Some("50".into()),
        ..sample_snapshot()
    }
}

/// Snapshot with the v3 reserved `analytics_greeks` block active (emitted only while
/// `[analytics]` is enabled and its sourced inputs resolve; additive, no version bump).
fn sample_analytics_snapshot() -> StrategySnapshot {
    StrategySnapshot {
        analytics_greeks: Some(vec![athenas_pallas::metrics::OptionAnalyticsRow {
            instrument: InstrumentId::new("cboe", "SPY_C500"),
            model: "black_scholes_merton".into(),
            value: 4.6150,
            delta: 0.5695,
            gamma: 0.0394,
            vega: 19.6853,
            theta: -10.4062,
            rho: 13.0656,
            vol_source: "manual:test".into(),
            rate_source: "manual:fomc-2024".into(),
        }]),
        ..sample_snapshot()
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

fn sample_short_event(seq: u64) -> EventMsg {
    EventMsg {
        ctx: sample_short_snapshot(),
        ..sample_event(seq)
    }
}

fn sample_analytics_event(seq: u64) -> EventMsg {
    EventMsg {
        ctx: sample_analytics_snapshot(),
        ..sample_event(seq)
    }
}

fn sample_finish(seq: u64) -> FinishMsg {
    FinishMsg {
        msg: "finish".into(),
        seq,
        ctx: sample_snapshot(),
    }
}

fn sample_ready() -> ReadyMsg {
    ReadyMsg {
        msg: "ready".into(),
        protocol_version: Some(PROTOCOL_VERSION),
        capabilities: vec!["finish".into()],
    }
}

fn assert_probe_intents(intents: &IntentsMsg, seq: u64) {
    assert_eq!(intents.msg, "intents");
    assert_eq!(intents.seq, seq);
    assert_eq!(intents.intents.len(), 4);
    let ActionJson::Order(intent) = &intents.intents[0] else {
        panic!("expected order action first, got {:?}", intents.intents[0]);
    };
    assert_eq!(intent.instrument, InstrumentId::new("binance", "BTCUSDT"));
    assert_eq!(intent.side, Side::Buy);
    assert_eq!(intent.order_type, OrderType::StopLimit);
    assert_eq!(intent.qty, "0.01");
    assert_eq!(intent.price.as_deref(), Some("40100"));
    assert_eq!(intent.stop_price.as_deref(), Some("40000"));
    assert_eq!(intent.strategy_id.as_deref(), Some("conformance"));
    assert_eq!(intent.client_order_id.as_deref(), Some("probe-1"));
    assert_eq!(intent.oco_group.as_deref(), Some("bracket-1"));
    assert_eq!(intent.time_in_force, TimeInForce::Day);
    assert!(intent.reduce_only);
    // Activated v3 multi-leg grouping (no longer reserved).
    assert_eq!(intent.leg_group.as_deref(), Some("probe-legs"));
    let orders = intents_to_orders(vec![intent.clone()]).expect("leg_group parses");
    assert_eq!(orders[0].leg_group.as_deref(), Some("probe-legs"));
    let ActionJson::Cancel(cancel) = &intents.intents[1] else {
        panic!(
            "expected cancel action second, got {:?}",
            intents.intents[1]
        );
    };
    assert_eq!(cancel.client_order_id.as_deref(), Some("stale-2"));
    assert!(cancel.order_id.is_none());
    let ActionJson::Replace(replace) = &intents.intents[2] else {
        panic!(
            "expected replace action third, got {:?}",
            intents.intents[2]
        );
    };
    assert_eq!(replace.target_client_order_id.as_deref(), Some("resting-1"));
    assert_eq!(replace.qty.as_deref(), Some("0.02"));
    assert_eq!(replace.price.as_deref(), Some("40200"));
    // Activated v3 exercise intent (no longer reserved): American early exercise.
    let ActionJson::Exercise(exercise) = &intents.intents[3] else {
        panic!(
            "expected exercise action fourth, got {:?}",
            intents.intents[3]
        );
    };
    assert_eq!(exercise.instrument, InstrumentId::new("cboe", "SPY_C500"));
    assert_eq!(exercise.qty, "1");
    assert_eq!(intents.cancel_client_order_ids, vec!["stale-1".to_string()]);
    assert!(!intents.cancel_all);
    assert!(!intents.flatten);
    assert!(intents.diagnostics.contains_key("sdk"));

    let orders = intents_to_orders(vec![intent.clone()]).expect("intents_to_orders");
    assert_eq!(orders[0].stop_price, Some(Decimal::from(40_000)));
    assert_eq!(orders[0].price, Some(Decimal::from(40_100)));
    assert_eq!(orders[0].time_in_force, TimeInForce::Day);
    assert!(orders[0].reduce_only);
}

/// Send one engine-authored event and assert the probe's intents echo its seq.
fn exchange_event(
    writer: &mut impl Write,
    reader: &mut impl BufRead,
    event: &EventMsg,
    context: &str,
) {
    writeln!(writer, "{}", serde_json::to_string(event).unwrap()).unwrap();
    writer.flush().unwrap();
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .unwrap_or_else(|error| panic!("{context} intents line: {error}"));
    let intents: IntentsMsg = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("{context} intents json: {error}"));
    assert_probe_intents(&intents, event.seq);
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
    assert_eq!(
        ready.protocol_version,
        Some(PROTOCOL_VERSION),
        "SDK ready must echo protocol_version {PROTOCOL_VERSION}; got {:?}",
        ready.protocol_version
    );
    require_protocol_version(&ready).expect("version accepted");
    assert!(
        ready.capabilities.iter().any(|c| c == "finish"),
        "SDK must advertise finish capability; got {:?}",
        ready.capabilities
    );

    exchange_event(&mut writer, &mut reader, &sample_event(1), "event");
    // Second event carries the activated short-selling account fields; the SDK must parse
    // the extended ctx (and the Python probe asserts the fields it read).
    exchange_event(&mut writer, &mut reader, &sample_short_event(2), "short");
    // Third event carries the activated `analytics_greeks` block; the SDK must parse the
    // extended ctx (and the Python probe asserts the row fields it read).
    exchange_event(
        &mut writer,
        &mut reader,
        &sample_analytics_event(3),
        "analytics",
    );

    let finish = sample_finish(4);
    writeln!(writer, "{}", serde_json::to_string(&finish).unwrap()).unwrap();
    writer.flush().unwrap();

    line.clear();
    reader.read_line(&mut line).expect("finish intents line");
    let finish_intents: IntentsMsg =
        serde_json::from_str(line.trim()).expect("finish intents json");
    assert_eq!(finish_intents.msg, "intents");
    assert_eq!(finish_intents.seq, 4);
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

/// Reserved `analytics_greeks` block: omitted while analytics is inactive on the given
/// plain event, an array of per-option rows (JSON numbers, named model and sources) when
/// it is active.
fn assert_analytics_greeks_shape(inactive_event: &serde_json::Value) {
    assert!(
        inactive_event["ctx"].get("analytics_greeks").is_none(),
        "inactive-analytics ctx must omit analytics_greeks"
    );
    let analytics_event = serde_json::to_value(sample_analytics_event(9)).unwrap();
    let row = &analytics_event["ctx"]["analytics_greeks"][0];
    for key in [
        "instrument",
        "model",
        "value",
        "delta",
        "gamma",
        "vega",
        "theta",
        "rho",
        "vol_source",
        "rate_source",
    ] {
        assert!(row.get(key).is_some(), "analytics_greeks row missing {key}");
    }
    assert_eq!(row["model"], "black_scholes_merton");
    assert!(row["value"].is_f64(), "value must be a JSON number");
    assert_eq!(row["rate_source"], "manual:fomc-2024");
}

/// Shape assertions for engine-authored messages: init header, event ctx keys, and the v3
/// per-order snapshot fields on `pending_orders`.
fn assert_engine_message_shapes() {
    let value = serde_json::to_value(sample_init()).unwrap();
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
    let pending = &event["ctx"]["pending_orders"][0];
    for key in [
        "id",
        "remaining_qty",
        "original_qty",
        "status",
        "time_in_force",
        "reduce_only",
        "placed_at",
    ] {
        assert!(pending.get(key).is_some(), "pending order missing {key}");
    }
    assert_eq!(pending["status"], "partially_filled");

    // Reserved short-selling account fields: omitted while the policy is inactive, present
    // (as decimal strings) when it is active.
    let short_fields = [
        "borrowed_qty",
        "restricted_proceeds",
        "free_collateral",
        "margin_required",
    ];
    for key in short_fields {
        assert!(
            event["ctx"].get(key).is_none(),
            "inactive-policy ctx must omit {key}"
        );
    }
    let short_event = serde_json::to_value(sample_short_event(8)).unwrap();
    for key in short_fields {
        assert!(
            short_event["ctx"].get(key).is_some(),
            "active-policy ctx missing {key}"
        );
    }
    assert_eq!(short_event["ctx"]["borrowed_qty"], "10");
    assert_eq!(short_event["ctx"]["free_collateral"], "450");

    assert_analytics_greeks_shape(&event);

    assert_eq!(
        serde_json::to_value(sample_ready()).unwrap(),
        serde_json::json!({
            "msg": "ready",
            "protocol_version": PROTOCOL_VERSION,
            "capabilities": ["finish"],
        })
    );
}

#[test]
fn rust_wire_fixture_matches_protocol_version() {
    assert_engine_message_shapes();

    let init = sample_init();
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/protocol/wire_v3.json")).unwrap();
    assert_eq!(golden["protocol_version"], PROTOCOL_VERSION);
    assert_eq!(
        golden["init"]["protocol_version"],
        serde_json::json!(PROTOCOL_VERSION)
    );
    assert_eq!(
        serde_json::to_value(&init).unwrap(),
        golden["init"],
        "InitMsg serde drifted from committed wire_v3.json"
    );
    assert_eq!(
        serde_json::to_value(sample_event(1)).unwrap(),
        golden["event"],
        "EventMsg serde drifted from committed wire_v3.json"
    );
    assert_eq!(
        serde_json::to_value(sample_finish(2)).unwrap(),
        golden["finish"],
        "FinishMsg serde drifted from committed wire_v3.json"
    );
    assert_eq!(
        serde_json::to_value(sample_ready()).unwrap(),
        golden["ready"],
        "ReadyMsg serde drifted from committed wire_v3.json"
    );

    let locked_intents: IntentsMsg =
        serde_json::from_value(golden["intents"].clone()).expect("intents fixture parses");
    assert_probe_intents(&locked_intents, 1);
    assert_eq!(
        serde_json::to_value(&locked_intents).unwrap(),
        golden["intents"],
        "IntentsMsg serde drifted from committed wire_v3.json"
    );
}

/// The frozen v2 fixture must stay byte-stable, and a v2 `ready` (which never carried
/// `protocol_version`) must be refused with an error naming both versions.
#[test]
fn v2_clients_are_refused_with_actionable_error() {
    let golden_v2: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/protocol/wire_v2.json")).unwrap();
    assert_eq!(golden_v2["protocol_version"], 2);

    let v2_ready: ReadyMsg =
        serde_json::from_str(r#"{"msg":"ready","capabilities":["finish"]}"#).unwrap();
    assert_eq!(v2_ready.protocol_version, None);
    let error = require_protocol_version(&v2_ready).unwrap_err().to_string();
    assert!(error.contains("strategy speaks protocol 2"), "{error}");
    assert!(
        error.contains(&format!("engine requires {PROTOCOL_VERSION}")),
        "{error}"
    );
    assert!(error.contains("update trading/_sdk"), "{error}");

    let explicit: ReadyMsg =
        serde_json::from_str(r#"{"msg":"ready","protocol_version":2,"capabilities":[]}"#).unwrap();
    let error = require_protocol_version(&explicit).unwrap_err().to_string();
    assert!(error.contains("strategy speaks protocol 2"), "{error}");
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
