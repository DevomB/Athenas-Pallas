//! Listed-option settlement engine and audit ledger.
//!
//! Exercise, assignment, and worthless expiry all settle through here so the lifecycle
//! sweep (expiry), the strategy `exercise` intent (American early exercise), and the
//! explicit `[[options.assignments]]` schedule share one accounting path. Cash settlement
//! moves intrinsic value through [`CashFlowKind::OptionSettlement`]; physical settlement
//! moves the deliverable quantity of the underlying at the strike through the normal fill
//! path ([`GlobalState::apply_account`]) so positions, balances, blotter, and reports agree
//! and the underlying's cash-regime invariants hold. Every economic decision carries a
//! NAMED model; a physical delivery that cannot be funded or sourced falls back to the
//! named `cash_settle_intrinsic` policy — never a silent failure.

use crate::events::{AccountEvent, FillRecord, OrderId, Side};
use crate::instrument::pricing::option_intrinsic_value;
use crate::instrument::{
    InstrumentId, InstrumentIndex, InstrumentMeta, OptionExerciseStyle, OptionKind,
    OptionSettlement,
};
use crate::state::{CashFlowKind, CashFlowRecord, GlobalState};
use rust_decimal::Decimal;
use serde::Serialize;
use time::{Date, OffsetDateTime};

/// Blotter model for a long option settled in cash.
pub const OPTION_EXERCISE_CASH_SIMULATION_MODEL: &str = "option_exercise_cash";
/// Blotter model for a short option assigned in cash.
pub const OPTION_ASSIGNMENT_CASH_SIMULATION_MODEL: &str = "option_assignment_cash";
/// Blotter model for a long option settled by physical delivery.
pub const OPTION_EXERCISE_PHYSICAL_SIMULATION_MODEL: &str = "option_exercise_physical";
/// Blotter model for a short option assigned by physical delivery.
pub const OPTION_ASSIGNMENT_PHYSICAL_SIMULATION_MODEL: &str = "option_assignment_physical";
/// Blotter model for an option that expired below its auto-exercise threshold.
pub const OPTION_EXPIRED_WORTHLESS_SIMULATION_MODEL: &str = "option_expired_worthless";
/// Cash-flow model for European cash settlement at intrinsic value.
pub const EUROPEAN_CASH_INTRINSIC_MODEL: &str = "european_cash_intrinsic";
/// Cash-flow model for American cash settlement at intrinsic value.
pub const AMERICAN_CASH_INTRINSIC_MODEL: &str = "american_cash_intrinsic";
/// Named fallback when a physical delivery leg cannot be funded or sourced.
pub const EXERCISE_SHORTFALL_CASH_SETTLE_MODEL: &str = "cash_settle_intrinsic";
/// Decision model recorded on worthless expiries (intrinsic below the explicit threshold).
pub const WORTHLESS_DECISION_MODEL: &str = "intrinsic_below_threshold";

/// Why an option ledger event was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionEventKind {
    /// Long position exercised at expiry.
    Exercise,
    /// Short position assigned at expiry (the counterparty exercised).
    Assignment,
    /// Position expired below the auto-exercise threshold.
    WorthlessExpiry,
    /// Long American position exercised early via a strategy `exercise` intent.
    EarlyExercise,
    /// Short American position assigned early via the explicit `[[options.assignments]]`
    /// schedule.
    ScheduledAssignment,
}

/// One auditable option settlement decision (serialized into the report's `options` block).
#[derive(Clone, Debug, Serialize)]
pub struct OptionEvent {
    /// Replay time the settlement was applied.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Option instrument settled.
    pub instrument: InstrumentId,
    /// Decision kind.
    pub kind: OptionEventKind,
    /// Settled contract quantity (positive).
    #[serde(with = "rust_decimal::serde::str")]
    pub qty: Decimal,
    /// Intrinsic value per unit at settlement.
    #[serde(with = "rust_decimal::serde::str")]
    pub intrinsic: Decimal,
    /// Declared settlement kind (`cash` or `physical`).
    pub settlement: &'static str,
    /// Named model that produced the settlement (fallbacks record
    /// [`EXERCISE_SHORTFALL_CASH_SETTLE_MODEL`]).
    pub model: &'static str,
}

