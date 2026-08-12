//! Scheduled cash flows during replay: perp funding, bond coupons, option exercise.

use rust_decimal::Decimal;
use time::{Month, OffsetDateTime};

use super::economics::{
    DecimalSeries, EconomicsRuntime, FUTURES_EXPIRY_CASH_SIMULATION_MODEL,
    FUTURES_EXPIRY_MARK_MODEL, LIQUIDATION_FEE_MODEL, PERP_FUNDING_CONSTANT_MODEL,
    PERP_FUNDING_HISTORICAL_MODEL,
};
use crate::events::{AccountEvent, OrderId, Side};
use crate::execution::{OptionsPolicy, ShortSellingPolicy};
use crate::instrument::pricing::{apply_perp_funding, bond_coupon_cash, maintenance_margin};
use crate::instrument::{AssetClass, InstrumentId, InstrumentMeta};
use crate::state::options::{
    apply_scheduled_assignments, liquidate_short_option_maintenance, settle_option_at_expiry,
    SettledClose,
};
use crate::state::{BorrowEventKind, CashFlowKind, CashFlowRecord, GlobalState};

/// Default 8h perpetual funding rate when not configured on meta (0.01%).
pub fn default_perp_funding_rate_8h() -> Decimal {
    Decimal::new(1, 4)
}

/// Simulation model stamped on fill-log rows written by margin liquidation.
pub const MARGIN_LIQUIDATION_SIMULATION_MODEL: &str = "margin_liquidation";

/// Pricing model for derivative forced liquidation: the position closes at the current mid.
pub const MID_PRICE_LIQUIDATION_MODEL: &str = "mid_price_liquidation";

/// Simulation model stamped on fill-log rows written by equity-short maintenance liquidation.
pub const SHORT_LIQUIDATION_SIMULATION_MODEL: &str = "short_liquidation";

/// Day-count convention for daily borrow-fee accrual: actual/360 charged once per elapsed
/// UTC calendar day against the short market value at that day's close mark.
pub const BORROW_ACCRUAL_MODEL: &str = "act360_daily_close";

/// Perpetual funding settles on the standard 00:00 / 08:00 / 16:00 UTC schedule.
///
/// A bar is a funding boundary when its timestamp lands exactly on one of those hours. Daily
/// (00:00) bars therefore settle once per day; intraday bars hit all three windows. This replaces
/// the previous (incorrect) every-bar accrual, which over-charged high-frequency replays.
fn is_funding_time(ts: OffsetDateTime) -> bool {
    matches!(ts.hour(), 0 | 8 | 16) && ts.minute() == 0 && ts.second() == 0
}

/// Apply funding, coupons, scheduled option assignments, and expiry settlement after a bar
/// at `ts`, with no run-level economics configured (constant funding default, no daily
/// settlement). Kept as the stable entry point for callers without an
/// [`EconomicsRuntime`]; the runner uses [`apply_bar_lifecycle_with_economics`].
pub fn apply_bar_lifecycle(state: &mut GlobalState, ts: OffsetDateTime, options: &OptionsPolicy) {
    apply_bar_lifecycle_with_economics(
        state,
        ts,
        options,
        &mut EconomicsRuntime::disabled(state.registry.len()),
    )
    .expect("lifecycle without configured economics sources has no error paths");
}

/// [`apply_bar_lifecycle`] plus run-level economics: historical funding series, dated
/// futures expiry settlement, then the daily variation-margin / FX-financing step. Errors
/// only when a configured source cannot serve (both economics modes fail the run).
pub fn apply_bar_lifecycle_with_economics(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    options: &OptionsPolicy,
    economics: &mut EconomicsRuntime,
) -> crate::Result<()> {
    apply_scheduled_assignments(state, ts, &options.assignments);
    // Only Future/Perpetual/Bond/Option rows can produce lifecycle work (liquidation
    // checks and scheduled cash flows); every other class was a per-row no-op in the old
    // full-registry scan. The run-scoped plan lists exactly those rows (ascending, the
    // same visit order) with metadata cloned once per run instead of once per row per bar.
    let plan = state.lifecycle_plan();
    for (ix, meta) in &plan.rows {
        let ix = *ix;
        let Some(mid) = state.mid_or_last_ix(ix) else {
            continue;
        };
        let position = state.positions.get(ix).copied().unwrap_or(Decimal::ZERO);
        if let Some(shortfall) = liquidation_shortfall(state, ix, meta, mid, position) {
            liquidate_position(state, ts, ix, meta, mid, shortfall);
            continue;
        }
        apply_scheduled_cash_flow(state, ts, ix, meta, mid, position, economics)?;
    }
    if let Some(model) = &options.short_margin {
        liquidate_short_option_maintenance(state, ts, model);
    }
    economics.apply_daily(state, ts)
}

