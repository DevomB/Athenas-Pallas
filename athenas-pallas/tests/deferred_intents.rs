//! Deferred-intent (latency wheel) behavior across multi-instrument replays.
//!
//! These tests pin the observable contract of `latency_bars` deferral: per-instrument
//! FIFO release at the target instrument's next eligible bar open, leftovers surviving
//! wheel rotations ahead of newer intents, unmatched intents persisting into the final
//! report in submission order, and full-run byte determinism.

use athenas_pallas::backtest::{BacktestConfig, BacktestRunner, DataFormat, ExtraInstrument};
use athenas_pallas::events::{
    ClientOrderId, Event, MarketEvent, OrderIntent, OrderType, Side, TimeInForce,
};
use athenas_pallas::execution::MultiLegPolicy;
use athenas_pallas::instrument::{Asset, AssetClass, InstrumentId};
use athenas_pallas::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::path::PathBuf;

fn instrument(symbol: &str) -> InstrumentId {
    InstrumentId::new("test", symbol)
}

/// Write a daily OHLCV CSV holding `days` (day-of-January 2024) at a flat price.
fn write_csv(dir: &std::path::Path, symbol: &str, days: &[u8], price: i64) -> PathBuf {
    let mut body = String::from("ts,open,high,low,close,volume\n");
    for day in days {
        body.push_str(&format!(
            "2024-01-{day:02},{price},{price},{price},{price},1000000\n"
        ));
    }
    let path = dir.join(format!("{symbol}.csv"));
    std::fs::write(&path, body).expect("write fixture csv");
    path
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pallas_deferred_intents_{name}"));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn extra(symbol: &str, path: PathBuf) -> ExtraInstrument {
    ExtraInstrument {
        instrument: instrument(symbol),
        asset_class: AssetClass::Equity,
        lot_size: None,
        tick_size: None,
        contract_multiplier: None,
        expiry: None,
        margin_initial_rate: None,
        option: Default::default(),
        economics: Default::default(),
        data_path: Some(path),
        data_format: Some(DataFormat::Ohlcv),
    }
}

fn base_config(primary_csv: PathBuf, extras: Vec<ExtraInstrument>) -> BacktestConfig {
    let mut balances = HashMap::new();
    balances.insert(Asset::new("USD"), Decimal::from(1_000_000u64));
    BacktestConfig {
        data_path: primary_csv,
        data_format: DataFormat::Ohlcv,
        instrument: instrument("AAA"),
        asset_class: AssetClass::Equity,
        base_asset: Some("AAA".into()),
        quote_asset: Some("USD".into()),
        balances,
        extra_instruments: extras,
        ..BacktestConfig::default()
    }
}

fn market_buy(target: InstrumentId, client_order_id: String) -> OrderIntent {
    OrderIntent {
        instrument: target,
        side: Side::Buy,
        order_type: OrderType::Market,
        price: None,
        stop_price: None,
        qty: Decimal::ONE,
        client_order_id: Some(ClientOrderId(client_order_id)),
        oco_group: None,
        source: athenas_pallas::events::OrderIntentSource::User,
        time_in_force: TimeInForce::Gtc,
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    }
}

/// Emits two tagged market buys (`<SYM>-d<day>-a`, `<SYM>-d<day>-b`) on every bar of the
/// bar's own instrument.
struct EmitPerBar;

impl Strategy for EmitPerBar {
    fn on_event(&mut self, _ctx: &StrategyContext<'_>, event: &Event, out: &mut Vec<OrderIntent>) {
        if let Event::Market(MarketEvent::Bar { instrument, ts, .. }) = event {
            let day = ts.day();
            let symbol = &instrument.symbol;
            out.push(market_buy(
                instrument.clone(),
                format!("{symbol}-d{day:02}-a"),
            ));
            out.push(market_buy(
                instrument.clone(),
                format!("{symbol}-d{day:02}-b"),
            ));
        }
    }
}

/// Fill tags `(instrument symbol, client_order_id, bar day)` in fill-log order.
fn fill_tags(report: &athenas_pallas::backtest::BacktestReport) -> Vec<(String, String, u8)> {
    report
        .fills
        .iter()
        .map(|fill| {
            (
                fill.instrument.symbol.clone(),
                fill.client_order_id
                    .as_ref()
                    .map(|id| id.0.clone())
                    .unwrap_or_default(),
                fill.ts.day(),
            )
        })
        .collect()
}