/// Append-only option settlement ledger owned by [`GlobalState`].
#[derive(Clone, Debug, Default)]
pub struct OptionLedger {
    /// Auditable settlement decisions, oldest first.
    pub events: Vec<OptionEvent>,
    last_assignment_sweep: Option<Date>,
}

impl OptionLedger {
    /// Last UTC date the scheduled-assignment sweep ran.
    pub(crate) fn last_assignment_sweep(&self) -> Option<Date> {
        self.last_assignment_sweep
    }

    /// Mark the scheduled-assignment sweep as run through `date`.
    pub(crate) fn set_assignment_sweep(&mut self, date: Date) {
        self.last_assignment_sweep = Some(date);
    }
}

/// Why a settlement was triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettleReason {
    /// First event at or after `expiry_ts`.
    Expiry,
    /// Strategy `exercise` intent on a long American position.
    EarlyExercise,
    /// Explicit `[[options.assignments]]` schedule entry on a short American position.
    ScheduledAssignment,
}

/// Complete, validated economics of one option row (cloned out of the registry so the
/// settlement mutations below cannot alias it).
struct OptionRow {
    ix: usize,
    instrument: InstrumentId,
    meta: InstrumentMeta,
    kind: OptionKind,
    strike: Decimal,
    style: OptionExerciseStyle,
    settlement: OptionSettlement,
    deliverable_qty: Decimal,
    threshold: Decimal,
    multiplier: Decimal,
    underlying_ix: usize,
}

/// One settlement to apply: a signed contract portion at a computed intrinsic.
struct Settle {
    portion_signed: Decimal,
    intrinsic: Decimal,
    reason: SettleReason,
}

impl Settle {
    fn is_long(&self) -> bool {
        self.portion_signed.is_sign_positive()
    }

    fn kind(&self) -> OptionEventKind {
        match (self.reason, self.is_long()) {
            (SettleReason::Expiry, true) => OptionEventKind::Exercise,
            (SettleReason::Expiry, false) => OptionEventKind::Assignment,
            (SettleReason::EarlyExercise, _) => OptionEventKind::EarlyExercise,
            (SettleReason::ScheduledAssignment, _) => OptionEventKind::ScheduledAssignment,
        }
    }
}

/// Cash-flow model for cash settlement at intrinsic, named per exercise style.
fn cash_intrinsic_model(style: OptionExerciseStyle) -> &'static str {
    match style {
        OptionExerciseStyle::European => EUROPEAN_CASH_INTRINSIC_MODEL,
        OptionExerciseStyle::American => AMERICAN_CASH_INTRINSIC_MODEL,
    }
}

/// Validated option economics for a registry row; `None` when the row is not a complete
/// option (complete economics are guaranteed by config validation before replay).
fn option_row(state: &GlobalState, ix: usize) -> Option<OptionRow> {
    let meta = state.registry.meta(InstrumentIndex(ix))?.clone();
    let instrument = state.registry.id(InstrumentIndex(ix))?.clone();
    let underlying_ix = state.registry.index_of(meta.option_underlying.as_ref()?)?.0;
    Some(OptionRow {
        ix,
        instrument,
        kind: meta.option_kind?,
        strike: meta.option_strike?,
        style: meta.option_exercise_style?,
        settlement: meta.option_settlement?,
        deliverable_qty: meta.option_deliverable_qty.unwrap_or(Decimal::ZERO),
        threshold: meta.option_auto_exercise_threshold?,
        multiplier: meta.contract_multiplier.unwrap_or(Decimal::ONE),
        underlying_ix,
        meta,
    })
}