/// Equity short-selling sweeps after a bar at `ts`: daily borrow-fee accrual, then
/// maintenance-breach forced covers. No-op unless the policy is enabled and the state's
/// [`crate::state::ShortLedger`] is active.
pub fn apply_short_lifecycle(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    policy: &ShortSellingPolicy,
) {
    if !policy.enabled || !state.short.is_active() {
        return;
    }
    accrue_borrow_costs(state, ts, policy);
    liquidate_short_maintenance(state, ts, policy);
}

/// `act360_daily_close` borrow accrual: once per elapsed UTC day, charge
/// `annual_rate_bps / 10_000 / 360 x borrowed_qty x close mark` per day via a
/// [`CashFlowKind::BorrowFee`] debit. `last_accrual_date` guards single application; a
/// borrow opened intraday starts accruing at the next day rollover.
///
/// Iterates only the ledger's active borrow rows (ascending — the charge order of the old
/// full-registry equity scan). Flat rows no longer get a per-sweep clock refresh; instead
/// a re-opened borrow inherits the last sweep date in
/// [`crate::state::ShortLedger::apply_fill_delta`], which leaves the same clock a flat row
/// would have carried. Once today's sweep has armed every active row and no borrow has
/// been opened since, repeat same-day calls return in O(1).
fn accrue_borrow_costs(state: &mut GlobalState, ts: OffsetDateTime, policy: &ShortSellingPolicy) {
    let today = ts.date();
    if state.short.accrual_swept(today) {
        return;
    }
    let active: Vec<usize> = state.short.active_rows().to_vec();
    // Whether every active row's clock reads `today` after this sweep; rows that cannot be
    // valued or have no borrow terms keep stale clocks (exactly as before) and disable the
    // same-day fast path so a later same-day call re-examines them.
    let mut all_armed = true;
    for ix in active {
        let borrowed = state.short.borrowed_qty(ix);
        if borrowed.is_zero() {
            continue;
        }
        let armed = accrue_borrow_row(state, ts, today, ix, borrowed, policy);
        all_armed &= armed;
    }
    state.short.finish_accrual_sweep(today, all_armed);
}

/// One row of the borrow-accrual sweep; returns whether the row's clock reads `today`
/// afterwards (charge applied or freshly armed).
fn accrue_borrow_row(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    today: time::Date,
    ix: usize,
    borrowed: Decimal,
    policy: &ShortSellingPolicy,
) -> bool {
    let Some(mid) = state.mid_or_last_ix(ix) else {
        return false;
    };
    let index = crate::state::InstrumentIndex(ix);
    let Some(meta) = state.registry.meta(index) else {
        return false;
    };
    if meta.asset_class != AssetClass::Equity {
        // Ledger rows are only ever created for equity fills; mirror the old scan's
        // equity filter (such a row would never have been visited or charged).
        return true;
    }
    let quote = meta.quote.clone();
    let Some(id) = state.registry.id(index) else {
        return false;
    };
    let Some(terms) = policy.terms_for(id) else {
        return false;
    };
    let daily =
        terms.annual_rate_bps / Decimal::from(10_000u64) / Decimal::from(360u64) * borrowed * mid;
    let id = id.clone();
    let Some(row) = state.short.row_mut(ix) else {
        return false;
    };
    let days = match row.last_accrual_date {
        None => {
            row.last_accrual_date = Some(today);
            0
        }
        Some(prev) if prev < today => {
            row.last_accrual_date = Some(today);
            (today - prev).whole_days()
        }
        Some(_) => 0,
    };
    if days <= 0 {
        return true;
    }
    let amount = daily * Decimal::from(days);
    if amount.is_zero() {
        return true;
    }
    row.accrued_borrow_cost += amount;
    state.short.record(
        ts,
        id.clone(),
        BorrowEventKind::Accrual,
        amount,
        BORROW_ACCRUAL_MODEL,
    );
    state.apply_cash_flow(CashFlowRecord {
        ts,
        kind: CashFlowKind::BorrowFee,
        instrument: Some(id),
        asset: quote,
        amount: -amount,
        model: BORROW_ACCRUAL_MODEL,
    });
    true
}

