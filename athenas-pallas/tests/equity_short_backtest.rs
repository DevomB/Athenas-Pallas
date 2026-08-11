//! Real equity short selling under the `reg_t_simple` policy: borrow ledger, restricted
//! proceeds, borrow-fee accrual, dividends, recalls, maintenance liquidation, and the
//! fail-closed defaults. Every expected number is hand-computed in the test body.

use athenas_pallas::backtest::lifecycle::{
    apply_short_lifecycle, SHORT_LIQUIDATION_SIMULATION_MODEL,
};
use athenas_pallas::backtest::{
    BacktestConfig, BacktestReport, BacktestRunner, CorpAction, CorpActionKind, DataFormat,
};
use athenas_pallas::events::{ControlEvent, Event, MarketEvent, OrderIntent, OrderIntentSource};
use athenas_pallas::events::{OrderType, Side};
use athenas_pallas::execution::{
    BorrowRecall, BorrowTerms, PaperConfig, PaperExecution, ShortSellingPolicy,
    SyncExecutionGateway,
};
use athenas_pallas::instrument::{Asset, AssetClass, InstrumentId};
use athenas_pallas::risk::{PauseCheck, RiskEngine};
use athenas_pallas::state::{BorrowEventKind, GlobalState, InstrumentMeta, InstrumentRegistry};
use athenas_pallas::strategy::{Strategy, StrategyContext};
use athenas_pallas::{dispatch_event_sync, ShortMarginModel};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::io::Write;
use time::macros::datetime;

/// Emit one market order per scripted `(bar_index, side, qty)` action (1-based bars).
struct ScriptedTrader {
    instrument: InstrumentId,
    actions: Vec<(usize, Side, Decimal)>,
    bars_seen: usize,
}

impl ScriptedTrader {
    fn new(instrument: InstrumentId, actions: Vec<(usize, Side, Decimal)>) -> Self {
        Self {
            instrument,
            actions,
            bars_seen: 0,
        }
    }
}

impl Strategy for ScriptedTrader {
    fn on_event(&mut self, _: &StrategyContext<'_>, event: &Event, out: &mut Vec<OrderIntent>) {
        if !matches!(event, Event::Market(MarketEvent::Bar { .. })) {
            return;
        }
        self.bars_seen += 1;
        for (bar, side, qty) in &self.actions {
            if *bar != self.bars_seen {
                continue;
            }
            out.push(OrderIntent {
                instrument: self.instrument.clone(),
                side: *side,
                order_type: OrderType::Market,
                price: None,
                stop_price: None,
                qty: *qty,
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
}

/// Daily CSV with one flat price per bar (open = high = low = close).
fn write_flat_csv(name: &str, prices: &[u64]) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "pallas-eq-short-{name}-{}.csv",
        uuid::Uuid::new_v4()
    ));
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(file, "ts,open,high,low,close,volume").unwrap();
    for (day, price) in prices.iter().enumerate() {
        writeln!(
            file,
            "2025-01-{:02},{p},{p},{p},{p},100",
            day + 1,
            p = price
        )
        .unwrap();
    }
    path
}

fn example_instrument() -> InstrumentId {
    InstrumentId::new("test", "EXAMPLE")
}

/// Enabled `reg_t_simple` policy (0.50 / 0.30 defaults) with one borrow entry for the
/// primary test instrument.
fn enabled_policy(terms: BorrowTerms) -> ShortSellingPolicy {
    let mut policy = ShortSellingPolicy {
        enabled: true,
        ..ShortSellingPolicy::default()
    };
    policy.borrow.insert(example_instrument(), terms);
    policy
}

fn unlimited_free_borrow() -> BorrowTerms {
    BorrowTerms {
        available_qty: None,
        annual_rate_bps: Decimal::ZERO,
        recalls: Vec::new(),
    }
}

fn equity_cfg(data_path: std::path::PathBuf, policy: ShortSellingPolicy) -> BacktestConfig {
    BacktestConfig {
        data_path,
        data_format: DataFormat::Ohlcv,
        instrument: example_instrument(),
        asset_class: AssetClass::Equity,
        base_asset: Some("EXAMPLE".into()),
        quote_asset: Some("USD".into()),
        balances: HashMap::from([(Asset::new("USD"), Decimal::from(10_000u64))]),
        fee_bps: Decimal::ZERO,
        slippage_bps: Decimal::ZERO,
        half_spread_bps: Decimal::ZERO,
        short_selling: policy,
        ..BacktestConfig::default()
    }
}

fn run_scripted(cfg: &BacktestConfig, actions: Vec<(usize, Side, Decimal)>) -> BacktestReport {
    let mut strategy = ScriptedTrader::new(cfg.instrument.clone(), actions);
    let report = BacktestRunner::run_with_strategy(cfg, &mut strategy).unwrap();
    std::fs::remove_file(&cfg.data_path).unwrap();
    report
}

fn pnl(report: &BacktestReport) -> Decimal {
    report.pnl.parse().unwrap()
}

fn final_qty(report: &BacktestReport, instrument: &InstrumentId) -> Decimal {
    report
        .final_positions
        .iter()
        .find(|position| position.instrument == *instrument)
        .unwrap()
        .qty
        .parse()
        .unwrap()
}

#[test]
fn short_disabled_matches_legacy_rejection() {
    let path = write_flat_csv("disabled", &[100, 100, 100]);
    let cfg = equity_cfg(path, ShortSellingPolicy::default());
    let report = run_scripted(&cfg, vec![(1, Side::Sell, Decimal::TEN)]);

    // Policy off: the default RiskEngine's RejectShort fires with its legacy message and
    // the report carries no short_selling section or parameter echoes.
    assert_eq!(report.fill_count, 0);
    assert_eq!(report.risk_rejection_count, 1);
    assert_eq!(
        report.rejections[0].reason,
        "risk rejected: short selling not allowed for equity"
    );
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("short_selling").is_none());
    assert!(json["parameters"]
        .get("short_selling_margin_model")
        .is_none());
    assert!(json["parameters"]
        .get("short_selling_initial_pct")
        .is_none());
}

