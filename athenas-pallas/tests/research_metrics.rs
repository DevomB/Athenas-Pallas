//! Research-evaluation phase: extended metrics with named methodologies, cost and side
//! attribution conservation identities, and capsule auxiliary-input hashing — every
//! expected number hand-computed.

use athenas_pallas::backtest::{
    BacktestConfig, BacktestRunner, DataFormat, InstrumentEconomics, ReproducibilityCapsule,
};
use athenas_pallas::events::{
    Event, FillRecord, OrderId, OrderIntent, OrderIntentSource, OrderType, Side,
};
use athenas_pallas::instrument::{Asset, AssetClass, InstrumentId};
use athenas_pallas::metrics::{
    historical_var_es, research_metrics, side_attribution, trade_ledger_from_fills, RollingMetrics,
};
use athenas_pallas::state::CashFlowKind;
use athenas_pallas::strategy::{Strategy, StrategyContext};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use time::macros::datetime;

fn temp_file(label: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("pallas-{label}-{}.csv", uuid::Uuid::new_v4()));
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(contents.as_bytes()).unwrap();
    path
}

fn fill(symbol: &str, side: Side, qty: &str, price: &str, fee: &str) -> FillRecord {
    FillRecord {
        ts: time::OffsetDateTime::UNIX_EPOCH,
        order_id: OrderId::new_v4(),
        instrument: InstrumentId::new("test", symbol),
        side,
        qty: qty.into(),
        price: price.into(),
        fee: fee.into(),
        contract_multiplier: None,
        simulation_model: None,
        fee_schedule: None,
        participation_model: None,
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        leg_group: None,
    }
}

#[test]
fn cagr_vol_calmar_reference_values() {
    // Hand-built 3-point curve: 100 -> 110 -> 105 over two calendar days.
    let mut rolling = RollingMetrics::new();
    rolling.record(
        datetime!(2024-01-01 00:00:00 UTC),
        Decimal::from(100),
        252.0,
    );
    rolling.record(
        datetime!(2024-01-02 00:00:00 UTC),
        Decimal::from(110),
        252.0,
    );
    rolling.record(
        datetime!(2024-01-03 00:00:00 UTC),
        Decimal::from(105),
        252.0,
    );
    let returns = [0.10, -5.0 / 110.0];
    let max_dd = 5.0 / 110.0;
    let metrics = research_metrics(&rolling, &returns, 252.0, max_dd);

    // cagr_calendar_days: (105/100)^(365/2) - 1 over the two-day span.
    let expected_cagr = (1.05f64).powf(365.0 / 2.0) - 1.0;
    let cagr = metrics.cagr.unwrap();
    assert_eq!(cagr.methodology, "cagr_calendar_days");
    assert!(
        (cagr.value - expected_cagr).abs() < 1e-9 * expected_cagr,
        "{}",
        cagr.value
    );

    // ann_vol_sqrt_t: sample stdev of [0.10, -1/22] x sqrt(252). With two returns the
    // sample stdev is |r1 - r2| / sqrt(2).
    let expected_vol = (0.10 - (-5.0 / 110.0)) / 2f64.sqrt() * 252f64.sqrt();
    let vol = metrics.ann_vol.unwrap();
    assert_eq!(vol.methodology, "ann_vol_sqrt_t");
    assert!((vol.value - expected_vol).abs() < 1e-12, "{}", vol.value);

    // calmar_cagr_over_max_dd: CAGR / (5/110).
    let calmar = metrics.calmar.unwrap();
    assert_eq!(calmar.methodology, "calmar_cagr_over_max_dd");
    assert!(
        (calmar.value - expected_cagr / max_dd).abs() < 1e-6,
        "{}",
        calmar.value
    );

    // A flat curve has zero drawdown: Calmar must be None, never infinity.
    let mut flat = RollingMetrics::new();
    flat.record(
        datetime!(2024-01-01 00:00:00 UTC),
        Decimal::from(100),
        252.0,
    );
    flat.record(
        datetime!(2024-01-03 00:00:00 UTC),
        Decimal::from(105),
        252.0,
    );
    let flat_metrics = research_metrics(&flat, &[0.05], 252.0, 0.0);
    assert!(flat_metrics.calmar.is_none());
    assert!(flat_metrics.cagr.is_some());
}