/// Maintenance sweep (`reg_t_simple`): a borrow row is deficient when its equity
/// `restricted_proceeds - short_mv + (quote_free - sum(restricted_proceeds))` falls below
/// `maintenance_pct x short_mv`. Deficient rows are force-covered fully through the fill
/// path (`short_liquidation` blotter rows), ordered `largest_shortfall_first` with ties by
/// registry index; the sweep repeats until no priced row is deficient (each cover changes
/// the shared free-cash term).
fn liquidate_short_maintenance(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    policy: &ShortSellingPolicy,
) {
    let maintenance_pct = policy.margin_model.maintenance_pct();
    loop {
        let restricted_total = state.short.restricted_total();
        let mut worst: Option<(usize, Decimal)> = None;
        // Only rows with an open borrow can be deficient; the ledger's active list holds
        // exactly those, ascending, so ties still resolve to the lowest registry index.
        for &ix in state.short.active_rows() {
            let index = crate::state::InstrumentIndex(ix);
            let Some(meta) = state.registry.meta(index) else {
                continue;
            };
            if meta.asset_class != AssetClass::Equity {
                continue;
            }
            let borrowed = state.short.borrowed_qty(ix);
            if borrowed.is_zero() {
                continue;
            }
            let Some(mid) = state.mid_or_last_ix(ix) else {
                continue;
            };
            let short_mv = borrowed * mid;
            let quote_free = state
                .balances
                .get(&meta.quote)
                .copied()
                .unwrap_or(Decimal::ZERO);
            let row_equity =
                state.short.restricted_proceeds(ix) - short_mv + (quote_free - restricted_total);
            let shortfall = maintenance_pct * short_mv - row_equity;
            if shortfall > Decimal::ZERO
                && worst.is_none_or(|(_, worst_shortfall)| shortfall > worst_shortfall)
            {
                worst = Some((ix, shortfall));
            }
        }
        let Some((ix, shortfall)) = worst else {
            break;
        };
        force_cover_short(state, ts, ix, shortfall);
    }
}

/// Fully cover one deficient short row at the current mark through the fill path: a
/// synthesized Buy fill (`short_liquidation`) plus the matching base/quote balance deltas,
/// so positions, balances, blotter, and the borrow ledger all update through
/// [`GlobalState::apply_account`].
fn force_cover_short(state: &mut GlobalState, ts: OffsetDateTime, ix: usize, shortfall: Decimal) {
    let Some(meta) = state
        .registry
        .meta(crate::state::InstrumentIndex(ix))
        .cloned()
    else {
        return;
    };
    let qty = state.short.borrowed_qty(ix);
    let Some(mid) = state.mid_or_last_ix(ix) else {
        return;
    };
    if qty.is_zero() {
        return;
    }
    let instrument = row_id(state, ix);
    state.liquidations.push(crate::state::LiquidationRecord {
        ts,
        instrument: instrument.clone(),
        qty: -qty,
        price: mid,
        shortfall,
        fee: Decimal::ZERO,
        model: SHORT_LIQUIDATION_SIMULATION_MODEL,
    });
    state.last_event_ts.get_or_insert(ts);
    // Synthetic id derives deterministically from the post-increment fill counter,
    // mirroring `close_settled_row`.
    let order_id = OrderId::from_synthetic_u64(state.fill_count + 1);
    state.apply_account(&AccountEvent::Fill {
        order_id,
        instrument,
        side: Side::Buy,
        price: mid,
        qty,
        fee: Decimal::ZERO,
        fee_asset: meta.quote.clone(),
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        simulation_model: Some(SHORT_LIQUIDATION_SIMULATION_MODEL.into()),
        fee_schedule: None,
        participation_model: None,
        leg_group: None,
    });
    state.apply_balance_delta(&meta.base, qty);
    state.apply_balance_delta(&meta.quote, -(mid * qty));
}

/// Maintenance shortfall (`required - equity`) when the row must liquidate, else `None`.
fn liquidation_shortfall(
    state: &mut GlobalState,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    position: Decimal,
) -> Option<Decimal> {
    if !matches!(meta.asset_class, AssetClass::Future | AssetClass::Perpetual)
        || position.is_zero()
        || meta
            .margin_initial_rate
            .is_none_or(|rate| rate >= Decimal::ONE)
    {
        return None;
    }
    let maintenance = maintenance_margin(meta, mid, position);
    // Name the maintenance model at its point of use (tiers, explicit rate, or the
    // derived half-initial fallback).
    state.record_economic_model("maintenance_margin", maintenance.model);
    let equity = state.mark_to_market_equity_ix(ix)?;
    (equity < maintenance.required).then(|| maintenance.required - equity)
}

fn apply_scheduled_cash_flow(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    position: Decimal,
    economics: &EconomicsRuntime,
) -> crate::Result<()> {
    match meta.asset_class {
        AssetClass::Perpetual if !position.is_zero() && is_funding_time(ts) => {
            settle_funding(
                state,
                ts,
                ix,
                meta,
                mid,
                position,
                economics.funding_series(ix),
            )?;
        }
        AssetClass::Bond if is_coupon_date(ts, meta.coupon_payments_per_year.unwrap_or(2)) => {
            settle_coupon(state, ts, ix, meta);
        }
        // Expiry settlement keys off the exact expiry instant: the first event at or after
        // `expiry_ts` settles the position (auto-exercise vs worthless per the explicit
        // threshold, mirrored onto shorts as assignment; cash or physical per contract).
        AssetClass::Option
            if !position.is_zero()
                && meta
                    .option_expiry_ts
                    .is_some_and(|expiry_ts| ts >= expiry_ts) =>
        {
            settle_option_at_expiry(state, ts, ix);
        }
        // Dated futures cash-settle at the first event at-or-after the resolved expiry
        // instant; the placement gate rejects new orders from the same instant.
        AssetClass::Future
            if !position.is_zero()
                && meta
                    .future_expiry_ts
                    .is_some_and(|expiry_ts| ts >= expiry_ts) =>
        {
            settle_future_at_expiry(state, ts, ix, meta, mid);
        }
        _ => {}
    }
    Ok(())
}