/// Deferred (`awaiting_next_market`) pending-order client ids in report order.
fn deferred_tags(report: &athenas_pallas::backtest::BacktestReport) -> Vec<String> {
    report
        .pending_orders
        .iter()
        .filter(|order| order.state == "awaiting_next_market")
        .map(|order| {
            order
                .client_order_id
                .as_ref()
                .map(|id| id.0.clone())
                .unwrap_or_default()
        })
        .collect()
}

/// Three instruments bar-ing every day, two tagged intents per bar; the wheel rotates once
/// per bar EVENT (three times per calendar day), so with per-day event count K = 3 an
/// intent emitted on its own instrument's bar releases at that instrument's next bar for
/// latency 0..=2 and one bar later for latency 3.
#[test]
fn interleaved_release_across_latencies() {
    let dir = temp_dir("interleaved");
    let days: Vec<u8> = (1..=6).collect();
    let aaa = write_csv(&dir, "AAA", &days, 100);
    let bbb = write_csv(&dir, "BBB", &days, 200);
    let ccc = write_csv(&dir, "CCC", &days, 300);

    for latency in [0u32, 1, 3] {
        let cfg = BacktestConfig {
            latency_bars: latency,
            ..base_config(
                aaa.clone(),
                vec![extra("BBB", bbb.clone()), extra("CCC", ccc.clone())],
            )
        };
        let mut strategy = EmitPerBar;
        let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).expect("run");

        // Release day for an intent emitted on day d: the first own-instrument bar at
        // least latency+1 bar events later. With 3 events per day that is d+1 for
        // latency {0,1} and d+2 for latency 3.
        let delay_days: u8 = if latency <= 2 { 1 } else { 2 };
        let mut expected: Vec<(String, String, u8)> = Vec::new();
        for day in (1 + delay_days)..=6u8 {
            let emitted = day - delay_days;
            for symbol in ["AAA", "BBB", "CCC"] {
                for leg in ["a", "b"] {
                    expected.push((symbol.into(), format!("{symbol}-d{emitted:02}-{leg}"), day));
                }
            }
        }
        assert_eq!(
            fill_tags(&report),
            expected,
            "latency {latency}: fill sequence"
        );

        // Whatever never released is reported in submission order.
        let mut expected_pending: Vec<String> = Vec::new();
        for day in (6u8 - delay_days + 1)..=6u8 {
            for symbol in ["AAA", "BBB", "CCC"] {
                for leg in ["a", "b"] {
                    expected_pending.push(format!("{symbol}-d{day:02}-{leg}"));
                }
            }
        }
        assert_eq!(
            deferred_tags(&report),
            expected_pending,
            "latency {latency}: deferred report order"
        );

        // Per-instrument FIFO: fills for each instrument appear in submission order.
        for symbol in ["AAA", "BBB", "CCC"] {
            let ids: Vec<&str> = report
                .fills
                .iter()
                .filter(|fill| fill.instrument.symbol == symbol)
                .map(|fill| fill.client_order_id.as_ref().expect("tagged").0.as_str())
                .collect();
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            assert_eq!(ids, sorted, "latency {latency}: {symbol} FIFO");
        }
    }
}

/// Emits one tagged market buy for a fixed TARGET instrument on every bar of the primary.
struct EmitForTarget {
    target: InstrumentId,
}

impl Strategy for EmitForTarget {
    fn on_event(&mut self, _ctx: &StrategyContext<'_>, event: &Event, out: &mut Vec<OrderIntent>) {
        if let Event::Market(MarketEvent::Bar { instrument, ts, .. }) = event {
            if instrument.symbol == "AAA" {
                out.push(market_buy(
                    self.target.clone(),
                    format!("{}-from-d{:02}", self.target.symbol, ts.day()),
                ));
            }
        }
    }
}