/// Borrow-event kinds recorded in a report's `short_selling` section, in order.
fn borrow_event_kinds(report: &BacktestReport) -> Vec<BorrowEventKind> {
    report
        .short_selling
        .as_ref()
        .unwrap()
        .borrow_events
        .iter()
        .map(|event| event.kind)
        .collect()
}

/// Flat +100 PnL scenario shared by the partial/full cover variants: proceeds 1000 minus
/// cover 900, position flat, no fees or borrow cost, ledger fully returned.
fn assert_cover_scenario_economics(report: &BacktestReport) {
    assert_eq!(pnl(report), Decimal::from(100u64));
    assert_eq!(final_qty(report, &example_instrument()), Decimal::ZERO);
    assert_eq!(report.total_fees.parse::<Decimal>().unwrap(), Decimal::ZERO);
    let short = report.short_selling.as_ref().unwrap();
    assert_eq!(short.margin_model, "reg_t_simple");
    assert_eq!(short.initial_pct, "0.5");
    assert_eq!(short.maintenance_pct, "0.3");
    assert_eq!(
        short.total_borrow_cost.parse::<Decimal>().unwrap(),
        Decimal::ZERO
    );
    assert_eq!(
        short.borrow_events.last().unwrap().kind,
        BorrowEventKind::Return
    );
}