/// Cash-settle an expired dated future at the final mark: realize
/// `(mark - average_entry) x position x multiplier` to quote cash
/// ([`CashFlowKind::FuturesSettlement`], model [`FUTURES_EXPIRY_MARK_MODEL`]) and close
/// the position through the fill path (blotter row
/// [`FUTURES_EXPIRY_CASH_SIMULATION_MODEL`]), mirroring the liquidation bookkeeping so
/// equity is conserved at the settlement instant.
fn settle_future_at_expiry(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
) {
    let position = state.positions[ix];
    let entry = state.average_entry_price[ix].unwrap_or(mid);
    let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
    let realized = (mid - entry) * position * multiplier;
    if !realized.is_zero() {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::FuturesSettlement,
            instrument: Some(row_id(state, ix)),
            asset: meta.quote.clone(),
            amount: realized,
            model: FUTURES_EXPIRY_MARK_MODEL,
        });
    }
    state.close_settled_quantity(
        ts,
        ix,
        meta,
        SettledClose {
            qty_signed: position,
            price: mid,
            multiplier,
            simulation_model: FUTURES_EXPIRY_CASH_SIMULATION_MODEL,
        },
    );
    state.average_entry_price[ix] = None;
}

/// Instrument id for a registry row (rows come from the registry, so the id must exist).
fn row_id(state: &GlobalState, ix: usize) -> InstrumentId {
    state
        .registry
        .id(crate::state::InstrumentIndex(ix))
        .cloned()
        .expect("lifecycle rows come from the registry")
}

/// Settle one funding boundary. With a configured series the boundary consumes the LAST
/// rate at-or-before its instant (`historical_funding_csv`; no rate yet = run error in
/// both economics modes); otherwise the named constant default applies. The rate is per
/// 8h interval; longs pay a positive rate, shorts receive it.
fn settle_funding(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    position: Decimal,
    series: Option<&DecimalSeries>,
) -> crate::Result<()> {
    let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
    let notional = mid * position.abs() * multiplier;
    let (rate, model) = match series {
        Some(series) => (series.required_at(ts)?, PERP_FUNDING_HISTORICAL_MODEL),
        None => (default_perp_funding_rate_8h(), PERP_FUNDING_CONSTANT_MODEL),
    };
    state.record_economic_model("perp_funding", model);
    let funding = apply_perp_funding(position, notional, rate);
    if !funding.is_zero() {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::Funding,
            instrument: Some(row_id(state, ix)),
            asset: meta.quote.clone(),
            amount: funding,
            model,
        });
    }
    Ok(())
}

fn settle_coupon(state: &mut GlobalState, ts: OffsetDateTime, ix: usize, meta: &InstrumentMeta) {
    let face = meta.face_value.unwrap_or(Decimal::from(1000u64));
    let rate = meta.coupon_rate.unwrap_or(Decimal::new(5, 2));
    let payments = meta.coupon_payments_per_year.unwrap_or(2);
    let held = state
        .balances
        .get(&meta.base)
        .copied()
        .unwrap_or(Decimal::ZERO);
    if held > Decimal::ZERO {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::Coupon,
            instrument: Some(row_id(state, ix)),
            asset: meta.quote.clone(),
            amount: bond_coupon_cash(rate, face, payments) * held,
            model: "semiannual_fixed",
        });
    }
}

/// Close a leveraged derivative position at `mid`, realizing its mark-to-market exposure into the
/// quote balance and closing exactly this row's base/position quantities. Mirrors the bookkeeping
/// used for option exercise so equity is conserved at the instant of liquidation. A configured
/// `liquidation_fee_bps` additionally debits the penalty (bps of liquidated notional) once per
/// forced liquidation via [`CashFlowKind::LiquidationFee`].
fn liquidate_position(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    shortfall: Decimal,
) {
    let position = state.positions[ix];
    let entry = state.average_entry_price[ix].unwrap_or(mid);
    let mult = meta.contract_multiplier.unwrap_or(Decimal::ONE);
    let realized = (mid - entry) * position * mult;
    let instrument = row_id(state, ix);
    if !realized.is_zero() {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::Liquidation,
            instrument: Some(instrument.clone()),
            asset: meta.quote.clone(),
            amount: realized,
            model: MID_PRICE_LIQUIDATION_MODEL,
        });
    }
    let mut charged_fee = Decimal::ZERO;
    if let Some(fee_bps) = meta.liquidation_fee_bps {
        let fee = mid * position.abs() * mult * fee_bps / Decimal::from(10_000u64);
        if !fee.is_zero() {
            charged_fee = fee;
            state.apply_cash_flow(CashFlowRecord {
                ts,
                kind: CashFlowKind::LiquidationFee,
                instrument: Some(instrument.clone()),
                asset: meta.quote.clone(),
                amount: -fee,
                model: LIQUIDATION_FEE_MODEL,
            });
        }
    }
    state.liquidations.push(crate::state::LiquidationRecord {
        ts,
        instrument,
        qty: position,
        price: mid,
        shortfall,
        fee: charged_fee,
        model: MID_PRICE_LIQUIDATION_MODEL,
    });
    state.close_settled_quantity(
        ts,
        ix,
        meta,
        SettledClose {
            qty_signed: position,
            price: mid,
            multiplier: mult,
            simulation_model: MARGIN_LIQUIDATION_SIMULATION_MODEL,
        },
    );
    state.average_entry_price[ix] = None;
}

