//! Short-option margin (`premium_plus_pct_underlying`), covered/secured structure
//! recognition, defined-risk verticals, and the NAMED multi-leg policies. Every expected
//! number is hand-computed in the test body.

use athenas_pallas::backtest::lifecycle::apply_bar_lifecycle;
use athenas_pallas::dispatch_event_sync;
use athenas_pallas::events::{Event, MarketEvent, OrderIntent, OrderType, Side};
use athenas_pallas::execution::{
    MultiLegPolicy, OptionsPolicy, PaperConfig, PaperExecution, ShortOptionMarginModel,
    SyncExecutionGateway,
};
use athenas_pallas::instrument::{
    Asset, InstrumentId, InstrumentMeta, InstrumentRegistry, OptionContractMeta,
    OptionExerciseStyle, OptionKind, OptionSettlement,
};
use athenas_pallas::risk::RiskEngine;
use athenas_pallas::state::GlobalState;
use rust_decimal::Decimal;
use std::collections::HashMap;
use time::macros::datetime;
use time::OffsetDateTime;

const NOW: OffsetDateTime = datetime!(2024-06-03 15:00:00 UTC);
const EXPIRY: OffsetDateTime = datetime!(2024-06-21 20:00:00 UTC);

/// One option leg on the shared `test:SPY` underlying (physical, 100 shares/contract,
/// unless overridden).
struct Leg {
    symbol: &'static str,
    kind: OptionKind,
    strike: u64,
    settlement: OptionSettlement,
    deliverable: Option<u64>,
    qty: Decimal,
    mark: Decimal,
}

impl Leg {
    fn physical(symbol: &'static str, kind: OptionKind, strike: u64, qty: Decimal) -> Self {
        Self {
            symbol,
            kind,
            strike,
            settlement: OptionSettlement::Physical,
            deliverable: Some(100),
            qty,
            mark: Decimal::from(5u64),
        }
    }

    fn cash(symbol: &'static str, kind: OptionKind, strike: u64, qty: Decimal) -> Self {
        Self {
            settlement: OptionSettlement::Cash,
            deliverable: None,
            ..Self::physical(symbol, kind, strike, qty)
        }
    }

    fn contract(&self, underlying: &InstrumentId) -> OptionContractMeta {
        OptionContractMeta {
            contract_multiplier: Decimal::from(100u64),
            tick_size: Decimal::new(1, 2),
            margin_initial_rate: None,
            expiry: "2024-06-21".into(),
            expiry_ts: EXPIRY,
            exercise_style: OptionExerciseStyle::European,
            settlement: self.settlement,
            deliverable_qty: self.deliverable.map(Decimal::from),
            premium_currency: Asset::new("USD"),
            auto_exercise_threshold: Decimal::new(1, 2),
            kind: self.kind,
            strike: Decimal::from(self.strike),
            underlying: underlying.clone(),
            effective_ts: OffsetDateTime::UNIX_EPOCH,
            provenance: "test".into(),
        }
    }
}

fn spy() -> InstrumentId {
    InstrumentId::new("test", "SPY")
}

fn id(symbol: &str) -> InstrumentId {
    InstrumentId::new("test", symbol)
}

/// Margin model with the documented defaults a = 0.20, b = 0.10.
fn margin_model() -> ShortOptionMarginModel {
    ShortOptionMarginModel::default()
}

/// Paper gateway with zero costs and the short-option margin model active.
fn gateway() -> PaperExecution {
    PaperExecution::new(PaperConfig {
        fee_bps: Decimal::ZERO,
        market_slippage_bps: Decimal::ZERO,
        options: OptionsPolicy {
            short_margin: Some(margin_model()),
            ..OptionsPolicy::default()
        },
        ..PaperConfig::default()
    })
}

/// State with SPY marked at `underlying_px`, `spy_shares` held, `usd` cash, and legs
/// (positions mirrored into base balances; every row marked at NOW).
fn strategies_state(underlying_px: u64, spy_shares: u64, usd: u64, legs: &[Leg]) -> GlobalState {
    let underlying = spy();
    let mut map = HashMap::from([(underlying.clone(), InstrumentMeta::spot("SPY", "USD"))]);
    for leg in legs {
        map.insert(
            id(leg.symbol),
            InstrumentMeta::option_meta(leg.symbol, "USD", leg.contract(&underlying)),
        );
    }
    let mut balances = HashMap::from([
        (Asset::new("USD"), Decimal::from(usd)),
        (Asset::new("SPY"), Decimal::from(spy_shares)),
    ]);
    for leg in legs {
        balances.insert(Asset::new(leg.symbol), leg.qty);
    }
    let mut state = GlobalState::new(InstrumentRegistry::from_instruments(map), balances);
    let spy_ix = state.registry.index_of(&underlying).unwrap().0;
    state.positions[spy_ix] = Decimal::from(spy_shares);
    let px = Decimal::from(underlying_px);
    state.l1[spy_ix] = Some((NOW, px, px));
    for leg in legs {
        let ix = state.registry.index_of(&id(leg.symbol)).unwrap().0;
        state.positions[ix] = leg.qty;
        state.l1[ix] = Some((NOW, leg.mark, leg.mark));
    }
    state.last_event_ts = Some(NOW);
    state.synthetic_half_spread_bps = Decimal::ZERO;
    state
}