#[test]
fn var_es_methodology_named_and_deterministic() {
    // Hand-computed 10-return sample, worst first after sorting:
    // [-0.05, -0.03, -0.01, 0.00, 0.01, 0.01, 0.02, 0.02, 0.03, 0.04].
    let returns = [
        0.01, -0.05, 0.02, 0.00, -0.01, 0.03, 0.01, -0.03, 0.04, 0.02,
    ];

    // k(0.95) = ceil(0.05 x 10) = 1 -> VaR = 0.05, ES = 0.05.
    let (var95, es95) = historical_var_es(&returns, 0.95).unwrap();
    assert_eq!(var95, 0.05);
    assert_eq!(es95, 0.05);

    // k(0.90) = ceil(0.1 x 10) = 1 as well; k(0.75) = ceil(2.5) = 3 -> VaR is the
    // 3rd-worst (0.01 loss), ES = mean(0.05, 0.03, 0.01) = 0.03.
    let (var75, es75) = historical_var_es(&returns, 0.75).unwrap();
    assert_eq!(var75, 0.01);
    assert!((es75 - 0.03).abs() < 1e-12);

    // The report block names both methodologies beside each value at both confidences.
    let rolling = RollingMetrics::new();
    let metrics = research_metrics(&rolling, &returns, 252.0, 0.0);
    assert_eq!(metrics.tail_risk.len(), 2);
    let confidences: Vec<f64> = metrics.tail_risk.iter().map(|row| row.confidence).collect();
    assert_eq!(confidences, vec![0.95, 0.99]);
    for row in &metrics.tail_risk {
        assert_eq!(row.window, "full_sample");
        assert_eq!(row.var.methodology, "historical_var");
        assert_eq!(row.es.methodology, "historical_es");
        assert_eq!(row.var.value, 0.05);
        assert_eq!(row.es.value, 0.05);
    }

    // Determinism: identical input, identical output.
    let again = research_metrics(&rolling, &returns, 252.0, 0.0);
    assert_eq!(
        serde_json::to_value(&metrics.tail_risk).unwrap(),
        serde_json::to_value(&again.tail_risk).unwrap()
    );

    // No returns (streaming runs without a curve): tail risk is honestly absent.
    assert!(research_metrics(&rolling, &[], 252.0, 0.0)
        .tail_risk
        .is_empty());
}

/// Market-sells one unit on the first bar (fills at the next bar open) — a short perp.
struct SellOnFirstBar {
    instrument: InstrumentId,
    sold: bool,
}

impl Strategy for SellOnFirstBar {
    fn on_event(&mut self, _: &StrategyContext<'_>, event: &Event, out: &mut Vec<OrderIntent>) {
        if self.sold
            || !matches!(
                event,
                Event::Market(athenas_pallas::events::MarketEvent::Bar { .. })
            )
        {
            return;
        }
        self.sold = true;
        out.push(OrderIntent {
            instrument: self.instrument.clone(),
            side: Side::Sell,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        });
    }
}

fn short_perp_with_funding() -> (BacktestConfig, PathBuf, PathBuf) {
    let rates = temp_file(
        "research-funding",
        "ts,value\n2024-01-01T00:00:00Z,0.0002\n",
    );
    let data = temp_file(
        "research-perp",
        "ts,open,high,low,close,volume\n\
         2024-01-01,100,100,100,100,1\n\
         2024-01-02,100,100,100,100,1\n\
         2024-01-03,100,100,100,100,1\n\
         2024-01-04,100,100,100,100,1\n",
    );
    let mut cfg = BacktestConfig {
        instrument: InstrumentId::new("test", "BTCUSD"),
        asset_class: AssetClass::Perpetual,
        base_asset: Some("BTC".into()),
        quote_asset: Some("USD".into()),
        slippage_bps: Decimal::ZERO,
        half_spread_bps: Decimal::ZERO,
        data_path: data.clone(),
        data_format: DataFormat::Ohlcv,
        balances: HashMap::from([(Asset::new("USD"), Decimal::from(1_000u64))]),
        ..BacktestConfig::default()
    };
    cfg.instrument_economics = InstrumentEconomics {
        funding_source: Some(format!("csv:{}", rates.display())),
        ..InstrumentEconomics::default()
    };
    cfg.research.metrics = true;
    (cfg, data, rates)
}

#[test]
fn cost_attribution_sums_to_ledger_total() {
    let (cfg, data, rates) = short_perp_with_funding();
    let mut strategy = SellOnFirstBar {
        instrument: cfg.instrument.clone(),
        sold: false,
    };
    let report = BacktestRunner::run_with_strategy(&cfg, &mut strategy).unwrap();

    // The short fill pays a fee and the short position RECEIVES positive funding at each
    // later 00:00 boundary — both substrates are nonzero.
    assert_eq!(report.fill_count, 1);
    assert!(report
        .cash_flows
        .iter()
        .any(|flow| flow.kind == CashFlowKind::Funding && flow.amount > Decimal::ZERO));

    let attribution = report.cost_attribution.as_ref().unwrap();
    assert_eq!(attribution.methodology, "fill_fees_plus_cash_flow_ledger");

    // Conservation (exact Decimal): fee rows == total_fill_fees == report.total_fees.
    let fee_row_sum: Decimal = attribution
        .fees
        .iter()
        .map(|row| row.fee.parse::<Decimal>().unwrap())
        .sum();
    let total_fill_fees: Decimal = attribution.total_fill_fees.parse().unwrap();
    assert_eq!(fee_row_sum, total_fill_fees);
    assert_eq!(
        total_fill_fees,
        report.total_fees.parse::<Decimal>().unwrap()
    );
    assert!(total_fill_fees > Decimal::ZERO);

    // Conservation (exact Decimal): attribution cash-flow rows == the ledger's signed sum
    // == credits - debits.
    let row_sum: Decimal = attribution
        .cash_flows
        .iter()
        .map(|row| row.amount.parse::<Decimal>().unwrap())
        .sum();
    let ledger_sum: Decimal = report.cash_flows.iter().map(|flow| flow.amount).sum();
    let credits: Decimal = attribution.cash_flow_credits.parse().unwrap();
    let debits: Decimal = attribution.cash_flow_debits.parse().unwrap();
    assert_eq!(row_sum, ledger_sum);
    assert_eq!(credits - debits, ledger_sum);
    assert_ne!(ledger_sum, Decimal::ZERO);

    // Total line identity: fees + debits - credits.
    assert_eq!(
        attribution.total_cost.parse::<Decimal>().unwrap(),
        total_fill_fees + debits - credits
    );
    std::fs::remove_file(data).unwrap();
    std::fs::remove_file(rates).unwrap();
}