#[test]
fn short_open_partial_cover_full_cover_reversal_agree() {
    // Bars: 100, 100, 90, 90, 90. Short 10 on bar 1 fills bar 2 open @100 (+1000).
    // Covers scripted on bar 3 fill bar 4 open @90.
    let prices = [100u64, 100, 90, 90, 90];

    // A: two partial covers (4 then 6) on the same bar.
    let report_partial = run_scripted(
        &equity_cfg(
            write_flat_csv("partial", &prices),
            enabled_policy(unlimited_free_borrow()),
        ),
        vec![
            (1, Side::Sell, Decimal::TEN),
            (3, Side::Buy, Decimal::from(4u64)),
            (3, Side::Buy, Decimal::from(6u64)),
        ],
    );
    // B: one full cover of 10.
    let report_full = run_scripted(
        &equity_cfg(
            write_flat_csv("full", &prices),
            enabled_policy(unlimited_free_borrow()),
        ),
        vec![(1, Side::Sell, Decimal::TEN), (3, Side::Buy, Decimal::TEN)],
    );

    assert_cover_scenario_economics(&report_partial);
    assert_cover_scenario_economics(&report_full);
    assert_eq!(report_partial.pnl, report_full.pnl);
    assert_eq!(
        borrow_event_kinds(&report_partial),
        vec![
            BorrowEventKind::Open,
            BorrowEventKind::Cover,
            BorrowEventKind::Return
        ]
    );

    // Reversal: long 5 -> short 10 -> long 2 at a flat 100 tape nets to zero PnL and the
    // ledger opens only the short portion, then fully returns it.
    let report_reversal = run_scripted(
        &equity_cfg(
            write_flat_csv("reversal", &[100, 100, 100, 100, 100]),
            enabled_policy(unlimited_free_borrow()),
        ),
        vec![
            (1, Side::Buy, Decimal::from(5u64)),
            (2, Side::Sell, Decimal::from(15u64)),
            (3, Side::Buy, Decimal::from(12u64)),
        ],
    );
    assert_eq!(pnl(&report_reversal), Decimal::ZERO);
    assert_eq!(
        final_qty(&report_reversal, &example_instrument()),
        Decimal::from(2u64)
    );
    assert_eq!(
        borrow_event_kinds(&report_reversal),
        vec![BorrowEventKind::Open, BorrowEventKind::Return]
    );
    assert_eq!(report_reversal.fill_count, 3);
}

#[test]
fn shorts_pay_borrow_daily_act360() {
    // 3600 bps annual => 3600/10_000/360 = 0.001/day. Short 10 fills day 2 @100; the
    // accrual clock starts that day and charges 0.001 x 10 x 100 = 1.00 on each of days
    // 3, 4, 5 => 3.00 total. PnL = -3.00 (flat tape).
    let terms = BorrowTerms {
        available_qty: None,
        annual_rate_bps: Decimal::from(3_600u64),
        recalls: Vec::new(),
    };
    let report = run_scripted(
        &equity_cfg(
            write_flat_csv("borrowfee", &[100, 100, 100, 100, 100]),
            enabled_policy(terms),
        ),
        vec![(1, Side::Sell, Decimal::TEN)],
    );
    assert_eq!(pnl(&report), -Decimal::from(3u64));
    let short = report.short_selling.as_ref().unwrap();
    assert_eq!(
        short.total_borrow_cost.parse::<Decimal>().unwrap(),
        Decimal::from(3u64)
    );
    let fees: Vec<Decimal> = report
        .cash_flows
        .iter()
        .filter(|flow| flow.model == "act360_daily_close")
        .map(|flow| flow.amount)
        .collect();
    assert_eq!(fees, vec![-Decimal::ONE, -Decimal::ONE, -Decimal::ONE]);
    let accruals = short
        .borrow_events
        .iter()
        .filter(|event| event.kind == BorrowEventKind::Accrual)
        .count();
    assert_eq!(accruals, 3);
}

#[test]
fn shorts_pay_dividends_on_ex_date() {
    // Short 10 from day 2 @100; $0.50/share dividend ex 2025-01-03 debits 5.00.
    let mut cfg = equity_cfg(
        write_flat_csv("dividend", &[100, 100, 100, 100]),
        enabled_policy(unlimited_free_borrow()),
    );
    cfg.corp_actions = vec![CorpAction {
        id: "div-1".into(),
        instrument: example_instrument(),
        ex_date: time::macros::date!(2025 - 01 - 03),
        kind: CorpActionKind::CashDividend {
            amount_per_share: Decimal::new(5, 1),
        },
    }];
    let report = run_scripted(&cfg, vec![(1, Side::Sell, Decimal::TEN)]);
    assert_eq!(pnl(&report), -Decimal::from(5u64));
    assert_eq!(
        report.corp_action_settlements[0].cash_delta,
        -Decimal::from(5u64)
    );
    assert_eq!(
        report
            .short_selling
            .as_ref()
            .unwrap()
            .dividends_paid_short
            .parse::<Decimal>()
            .unwrap(),
        Decimal::from(5u64)
    );
}

