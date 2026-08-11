//! Order lifecycle determinism and time-in-force behavior across full replays.

mod common;

use athenas_pallas::backtest::config::DayExpiryMode;
use athenas_pallas::backtest::{BacktestConfig, BacktestRunner};
use athenas_pallas::events::{Event, OrderId, OrderIntent, OrderType, Side, TimeInForce};
use athenas_pallas::instrument::{AssetClass, InstrumentId};
use athenas_pallas::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;

fn example_config() -> BacktestConfig {
    BacktestConfig {
        data_path: common::fixture("EXAMPLE_1d.csv"),
        instrument: InstrumentId::new("test", "EXAMPLE"),
        asset_class: AssetClass::Equity,
        base_asset: Some("EXAMPLE".into()),
        quote_asset: Some("USD".into()),
        ..BacktestConfig::default()
    }
}

#[test]
fn order_ids_identical_across_two_runs() {
    let cfg = example_config();
    // Wall time is the one field outside the engine's control: retry until both runs land
    // in the same millisecond bucket, then demand byte identity for everything (order ids,
    // fills, metrics, and the report_hash derived from them).
    for attempt in 0..16 {
        let first = BacktestRunner::run_buy_and_hold(&cfg).expect("first run");
        let second = BacktestRunner::run_buy_and_hold(&cfg).expect("second run");
        if first.wall_time_ms != second.wall_time_ms {
            continue;
        }

        // Order ids come from the deterministic placement sequence, starting at 1.
        assert_eq!(first.fill_count, 1);
        assert_eq!(first.fills[0].order_id, OrderId::from_venue_u64(1));

        let first_json = serde_json::to_string_pretty(&first).expect("serialize first");
        let second_json = serde_json::to_string_pretty(&second).expect("serialize second");
        assert_eq!(
            first_json, second_json,
            "two identical runs must serialize byte-identically, including order ids and \
             report_hash (attempt {attempt})"
        );
        return;
    }
    panic!("wall_time_ms never matched across paired runs");
}

/// Places one deep (never-filling) limit buy on the first bar with the given time-in-force.
struct DeepLimitOnce {
    instrument: InstrumentId,
    time_in_force: TimeInForce,
    done: bool,
}

impl Strategy for DeepLimitOnce {
    fn on_event(&mut self, _ctx: &StrategyContext<'_>, _event: &Event, out: &mut Vec<OrderIntent>) {
        if self.done {
            return;
        }
        self.done = true;
        out.push(OrderIntent {
            instrument: self.instrument.clone(),
            side: Side::Buy,
            order_type: OrderType::Limit,
            price: Some(Decimal::ONE),
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: athenas_pallas::events::OrderIntentSource::User,
            strategy_id: None,
            time_in_force: self.time_in_force,
            reduce_only: false,
            leg_group: None,
            net_limit: None,
        });
    }
}

#[test]
fn day_orders_expire_at_utc_rollover() {
    let cfg = example_config();
    let run = |time_in_force| {
        let mut strategy = DeepLimitOnce {
            instrument: cfg.instrument.clone(),
            time_in_force,
            done: false,
        };
        BacktestRunner::run_with_strategy(&cfg, &mut strategy).expect("run")
    };

    // A GTC order at the same price survives the whole replay...
    let gtc = run(TimeInForce::Gtc);
    assert_eq!(gtc.pending_orders.len(), 1);
    assert_eq!(gtc.pending_orders[0].state, "working");

    // ...while the Day order cancels on the first bar after its placement date.
    let day = run(TimeInForce::Day);
    assert!(
        day.pending_orders.is_empty(),
        "day order must expire at UTC-date rollover"
    );
    assert_eq!(day.fill_count, 0);
}

#[test]
fn day_session_expiry_requires_session_filter() {
    let cfg = BacktestConfig {
        day_expiry: DayExpiryMode::DaySession,
        ..example_config()
    };
    let error = BacktestRunner::run_buy_and_hold(&cfg)
        .unwrap_err()
        .to_string();
    assert!(error.contains("session_filter"), "{error}");
}

#[test]
fn latency_bars_defers_fill_by_n_bars() {
    // Default contract: buy-and-hold's first-bar intent executes at the second bar's open
    // (2024-01-03). One extra bar of latency moves it to the third bar (2024-01-04).
    let baseline = BacktestRunner::run_buy_and_hold(&example_config()).expect("baseline run");
    assert_eq!(
        baseline.fills[0].ts,
        time::macros::datetime!(2024-01-03 00:00 UTC)
    );

    let cfg = BacktestConfig {
        latency_bars: 1,
        ..example_config()
    };
    let delayed = BacktestRunner::run_buy_and_hold(&cfg).expect("delayed run");
    assert_eq!(delayed.fill_count, 1);
    assert_eq!(delayed.fills[0].order_id, OrderId::from_venue_u64(1));
    assert_eq!(
        delayed.fills[0].ts,
        time::macros::datetime!(2024-01-04 00:00 UTC)
    );
    // The non-default latency is recorded in report parameters.
    assert_eq!(delayed.parameters.latency_bars, Some(1));
    assert_eq!(
        delayed.parameters.latency_model.as_deref(),
        Some("next_bar_open")
    );
    assert!(baseline.parameters.latency_bars.is_none());
}