#[test]
fn attribution_long_short_partitions_pnl() {
    // Long round trip: buy 1 @ 100 (fee 1), sell 1 @ 110 (fee 1) -> +10 - 2 = 8.
    // Short round trip: sell 2 @ 90, buy 2 @ 80 (no fees) -> (90 - 80) x 2 = 20.
    let fills = vec![
        fill("ABC", Side::Buy, "1", "100", "1"),
        fill("ABC", Side::Sell, "1", "110", "1"),
        fill("ABC", Side::Sell, "2", "90", "0"),
        fill("ABC", Side::Buy, "2", "80", "0"),
    ];
    let attribution = side_attribution(&fills);
    assert_eq!(attribution.methodology, "avg_cost_side_before_fill");
    assert_eq!(attribution.rows.len(), 2);
    let long = &attribution.rows[0];
    assert_eq!((long.side, long.realized_pnl.as_str()), ("long", "8"));
    assert_eq!(long.closed_qty, "1");
    let short = &attribution.rows[1];
    assert_eq!((short.side, short.realized_pnl.as_str()), ("short", "20"));
    assert_eq!(short.closed_qty, "2");

    // Conservation (exact Decimal): attribution rows partition the ledger's realized PnL.
    let attributed: Decimal = attribution
        .rows
        .iter()
        .map(|row| row.realized_pnl.parse::<Decimal>().unwrap())
        .sum();
    let ledger = trade_ledger_from_fills(&fills);
    assert_eq!(attributed, ledger.gross_profit - ledger.gross_loss);
    assert_eq!(attributed, Decimal::from(28));
}

#[test]
fn research_sections_absent_by_default_and_emitted_when_gated() {
    let (mut cfg, data, rates) = short_perp_with_funding();
    cfg.research.metrics = false;
    let report = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    assert!(report.research_metrics.is_none());
    assert!(report.cost_attribution.is_none());
    assert!(report.attribution.is_none());
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("research_metrics").is_none());
    assert!(json.get("cost_attribution").is_none());
    assert!(json.get("attribution").is_none());

    cfg.research.metrics = true;
    let report = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
    let metrics = report.research_metrics.as_ref().unwrap();
    assert!(metrics.cagr.is_some());
    assert!(metrics.ann_vol.is_some());
    assert_eq!(metrics.tail_risk.len(), 2);
    assert!(report.cost_attribution.is_some());
    assert!(report.attribution.is_some());
    std::fs::remove_file(data).unwrap();
    std::fs::remove_file(rates).unwrap();
}

#[test]
fn capsule_reproducibility() {
    let (cfg, data, rates) = short_perp_with_funding();
    let run = || {
        let mut report = BacktestRunner::run_buy_and_hold(&cfg).unwrap();
        // Wall time is the one honestly nondeterministic report field; the capsule is
        // rebuilt over the normalized body.
        report.wall_time_ms = 0;
        report.reproducibility = None;
        ReproducibilityCapsule::from_run(&cfg, &report)
    };
    let first = serde_json::to_value(run()).unwrap();
    let second = serde_json::to_value(run()).unwrap();
    assert_eq!(first, second);

    // The capsule carries the run's economic models, and one aux hash per configured
    // economic input file.
    assert_eq!(
        first["economic_models"]["perp_funding"],
        "historical_funding_csv"
    );
    let aux = first["auxiliary_input_hashes"].as_array().unwrap();
    assert_eq!(aux.len(), 1);
    assert_eq!(aux[0]["role"], "funding_source:test:BTCUSD");
    assert_eq!(aux[0]["path"], rates.display().to_string());

    // Touch the funding CSV with a row dated beyond the replay range: the run is
    // unchanged, so ONLY the aux hash entry may differ.
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&rates)
            .unwrap();
        file.write_all(b"2030-01-01T00:00:00Z,0.0009\n").unwrap();
    }
    let third = serde_json::to_value(run()).unwrap();
    assert_ne!(
        first["auxiliary_input_hashes"][0]["sha256"],
        third["auxiliary_input_hashes"][0]["sha256"]
    );
    let mut normalized = third.clone();
    normalized["auxiliary_input_hashes"][0]["sha256"] =
        first["auxiliary_input_hashes"][0]["sha256"].clone();
    assert_eq!(first, normalized);
    std::fs::remove_file(data).unwrap();
    std::fs::remove_file(rates).unwrap();
}