/// Settle an option row whose expiry instant has been reached: auto-exercise (long) or
/// mirror-assign (short) when intrinsic meets the explicit threshold, else expire the
/// position worthless. Both decisions are recorded. Skips (retries next bar) while the
/// underlying has no mark to value intrinsic against.
pub(crate) fn settle_option_at_expiry(state: &mut GlobalState, ts: OffsetDateTime, ix: usize) {
    let Some(row) = option_row(state, ix) else {
        return;
    };
    let Some(underlying_mid) = state.mid_or_last_ix(row.underlying_ix) else {
        return;
    };
    let position = state.positions[ix];
    if position.is_zero() {
        return;
    }
    let intrinsic = option_intrinsic_value(row.kind, underlying_mid, row.strike);
    if intrinsic >= row.threshold {
        // The holder exercises; a short is assigned because a rational counterparty
        // applies the same threshold to the same intrinsic value.
        settle_exercised(
            state,
            ts,
            &row,
            Settle {
                portion_signed: position,
                intrinsic,
                reason: SettleReason::Expiry,
            },
        );
    } else {
        expire_worthless(state, ts, &row, position, intrinsic);
    }
}

/// Expire a position worthless: zero-cash blotter row plus a ledger record (reported in
/// the `options` section; a zero-amount cash-flow record would be noise).
fn expire_worthless(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    row: &OptionRow,
    position: Decimal,
    intrinsic: Decimal,
) {
    state.close_settled_quantity(
        ts,
        row.ix,
        &row.meta,
        SettledClose {
            qty_signed: position,
            price: Decimal::ZERO,
            multiplier: row.multiplier,
            simulation_model: OPTION_EXPIRED_WORTHLESS_SIMULATION_MODEL,
        },
    );
    state.options.events.push(OptionEvent {
        ts,
        instrument: row.instrument.clone(),
        kind: OptionEventKind::WorthlessExpiry,
        qty: position.abs(),
        intrinsic,
        settlement: row.settlement.name(),
        model: WORTHLESS_DECISION_MODEL,
    });
}

/// Exercise `qty` contracts of a long American option immediately (v3 `exercise` intent).
///
/// Fails closed with a clear error on: unknown/non-option instruments, European style,
/// an expired contract, a long position smaller than `qty`, or an unpriceable underlying.
pub fn exercise_option(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    instrument: &InstrumentId,
    qty: Decimal,
) -> crate::Result<()> {
    let ix = state
        .registry
        .index_of(instrument)
        .ok_or_else(|| crate::Error::Invalid(format!("exercise: unknown instrument {instrument}")))?
        .0;
    let row = option_row(state, ix).ok_or_else(|| {
        crate::Error::Invalid(format!("exercise: {instrument} is not a listed option"))
    })?;
    match row.style {
        OptionExerciseStyle::American => {}
        OptionExerciseStyle::European => {
            return Err(crate::Error::Invalid(format!(
                "exercise: {instrument} is european; early exercise requires American style"
            )))
        }
    }
    let expiry_ts = row.meta.option_expiry_ts.expect("validated option expiry");
    if ts >= expiry_ts {
        return Err(crate::Error::Invalid(format!(
            "exercise: instrument expired {expiry_ts}"
        )));
    }
    let position = state.positions[ix];
    if qty <= Decimal::ZERO || position < qty {
        return Err(crate::Error::Invalid(format!(
            "exercise: qty {qty} exceeds long position {position} on {instrument}"
        )));
    }
    let underlying_mid = state.mid_or_last_ix(row.underlying_ix).ok_or_else(|| {
        crate::Error::Invalid(format!(
            "exercise: no underlying mark to settle {instrument}"
        ))
    })?;
    let intrinsic = option_intrinsic_value(row.kind, underlying_mid, row.strike);
    settle_exercised(
        state,
        ts,
        &row,
        Settle {
            portion_signed: qty,
            intrinsic,
            reason: SettleReason::EarlyExercise,
        },
    );
    Ok(())
}

/// Apply explicit early assignments due since the previous sweep (config order, once per
/// UTC day). Shorts are never early-assigned outside this schedule — there is no
/// behavioral early-assignment model by design.
pub(crate) fn apply_scheduled_assignments(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    assignments: &[crate::execution::ScheduledAssignment],
) {
    let today = ts.date();
    let prev = state.options.last_assignment_sweep();
    if prev == Some(today) {
        return;
    }
    state.options.set_assignment_sweep(today);
    for assignment in assignments {
        if assignment.date > today || prev.is_some_and(|swept| assignment.date <= swept) {
            continue;
        }
        let Some(ix) = state.registry.index_of(&assignment.instrument).map(|i| i.0) else {
            continue;
        };
        let Some(row) = option_row(state, ix) else {
            continue;
        };
        let position = state.positions[ix];
        if position >= Decimal::ZERO {
            continue;
        }
        let Some(underlying_mid) = state.mid_or_last_ix(row.underlying_ix) else {
            continue;
        };
        let qty = assignment.qty.min(position.abs());
        let intrinsic = option_intrinsic_value(row.kind, underlying_mid, row.strike);
        settle_exercised(
            state,
            ts,
            &row,
            Settle {
                portion_signed: -qty,
                intrinsic,
                reason: SettleReason::ScheduledAssignment,
            },
        );
    }
}

