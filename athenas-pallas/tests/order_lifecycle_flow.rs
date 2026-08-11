//! Order lifecycle determinism across full replays.

mod common;

use athenas_pallas::backtest::{BacktestConfig, BacktestRunner};
use athenas_pallas::events::OrderId;
use athenas_pallas::instrument::{AssetClass, InstrumentId};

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