fn sell(instrument: InstrumentId, qty: u64) -> OrderIntent {
    OrderIntent {
        instrument,
        side: Side::Sell,
        order_type: OrderType::Market,
        price: None,
        stop_price: None,
        qty: Decimal::from(qty),
        client_order_id: None,
        oco_group: None,
        source: athenas_pallas::events::OrderIntentSource::User,
        time_in_force: Default::default(),
        reduce_only: false,
        strategy_id: None,
        leg_group: None,
        net_limit: None,
    }
}

fn buy(instrument: InstrumentId, qty: u64) -> OrderIntent {
    OrderIntent {
        side: Side::Buy,
        ..sell(instrument, qty)
    }
}

fn apply_all(state: &mut GlobalState, events: athenas_pallas::execution::AccountEvents) {
    for event in events {
        state.apply_account(&event);
    }
}

#[test]
fn covered_call_requires_no_margin_and_reserves_underlying() {
    // 100 SPY shares cover one physical call (100 shares/contract): the sale passes with
    // only 10 USD cash, where naked margin would need max(0.2x100 - 10, 0.1x100) x 100
    // = 1000 per contract.
    let legs = [Leg::physical(
        "CALL110",
        OptionKind::Call,
        110,
        Decimal::ZERO,
    )];
    let gateway = gateway();
    let mut state = strategies_state(100, 100, 10, &legs);
    let events = gateway
        .place_market(&state, &sell(id("CALL110"), 1))
        .unwrap();
    apply_all(&mut state, events);
    let call_ix = state.registry.index_of(&id("CALL110")).unwrap().0;
    assert_eq!(state.positions[call_ix], Decimal::NEGATIVE_ONE);

    // The reservation prevents double-cover: a second covered contract has no underlying
    // left, and 10 USD cannot carry the 1000 naked requirement.
    let error = gateway
        .place_market(&state, &sell(id("CALL110"), 1))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("insufficient short-option collateral"),
        "{error}"
    );
    assert!(error.contains("premium_plus_pct_underlying"), "{error}");

    // Nor can the reserved shares themselves be sold out from under the short call.
    let error = gateway
        .place_market(&state, &sell(spy(), 100))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("net of option collateral reservations"),
        "{error}"
    );
}

#[test]
fn cash_secured_put_restricts_cash() {
    // Short 1 physical put struck 100 (100 shares/contract) with 10_000 cash: the put is
    // cash-secured by strike x deliverable = 10_000 restricted cash, NOT naked margin
    // (which would be only max(0.2x100 - 0, 0.1x100) x 100 = 2000).
    let legs = [Leg::physical("PUT100", OptionKind::Put, 100, Decimal::ZERO)];
    let gateway = gateway();
    let mut state = strategies_state(100, 0, 10_000, &legs);
    let events = gateway
        .place_market(&state, &sell(id("PUT100"), 1))
        .unwrap();
    apply_all(&mut state, events);
    // Premium 5 x 100 multiplier = +500 cash.
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied(),
        Some(Decimal::from(10_500u64))
    );

    // Free cash is 10_500 - 10_000 restricted = 500: a 5_000 SPY purchase must fail. Had
    // the put carried only the 2_000 naked margin, 8_500 would have been free.
    let error = gateway
        .place_market(&state, &buy(spy(), 50))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("insufficient quote balance net of option collateral"),
        "{error}"
    );
    // A purchase inside the free 500 still passes (4 shares x 100 = 400).
    assert!(gateway.place_market(&state, &buy(spy(), 4)).is_ok());
}