fn equity_meta(base: &str) -> InstrumentMeta {
    let mut meta = InstrumentMeta::spot(base, "USD");
    meta.asset_class = AssetClass::Equity;
    meta
}

/// Two-equity state with L1 marks at `px` and an activated `reg_t_simple` ledger.
fn two_equity_state(cash: Decimal, px: Decimal) -> (GlobalState, InstrumentId, InstrumentId) {
    let aapl = InstrumentId::new("test", "AAPL");
    let msft = InstrumentId::new("test", "MSFT");
    let instruments = HashMap::from([
        (aapl.clone(), equity_meta("AAPL")),
        (msft.clone(), equity_meta("MSFT")),
    ]);
    let balances = HashMap::from([(Asset::new("USD"), cash)]);
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
    let model = ShortMarginModel::default();
    state
        .short
        .activate(model.name(), model.initial_pct(), model.maintenance_pct());
    for instrument in [&aapl, &msft] {
        state.apply_market(&MarketEvent::BookL1 {
            instrument: instrument.clone(),
            ts: datetime!(2025-01-02 14:30:00 UTC),
            bid: px,
            ask: px,
            provenance: None,
        });
    }
    (state, aapl, msft)
}

fn market_intent(instrument: &InstrumentId, side: Side, qty: Decimal) -> OrderIntent {
    OrderIntent {
        instrument: instrument.clone(),
        side,
        order_type: OrderType::Market,
        price: None,
        stop_price: None,
        qty,
        client_order_id: None,
        oco_group: None,
        source: OrderIntentSource::User,
        time_in_force: Default::default(),
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    }
}

fn apply_all(state: &mut GlobalState, events: athenas_pallas::execution::AccountEvents) {
    for event in events {
        state.apply_account(&event);
    }
}

/// Policy-enabled paper gateway with zero fees/slippage and free unlimited AAPL borrow.
fn short_gateway() -> PaperExecution {
    let mut policy = ShortSellingPolicy {
        enabled: true,
        ..ShortSellingPolicy::default()
    };
    policy
        .borrow
        .insert(InstrumentId::new("test", "AAPL"), unlimited_free_borrow());
    PaperExecution::new(PaperConfig {
        fee_bps: Decimal::ZERO,
        market_slippage_bps: Decimal::ZERO,
        short_selling: policy,
        ..PaperConfig::default()
    })
}

#[test]
fn restricted_proceeds_reduce_buying_power() {
    // Cash 500 @px 100: shorting 10 AAPL needs free collateral 0.5 x 10 x 100 = 500 (ok,
    // exactly). Post-fill: cash 1500, restricted 1000.
    let (mut state, aapl, msft) = two_equity_state(Decimal::from(500u64), Decimal::from(100u64));
    let exec = short_gateway();
    let events = exec
        .place_market(&state, &market_intent(&aapl, Side::Sell, Decimal::TEN))
        .unwrap();
    apply_all(&mut state, events);
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied().unwrap(),
        Decimal::from(1_500u64)
    );
    state.debug_assert_reconciled();

    // Raw quote 1500 would afford a 600 MSFT buy, but buying power is
    // 1500 - 1000 restricted = 500 < 600 => rejected.
    let error = exec
        .place_market(
            &state,
            &market_intent(&msft, Side::Buy, Decimal::from(6u64)),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("net of restricted short proceeds"),
        "{error}"
    );

    // A 500 buy fits the remaining power; a cover buy may spend this row's restricted
    // proceeds (power = 1000 - 1000 + released 1000 = 1000 >= 1000).
    let events = exec
        .place_market(
            &state,
            &market_intent(&msft, Side::Buy, Decimal::from(5u64)),
        )
        .unwrap();
    apply_all(&mut state, events);
    let events = exec
        .place_market(&state, &market_intent(&aapl, Side::Buy, Decimal::TEN))
        .unwrap();
    apply_all(&mut state, events);
    state.debug_assert_reconciled();
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied().unwrap(),
        Decimal::ZERO
    );
    let aapl_ix = state.registry.index_of(&aapl).unwrap().0;
    assert_eq!(state.short.borrowed_qty(aapl_ix), Decimal::ZERO);
    assert_eq!(state.short.restricted_total(), Decimal::ZERO);
}