/// Settle an exercised/assigned portion per the contract's declared settlement kind.
fn settle_exercised(state: &mut GlobalState, ts: OffsetDateTime, row: &OptionRow, settle: Settle) {
    match row.settlement {
        OptionSettlement::Cash => {
            cash_settle(state, ts, row, &settle, cash_intrinsic_model(row.style));
        }
        OptionSettlement::Physical => {
            if physical_delivery(state, ts, row, &settle) {
                return;
            }
            // Named fallback policy `exercise_shortfall = "cash_settle_intrinsic"`: the
            // delivery leg could not be funded/sourced, so the portion settles in cash at
            // intrinsic — recorded, never silent.
            cash_settle(
                state,
                ts,
                row,
                &settle,
                EXERCISE_SHORTFALL_CASH_SETTLE_MODEL,
            );
        }
    }
}

/// Cash settlement at intrinsic: `intrinsic x signed contracts x multiplier` through the
/// cash-flow ledger, one closing blotter row, one ledger event.
fn cash_settle(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    row: &OptionRow,
    settle: &Settle,
    flow_model: &'static str,
) {
    let amount = settle.intrinsic * settle.portion_signed * row.multiplier;
    if !amount.is_zero() {
        state.apply_cash_flow(CashFlowRecord {
            ts,
            kind: CashFlowKind::OptionSettlement,
            instrument: Some(row.instrument.clone()),
            asset: row.meta.quote.clone(),
            amount,
            model: flow_model,
        });
    }
    let simulation_model = if settle.is_long() {
        OPTION_EXERCISE_CASH_SIMULATION_MODEL
    } else {
        OPTION_ASSIGNMENT_CASH_SIMULATION_MODEL
    };
    close_and_record(
        state,
        ts,
        row,
        settle,
        settle.intrinsic,
        simulation_model,
        flow_model,
    );
}

/// Physical settlement: move `deliverable_qty x contracts` of the underlying at the strike
/// by synthesizing an underlying fill through the normal fill path. Returns `false`
/// (shortfall) when the buying leg cannot be funded from free quote cash or the selling
/// leg cannot be sourced from free base inventory.
fn physical_delivery(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    row: &OptionRow,
    settle: &Settle,
) -> bool {
    let qty_underlying = row.deliverable_qty * settle.portion_signed.abs();
    let side = match (row.kind, settle.is_long()) {
        (OptionKind::Call, true) | (OptionKind::Put, false) => Side::Buy,
        (OptionKind::Call, false) | (OptionKind::Put, true) => Side::Sell,
    };
    let underlying_meta = state
        .registry
        .meta(InstrumentIndex(row.underlying_ix))
        .expect("validated option underlying")
        .clone();
    let feasible = match side {
        Side::Buy => {
            let quote_free = state
                .balances
                .get(&underlying_meta.quote)
                .copied()
                .unwrap_or(Decimal::ZERO);
            quote_free >= row.strike * qty_underlying
        }
        Side::Sell => {
            let base_free = state
                .balances
                .get(&underlying_meta.base)
                .copied()
                .unwrap_or(Decimal::ZERO);
            base_free >= qty_underlying
        }
    };
    if !feasible {
        return false;
    }
    let simulation_model = if settle.is_long() {
        OPTION_EXERCISE_PHYSICAL_SIMULATION_MODEL
    } else {
        OPTION_ASSIGNMENT_PHYSICAL_SIMULATION_MODEL
    };
    deliver_underlying(
        state,
        ts,
        &underlying_meta,
        row,
        side,
        qty_underlying,
        simulation_model,
    );
    close_and_record(
        state,
        ts,
        row,
        settle,
        settle.intrinsic,
        simulation_model,
        simulation_model,
    );
    true
}