#[test]
fn bull_call_vertical_margin_is_max_loss() {
    // Long 1 CALL100, short 1 CALL110, SPY at 200: the vertical is defined-risk, margin =
    // strike diff x mult = 10 x 100 = 1000 (model max_loss_of_structure). Naked margin at
    // U = 200 would be 0.2 x 200 x 100 = 4000, so 1000 cash proves the structural model.
    let legs = [
        Leg::cash("CALL100", OptionKind::Call, 100, Decimal::ONE),
        Leg::cash("CALL110", OptionKind::Call, 110, Decimal::ZERO),
    ];
    let gateway = gateway();
    let mut funded = strategies_state(200, 0, 1_000, &legs);
    let events = gateway
        .place_market(&funded, &sell(id("CALL110"), 1))
        .unwrap();
    apply_all(&mut funded, events);
    let short_ix = funded.registry.index_of(&id("CALL110")).unwrap().0;
    assert_eq!(funded.positions[short_ix], Decimal::NEGATIVE_ONE);

    // One dollar short of the max loss fails closed.
    let underfunded = strategies_state(200, 0, 999, &legs);
    let error = gateway
        .place_market(&underfunded, &sell(id("CALL110"), 1))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("insufficient short-option collateral"),
        "{error}"
    );
}

#[test]
fn short_option_margin_hand_computed() {
    // Naked cash call struck 110 with SPY at 100 (OTM by 10), a = 0.20, b = 0.10:
    // per contract = max(0.2 x 100 - 10, 0.1 x 100) x 100 = max(10, 10) x 100 = 1000.
    // Selling 2 requires 2000 free cash (premium excluded from both sides).
    let legs = [Leg::cash("CALL110", OptionKind::Call, 110, Decimal::ZERO)];
    let gateway = gateway();
    let mut funded = strategies_state(100, 0, 2_000, &legs);
    let events = gateway
        .place_market(&funded, &sell(id("CALL110"), 2))
        .unwrap();
    apply_all(&mut funded, events);
    let ix = funded.registry.index_of(&id("CALL110")).unwrap().0;
    assert_eq!(funded.positions[ix], Decimal::from(-2i64));

    let underfunded = strategies_state(100, 0, 1_999, &legs);
    assert!(gateway
        .place_market(&underfunded, &sell(id("CALL110"), 2))
        .is_err());

    // Missing [options] margin params: current behavior preserved (fail closed with the
    // plain spot rejection).
    let bare = PaperExecution::new(PaperConfig {
        fee_bps: Decimal::ZERO,
        market_slippage_bps: Decimal::ZERO,
        ..PaperConfig::default()
    });
    let error = bare
        .place_market(
            &strategies_state(100, 0, 1_000_000, &legs),
            &sell(id("CALL110"), 1),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("insufficient base balance"), "{error}");

    // Maintenance: SPY rallies to 130 -> requirement max(0.2x130 - 0, 0.1x130) x 100 x 2
    // = 5200 against 2000 + 1000 premium cash -> breach -> forced cover through the fill
    // path ("short_option_liquidation").
    let spy_ix = funded.registry.index_of(&spy()).unwrap().0;
    funded.l1[spy_ix] = Some((NOW, Decimal::from(130u64), Decimal::from(130u64)));
    let policy = OptionsPolicy {
        short_margin: Some(margin_model()),
        ..OptionsPolicy::default()
    };
    apply_bar_lifecycle(&mut funded, NOW, &policy);
    assert_eq!(funded.positions[ix], Decimal::ZERO, "forced cover flattens");
    assert!(funded
        .fill_log
        .iter()
        .any(|fill| fill.simulation_model.as_deref() == Some("short_option_liquidation")));
}

/// Emits the given intents on the first bar event.
struct OneShot(Vec<OrderIntent>);

impl athenas_pallas::strategy::Strategy for OneShot {
    fn on_event(
        &mut self,
        _: &athenas_pallas::strategy::StrategyContext<'_>,
        event: &Event,
        out: &mut Vec<OrderIntent>,
    ) {
        if matches!(event, Event::Market(MarketEvent::Bar { .. })) {
            out.append(&mut self.0);
        }
    }
}

fn bar_event(instrument: InstrumentId, px: u64) -> Event {
    let px = Decimal::from(px);
    Event::Market(MarketEvent::Bar {
        instrument,
        ts: NOW,
        open: px,
        high: px,
        low: px,
        close: px,
        volume: Decimal::from(100u64),
    })
}

fn leg(mut intent: OrderIntent, group: &str) -> OrderIntent {
    intent.leg_group = Some(group.into());
    intent
}

/// Submit `intents` on a SPY bar under `risk`, then release each named leg instrument
/// with its own bar at mark 5 (the next-bar-open contract).
fn submit_and_release(
    state: &mut GlobalState,
    risk: &RiskEngine,
    intents: Vec<OrderIntent>,
    release: &[&str],
) {
    let exec = gateway();
    let mut strategy = OneShot(intents);
    let mut scratch = Vec::new();
    dispatch_event_sync(
        state,
        &mut strategy,
        risk,
        &exec,
        bar_event(spy(), 100),
        &mut scratch,
    )
    .unwrap();
    for symbol in release {
        dispatch_event_sync(
            state,
            &mut strategy,
            risk,
            &exec,
            bar_event(id(symbol), 5),
            &mut scratch,
        )
        .unwrap();
    }
}