#[test]
fn no_borrow_fails_closed() {
    // Policy enabled but no borrow entry for the instrument and no general collateral:
    // the fill gate rejects with an execution rejection naming the instrument.
    let policy = ShortSellingPolicy {
        enabled: true,
        ..ShortSellingPolicy::default()
    };
    let report = run_scripted(
        &equity_cfg(write_flat_csv("noborrow", &[100, 100, 100]), policy),
        vec![(1, Side::Sell, Decimal::TEN)],
    );
    assert_eq!(report.fill_count, 0);
    assert_eq!(report.execution_rejection_count, 1);
    assert_eq!(
        report.rejections[0].reason,
        "execution rejected: no borrow available for test:EXAMPLE"
    );
}

#[test]
fn borrow_availability_cap_enforced() {
    // Only 8 shares available: a 10-share short is rejected at the fill gate; a later
    // 5-share short passes.
    let terms = BorrowTerms {
        available_qty: Some(Decimal::from(8u64)),
        annual_rate_bps: Decimal::ZERO,
        recalls: Vec::new(),
    };
    let report = run_scripted(
        &equity_cfg(
            write_flat_csv("cap", &[100, 100, 100, 100]),
            enabled_policy(terms),
        ),
        vec![
            (1, Side::Sell, Decimal::TEN),
            (2, Side::Sell, Decimal::from(5u64)),
        ],
    );
    assert_eq!(report.fill_count, 1);
    assert_eq!(report.execution_rejection_count, 1);
    assert!(
        report.rejections[0]
            .reason
            .contains("borrow availability exhausted for test:EXAMPLE"),
        "{}",
        report.rejections[0].reason
    );
    assert_eq!(
        final_qty(&report, &example_instrument()),
        -Decimal::from(5u64)
    );
}

#[test]
fn recall_forces_buyin_at_market() {
    // Short 10 from day 2 @100; lender recalls 6 shares on 2025-01-04. The sweep
    // synthesizes a ForcedBuyIn market buy of 6 @100, leaving 4 short. Flat tape => 0 PnL.
    let terms = BorrowTerms {
        available_qty: None,
        annual_rate_bps: Decimal::ZERO,
        recalls: vec![BorrowRecall {
            date: time::macros::date!(2025 - 01 - 04),
            qty: Decimal::from(6u64),
        }],
    };
    let report = run_scripted(
        &equity_cfg(
            write_flat_csv("recall", &[100, 100, 100, 100, 100]),
            enabled_policy(terms),
        ),
        vec![(1, Side::Sell, Decimal::TEN)],
    );
    assert_eq!(pnl(&report), Decimal::ZERO);
    assert_eq!(
        final_qty(&report, &example_instrument()),
        -Decimal::from(4u64)
    );
    assert_eq!(report.fill_count, 2);
    assert_eq!(report.fills[1].side, Side::Buy);
    assert_eq!(
        report.fills[1].qty.parse::<Decimal>().unwrap(),
        Decimal::from(6u64)
    );
    assert_eq!(
        report.fills[1].price.parse::<Decimal>().unwrap(),
        Decimal::from(100u64)
    );
    let short = report.short_selling.as_ref().unwrap();
    assert_eq!(short.forced_buyins, 1);
    let kinds: Vec<BorrowEventKind> = short.borrow_events.iter().map(|event| event.kind).collect();
    assert_eq!(
        kinds,
        vec![
            BorrowEventKind::Open,
            BorrowEventKind::Recall,
            BorrowEventKind::Cover,
            BorrowEventKind::ForcedBuyIn
        ]
    );
}