/// Synthesize the underlying delivery fill through [`GlobalState::apply_account`] plus the
/// matching base/quote balance deltas, mirroring the forced-cover path so positions,
/// balances, blotter, and the borrow ledger all agree.
fn deliver_underlying(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    underlying_meta: &InstrumentMeta,
    row: &OptionRow,
    side: Side,
    qty: Decimal,
    simulation_model: &'static str,
) {
    let underlying_id = state
        .registry
        .id(InstrumentIndex(row.underlying_ix))
        .cloned()
        .expect("validated option underlying");
    state.last_event_ts.get_or_insert(ts);
    // Synthetic id derives deterministically from the post-increment fill counter,
    // mirroring `close_settled_quantity`.
    let order_id = OrderId::from_synthetic_u64(state.fill_count + 1);
    state.apply_account(&AccountEvent::Fill {
        order_id,
        instrument: underlying_id,
        side,
        price: row.strike,
        qty,
        fee: Decimal::ZERO,
        fee_asset: underlying_meta.quote.clone(),
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        simulation_model: Some(simulation_model.into()),
        fee_schedule: None,
        participation_model: None,
    });
    let signed = match side {
        Side::Buy => qty,
        Side::Sell => -qty,
    };
    state.apply_balance_delta(&underlying_meta.base, signed);
    state.apply_balance_delta(&underlying_meta.quote, -(row.strike * signed));
}

/// Close the settled option portion and append its ledger event.
fn close_and_record(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    row: &OptionRow,
    settle: &Settle,
    price: Decimal,
    simulation_model: &'static str,
    model: &'static str,
) {
    state.close_settled_quantity(
        ts,
        row.ix,
        &row.meta,
        SettledClose {
            qty_signed: settle.portion_signed,
            price,
            multiplier: row.multiplier,
            simulation_model,
        },
    );
    state.options.events.push(OptionEvent {
        ts,
        instrument: row.instrument.clone(),
        kind: settle.kind(),
        qty: settle.portion_signed.abs(),
        intrinsic: settle.intrinsic,
        settlement: row.settlement.name(),
        model,
    });
}

/// One settled quantity to close: the closing blotter leg plus its signed contracts.
pub(crate) struct SettledClose {
    /// Signed contracts leaving the position (`+` reduces a long, `-` reduces a short).
    pub qty_signed: Decimal,
    /// Blotter price for the closing row.
    pub price: Decimal,
    /// Contract multiplier recorded on the row.
    pub multiplier: Decimal,
    /// Named simulation model stamped on the row.
    pub simulation_model: &'static str,
}

impl GlobalState {
    /// Reduce a settled row by signed `qty_signed` (never zeroing the whole base asset) and
    /// write the closing blotter row, mirroring how scheduled rolls log their legs.
    pub(crate) fn close_settled_quantity(
        &mut self,
        ts: OffsetDateTime,
        ix: usize,
        meta: &InstrumentMeta,
        close: SettledClose,
    ) {
        self.positions[ix] -= close.qty_signed;
        self.apply_balance_delta(&meta.base, -close.qty_signed);
        let side = if close.qty_signed.is_sign_positive() {
            Side::Sell
        } else {
            Side::Buy
        };
        let instrument = self
            .registry
            .id(InstrumentIndex(ix))
            .cloned()
            .expect("settled rows come from the registry");
        self.fill_count += 1;
        self.fill_log.push(FillRecord {
            ts,
            // Settlement rows execute outside the fill engine's placement sequence; the
            // synthetic id derives deterministically from the post-increment fill counter.
            order_id: OrderId::from_synthetic_u64(self.fill_count),
            instrument,
            side,
            qty: close.qty_signed.abs().to_string(),
            price: close.price.to_string(),
            fee: "0".into(),
            contract_multiplier: Some(close.multiplier.to_string()),
            simulation_model: Some(close.simulation_model.into()),
            fee_schedule: None,
            participation_model: None,
            client_order_id: None,
            oco_group: None,
            strategy_id: None,
        });
    }
}