#[test]
fn straddle_and_strangle_per_leg_fills_under_sequential_policy() {
    // Buy a straddle (call + put, same strike) under the default sequential policy: each
    // leg fills independently at its own market and carries the group id for attribution.
    let legs = [
        Leg::cash("CALL100", OptionKind::Call, 100, Decimal::ZERO),
        Leg::cash("PUT100", OptionKind::Put, 100, Decimal::ZERO),
        Leg::cash("CALL110", OptionKind::Call, 110, Decimal::ZERO),
        Leg::cash("PUT90", OptionKind::Put, 90, Decimal::ZERO),
    ];
    let mut state = strategies_state(100, 0, 100_000, &legs);
    let intents = vec![
        leg(buy(id("CALL100"), 1), "straddle-1"),
        leg(buy(id("PUT100"), 1), "straddle-1"),
        leg(buy(id("CALL110"), 1), "strangle-1"),
        leg(buy(id("PUT90"), 1), "strangle-1"),
    ];
    // Accepted bar orders release on each leg instrument's next market update.
    submit_and_release(
        &mut state,
        &RiskEngine::default(),
        intents,
        &["CALL100", "PUT100", "CALL110", "PUT90"],
    );
    // Four per-leg fills at each leg's own mark (5), each stamped with its group.
    let groups: Vec<Option<String>> = state
        .fill_log
        .iter()
        .map(|fill| fill.leg_group.clone())
        .collect();
    assert_eq!(
        groups,
        vec![
            Some("straddle-1".to_string()),
            Some("straddle-1".to_string()),
            Some("strangle-1".to_string()),
            Some("strangle-1".to_string()),
        ]
    );
    assert!(state
        .fill_log
        .iter()
        .all(|fill| fill.price == "5" && fill.qty == "1"));
    // Per-leg accounting: 4 x 5 x 100 = 2000 premium paid.
    assert_eq!(
        state.balances.get(&Asset::new("USD")).copied(),
        Some(Decimal::from(98_000u64))
    );
}

#[test]
fn all_or_none_net_debit_rejects_partial_structures() {
    // Under all_or_none_net_debit, a group with an unpriceable leg rejects ALL legs with
    // one rejection record per leg sharing the group.
    let legs = [
        Leg::cash("CALL100", OptionKind::Call, 100, Decimal::ZERO),
        Leg::cash("PUT100", OptionKind::Put, 100, Decimal::ZERO),
    ];
    let mut state = strategies_state(100, 0, 100_000, &legs);
    let unmarked_ix = state.registry.index_of(&id("PUT100")).unwrap().0;
    state.l1[unmarked_ix] = None;
    let risk = RiskEngine::default().with_multi_leg(MultiLegPolicy::AllOrNoneNetDebit);
    let intents = vec![
        leg(buy(id("CALL100"), 1), "straddle-1"),
        leg(buy(id("PUT100"), 1), "straddle-1"),
    ];
    submit_and_release(&mut state, &risk, intents, &[]);
    assert!(state.fill_log.is_empty(), "no partial structure fills");
    assert_eq!(state.rejection_log.len(), 2, "one rejection per leg");
    for rejection in &state.rejection_log {
        assert!(
            rejection.reason.contains("has no current mark"),
            "{}",
            rejection.reason
        );
    }

    // A priced group whose net debit exceeds its net_limit is also rejected whole:
    // net debit = (5 + 5) x 100 = 1000 > limit 900.
    let mut capped = strategies_state(100, 0, 100_000, &legs);
    let mut call_leg = leg(buy(id("CALL100"), 1), "straddle-2");
    call_leg.net_limit = Some(Decimal::from(900u64));
    let intents = vec![call_leg, leg(buy(id("PUT100"), 1), "straddle-2")];
    submit_and_release(&mut capped, &risk, intents, &[]);
    assert!(capped.fill_log.is_empty());
    assert_eq!(capped.rejection_log.len(), 2);
    assert!(capped.rejection_log[0]
        .reason
        .contains("net debit 1000 exceeds net_limit 900"));

    // The same group inside the limit fills both legs.
    let mut allowed = strategies_state(100, 0, 100_000, &legs);
    let mut call_leg = leg(buy(id("CALL100"), 1), "straddle-3");
    call_leg.net_limit = Some(Decimal::from(1_000u64));
    let intents = vec![call_leg, leg(buy(id("PUT100"), 1), "straddle-3")];
    submit_and_release(&mut allowed, &risk, intents, &["CALL100", "PUT100"]);
    assert_eq!(allowed.fill_log.len(), 2);
    assert!(allowed
        .fill_log
        .iter()
        .all(|fill| fill.leg_group.as_deref() == Some("straddle-3")));
}