fn is_coupon_date(ts: OffsetDateTime, payments_per_year: u32) -> bool {
    if payments_per_year == 0 {
        return false;
    }
    let month = ts.month();
    let day = ts.day();
    match payments_per_year {
        2 => matches!(month, Month::June | Month::December) && day == 1,
        4 => {
            matches!(
                month,
                Month::March | Month::June | Month::September | Month::December
            ) && day == 1
        }
        12 => day == 1,
        _ => day == 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::Asset;
    use crate::instrument::{
        InstrumentRegistry, OptionContractMeta, OptionExerciseStyle, OptionKind,
    };
    use std::collections::HashMap;

    #[test]
    fn bond_coupon_credits_quote_on_june_first() {
        let mut map = HashMap::new();
        let id = crate::instrument::InstrumentId::new("treasury", "UST10Y");
        map.insert(
            id.clone(),
            InstrumentMeta::bond(
                "UST10Y",
                "USD",
                Decimal::from(1000u64),
                Decimal::new(5, 2),
                2,
                None,
            ),
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USD".into()), Decimal::from(10_000u64));
        bal.insert(Asset("UST10Y".into()), Decimal::ONE);
        let reg = InstrumentRegistry::from_instruments(map);
        let mut state = GlobalState::new(reg, bal);
        state.l1[0] = Some((
            time::macros::datetime!(2024-06-01 00:00:00 UTC),
            Decimal::from(99u64),
            Decimal::from(101u64),
        ));
        state.bar_close[0] = Some(Decimal::from(100u64));
        apply_bar_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-01 00:00:00 UTC),
            &OptionsPolicy::default(),
        );
        let usd = state.balances.get(&Asset("USD".into())).copied().unwrap();
        assert!(usd > Decimal::from(10_000u64));
    }

    fn option_state(
        underlying_mid: Decimal,
        legs: &[(&str, OptionKind, u64, Decimal)],
    ) -> GlobalState {
        let underlying = crate::instrument::InstrumentId::new("test", "SPY");
        let mut map = HashMap::from([(underlying.clone(), InstrumentMeta::spot("SPY", "USD"))]);
        for (symbol, kind, strike, _) in legs {
            map.insert(
                crate::instrument::InstrumentId::new("test", *symbol),
                InstrumentMeta::option_meta(
                    *symbol,
                    "USD",
                    OptionContractMeta {
                        contract_multiplier: Decimal::from(100u64),
                        tick_size: Decimal::new(1, 2),
                        margin_initial_rate: None,
                        expiry: "2024-06-03".into(),
                        expiry_ts: time::macros::datetime!(2024-06-03 20:00:00 UTC),
                        exercise_style: OptionExerciseStyle::European,
                        settlement: crate::instrument::OptionSettlement::Cash,
                        deliverable_qty: None,
                        premium_currency: Asset::new("USD"),
                        auto_exercise_threshold: Decimal::new(1, 2),
                        kind: *kind,
                        strike: Decimal::from(*strike),
                        underlying: underlying.clone(),
                        effective_ts: OffsetDateTime::UNIX_EPOCH,
                        provenance: "test".into(),
                    },
                ),
            );
        }
        let mut balances = HashMap::from([(Asset::new("USD"), Decimal::from(10_000u64))]);
        let registry = InstrumentRegistry::from_instruments(map);
        let mut state = GlobalState::new(registry, balances.clone());
        let underlying_ix = state.registry.index_of(&underlying).unwrap().0;
        state.l1[underlying_ix] = Some((
            time::macros::datetime!(2024-06-03 20:00:00 UTC),
            underlying_mid,
            underlying_mid,
        ));
        for (symbol, _, _, qty) in legs {
            let instrument = crate::instrument::InstrumentId::new("test", *symbol);
            let ix = state.registry.index_of(&instrument).unwrap().0;
            state.positions[ix] = *qty;
            state.l1[ix] = Some((
                time::macros::datetime!(2024-06-03 20:00:00 UTC),
                Decimal::ONE,
                Decimal::ONE,
            ));
            balances.insert(Asset::new(*symbol), *qty);
        }
        state.balances = balances;
        state
    }

    #[test]
    fn call_and_put_settle_against_linked_underlying() {
        let mut state = option_state(
            Decimal::from(120u64),
            &[
                ("CALL100", OptionKind::Call, 100, Decimal::ONE),
                ("PUT130", OptionKind::Put, 130, Decimal::ONE),
            ],
        );
        apply_bar_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-03 20:00:00 UTC),
            &OptionsPolicy::default(),
        );
        assert_eq!(
            state.balances.get(&Asset::new("USD")),
            Some(&Decimal::from(13_000u64))
        );
        assert!(state.positions.iter().all(Decimal::is_zero));
    }

    #[test]
    fn covered_call_and_vertical_spread_have_signed_cashflows() {
        let mut state = option_state(
            Decimal::from(120u64),
            &[
                ("CALL100", OptionKind::Call, 100, Decimal::ONE),
                ("CALL110", OptionKind::Call, 110, Decimal::NEGATIVE_ONE),
            ],
        );
        state
            .balances
            .insert(Asset::new("SPY"), Decimal::from(100u64));
        apply_bar_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-03 20:00:00 UTC),
            &OptionsPolicy::default(),
        );
        assert_eq!(
            state.balances.get(&Asset::new("USD")),
            Some(&Decimal::from(11_000u64))
        );
        assert_eq!(
            state.balances.get(&Asset::new("SPY")),
            Some(&Decimal::from(100u64))
        );
    }

    fn perp_state(qty: Decimal, usd: Decimal, mid: Decimal) -> (GlobalState, usize) {
        let mut map = HashMap::new();
        let id = crate::instrument::InstrumentId::new("test", "BTCUSDT");
        map.insert(
            id.clone(),
            InstrumentMeta::perpetual("BTC", "USD", None, Some(Decimal::new(1, 1))), // 10% initial
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USD".into()), usd);
        bal.insert(Asset("BTC".into()), qty);
        let reg = InstrumentRegistry::from_instruments(map);
        let mut state = GlobalState::new(reg, bal);
        state.positions[0] = qty;
        if !qty.is_zero() {
            state.average_entry_price[0] = Some(Decimal::from(100u64));
        }
        state.l1[0] = Some((
            time::macros::datetime!(2024-06-03 08:00:00 UTC),
            mid - Decimal::ONE,
            mid + Decimal::ONE,
        ));
        (state, 0)
    }

    #[test]
    fn perp_funding_only_settles_on_8h_boundary() {
        let (mut off_state, _) =
            perp_state(Decimal::ONE, Decimal::from(1_000u64), Decimal::from(100u64));
        // 09:30 is not a funding boundary -> quote untouched.
        apply_bar_lifecycle(
            &mut off_state,
            time::macros::datetime!(2024-06-03 09:30:00 UTC),
            &OptionsPolicy::default(),
        );
        let usd_off = off_state
            .balances
            .get(&Asset("USD".into()))
            .copied()
            .unwrap();
        assert_eq!(usd_off, Decimal::from(1_000u64));

        let (mut on_state, _) =
            perp_state(Decimal::ONE, Decimal::from(1_000u64), Decimal::from(100u64));
        // 08:00 UTC is a funding boundary -> quote moves by funding.
        apply_bar_lifecycle(
            &mut on_state,
            time::macros::datetime!(2024-06-03 08:00:00 UTC),
            &OptionsPolicy::default(),
        );
        let usd_on = on_state
            .balances
            .get(&Asset("USD".into()))
            .copied()
            .unwrap();
        assert_ne!(usd_on, Decimal::from(1_000u64));
    }

    #[test]
    fn underwater_short_is_liquidated() {
        // Short from 100, only $50 cash, mid 200 -> equity -50 < maintenance 10 -> flatten.
        let (mut state, ix) = perp_state(
            Decimal::NEGATIVE_ONE,
            Decimal::from(50u64),
            Decimal::from(200u64),
        );
        apply_bar_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-03 09:30:00 UTC),
            &OptionsPolicy::default(),
        );
        assert_eq!(state.positions[ix], Decimal::ZERO);
        assert_eq!(
            state.balances.get(&Asset("BTC".into())).copied().unwrap(),
            Decimal::ZERO
        );
    }

    #[test]
    fn healthy_position_is_not_liquidated() {
        // Long 1, $1000 cash, mid 100 -> equity 1100, well above maintenance -> untouched.
        let (mut state, ix) =
            perp_state(Decimal::ONE, Decimal::from(1_000u64), Decimal::from(100u64));
        apply_bar_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-03 09:30:00 UTC),
            &OptionsPolicy::default(),
        );
        assert_eq!(state.positions[ix], Decimal::ONE);
    }

    /// One instrument of every asset class relevant to (and irrelevant to) the lifecycle
    /// sweep: SPOT (crypto), EQ (equity), EURUSD (forex), BOND, PERP, FUT, OPT.
    fn mixed_class_state() -> GlobalState {
        use crate::instrument::AssetClass;
        let mut map = HashMap::new();
        map.insert(
            crate::instrument::InstrumentId::new("test", "SPOT"),
            InstrumentMeta::spot("SPOT", "USD"),
        );
        let mut equity = InstrumentMeta::spot("EQ", "USD");
        equity.asset_class = AssetClass::Equity;
        map.insert(crate::instrument::InstrumentId::new("test", "EQ"), equity);
        let mut forex = InstrumentMeta::spot("EUR", "USD");
        forex.asset_class = AssetClass::Forex;
        map.insert(
            crate::instrument::InstrumentId::new("test", "EURUSD"),
            forex,
        );
        map.insert(
            crate::instrument::InstrumentId::new("test", "BOND"),
            InstrumentMeta::bond(
                "BOND",
                "USD",
                Decimal::from(1000u64),
                Decimal::new(5, 2),
                2,
                None,
            ),
        );
        map.insert(
            crate::instrument::InstrumentId::new("test", "PERP"),
            InstrumentMeta::perpetual("PERP", "USD", None, Some(Decimal::new(1, 1))),
        );
        map.insert(
            crate::instrument::InstrumentId::new("test", "FUT"),
            InstrumentMeta::future("FUT", "USD", Decimal::ONE, Decimal::new(1, 2), None, None),
        );
        let underlying = crate::instrument::InstrumentId::new("test", "SPOT");
        map.insert(
            crate::instrument::InstrumentId::new("test", "OPT"),
            InstrumentMeta::option_meta(
                "OPT",
                "USD",
                OptionContractMeta {
                    contract_multiplier: Decimal::from(100u64),
                    tick_size: Decimal::new(1, 2),
                    margin_initial_rate: None,
                    expiry: "2024-06-03".into(),
                    expiry_ts: time::macros::datetime!(2024-06-03 20:00:00 UTC),
                    exercise_style: OptionExerciseStyle::European,
                    settlement: crate::instrument::OptionSettlement::Cash,
                    deliverable_qty: None,
                    premium_currency: Asset::new("USD"),
                    auto_exercise_threshold: Decimal::new(1, 2),
                    kind: OptionKind::Call,
                    strike: Decimal::from(100u64),
                    underlying,
                    effective_ts: OffsetDateTime::UNIX_EPOCH,
                    provenance: "test".into(),
                },
            ),
        );
        GlobalState::new(InstrumentRegistry::from_instruments(map), HashMap::new())
    }

    #[test]
    fn lifecycle_plan_lists_exactly_the_sweepable_classes() {
        let state = mixed_class_state();
        let mut expected: Vec<usize> = ["BOND", "PERP", "FUT", "OPT"]
            .iter()
            .map(|symbol| {
                state
                    .registry
                    .index_of(&crate::instrument::InstrumentId::new("test", *symbol))
                    .unwrap()
                    .0
            })
            .collect();
        expected.sort_unstable();
        let plan = state.lifecycle_plan();
        let planned: Vec<usize> = plan.rows.iter().map(|(ix, _)| *ix).collect();
        assert_eq!(planned, expected);
        for (ix, meta) in &plan.rows {
            let registry_meta = state
                .registry
                .meta(crate::state::InstrumentIndex(*ix))
                .unwrap();
            assert_eq!(registry_meta.asset_class, meta.asset_class);
            assert_eq!(registry_meta.base, meta.base);
        }
    }

    // --- Borrow-accrual clock semantics (arming, fast path, flat intervals) ---

    fn short_state(rate_bps: u64) -> (GlobalState, ShortSellingPolicy, InstrumentId) {
        let id = InstrumentId::new("test", "AAPL");
        let mut meta = InstrumentMeta::spot("AAPL", "USD");
        meta.asset_class = crate::instrument::AssetClass::Equity;
        let registry = InstrumentRegistry::from_instruments(HashMap::from([(id.clone(), meta)]));
        let mut state = GlobalState::new(
            registry,
            HashMap::from([(Asset::new("USD"), Decimal::from(1_000_000u64))]),
        );
        state
            .short
            .activate("reg_t_simple", Decimal::new(5, 1), Decimal::new(3, 1));
        state.l1[0] = Some((
            time::macros::datetime!(2024-06-03 14:30:00 UTC),
            Decimal::from(100u64),
            Decimal::from(100u64),
        ));
        let mut policy = ShortSellingPolicy {
            enabled: true,
            ..ShortSellingPolicy::default()
        };
        policy.borrow.insert(
            id.clone(),
            crate::execution::BorrowTerms {
                available_qty: None,
                annual_rate_bps: Decimal::from(rate_bps),
                recalls: Vec::new(),
            },
        );
        (state, policy, id)
    }

    /// Fill through the account choke point so the borrow ledger updates exactly as in a run.
    fn short_fill(
        state: &mut GlobalState,
        id: &InstrumentId,
        side: Side,
        qty: Decimal,
        ts: OffsetDateTime,
    ) {
        state.last_event_ts = Some(ts);
        state.apply_account(&AccountEvent::Fill {
            order_id: OrderId::from_venue_u64(1),
            instrument: id.clone(),
            side,
            price: Decimal::from(100u64),
            qty,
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
    }

    /// Borrow-fee amounts recorded so far (3600 bps at qty 10 x mid 100 = 1.00 per day).
    fn accrual_amounts(state: &GlobalState) -> Vec<Decimal> {
        state
            .short
            .events
            .iter()
            .filter(|event| event.kind == crate::state::BorrowEventKind::Accrual)
            .map(|event| event.qty_or_amount)
            .collect()
    }

    #[test]
    fn borrow_opened_with_same_day_sweep_charges_from_next_day() {
        let (mut state, policy, id) = short_state(3600);
        short_fill(
            &mut state,
            &id,
            Side::Sell,
            Decimal::TEN,
            time::macros::datetime!(2024-06-03 14:30:00 UTC),
        );
        // Same-day sweep arms the clock without charging.
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-03 21:00:00 UTC),
            &policy,
        );
        assert!(accrual_amounts(&state).is_empty());
        // Next-day sweep charges exactly one day (0.001 x 10 x 100 = 1.00).
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-04 21:00:00 UTC),
            &policy,
        );
        assert_eq!(accrual_amounts(&state), vec![Decimal::ONE]);
    }

    #[test]
    fn borrow_opened_without_same_day_sweep_arms_at_next_sweep() {
        // No sweep on the open day: the first sweep (next day) only arms the clock, so the
        // first charge lands the day after — the pre-existing per-row clock semantics.
        let (mut state, policy, id) = short_state(3600);
        short_fill(
            &mut state,
            &id,
            Side::Sell,
            Decimal::TEN,
            time::macros::datetime!(2024-06-03 14:30:00 UTC),
        );
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-04 21:00:00 UTC),
            &policy,
        );
        assert!(accrual_amounts(&state).is_empty());
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-05 21:00:00 UTC),
            &policy,
        );
        assert_eq!(accrual_amounts(&state), vec![Decimal::ONE]);
    }

    #[test]
    fn same_day_repeat_sweeps_never_double_charge_and_multi_day_gaps_charge_whole_days() {
        let (mut state, policy, id) = short_state(3600);
        short_fill(
            &mut state,
            &id,
            Side::Sell,
            Decimal::TEN,
            time::macros::datetime!(2024-06-03 14:30:00 UTC),
        );
        for _ in 0..3 {
            apply_short_lifecycle(
                &mut state,
                time::macros::datetime!(2024-06-03 21:00:00 UTC),
                &policy,
            );
        }
        assert!(accrual_amounts(&state).is_empty());
        // Three elapsed days at once -> one charge of 3 days.
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-06 21:00:00 UTC),
            &policy,
        );
        for _ in 0..3 {
            apply_short_lifecycle(
                &mut state,
                time::macros::datetime!(2024-06-06 22:00:00 UTC),
                &policy,
            );
        }
        assert_eq!(accrual_amounts(&state), vec![Decimal::from(3u64)]);
    }

    #[test]
    fn reshort_after_flat_interval_does_not_back_charge() {
        let (mut state, policy, id) = short_state(3600);
        // Short on day 3 (armed same day), charged 1 day on day 4.
        short_fill(
            &mut state,
            &id,
            Side::Sell,
            Decimal::TEN,
            time::macros::datetime!(2024-06-03 14:30:00 UTC),
        );
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-03 21:00:00 UTC),
            &policy,
        );
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-04 21:00:00 UTC),
            &policy,
        );
        // Cover on day 5 before the sweep; stay flat through day 6.
        short_fill(
            &mut state,
            &id,
            Side::Buy,
            Decimal::TEN,
            time::macros::datetime!(2024-06-05 14:30:00 UTC),
        );
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-05 21:00:00 UTC),
            &policy,
        );
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-06 21:00:00 UTC),
            &policy,
        );
        // Re-short on day 7 before the sweep: the day-7 sweep may charge at most the one
        // day since the last flat sweep (day 6) — never the flat days 5-6.
        short_fill(
            &mut state,
            &id,
            Side::Sell,
            Decimal::TEN,
            time::macros::datetime!(2024-06-07 14:30:00 UTC),
        );
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-07 21:00:00 UTC),
            &policy,
        );
        assert_eq!(accrual_amounts(&state), vec![Decimal::ONE, Decimal::ONE]);
        // And the next day charges exactly one more.
        apply_short_lifecycle(
            &mut state,
            time::macros::datetime!(2024-06-08 21:00:00 UTC),
            &policy,
        );
        assert_eq!(
            accrual_amounts(&state),
            vec![Decimal::ONE, Decimal::ONE, Decimal::ONE]
        );
    }
}