/// BBB bars are missing on days 2 and 3: BBB intents emitted on AAA bars pile up as
/// leftovers across rotations and must release on BBB's day-4 bar oldest-first, ahead of
/// the newly promoted intent; the day-4 emission stays deferred into the final report.
#[test]
fn leftovers_precede_promoted_and_unmatched_persist() {
    let dir = temp_dir("leftovers");
    let aaa = write_csv(&dir, "AAA", &[1, 2, 3, 4, 5], 100);
    let bbb = write_csv(&dir, "BBB", &[1, 4, 5], 200);

    let cfg = BacktestConfig {
        latency_bars: 1,
        ..base_config(aaa, vec![extra("BBB", bbb)])
    };
    let mut strategy = EmitForTarget {
        target: instrument("BBB"),
    };
    let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).expect("run");

    let tags = fill_tags(&report);
    let bbb_fills: Vec<(String, u8)> = tags
        .iter()
        .filter(|(symbol, _, _)| symbol == "BBB")
        .map(|(_, id, day)| (id.clone(), *day))
        .collect();
    assert_eq!(
        bbb_fills,
        vec![
            ("BBB-from-d01".to_owned(), 4),
            ("BBB-from-d02".to_owned(), 4),
            ("BBB-from-d03".to_owned(), 4),
            ("BBB-from-d04".to_owned(), 5),
        ],
        "leftovers must release oldest-first at the next BBB bar"
    );
    assert_eq!(
        deferred_tags(&report),
        vec!["BBB-from-d05".to_owned()],
        "the last emission has no later BBB bar and stays deferred"
    );
}

/// CCC's data ends on day 1; intents targeting it (emitted from day 2 on) can never
/// release and persist to the final report in submission order.
#[test]
fn absent_instrument_bars_leave_intents_deferred() {
    let dir = temp_dir("absent");
    let aaa = write_csv(&dir, "AAA", &[1, 2, 3, 4], 100);
    let ccc = write_csv(&dir, "CCC", &[1], 300);

    let cfg = BacktestConfig {
        latency_bars: 1,
        ..base_config(aaa, vec![extra("CCC", ccc)])
    };
    let mut strategy = EmitForTarget {
        target: instrument("CCC"),
    };
    let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).expect("run");

    assert_eq!(
        fill_tags(&report)
            .iter()
            .filter(|(symbol, _, _)| symbol == "CCC")
            .count(),
        0,
        "no CCC bar after emission, so no CCC fill"
    );
    assert_eq!(
        deferred_tags(&report),
        vec![
            "CCC-from-d01".to_owned(),
            "CCC-from-d02".to_owned(),
            "CCC-from-d03".to_owned(),
            "CCC-from-d04".to_owned(),
        ],
        "unmatched intents persist in submission order"
    );
}

/// Emits one all-or-none leg group spanning AAA and BBB on AAA's day-2 bar, tagged with
/// the given net limit.
struct EmitLegGroup {
    net_limit: Decimal,
    done: bool,
}

impl Strategy for EmitLegGroup {
    fn on_event(&mut self, _ctx: &StrategyContext<'_>, event: &Event, out: &mut Vec<OrderIntent>) {
        if self.done {
            return;
        }
        if let Event::Market(MarketEvent::Bar { instrument, ts, .. }) = event {
            if instrument.symbol == "AAA" && ts.day() == 2 {
                self.done = true;
                let mut leg_a = market_buy(crate::instrument("AAA"), "leg-AAA".into());
                leg_a.leg_group = Some("grp".into());
                leg_a.net_limit = Some(self.net_limit);
                let mut leg_b = market_buy(crate::instrument("BBB"), "leg-BBB".into());
                leg_b.leg_group = Some("grp".into());
                out.push(leg_a);
                out.push(leg_b);
            }
        }
    }
}

/// `all_or_none_net_debit` groups are judged whole at SUBMISSION; with latency the legs
/// then release independently on their own instruments' bars. A group over its net limit
/// is rejected whole at submission and never enters the wheel.
#[test]
fn all_or_none_group_judged_at_submission_releases_per_leg() {
    let dir = temp_dir("leg_group");
    let aaa = write_csv(&dir, "AAA", &[1, 2, 3, 4], 100);
    let bbb = write_csv(&dir, "BBB", &[1, 2, 3, 4], 200);

    let run = |net_limit: Decimal| {
        let cfg = BacktestConfig {
            latency_bars: 1,
            options: athenas_pallas::execution::OptionsPolicy {
                multi_leg: MultiLegPolicy::AllOrNoneNetDebit,
                ..Default::default()
            },
            ..base_config(aaa.clone(), vec![extra("BBB", bbb.clone())])
        };
        let mut strategy = EmitLegGroup {
            net_limit,
            done: false,
        };
        BacktestRunner::run_with_strategy(&cfg, &mut strategy).expect("run")
    };

    // Generous cap: both legs accepted at submission, each filling at its own
    // instrument's next bar (day 3).
    let accepted = run(Decimal::from(1_000u64));
    assert_eq!(
        fill_tags(&accepted),
        vec![
            ("AAA".to_owned(), "leg-AAA".to_owned(), 3),
            ("BBB".to_owned(), "leg-BBB".to_owned(), 3),
        ],
        "legs release on their own instruments' bars"
    );
    assert_eq!(accepted.risk_rejection_count, 0);

    // Cap below the combined debit: the whole group is rejected at submission.
    let rejected = run(Decimal::ONE);
    assert!(fill_tags(&rejected).is_empty(), "no leg may fill");
    assert_eq!(
        rejected.risk_rejection_count, 2,
        "both legs rejected at submission"
    );
    assert!(deferred_tags(&rejected).is_empty());
}