#[test]
fn maintenance_breach_liquidates_largest_shortfall_first_deterministically() {
    // Both rows shorted 10 @100 (restricted 1000 each) with 100 free cash. Marks move to
    // AAPL 120, MSFT 90. Shared free term F = 2100 - 2000 = 100.
    //   AAPL: equity = 1000 - 1200 + 100 = -100 < 0.3 x 1200 = 360 -> shortfall 460
    //   MSFT: equity = 1000 -  900 + 100 =  200 < 0.3 x  900 = 270 -> shortfall  70
    // Sweep covers AAPL first (largest shortfall), which drains F to -100 and leaves MSFT
    // still deficient (1000 - 900 - 100 = 0 < 270), so MSFT covers second.
    let (mut state, aapl, msft) = two_equity_state(Decimal::from(100u64), Decimal::from(100u64));
    let mut policy = ShortSellingPolicy {
        enabled: true,
        ..ShortSellingPolicy::default()
    };
    policy.borrow.insert(aapl.clone(), unlimited_free_borrow());
    policy.borrow.insert(msft.clone(), unlimited_free_borrow());
    // Seed both shorts directly through the account-fill choke point (the 100 free cash is
    // deliberately below the initial requirement so the marks below breach maintenance).
    for (instrument, base) in [(&aapl, "AAPL"), (&msft, "MSFT")] {
        state.last_event_ts = Some(datetime!(2025-01-02 14:30:00 UTC));
        state.apply_account(&athenas_pallas::events::AccountEvent::Fill {
            order_id: athenas_pallas::events::OrderId::from_venue_u64(1),
            instrument: instrument.clone(),
            side: Side::Sell,
            price: Decimal::from(100u64),
            qty: Decimal::TEN,
            fee: Decimal::ZERO,
            fee_asset: Asset::new("USD"),
            client_order_id: None,
            oco_group: None,
            strategy_id: None,
            simulation_model: None,
            fee_schedule: None,
            participation_model: None,
            leg_group: None,
        });
        state.apply_balance_delta(&Asset::new(base), -Decimal::TEN);
        state.apply_balance_delta(&Asset::new("USD"), Decimal::from(1_000u64));
    }
    state.debug_assert_reconciled();
    assert_eq!(state.short.restricted_total(), Decimal::from(2_000u64));

    // Re-mark: AAPL 120, MSFT 90.
    for (instrument, px) in [(&aapl, 120u64), (&msft, 90u64)] {
        state.apply_market(&MarketEvent::BookL1 {
            instrument: instrument.clone(),
            ts: datetime!(2025-01-03 14:30:00 UTC),
            bid: Decimal::from(px),
            ask: Decimal::from(px),
            provenance: None,
        });
    }

    apply_short_lifecycle(&mut state, datetime!(2025-01-03 21:00:00 UTC), &policy);
    state.debug_assert_reconciled();

    let liquidation_fills: Vec<_> = state
        .fill_log
        .iter()
        .filter(|fill| fill.simulation_model.as_deref() == Some(SHORT_LIQUIDATION_SIMULATION_MODEL))
        .collect();
    assert_eq!(liquidation_fills.len(), 2);
    // Largest shortfall first: AAPL (460) before MSFT (70).
    assert_eq!(liquidation_fills[0].instrument, aapl);
    assert_eq!(liquidation_fills[0].price, "120");
    assert_eq!(liquidation_fills[1].instrument, msft);
    assert_eq!(liquidation_fills[1].price, "90");
    for instrument in [&aapl, &msft] {
        assert_eq!(state.position_qty(instrument), Decimal::ZERO);
        let ix = state.registry.index_of(instrument).unwrap().0;
        assert_eq!(state.short.borrowed_qty(ix), Decimal::ZERO);
    }
    assert_eq!(state.short.restricted_total(), Decimal::ZERO);
    // Cash: 2100 - 1200 (AAPL cover) - 900 (MSFT cover) = 0.
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied().unwrap(),
        Decimal::ZERO
    );
}

