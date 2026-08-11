//! Scheduled cash flows during replay: perp funding, bond coupons, option exercise.

use rust_decimal::Decimal;
use time::{Date, Month, OffsetDateTime};

use crate::events::{AccountEvent, FillRecord, OrderId, Side};
use crate::execution::ShortSellingPolicy;
use crate::instrument::pricing::{
    apply_perp_funding, bond_coupon_cash, maintenance_margin_required, should_exercise_european,
};
use crate::instrument::{AssetClass, InstrumentId, InstrumentMeta, OptionExerciseStyle};
use crate::state::{BorrowEventKind, CashFlowKind, CashFlowRecord, GlobalState};

/// Default 8h perpetual funding rate when not configured on meta (0.01%).
pub fn default_perp_funding_rate_8h() -> Decimal {
    Decimal::new(1, 4)
}

/// Simulation model stamped on fill-log rows written by option expiry cash settlement.
pub const OPTION_EXPIRY_SIMULATION_MODEL: &str = "option_expiry_cash";

/// Simulation model stamped on fill-log rows written by margin liquidation.
pub const MARGIN_LIQUIDATION_SIMULATION_MODEL: &str = "margin_liquidation";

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

/// Apply funding, coupons, and expiry exercise after a bar at `ts`.
pub fn apply_bar_lifecycle(state: &mut GlobalState, ts: OffsetDateTime) {
    let instruments: Vec<_> = state
        .registry
        .iter()
        .map(|(ix, _, meta)| (ix.0, meta.clone()))
        .collect();
    for (ix, meta) in instruments {
        let Some(mid) = state.mid_or_last_ix(ix) else {
            continue;
        };
        let position = state.positions.get(ix).copied().unwrap_or(Decimal::ZERO);
        if should_liquidate(state, ix, &meta, mid, position) {
            liquidate_position(state, ts, ix, &meta, mid);
            continue;
        }
        apply_scheduled_cash_flow(state, ts, ix, &meta, mid, position);
    }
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
fn accrue_borrow_costs(state: &mut GlobalState, ts: OffsetDateTime, policy: &ShortSellingPolicy) {
    let today = ts.date();
    let rows: Vec<(usize, InstrumentId, InstrumentMeta)> = state
        .registry
        .iter()
        .filter(|(_, _, meta)| meta.asset_class == AssetClass::Equity)
        .map(|(ix, id, meta)| (ix.0, id.clone(), meta.clone()))
        .collect();
    for (ix, id, meta) in rows {
        let borrowed = state.short.borrowed_qty(ix);
        if borrowed.is_zero() {
            // Keep the accrual clock current so a later re-short never back-charges days
            // during which nothing was borrowed.
            if let Some(row) = state.short.row_mut(ix) {
                row.last_accrual_date = Some(today);
            }
            continue;
        }
        let Some(mid) = state.mid_or_last_ix(ix) else {
            continue;
        };
        let Some(terms) = policy.terms_for(&id) else {
            continue;
        };
        let daily = terms.annual_rate_bps / Decimal::from(10_000u64) / Decimal::from(360u64)
            * borrowed
            * mid;
        let Some(row) = state.short.row_mut(ix) else {
            continue;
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
            continue;
        }
        let amount = daily * Decimal::from(days);
        if amount.is_zero() {
            continue;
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
            asset: meta.quote.clone(),
            amount: -amount,
            model: BORROW_ACCRUAL_MODEL,
        });
    }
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
        for (ix, _, meta) in state.registry.iter() {
            if meta.asset_class != AssetClass::Equity {
                continue;
            }
            let borrowed = state.short.borrowed_qty(ix.0);
            if borrowed.is_zero() {
                continue;
            }
            let Some(mid) = state.mid_or_last_ix(ix.0) else {
                continue;
            };
            let short_mv = borrowed * mid;
            let quote_free = state
                .balances
                .get(&meta.quote)
                .copied()
                .unwrap_or(Decimal::ZERO);
            let row_equity =
                state.short.restricted_proceeds(ix.0) - short_mv + (quote_free - restricted_total);
            let shortfall = maintenance_pct * short_mv - row_equity;
            if shortfall > Decimal::ZERO
                && worst.is_none_or(|(_, worst_shortfall)| shortfall > worst_shortfall)
            {
                worst = Some((ix.0, shortfall));
            }
        }
        let Some((ix, _)) = worst else {
            break;
        };
        force_cover_short(state, ts, ix);
    }
}

/// Fully cover one deficient short row at the current mark through the fill path: a
/// synthesized Buy fill (`short_liquidation`) plus the matching base/quote balance deltas,
/// so positions, balances, blotter, and the borrow ledger all update through
/// [`GlobalState::apply_account`].
fn force_cover_short(state: &mut GlobalState, ts: OffsetDateTime, ix: usize) {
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
    });
    state.apply_balance_delta(&meta.base, qty);
    state.apply_balance_delta(&meta.quote, -(mid * qty));
}

fn should_liquidate(
    state: &GlobalState,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    position: Decimal,
) -> bool {
    if !matches!(meta.asset_class, AssetClass::Future | AssetClass::Perpetual)
        || position.is_zero()
        || meta
            .margin_initial_rate
            .is_none_or(|rate| rate >= Decimal::ONE)
    {
        return false;
    }
    state
        .mark_to_market_equity_ix(ix)
        .is_some_and(|equity| equity < maintenance_margin_required(meta, mid, position))
}