/// Finish-report order for deferred intents spanning multiple wheel slots and
/// instruments: exactly the submission sequence (the hand-written expectation below).
#[test]
fn finish_report_orders_deferred_by_submission_sequence() {
    let dir = temp_dir("finish_order");
    let aaa = write_csv(&dir, "AAA", &[1, 2, 3], 100);
    let bbb = write_csv(&dir, "BBB", &[1, 2, 3], 200);

    let cfg = BacktestConfig {
        latency_bars: 3,
        ..base_config(aaa, vec![extra("BBB", bbb)])
    };
    let mut strategy = EmitPerBar;
    let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).expect("run");

    // With 2 bar events per day and latency 3, an intent needs its own instrument's bar
    // at least 4 events later: day-1 intents release on day 3; days 2 and 3 never
    // release. Expected report order is pure submission order across slots.
    assert_eq!(
        fill_tags(&report),
        vec![
            ("AAA".to_owned(), "AAA-d01-a".to_owned(), 3),
            ("AAA".to_owned(), "AAA-d01-b".to_owned(), 3),
            ("BBB".to_owned(), "BBB-d01-a".to_owned(), 3),
            ("BBB".to_owned(), "BBB-d01-b".to_owned(), 3),
        ]
    );
    assert_eq!(
        deferred_tags(&report),
        vec![
            "AAA-d02-a".to_owned(),
            "AAA-d02-b".to_owned(),
            "BBB-d02-a".to_owned(),
            "BBB-d02-b".to_owned(),
            "AAA-d03-a".to_owned(),
            "AAA-d03-b".to_owned(),
            "BBB-d03-a".to_owned(),
            "BBB-d03-b".to_owned(),
        ],
        "deferred intents report in global submission order"
    );
}

/// A multi-instrument latency-2 run must serialize byte-identically across two runs
/// (wall-time bucket retried like the existing determinism test).
#[test]
fn multi_instrument_latency_run_is_deterministic() {
    let dir = temp_dir("determinism");
    let days: Vec<u8> = (1..=6).collect();
    let aaa = write_csv(&dir, "AAA", &days, 100);
    let bbb = write_csv(&dir, "BBB", &[1, 3, 5], 200);
    let ccc = write_csv(&dir, "CCC", &[2, 4, 6], 300);

    let cfg = BacktestConfig {
        latency_bars: 2,
        ..base_config(aaa, vec![extra("BBB", bbb), extra("CCC", ccc)])
    };
    for attempt in 0..16 {
        let mut first_strategy = EmitPerBar;
        let first =
            BacktestRunner::run_with_strategy(&cfg, &mut first_strategy).expect("first run");
        let mut second_strategy = EmitPerBar;
        let second =
            BacktestRunner::run_with_strategy(&cfg, &mut second_strategy).expect("second run");
        if first.wall_time_ms != second.wall_time_ms {
            continue;
        }
        let first_json = serde_json::to_string_pretty(&first).expect("serialize first");
        let second_json = serde_json::to_string_pretty(&second).expect("serialize second");
        assert_eq!(
            first_json, second_json,
            "identical latency runs must serialize byte-identically (attempt {attempt})"
        );
        assert!(first.fill_count > 0, "scenario must actually fill");
        assert!(
            !deferred_tags(&first).is_empty(),
            "scenario must leave deferred intents"
        );
        return;
    }
    panic!("wall_time_ms never matched across paired runs");
}