#[test]
fn final_flatten_returns_borrow_and_releases_proceeds() {
    // Short 10 AAPL @100 with 600 cash (free collateral 600 >= 500), then Flatten: the
    // engine buys 10 back @100, returning the borrow and releasing all restricted
    // proceeds; cash returns to 600.
    let (mut state, aapl, _) = two_equity_state(Decimal::from(600u64), Decimal::from(100u64));
    let exec = short_gateway();
    let events = exec
        .place_market(&state, &market_intent(&aapl, Side::Sell, Decimal::TEN))
        .unwrap();
    apply_all(&mut state, events);
    let aapl_ix = state.registry.index_of(&aapl).unwrap().0;
    assert_eq!(state.short.borrowed_qty(aapl_ix), Decimal::TEN);

    let mut strategy = ScriptedTrader::new(aapl.clone(), Vec::new());
    let risk = RiskEngine::new(vec![Box::new(PauseCheck)]);
    let mut intents = Vec::new();
    dispatch_event_sync(
        &mut state,
        &mut strategy,
        &risk,
        &exec,
        Event::Control(ControlEvent::Flatten),
        &mut intents,
    )
    .unwrap();
    state.debug_assert_reconciled();

    assert_eq!(state.position_qty(&aapl), Decimal::ZERO);
    assert_eq!(state.short.borrowed_qty(aapl_ix), Decimal::ZERO);
    assert_eq!(state.short.restricted_total(), Decimal::ZERO);
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied().unwrap(),
        Decimal::from(600u64)
    );
    assert_eq!(
        state.short.events.last().unwrap().kind,
        BorrowEventKind::Return
    );
}

#[test]
fn accounting_conserves_cash_plus_positions_through_short_lifecycle() {
    // Tape: 100, 100, 95, 95, 90. Short 10 fills day 2 @100 (+1000). Dividend $0.50 ex
    // day 3 (-5). Borrow 3600 bps: 0.001 x 10 x 95 = 0.95 charged on days 3 and 4 (the
    // day-5 cover lands at the open, before that day's accrual sweep sees any borrow).
    // Cover 10 fills day 5 open @90 (-900).
    // Final cash = 10000 + 1000 - 5 - 0.95 - 0.95 - 900 = 10093.10; flat => PnL 93.10.
    let terms = BorrowTerms {
        available_qty: None,
        annual_rate_bps: Decimal::from(3_600u64),
        recalls: Vec::new(),
    };
    let mut cfg = equity_cfg(
        write_flat_csv("conserve", &[100, 100, 95, 95, 90]),
        enabled_policy(terms),
    );
    cfg.corp_actions = vec![CorpAction {
        id: "div-1".into(),
        instrument: example_instrument(),
        ex_date: time::macros::date!(2025 - 01 - 03),
        kind: CorpActionKind::CashDividend {
            amount_per_share: Decimal::new(5, 1),
        },
    }];
    let report = run_scripted(
        &cfg,
        vec![(1, Side::Sell, Decimal::TEN), (4, Side::Buy, Decimal::TEN)],
    );

    let expected_pnl = Decimal::new(9310, 2); // 93.10
    assert_eq!(pnl(&report), expected_pnl);
    assert_eq!(final_qty(&report, &example_instrument()), Decimal::ZERO);

    // Conservation: initial cash + fill cash deltas + non-fill cash flows == final equity.
    let initial = Decimal::from(10_000u64);
    let fill_cash: Decimal = report
        .fills
        .iter()
        .map(|fill| {
            let px: Decimal = fill.price.parse().unwrap();
            let qty: Decimal = fill.qty.parse().unwrap();
            let fee: Decimal = fill.fee.parse().unwrap();
            let signed = match fill.side {
                Side::Sell => px * qty,
                Side::Buy => -(px * qty),
            };
            signed - fee
        })
        .sum();
    let flow_cash: Decimal = report.cash_flows.iter().map(|flow| flow.amount).sum();
    let final_equity = report.equity_curve.last().unwrap().equity_quote;
    assert_eq!(initial + fill_cash + flow_cash, final_equity);
    assert_eq!(final_equity, initial + expected_pnl);

    let short = report.short_selling.as_ref().unwrap();
    assert_eq!(
        short.total_borrow_cost.parse::<Decimal>().unwrap(),
        Decimal::new(190, 2) // 1.90
    );
    assert_eq!(
        short.dividends_paid_short.parse::<Decimal>().unwrap(),
        Decimal::from(5u64)
    );
    let kinds: Vec<BorrowEventKind> = short.borrow_events.iter().map(|event| event.kind).collect();
    assert_eq!(
        kinds,
        vec![
            BorrowEventKind::Open,
            BorrowEventKind::Accrual,
            BorrowEventKind::Accrual,
            BorrowEventKind::Return
        ]
    );
}