fn apply_scheduled_cash_flow(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    position: Decimal,
) {
    match meta.asset_class {
        AssetClass::Perpetual if !position.is_zero() && is_funding_time(ts) => {
            settle_funding(state, ts, ix, meta, mid, position);
        }
        AssetClass::Bond if is_coupon_date(ts, meta.coupon_payments_per_year.unwrap_or(2)) => {
            settle_coupon(state, ts, ix, meta);
        }
        AssetClass::Option
            if meta.option_exercise_style == Some(OptionExerciseStyle::European)
                && option_expired_on(ts, meta.expiry.as_deref())
                && !position.is_zero() =>
        {
            if let Some(underlying_mid) = meta
                .option_underlying
                .as_ref()
                .and_then(|underlying| state.mid_or_last(underlying))
            {
                settle_option(state, ts, ix, meta, underlying_mid, position);
            }
        }
        _ => {}
    }
}

/// Instrument id for a registry row (rows come from the registry, so the id must exist).
fn row_id(state: &GlobalState, ix: usize) -> InstrumentId {
    state
        .registry
        .id(crate::state::InstrumentIndex(ix))
        .cloned()
        .expect("lifecycle rows come from the registry")
}

fn settle_funding(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
    position: Decimal,
) {
    let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
    let notional = mid * position.abs() * multiplier;
    let funding = apply_perp_funding(position, notional, default_perp_funding_rate_8h());
    if !funding.is_zero() {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::Funding,
            instrument: Some(row_id(state, ix)),
            asset: meta.quote.clone(),
            amount: funding,
            model: "constant_1bp_8h",
        });
    }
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

fn settle_option(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    underlying_mid: Decimal,
    position: Decimal,
) {
    let (Some(kind), Some(strike)) = (meta.option_kind, meta.option_strike) else {
        return;
    };
    let instrument = row_id(state, ix);
    let intrinsic = if should_exercise_european(kind, underlying_mid, strike) {
        crate::instrument::option_intrinsic_value(kind, underlying_mid, strike)
    } else {
        Decimal::ZERO
    };
    let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
    if !intrinsic.is_zero() {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::OptionSettlement,
            instrument: Some(instrument.clone()),
            asset: meta.quote.clone(),
            amount: intrinsic * position * multiplier,
            model: "european_cash_intrinsic",
        });
    }
    close_settled_row(
        state,
        ts,
        ix,
        meta,
        CloseSettledRow {
            instrument,
            position,
            price: intrinsic,
            multiplier,
            simulation_model: OPTION_EXPIRY_SIMULATION_MODEL,
        },
    );
}

/// Close a leveraged derivative position at `mid`, realizing its mark-to-market exposure into the
/// quote balance and closing exactly this row's base/position quantities. Mirrors the bookkeeping
/// used for option exercise so equity is conserved at the instant of liquidation.
fn liquidate_position(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    mid: Decimal,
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
            model: "mid_price_liquidation",
        });
    }
    close_settled_row(
        state,
        ts,
        ix,
        meta,
        CloseSettledRow {
            instrument,
            position,
            price: mid,
            multiplier: mult,
            simulation_model: MARGIN_LIQUIDATION_SIMULATION_MODEL,
        },
    );
    state.average_entry_price[ix] = None;
}

/// One settled position row to close: the closing blotter leg plus its signed quantities.
struct CloseSettledRow {
    instrument: InstrumentId,
    position: Decimal,
    price: Decimal,
    multiplier: Decimal,
    simulation_model: &'static str,
}

/// Flatten a settled row with signed per-row deltas (never zeroing the whole base asset) and
/// write the closing blotter row, mirroring how scheduled rolls log their legs.
fn close_settled_row(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    meta: &InstrumentMeta,
    row: CloseSettledRow,
) {
    state.positions[ix] = Decimal::ZERO;
    state.apply_balance_delta(&meta.base, -row.position);
    let side = if row.position.is_sign_positive() {
        Side::Sell
    } else {
        Side::Buy
    };
    state.fill_count += 1;
    state.fill_log.push(FillRecord {
        ts,
        // Settlement rows execute outside the fill engine's placement sequence; the
        // synthetic id derives deterministically from the post-increment fill counter.
        order_id: OrderId::from_synthetic_u64(state.fill_count),
        instrument: row.instrument,
        side,
        qty: row.position.abs().to_string(),
        price: row.price.to_string(),
        fee: "0".into(),
        contract_multiplier: Some(row.multiplier.to_string()),
        simulation_model: Some(row.simulation_model.into()),
        fee_schedule: None,
        participation_model: None,
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
    });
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

fn option_expired_on(ts: OffsetDateTime, expiry: Option<&str>) -> bool {
    let Some(exp) = expiry else {
        return false;
    };
    let fmt = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]").ok();
    let Some(fmt) = fmt else {
        return false;
    };
    Date::parse(exp, &fmt).ok().is_some_and(|d| ts.date() >= d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::Asset;
    use crate::instrument::{InstrumentRegistry, OptionContractMeta, OptionKind};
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
        apply_bar_lifecycle(&mut state, time::macros::datetime!(2024-06-01 00:00:00 UTC));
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
        apply_bar_lifecycle(&mut state, time::macros::datetime!(2024-06-03 20:00:00 UTC));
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
        apply_bar_lifecycle(&mut state, time::macros::datetime!(2024-06-03 20:00:00 UTC));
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
        apply_bar_lifecycle(&mut state, time::macros::datetime!(2024-06-03 09:30:00 UTC));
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
        apply_bar_lifecycle(&mut state, time::macros::datetime!(2024-06-03 09:30:00 UTC));
        assert_eq!(state.positions[ix], Decimal::ONE);
    }
}
