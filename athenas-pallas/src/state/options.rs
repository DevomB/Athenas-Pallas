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
/// Blotter model for maintenance-breach forced covers of short options.
pub const SHORT_OPTION_LIQUIDATION_SIMULATION_MODEL: &str = "short_option_liquidation";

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
        leg_group: None,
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

/// Vertical-offset candidate group key: `(underlying registry row, expiry, kind)`.
///
/// Long legs matched by the vertical classification compare `option_underlying` ids,
/// `option_expiry_ts` (including `None == None`), and `option_kind`. Registry ids are
/// unique, so id equality is exactly resolved-row equality — and a candidate whose
/// underlying id does not resolve in the registry can never match a classified short row
/// (short rows require a resolvable underlying and ids would differ), so such rows are
/// excluded at build time.
type GroupKey = (usize, Option<OffsetDateTime>, OptionKind);

/// One long-leg candidate for the vertical classification (any registry row with a
/// resolvable underlying, a kind, and a strike — completeness beyond that is not required
/// of a long leg, mirroring the historical full-registry scan).
#[derive(Clone, Debug)]
struct LongCandidate {
    /// Registry row (availability pool key).
    ix: usize,
    /// Instrument id, precloned for structure legs.
    id: InstrumentId,
    /// Strike (drives the vertical's max loss).
    strike: Decimal,
}

/// Precloned facts for one complete option row (same completeness as [`option_row`]).
#[derive(Clone, Debug)]
pub(crate) struct OptionRowFacts {
    /// Registry row.
    pub(crate) ix: usize,
    /// Instrument id.
    instrument: InstrumentId,
    kind: OptionKind,
    strike: Decimal,
    expiry_ts: Option<OffsetDateTime>,
    deliverable_qty: Decimal,
    multiplier: Decimal,
    underlying_ix: usize,
    /// Quote asset (margin totals, cash-secured-put reservations).
    pub(crate) quote: crate::instrument::Asset,
    /// Base asset of the underlying row (covered-call inventory pool).
    underlying_base: crate::instrument::Asset,
    /// Underlying instrument id, precloned for covered-call structure legs.
    underlying_id: InstrumentId,
}

impl OptionRowFacts {
    fn group_key(&self) -> GroupKey {
        (self.underlying_ix, self.expiry_ts, self.kind)
    }
}

/// Run-scoped option topology derived solely from the immutable registry: the complete
/// option rows (ascending) plus the vertical-offset candidate lists per
/// `(underlying, expiry, kind)` group (ascending registry order inside each group).
///
/// Built lazily once per run via [`GlobalState::option_topology`] so every collateral
/// caller (sell gate, tracker sample, maintenance sweep, risk report) shares one build
/// with zero plumbing changes; per-row metadata is cloned once here instead of once per
/// row per computation.
#[derive(Clone, Debug)]
pub(crate) struct OptionTopology {
    /// Complete option rows in ascending registry order (the classification scan order).
    pub(crate) rows: Vec<OptionRowFacts>,
    /// Vertical candidates per group, ascending registry order.
    groups: rustc_hash::FxHashMap<GroupKey, Vec<LongCandidate>>,
}

impl OptionTopology {
    fn build(registry: &crate::instrument::InstrumentRegistry) -> Self {
        let mut rows = Vec::new();
        let mut groups: rustc_hash::FxHashMap<GroupKey, Vec<LongCandidate>> =
            rustc_hash::FxHashMap::default();
        for (ix, id, meta) in registry.iter() {
            let underlying_ix = meta
                .option_underlying
                .as_ref()
                .and_then(|underlying| registry.index_of(underlying))
                .map(|index| index.0);
            let (Some(underlying_ix), Some(kind), Some(strike)) =
                (underlying_ix, meta.option_kind, meta.option_strike)
            else {
                continue;
            };
            groups
                .entry((underlying_ix, meta.option_expiry_ts, kind))
                .or_default()
                .push(LongCandidate {
                    ix: ix.0,
                    id: id.clone(),
                    strike,
                });
            if meta.option_exercise_style.is_none()
                || meta.option_settlement.is_none()
                || meta.option_auto_exercise_threshold.is_none()
            {
                // Incomplete rows can still serve as long legs (above) but are never
                // classified as shorts, mirroring `option_row`.
                continue;
            }
            let underlying_meta = registry
                .meta(InstrumentIndex(underlying_ix))
                .expect("resolved underlying row");
            let underlying_id = registry
                .id(InstrumentIndex(underlying_ix))
                .expect("resolved underlying row")
                .clone();
            rows.push(OptionRowFacts {
                ix: ix.0,
                instrument: id.clone(),
                kind,
                strike,
                expiry_ts: meta.option_expiry_ts,
                deliverable_qty: meta.option_deliverable_qty.unwrap_or(Decimal::ZERO),
                multiplier: meta.contract_multiplier.unwrap_or(Decimal::ONE),
                underlying_ix,
                quote: meta.quote.clone(),
                underlying_base: underlying_meta.base.clone(),
                underlying_id,
            });
        }
        Self { rows, groups }
    }
}

impl GlobalState {
    /// The run's option topology, built on first use from the immutable registry.
    pub(crate) fn option_topology(&self) -> &OptionTopology {
        self.option_topology
            .get_or_init(|| OptionTopology::build(&self.registry))
    }
}

/// One structure recognized by the collateral classification (reported under the risk
/// section's `defined_risk_structures`).
///
/// `margin_relief` compares against the naked `premium_plus_pct_underlying` requirement
/// the same contracts would otherwise carry; it is `None` when the underlying has no mark
/// to price the naked alternative (never silently zero).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecognizedStructure {
    /// `vertical`, `covered_call`, or `cash_secured_put`.
    pub kind: &'static str,
    /// Instruments forming the structure (short leg first).
    pub legs: Vec<InstrumentId>,
    /// Contracts covered by this structure.
    #[serde(with = "rust_decimal::serde::str")]
    pub qty: Decimal,
    /// Additional cash the structure can lose beyond collateral already reserved:
    /// strike-diff notional for verticals, zero for covered calls (delivery comes from
    /// reserved shares), restricted strike cash for cash-secured puts.
    #[serde(with = "rust_decimal::serde::str")]
    pub max_loss: Decimal,
    /// Naked margin avoided by the recognition (naked requirement minus margin charged).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "rust_decimal::serde::str_option"
    )]
    pub margin_relief: Option<Decimal>,
}

/// Deterministic collateral snapshot for every shorted option row.
///
/// Structures are recognized greedily in registry order so no unit of collateral ever
/// double-covers: defined-risk verticals consume long option availability
/// (`max_loss_of_structure`), covered calls reserve underlying inventory
/// (`covered_underlying`), cash-secured puts restrict free quote cash
/// (`cash_secured_strike`; the cash stays in balances — the reservation only reduces
/// buying power, mirroring the equity-short restricted-proceeds mechanics), and any naked
/// remainder carries the configured `premium_plus_pct_underlying` margin.
#[derive(Debug, Default)]
pub(crate) struct OptionCollateral {
    /// Margin required per complete option row, keyed by registry row (`Some(None)` = a
    /// naked short with no underlying mark; rows absent from the map are not options).
    pub margin_by_row: rustc_hash::FxHashMap<usize, Option<Decimal>>,
    /// Total margin across priceable rows, per quote asset.
    pub margin_total: rustc_hash::FxHashMap<crate::instrument::Asset, Decimal>,
    /// Free cash restricted by cash-secured puts, per quote asset (ordered so reporting
    /// consumers can iterate deterministically without sorting).
    pub reserved_cash: std::collections::BTreeMap<crate::instrument::Asset, Decimal>,
    /// Underlying base units reserved by covered calls, per underlying registry row.
    pub reserved_underlying: rustc_hash::FxHashMap<usize, Decimal>,
    /// Structures recognized during classification, in recognition (registry) order.
    pub structures: Vec<RecognizedStructure>,
}

impl OptionCollateral {
    /// Margin + restricted cash charged against `quote` buying power.
    pub(crate) fn charged_against(&self, quote: &crate::instrument::Asset) -> Decimal {
        self.margin_total
            .get(quote)
            .copied()
            .unwrap_or(Decimal::ZERO)
            + self
                .reserved_cash
                .get(quote)
                .copied()
                .unwrap_or(Decimal::ZERO)
    }

    /// Underlying base units reserved on a registry row.
    pub(crate) fn reserved_underlying_qty(&self, ix: usize) -> Decimal {
        self.reserved_underlying
            .get(&ix)
            .copied()
            .unwrap_or(Decimal::ZERO)
    }
}

/// Remaining long availability for one vertical-offset group, consumed greedily in
/// ascending registry order.
///
/// Seeded lazily from live long positions on the group's first classified short; only
/// candidates with positive availability are materialized, and `cursor` skips fully
/// drained entries so repeated shorts in one group do total work proportional to the
/// legs actually matched, not the group size.
struct GroupPool {
    /// `(index into the group's candidate list, remaining availability)`.
    entries: Vec<(usize, Decimal)>,
    /// First entry that may still have availability.
    cursor: usize,
}

impl GroupPool {
    fn seed(state: &GlobalState, candidates: &[LongCandidate]) -> Self {
        Self {
            entries: candidates
                .iter()
                .enumerate()
                .filter_map(|(index, candidate)| {
                    let available = state.positions[candidate.ix].max(Decimal::ZERO);
                    (!available.is_zero()).then_some((index, available))
                })
                .collect(),
            cursor: 0,
        }
    }
}

/// Mutable pools consumed greedily while classifying short rows.
struct CollateralPools {
    /// Remaining long option contracts available for vertical offsets, per touched group.
    groups: rustc_hash::FxHashMap<GroupKey, GroupPool>,
    /// Remaining underlying inventory available for covered calls, per underlying row.
    underlying: rustc_hash::FxHashMap<usize, Decimal>,
    /// Remaining free cash available for cash-secured puts, per quote asset.
    cash: rustc_hash::FxHashMap<crate::instrument::Asset, Decimal>,
}

/// Compute the account's short-option collateral under `model`, optionally projecting
/// `extra_short` additional short contracts onto one row (the sell-gate hypothetical).
///
/// Iterates the run's [`OptionTopology`] rows (ascending registry order — the same order
/// the historical full-registry scan classified shorts in), so cost scales with the
/// option rows and the legs actually matched instead of the whole registry.
pub(crate) fn compute_option_collateral(
    state: &GlobalState,
    model: &crate::execution::ShortOptionMarginModel,
    extra_short: Option<(usize, Decimal)>,
) -> OptionCollateral {
    let topology = state.option_topology();
    let mut out = OptionCollateral::default();
    if topology.rows.is_empty() {
        return out;
    }
    let mut pools = CollateralPools {
        groups: rustc_hash::FxHashMap::default(),
        underlying: rustc_hash::FxHashMap::default(),
        cash: rustc_hash::FxHashMap::default(),
    };
    for facts in &topology.rows {
        let mut short = (-state.positions[facts.ix]).max(Decimal::ZERO);
        if let Some((extra_ix, extra)) = extra_short {
            if extra_ix == facts.ix {
                // `extra` may be negative for a covering-buy projection.
                short = (short + extra).max(Decimal::ZERO);
            }
        }
        if short.is_zero() {
            out.margin_by_row.insert(facts.ix, Some(Decimal::ZERO));
            continue;
        }
        classify_short_row(state, model, topology, &mut pools, &mut out, facts, short);
    }
    out
}

/// Naked `premium_plus_pct_underlying` margin per contract at current marks
/// (`max(a x U - OTM, b x U) x mult`); `None` when the underlying has no mark.
fn naked_margin_per_contract(
    state: &GlobalState,
    model: &crate::execution::ShortOptionMarginModel,
    facts: &OptionRowFacts,
) -> Option<Decimal> {
    let underlying_mid = state.mid_or_last_ix(facts.underlying_ix)?;
    let otm = match facts.kind {
        OptionKind::Call => (facts.strike - underlying_mid).max(Decimal::ZERO),
        OptionKind::Put => (underlying_mid - facts.strike).max(Decimal::ZERO),
    };
    Some((model.a() * underlying_mid - otm).max(model.b() * underlying_mid) * facts.multiplier)
}

/// Classify one short row's contracts: vertical offset, then covered call / cash-secured
/// put (physical contracts only), then naked margin on the remainder.
fn classify_short_row(
    state: &GlobalState,
    model: &crate::execution::ShortOptionMarginModel,
    topology: &OptionTopology,
    pools: &mut CollateralPools,
    out: &mut OptionCollateral,
    facts: &OptionRowFacts,
    short: Decimal,
) {
    let naked_per_contract = naked_margin_per_contract(state, model, facts);
    let mut remaining = short;
    let mut margin = Decimal::ZERO;
    // Defined-risk verticals: long legs on the same underlying + expiry + kind, greedily
    // in registry order; margin is the structure's max loss (`max_loss_of_structure`).
    let key = facts.group_key();
    if let Some(candidates) = topology.groups.get(&key) {
        let pool = pools
            .groups
            .entry(key)
            .or_insert_with(|| GroupPool::seed(state, candidates));
        while !remaining.is_zero() && pool.cursor < pool.entries.len() {
            let (candidate_index, available) = &mut pool.entries[pool.cursor];
            if available.is_zero() {
                pool.cursor += 1;
                continue;
            }
            let candidate = &candidates[*candidate_index];
            let qty = remaining.min(*available);
            *available -= qty;
            let max_loss = (facts.strike - candidate.strike).abs() * facts.multiplier * qty;
            margin += max_loss;
            out.structures.push(RecognizedStructure {
                kind: "vertical",
                legs: vec![facts.instrument.clone(), candidate.id.clone()],
                qty,
                max_loss,
                margin_relief: naked_per_contract.map(|naked| naked * qty - max_loss),
            });
            remaining -= qty;
        }
    }
    if !remaining.is_zero() && facts.deliverable_qty > Decimal::ZERO {
        remaining =
            reserve_physical_collateral(state, pools, out, facts, remaining, naked_per_contract);
    }
    if !remaining.is_zero() {
        let Some(per_contract) = naked_per_contract else {
            out.margin_by_row.insert(facts.ix, None);
            return;
        };
        margin += per_contract * remaining;
    }
    out.margin_by_row.insert(facts.ix, Some(margin));
    *out.margin_total
        .entry(facts.quote.clone())
        .or_insert(Decimal::ZERO) += margin;
}

/// Covered-call / cash-secured-put reservation for physically-settled contracts; returns
/// the contracts still uncollateralized.
fn reserve_physical_collateral(
    state: &GlobalState,
    pools: &mut CollateralPools,
    out: &mut OptionCollateral,
    facts: &OptionRowFacts,
    remaining: Decimal,
    naked_per_contract: Option<Decimal>,
) -> Decimal {
    match facts.kind {
        OptionKind::Call => {
            let pool = pools
                .underlying
                .entry(facts.underlying_ix)
                .or_insert_with(|| {
                    state
                        .balances
                        .get(&facts.underlying_base)
                        .copied()
                        .unwrap_or(Decimal::ZERO)
                        .max(Decimal::ZERO)
                });
            let covered = remaining.min(*pool / facts.deliverable_qty);
            *pool -= covered * facts.deliverable_qty;
            *out.reserved_underlying
                .entry(facts.underlying_ix)
                .or_insert(Decimal::ZERO) += covered * facts.deliverable_qty;
            if !covered.is_zero() {
                out.structures.push(RecognizedStructure {
                    kind: "covered_call",
                    legs: vec![facts.instrument.clone(), facts.underlying_id.clone()],
                    qty: covered,
                    // Assignment delivers the reserved shares; no further cash is at risk.
                    max_loss: Decimal::ZERO,
                    margin_relief: naked_per_contract.map(|naked| naked * covered),
                });
            }
            remaining - covered
        }
        OptionKind::Put => {
            let quote = facts.quote.clone();
            let pool = pools.cash.entry(quote.clone()).or_insert_with(|| {
                state
                    .balances
                    .get(&quote)
                    .copied()
                    .unwrap_or(Decimal::ZERO)
                    .max(Decimal::ZERO)
            });
            let per_contract = facts.strike * facts.deliverable_qty;
            let secured = remaining.min(*pool / per_contract);
            *pool -= secured * per_contract;
            *out.reserved_cash.entry(quote).or_insert(Decimal::ZERO) += secured * per_contract;
            if !secured.is_zero() {
                out.structures.push(RecognizedStructure {
                    kind: "cash_secured_put",
                    legs: vec![facts.instrument.clone()],
                    qty: secured,
                    // Worst case the restricted strike cash converts fully to stock.
                    max_loss: per_contract * secured,
                    margin_relief: naked_per_contract.map(|naked| naked * secured),
                });
            }
            remaining - secured
        }
    }
}

/// Maintenance sweep for short options: maintenance is the initial requirement recomputed
/// at current marks; a quote-asset pool is deficient when
/// `balances[quote] - restricted_short_proceeds - reserved_cash - margin_total < 0`.
/// Deficient pools force-cover the short row carrying the largest margin requirement
/// (largest margin first, ties by registry index) fully through the fill path
/// (`short_option_liquidation` blotter rows), repeating until no priced pool is deficient.
pub(crate) fn liquidate_short_option_maintenance(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    model: &crate::execution::ShortOptionMarginModel,
) {
    loop {
        let collateral = compute_option_collateral(state, model, None);
        // Loop-invariant across the row scan; recomputed each iteration because a forced
        // cover changes balances (restricted proceeds are equity-short state, untouched
        // here, but the recompute keeps the invariant obvious and cheap).
        let restricted = state.short.restricted_total();
        let worst = {
            let mut worst: Option<(usize, Decimal, Decimal)> = None;
            for facts in &state.option_topology().rows {
                if state.positions[facts.ix] >= Decimal::ZERO {
                    continue;
                }
                let Some(Some(margin)) = collateral.margin_by_row.get(&facts.ix) else {
                    continue;
                };
                if margin.is_zero() {
                    continue;
                }
                let quote_free = state
                    .balances
                    .get(&facts.quote)
                    .copied()
                    .unwrap_or(Decimal::ZERO);
                let free = quote_free - restricted - collateral.charged_against(&facts.quote);
                if free < Decimal::ZERO
                    && worst.is_none_or(|(_, worst_margin, _)| *margin > worst_margin)
                {
                    worst = Some((facts.ix, *margin, -free));
                }
            }
            worst
        };
        let Some((ix, _, shortfall)) = worst else {
            break;
        };
        if !force_cover_short_option(state, ts, ix, shortfall) {
            break;
        }
    }
}

/// Fully cover one deficient short option row at its current mark through the fill path
/// (mirrors the equity forced cover); returns `false` when the row has no mark.
fn force_cover_short_option(
    state: &mut GlobalState,
    ts: OffsetDateTime,
    ix: usize,
    shortfall: Decimal,
) -> bool {
    let Some(row) = option_row(state, ix) else {
        return false;
    };
    let position = state.positions[ix];
    let qty = (-position).max(Decimal::ZERO);
    let Some(mark) = state.mid_or_last_ix(ix) else {
        return false;
    };
    if qty.is_zero() {
        return false;
    }
    state.last_event_ts.get_or_insert(ts);
    let order_id = OrderId::from_synthetic_u64(state.fill_count + 1);
    state.apply_account(&AccountEvent::Fill {
        order_id,
        instrument: row.instrument.clone(),
        side: Side::Buy,
        price: mark,
        qty,
        fee: Decimal::ZERO,
        fee_asset: row.meta.quote.clone(),
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        simulation_model: Some(SHORT_OPTION_LIQUIDATION_SIMULATION_MODEL.into()),
        fee_schedule: None,
        participation_model: None,
        leg_group: None,
    });
    state.apply_balance_delta(&row.meta.base, qty);
    state.apply_balance_delta(&row.meta.quote, -(mark * qty * row.multiplier));
    state.liquidations.push(crate::state::LiquidationRecord {
        ts,
        instrument: row.instrument,
        qty: position,
        price: mark,
        shortfall,
        fee: Decimal::ZERO,
        model: SHORT_OPTION_LIQUIDATION_SIMULATION_MODEL,
    });
    true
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
            leg_group: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ShortOptionMarginModel;
    use crate::instrument::{Asset, InstrumentMeta, InstrumentRegistry, OptionContractMeta};
    use rustc_hash::FxHashMap;
    use std::collections::HashMap;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-06-01 15:00:00 UTC);
    const E1: OffsetDateTime = datetime!(2026-09-18 20:00:00 UTC);
    const E2: OffsetDateTime = datetime!(2026-12-18 21:00:00 UTC);
    const E3: OffsetDateTime = datetime!(2027-03-19 20:00:00 UTC);

    fn iid(symbol: &str) -> InstrumentId {
        InstrumentId::new("test", symbol)
    }

    fn dec(value: i64) -> Decimal {
        Decimal::from(value)
    }

    // ------------------------------------------------------------------------------
    // Oracle: the pre-topology implementation (full-registry scan), kept verbatim as
    // the executable contract the topology rewrite must reproduce byte-for-byte.
    // ------------------------------------------------------------------------------

    struct OracleCollateral {
        margin_by_row: Vec<Option<Decimal>>,
        margin_total: FxHashMap<Asset, Decimal>,
        reserved_cash: FxHashMap<Asset, Decimal>,
        reserved_underlying: FxHashMap<usize, Decimal>,
        structures: Vec<RecognizedStructure>,
    }

    struct OraclePools {
        long_options: Vec<Decimal>,
        underlying: FxHashMap<usize, Decimal>,
        cash: FxHashMap<Asset, Decimal>,
    }

    fn oracle_compute(
        state: &GlobalState,
        model: &ShortOptionMarginModel,
        extra_short: Option<(usize, Decimal)>,
    ) -> OracleCollateral {
        let n = state.registry.len();
        let mut pools = OraclePools {
            long_options: (0..n)
                .map(|ix| state.positions[ix].max(Decimal::ZERO))
                .collect(),
            underlying: FxHashMap::default(),
            cash: FxHashMap::default(),
        };
        let mut out = OracleCollateral {
            margin_by_row: vec![None; n],
            margin_total: FxHashMap::default(),
            reserved_cash: FxHashMap::default(),
            reserved_underlying: FxHashMap::default(),
            structures: Vec::new(),
        };
        for ix in 0..n {
            let Some(row) = option_row(state, ix) else {
                continue;
            };
            let mut short = (-state.positions[ix]).max(Decimal::ZERO);
            if let Some((extra_ix, extra)) = extra_short {
                if extra_ix == ix {
                    short = (short + extra).max(Decimal::ZERO);
                }
            }
            if short.is_zero() {
                out.margin_by_row[ix] = Some(Decimal::ZERO);
                continue;
            }
            oracle_classify_short_row(state, model, &mut pools, &mut out, &row, short);
        }
        out
    }

    fn oracle_naked_margin_per_contract(
        state: &GlobalState,
        model: &ShortOptionMarginModel,
        row: &OptionRow,
    ) -> Option<Decimal> {
        let underlying_mid = state.mid_or_last_ix(row.underlying_ix)?;
        let otm = match row.kind {
            OptionKind::Call => (row.strike - underlying_mid).max(Decimal::ZERO),
            OptionKind::Put => (underlying_mid - row.strike).max(Decimal::ZERO),
        };
        Some((model.a() * underlying_mid - otm).max(model.b() * underlying_mid) * row.multiplier)
    }

    fn oracle_classify_short_row(
        state: &GlobalState,
        model: &ShortOptionMarginModel,
        pools: &mut OraclePools,
        out: &mut OracleCollateral,
        row: &OptionRow,
        short: Decimal,
    ) {
        let naked_per_contract = oracle_naked_margin_per_contract(state, model, row);
        let mut remaining = short;
        let mut margin = Decimal::ZERO;
        for (long_ix, long_id, long_meta) in state.registry.iter() {
            if remaining.is_zero() {
                break;
            }
            let available = pools.long_options[long_ix.0];
            if available.is_zero()
                || long_meta.option_underlying != row.meta.option_underlying
                || long_meta.option_expiry_ts != row.meta.option_expiry_ts
                || long_meta.option_kind != Some(row.kind)
            {
                continue;
            }
            let Some(long_strike) = long_meta.option_strike else {
                continue;
            };
            let qty = remaining.min(available);
            pools.long_options[long_ix.0] -= qty;
            let max_loss = (row.strike - long_strike).abs() * row.multiplier * qty;
            margin += max_loss;
            out.structures.push(RecognizedStructure {
                kind: "vertical",
                legs: vec![row.instrument.clone(), long_id.clone()],
                qty,
                max_loss,
                margin_relief: naked_per_contract.map(|naked| naked * qty - max_loss),
            });
            remaining -= qty;
        }
        if !remaining.is_zero() && row.deliverable_qty > Decimal::ZERO {
            remaining = oracle_reserve_physical_collateral(
                state,
                pools,
                out,
                row,
                remaining,
                naked_per_contract,
            );
        }
        if !remaining.is_zero() {
            let Some(per_contract) = naked_per_contract else {
                out.margin_by_row[row.ix] = None;
                return;
            };
            margin += per_contract * remaining;
        }
        out.margin_by_row[row.ix] = Some(margin);
        *out.margin_total
            .entry(row.meta.quote.clone())
            .or_insert(Decimal::ZERO) += margin;
    }

    fn oracle_reserve_physical_collateral(
        state: &GlobalState,
        pools: &mut OraclePools,
        out: &mut OracleCollateral,
        row: &OptionRow,
        remaining: Decimal,
        naked_per_contract: Option<Decimal>,
    ) -> Decimal {
        match row.kind {
            OptionKind::Call => {
                let pool = pools
                    .underlying
                    .entry(row.underlying_ix)
                    .or_insert_with(|| {
                        let base = state
                            .registry
                            .meta(InstrumentIndex(row.underlying_ix))
                            .map(|meta| meta.base.clone());
                        base.and_then(|base| state.balances.get(&base).copied())
                            .unwrap_or(Decimal::ZERO)
                            .max(Decimal::ZERO)
                    });
                let covered = remaining.min(*pool / row.deliverable_qty);
                *pool -= covered * row.deliverable_qty;
                *out.reserved_underlying
                    .entry(row.underlying_ix)
                    .or_insert(Decimal::ZERO) += covered * row.deliverable_qty;
                if !covered.is_zero() {
                    let underlying = state
                        .registry
                        .id(InstrumentIndex(row.underlying_ix))
                        .cloned()
                        .expect("validated option underlying");
                    out.structures.push(RecognizedStructure {
                        kind: "covered_call",
                        legs: vec![row.instrument.clone(), underlying],
                        qty: covered,
                        max_loss: Decimal::ZERO,
                        margin_relief: naked_per_contract.map(|naked| naked * covered),
                    });
                }
                remaining - covered
            }
            OptionKind::Put => {
                let quote = row.meta.quote.clone();
                let pool = pools.cash.entry(quote.clone()).or_insert_with(|| {
                    state
                        .balances
                        .get(&quote)
                        .copied()
                        .unwrap_or(Decimal::ZERO)
                        .max(Decimal::ZERO)
                });
                let per_contract = row.strike * row.deliverable_qty;
                let secured = remaining.min(*pool / per_contract);
                *pool -= secured * per_contract;
                *out.reserved_cash.entry(quote).or_insert(Decimal::ZERO) += secured * per_contract;
                if !secured.is_zero() {
                    out.structures.push(RecognizedStructure {
                        kind: "cash_secured_put",
                        legs: vec![row.instrument.clone()],
                        qty: secured,
                        max_loss: per_contract * secured,
                        margin_relief: naked_per_contract.map(|naked| naked * secured),
                    });
                }
                remaining - secured
            }
        }
    }

    /// Assert the topology-based computation reproduces the oracle exactly: margins
    /// row-for-row, totals, reservations, and structures equal in order and content.
    fn assert_matches_oracle(
        state: &GlobalState,
        model: &ShortOptionMarginModel,
        extra_short: Option<(usize, Decimal)>,
    ) {
        let actual = compute_option_collateral(state, model, extra_short);
        let oracle = oracle_compute(state, model, extra_short);
        let n = state.registry.len();
        for ix in 0..n {
            assert_eq!(
                actual.margin_by_row.get(&ix).copied().unwrap_or(None),
                oracle.margin_by_row[ix],
                "margin_by_row mismatch at row {ix} (extra_short {extra_short:?})"
            );
            assert_eq!(
                actual.margin_by_row.contains_key(&ix),
                option_row(state, ix).is_some(),
                "margin_by_row entry presence mismatch at row {ix}"
            );
        }
        assert!(actual.margin_by_row.keys().all(|&ix| ix < n));
        assert_eq!(actual.margin_total, oracle.margin_total, "margin_total");
        let actual_reserved_cash: FxHashMap<Asset, Decimal> = actual
            .reserved_cash
            .iter()
            .map(|(asset, amount)| (asset.clone(), *amount))
            .collect();
        assert_eq!(actual_reserved_cash, oracle.reserved_cash, "reserved_cash");
        assert_eq!(
            actual.reserved_underlying, oracle.reserved_underlying,
            "reserved_underlying"
        );
        assert_eq!(actual.structures, oracle.structures, "structures");
    }

    // ------------------------------------------------------------------------------
    // Deterministic generator (no rand dependency): splitmix64.
    // ------------------------------------------------------------------------------

    struct Lcg(u64);

    impl Lcg {
        fn new(seed: u64) -> Self {
            Self(
                seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .wrapping_add(0xD1B5_4A32_D192_ED03),
            )
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }

        fn chance(&mut self, num: u64, den: u64) -> bool {
            self.below(den) < num
        }

        fn int_range(&mut self, lo: i64, hi: i64) -> i64 {
            lo + self.below((hi - lo + 1) as u64) as i64
        }

        /// Integer-or-fractional decimal in `[lo, hi]` (two decimal places when
        /// fractional).
        fn dec_range(&mut self, lo: i64, hi: i64) -> Decimal {
            if self.chance(1, 3) {
                Decimal::new(self.int_range(lo * 100, hi * 100), 2)
            } else {
                Decimal::from(self.int_range(lo, hi))
            }
        }
    }

    fn contract(
        rng: &mut Lcg,
        underlying: InstrumentId,
        kind: OptionKind,
        strike: Decimal,
        quote: &str,
    ) -> OptionContractMeta {
        OptionContractMeta {
            contract_multiplier: if rng.chance(1, 3) { dec(100) } else { dec(1) },
            tick_size: Decimal::new(1, 2),
            margin_initial_rate: None,
            expiry: "2026-12-18".into(),
            expiry_ts: E2,
            exercise_style: if rng.chance(1, 2) {
                OptionExerciseStyle::European
            } else {
                OptionExerciseStyle::American
            },
            settlement: if rng.chance(1, 2) {
                OptionSettlement::Cash
            } else {
                OptionSettlement::Physical
            },
            deliverable_qty: None,
            premium_currency: Asset::new(quote),
            auto_exercise_threshold: Decimal::new(1, 2),
            kind,
            strike,
            underlying,
            effective_ts: OffsetDateTime::UNIX_EPOCH,
            provenance: "test".into(),
        }
    }

    /// One randomized option row: random underlying (sometimes a ghost id that is never
    /// registered), kind, strike, quote, expiry (sometimes `None`), deliverable, and
    /// multiplier — degraded to incomplete metadata sometimes (still a vertical long-leg
    /// candidate when only style/settlement/threshold are missing, never classified as a
    /// short).
    fn random_option_meta(rng: &mut Lcg, underlying_count: usize, i: usize) -> InstrumentMeta {
        let expiries = [None, Some(E1), Some(E2), Some(E3)];
        let underlying = if rng.chance(1, 8) {
            iid("GHOST") // never registered: candidate for nothing, short for nothing
        } else {
            iid(&format!("UND{}", rng.below(underlying_count as u64)))
        };
        let kind = if rng.chance(1, 2) {
            OptionKind::Call
        } else {
            OptionKind::Put
        };
        let strike = rng.dec_range(50, 150);
        let quote = if rng.chance(1, 5) { "EUR" } else { "USD" };
        let mut meta = InstrumentMeta::option_meta(
            format!("OB{i}").as_str(),
            quote,
            contract(rng, underlying, kind, strike, quote),
        );
        meta.option_expiry_ts = expiries[rng.below(4) as usize];
        meta.option_deliverable_qty = match rng.below(4) {
            0 => None,
            1 => Some(Decimal::ZERO),
            2 => Some(dec(100)),
            _ => Some(rng.dec_range(1, 60)),
        };
        if rng.chance(1, 6) {
            meta.contract_multiplier = None;
        }
        match rng.below(12) {
            0 => meta.option_settlement = None,
            1 => meta.option_exercise_style = None,
            2 => meta.option_auto_exercise_threshold = None,
            3 => meta.option_strike = None,
            4 => meta.option_kind = None,
            _ => {}
        }
        meta
    }

    /// Quote balances from absent to negative to ample, plus per-underlying inventory.
    fn random_balances(rng: &mut Lcg, underlying_count: usize) -> HashMap<Asset, Decimal> {
        let mut balances = HashMap::new();
        for asset in ["USD", "EUR"] {
            let amount = match rng.below(5) {
                0 => continue,
                1 => rng.dec_range(0, 100),
                2 => rng.dec_range(100, 20_000),
                3 => rng.dec_range(20_000, 10_000_000),
                _ => -rng.dec_range(0, 5_000),
            };
            balances.insert(Asset::new(asset), amount);
        }
        for j in 0..underlying_count {
            if rng.chance(2, 3) {
                balances.insert(Asset::new(format!("UB{j}")), rng.dec_range(-200, 5_000));
            }
        }
        balances
    }

    /// Randomized registry/positions/balances/marks: mixed option and non-option rows,
    /// shared and distinct vertical groups, ghost underlyings, incomplete option rows,
    /// missing marks, tight and ample pools, long/short/fractional positions.
    fn random_state(rng: &mut Lcg) -> GlobalState {
        let underlying_count = 1 + rng.below(4) as usize;
        let option_count = 3 + rng.below(50) as usize;
        let plain_count = rng.below(6) as usize;
        let mut instruments = HashMap::new();
        for j in 0..underlying_count {
            let quote = if rng.chance(1, 4) { "EUR" } else { "USD" };
            instruments.insert(
                iid(&format!("UND{j}")),
                InstrumentMeta::spot(format!("UB{j}").as_str(), quote),
            );
        }
        for p in 0..plain_count {
            instruments.insert(
                iid(&format!("PLAIN{p}")),
                InstrumentMeta::spot(format!("PB{p}").as_str(), "USD"),
            );
        }
        for i in 0..option_count {
            instruments.insert(
                iid(&format!("OPT{i:03}")),
                random_option_meta(rng, underlying_count, i),
            );
        }
        let balances = random_balances(rng, underlying_count);
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        state.last_event_ts = Some(NOW);
        for j in 0..underlying_count {
            if rng.chance(3, 4) {
                let ix = state
                    .registry
                    .index_of(&iid(&format!("UND{j}")))
                    .expect("registered")
                    .0;
                let mid = rng.dec_range(40, 160);
                state.l1[ix] = Some((NOW, mid, mid));
            }
        }
        let n = state.registry.len();
        for ix in 0..n {
            state.positions[ix] = match rng.below(5) {
                0 | 1 => Decimal::ZERO,
                2 => rng.dec_range(1, 25),
                3 => -rng.dec_range(1, 25),
                _ => rng.dec_range(-8, 8),
            };
        }
        state
    }

    /// 200 randomized registries x (no projection + 4 random sell/buy projections),
    /// each asserted equal to the oracle field-for-field.
    #[test]
    fn topology_collateral_matches_oracle_on_randomized_registries() {
        for seed in 0..200u64 {
            let mut rng = Lcg::new(seed);
            let state = random_state(&mut rng);
            let model = if seed % 3 == 0 {
                ShortOptionMarginModel::PremiumPlusPctUnderlying {
                    a: Decimal::new(25, 2),
                    b: Decimal::new(15, 2),
                }
            } else {
                ShortOptionMarginModel::default()
            };
            assert_matches_oracle(&state, &model, None);
            let n = state.registry.len() as u64;
            for _ in 0..4 {
                let ix = rng.below(n) as usize;
                let magnitude = rng.dec_range(1, 15);
                let extra = if rng.chance(1, 3) {
                    -magnitude
                } else {
                    magnitude
                };
                assert_matches_oracle(&state, &model, Some((ix, extra)));
            }
        }
    }

    // ------------------------------------------------------------------------------
    // Directed coverage: explicit structures, pool sharing, quirks, projections,
    // sparse registries, forced-liquidation ordering.
    // ------------------------------------------------------------------------------

    fn directed_option(
        underlying: &str,
        kind: OptionKind,
        strike: i64,
        deliverable: Option<i64>,
    ) -> InstrumentMeta {
        let mut meta = InstrumentMeta::option_meta(
            "OPT",
            "USD",
            OptionContractMeta {
                contract_multiplier: dec(100),
                tick_size: Decimal::new(1, 2),
                margin_initial_rate: None,
                expiry: "2026-09-18".into(),
                expiry_ts: E1,
                exercise_style: OptionExerciseStyle::European,
                settlement: if deliverable.is_some() {
                    OptionSettlement::Physical
                } else {
                    OptionSettlement::Cash
                },
                deliverable_qty: deliverable.map(Decimal::from),
                premium_currency: Asset::new("USD"),
                auto_exercise_threshold: Decimal::new(1, 2),
                kind,
                strike: dec(strike),
                underlying: iid(underlying),
                effective_ts: OffsetDateTime::UNIX_EPOCH,
                provenance: "test".into(),
            },
        );
        meta.base = Asset::new("OPTBASE");
        meta
    }

    struct DirectedRow {
        symbol: &'static str,
        meta: InstrumentMeta,
        position: i64,
        mark: Option<i64>,
    }

    fn directed_state(
        underlying_mark: Option<i64>,
        usd: i64,
        underlying_shares: i64,
        rows: Vec<DirectedRow>,
    ) -> GlobalState {
        let mut instruments = HashMap::from([(iid("SPY"), InstrumentMeta::spot("SPYB", "USD"))]);
        for row in &rows {
            let mut meta = row.meta.clone();
            meta.base = Asset::new(format!("{}B", row.symbol));
            instruments.insert(iid(row.symbol), meta);
        }
        let mut balances = HashMap::from([(Asset::new("USD"), dec(usd))]);
        if underlying_shares != 0 {
            balances.insert(Asset::new("SPYB"), dec(underlying_shares));
        }
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        state.last_event_ts = Some(NOW);
        if let Some(mark) = underlying_mark {
            let ix = state.registry.index_of(&iid("SPY")).expect("registered").0;
            state.l1[ix] = Some((NOW, dec(mark), dec(mark)));
        }
        for row in rows {
            let ix = state
                .registry
                .index_of(&iid(row.symbol))
                .expect("registered")
                .0;
            state.positions[ix] = dec(row.position);
            if let Some(mark) = row.mark {
                state.l1[ix] = Some((NOW, dec(mark), dec(mark)));
            }
        }
        state
    }

    fn margin_at(
        collateral: &OptionCollateral,
        state: &GlobalState,
        symbol: &str,
    ) -> Option<Decimal> {
        let ix = state.registry.index_of(&iid(symbol)).expect("registered").0;
        collateral.margin_by_row.get(&ix).copied().unwrap_or(None)
    }

    #[test]
    fn multiple_shorts_share_one_long_pool_greedily_in_registry_order() {
        // OPTA long 5 @K100; OPTB short 3 @K105; OPTC short 4 @K110 — same group.
        let state = directed_state(
            Some(100),
            1_000_000,
            0,
            vec![
                DirectedRow {
                    symbol: "OPTA",
                    meta: directed_option("SPY", OptionKind::Call, 100, None),
                    position: 5,
                    mark: None,
                },
                DirectedRow {
                    symbol: "OPTB",
                    meta: directed_option("SPY", OptionKind::Call, 105, None),
                    position: -3,
                    mark: None,
                },
                DirectedRow {
                    symbol: "OPTC",
                    meta: directed_option("SPY", OptionKind::Call, 110, None),
                    position: -4,
                    mark: None,
                },
            ],
        );
        let model = ShortOptionMarginModel::default();
        assert_matches_oracle(&state, &model, None);
        let collateral = compute_option_collateral(&state, &model, None);
        // OPTB: fully vertical against OPTA, max loss 5 x 100 x 3.
        assert_eq!(margin_at(&collateral, &state, "OPTB"), Some(dec(1_500)));
        // OPTC: 2 vertical (10 x 100 x 2) + 2 naked (max(0.2x100-10, 0.1x100) x 100 = 1000/contract).
        assert_eq!(margin_at(&collateral, &state, "OPTC"), Some(dec(4_000)));
        assert_eq!(margin_at(&collateral, &state, "OPTA"), Some(Decimal::ZERO));
        let kinds: Vec<(&str, Decimal)> = collateral
            .structures
            .iter()
            .map(|s| (s.kind, s.qty))
            .collect();
        assert_eq!(kinds, vec![("vertical", dec(3)), ("vertical", dec(2))]);
        assert_eq!(
            collateral.structures[1].legs,
            vec![iid("OPTC"), iid("OPTA")]
        );
    }

    #[test]
    fn covered_call_cash_secured_put_and_naked_remainders() {
        // Physical call short 5 with 320 shares (deliverable 100 -> 3.2 covered) and a
        // physical put short 4 with tight cash (K90 x 100 = 9000/contract).
        let state = directed_state(
            Some(100),
            20_000,
            320,
            vec![
                DirectedRow {
                    symbol: "OPTC",
                    meta: directed_option("SPY", OptionKind::Call, 100, Some(100)),
                    position: -5,
                    mark: None,
                },
                DirectedRow {
                    symbol: "OPTP",
                    meta: directed_option("SPY", OptionKind::Put, 90, Some(100)),
                    position: -4,
                    mark: None,
                },
            ],
        );
        let model = ShortOptionMarginModel::default();
        assert_matches_oracle(&state, &model, None);
        let collateral = compute_option_collateral(&state, &model, None);
        let spy_ix = state.registry.index_of(&iid("SPY")).expect("registered").0;
        assert_eq!(collateral.reserved_underlying_qty(spy_ix), dec(320));
        // Put: covers 20000/9000 = 2.2... contracts of cash-secured; remainder naked.
        let reserved: Decimal = collateral
            .reserved_cash
            .get(&Asset::new("USD"))
            .copied()
            .unwrap();
        assert!(reserved > Decimal::ZERO && reserved <= dec(20_000));
        let kinds: Vec<&str> = collateral.structures.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, vec!["covered_call", "cash_secured_put"]);
    }

    #[test]
    fn unpriceable_underlying_quirk_preserves_structures_and_consumed_pools() {
        // No SPY mark. OPTA long 10 @K100; OPTB short 4 (fully vertical -> priced
        // margin, no relief); OPTC short 8 (6 vertical + 2 naked -> unpriceable:
        // margin None, margin_total untouched, structures retained, pool consumed).
        let state = directed_state(
            None,
            1_000_000,
            0,
            vec![
                DirectedRow {
                    symbol: "OPTA",
                    meta: directed_option("SPY", OptionKind::Call, 100, None),
                    position: 10,
                    mark: None,
                },
                DirectedRow {
                    symbol: "OPTB",
                    meta: directed_option("SPY", OptionKind::Call, 105, None),
                    position: -4,
                    mark: None,
                },
                DirectedRow {
                    symbol: "OPTC",
                    meta: directed_option("SPY", OptionKind::Call, 110, None),
                    position: -8,
                    mark: None,
                },
            ],
        );
        let model = ShortOptionMarginModel::default();
        assert_matches_oracle(&state, &model, None);
        let collateral = compute_option_collateral(&state, &model, None);
        assert_eq!(margin_at(&collateral, &state, "OPTB"), Some(dec(2_000)));
        assert_eq!(margin_at(&collateral, &state, "OPTC"), None);
        // Only OPTB's fully-defined margin lands in the total.
        assert_eq!(
            collateral.margin_total.get(&Asset::new("USD")).copied(),
            Some(dec(2_000))
        );
        // Both verticals were still recognized (4 then 6 = the whole long pool).
        let qtys: Vec<Decimal> = collateral.structures.iter().map(|s| s.qty).collect();
        assert_eq!(qtys, vec![dec(4), dec(6)]);
        assert!(collateral
            .structures
            .iter()
            .all(|s| s.margin_relief.is_none()));
    }

    #[test]
    fn sparse_options_inside_large_non_option_registry() {
        let mut rng = Lcg::new(424_242);
        for _ in 0..3 {
            let mut state = random_state(&mut rng);
            // Blow the registry up with non-option rows around the option rows.
            let mut instruments: HashMap<InstrumentId, InstrumentMeta> = state
                .registry
                .iter()
                .map(|(_, id, meta)| (id.clone(), meta.clone()))
                .collect();
            let positions: HashMap<InstrumentId, Decimal> = state
                .registry
                .iter()
                .map(|(ix, id, _)| (id.clone(), state.positions[ix.0]))
                .collect();
            for filler in 0..400 {
                instruments.insert(
                    iid(&format!("AFILL{filler:04}")),
                    InstrumentMeta::spot(format!("FB{filler}").as_str(), "USD"),
                );
                instruments.insert(
                    iid(&format!("ZFILL{filler:04}")),
                    InstrumentMeta::spot(format!("ZB{filler}").as_str(), "USD"),
                );
            }
            let marks: HashMap<InstrumentId, (OffsetDateTime, Decimal, Decimal)> = state
                .registry
                .iter()
                .filter_map(|(ix, id, _)| state.l1[ix.0].map(|l1| (id.clone(), l1)))
                .collect();
            let balances = state.balances.clone();
            let mut rebuilt =
                GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
            rebuilt.last_event_ts = Some(NOW);
            for (id, position) in &positions {
                let ix = rebuilt.registry.index_of(id).expect("registered").0;
                rebuilt.positions[ix] = *position;
            }
            for (id, l1) in &marks {
                let ix = rebuilt.registry.index_of(id).expect("registered").0;
                rebuilt.l1[ix] = Some(*l1);
            }
            state = rebuilt;
            let model = ShortOptionMarginModel::default();
            assert_matches_oracle(&state, &model, None);
            let collateral = compute_option_collateral(&state, &model, None);
            // Entries exist only for complete option rows, never the 800 fillers.
            assert!(collateral.margin_by_row.len() < state.registry.len() - 800);
        }
    }

    #[test]
    fn projections_match_oracle_including_covering_buys_and_non_option_rows() {
        let state = directed_state(
            Some(100),
            50_000,
            100,
            vec![
                DirectedRow {
                    symbol: "OPTA",
                    meta: directed_option("SPY", OptionKind::Call, 100, Some(100)),
                    position: -2,
                    mark: None,
                },
                DirectedRow {
                    symbol: "OPTP",
                    meta: directed_option("SPY", OptionKind::Put, 95, Some(100)),
                    position: 0,
                    mark: None,
                },
            ],
        );
        let model = ShortOptionMarginModel::default();
        let opt_a = state.registry.index_of(&iid("OPTA")).expect("row").0;
        let opt_p = state.registry.index_of(&iid("OPTP")).expect("row").0;
        let spy = state.registry.index_of(&iid("SPY")).expect("row").0;
        for projection in [
            None,
            Some((opt_p, dec(3))),  // fresh short on a flat row
            Some((opt_a, dec(5))),  // deepen an existing short
            Some((opt_a, dec(-2))), // covering buy releases the short entirely
            Some((opt_a, dec(-1))), // partial cover
            Some((spy, dec(4))),    // non-option row: projection is inert
        ] {
            assert_matches_oracle(&state, &model, projection);
        }
        let covered = compute_option_collateral(&state, &model, Some((opt_a, dec(-2))));
        assert_eq!(margin_at(&covered, &state, "OPTA"), Some(Decimal::ZERO));
        let inert = compute_option_collateral(&state, &model, Some((spy, dec(4))));
        let baseline = compute_option_collateral(&state, &model, None);
        assert_eq!(inert.margin_by_row, baseline.margin_by_row);
        assert_eq!(inert.structures, baseline.structures);
    }

    #[test]
    fn empty_and_zero_short_registries_take_fast_paths() {
        // No option rows at all.
        let mut instruments = HashMap::new();
        for p in 0..10 {
            instruments.insert(
                iid(&format!("PLAIN{p}")),
                InstrumentMeta::spot(format!("PB{p}").as_str(), "USD"),
            );
        }
        let state = GlobalState::new(
            InstrumentRegistry::from_instruments(instruments),
            HashMap::new(),
        );
        let model = ShortOptionMarginModel::default();
        assert_matches_oracle(&state, &model, None);
        let collateral = compute_option_collateral(&state, &model, None);
        assert!(collateral.margin_by_row.is_empty());
        assert!(collateral.structures.is_empty());
        // Option rows present but nothing short: every option row reports Some(0).
        let state = directed_state(
            Some(100),
            10_000,
            0,
            vec![DirectedRow {
                symbol: "OPTA",
                meta: directed_option("SPY", OptionKind::Call, 100, None),
                position: 3,
                mark: None,
            }],
        );
        assert_matches_oracle(&state, &model, None);
        let collateral = compute_option_collateral(&state, &model, None);
        assert_eq!(margin_at(&collateral, &state, "OPTA"), Some(Decimal::ZERO));
        assert!(collateral.margin_total.is_empty());
    }

    #[test]
    fn cloned_state_reuses_topology_and_stays_equal() {
        let mut rng = Lcg::new(7);
        let state = random_state(&mut rng);
        let model = ShortOptionMarginModel::default();
        let before = compute_option_collateral(&state, &model, None);
        let cloned = state.clone();
        let after = compute_option_collateral(&cloned, &model, None);
        assert_eq!(before.margin_by_row, after.margin_by_row);
        assert_eq!(before.margin_total, after.margin_total);
        assert_eq!(before.structures, after.structures);
        assert_matches_oracle(&cloned, &model, None);
    }

    #[test]
    fn maintenance_liquidates_largest_margin_first_with_repeated_recomputation() {
        // Two naked shorts, USD pool deficient: the larger margin row (OPTB: ATM K100)
        // covers first; recomputation then still finds a deficit and covers OPTA.
        let mut state = directed_state(
            Some(100),
            1_000, // far below the combined margin requirement
            0,
            vec![
                DirectedRow {
                    symbol: "OPTA",
                    meta: directed_option("SPY", OptionKind::Call, 120, None),
                    position: -1,
                    mark: Some(1),
                },
                DirectedRow {
                    symbol: "OPTB",
                    meta: directed_option("SPY", OptionKind::Call, 100, None),
                    position: -2,
                    mark: Some(3),
                },
            ],
        );
        let model = ShortOptionMarginModel::default();
        // OPTB margin: max(0.2x100, 0.1x100) x 100 x 2 = 4000; OPTA: OTM 20 -> max(0, 10) x 100 = 1000.
        liquidate_short_option_maintenance(&mut state, NOW, &model);
        let covered: Vec<InstrumentId> = state
            .liquidations
            .iter()
            .map(|record| record.instrument.clone())
            .collect();
        assert_eq!(covered, vec![iid("OPTB"), iid("OPTA")]);
        assert!(state
            .positions
            .iter()
            .all(|p| p.is_zero() || p.is_sign_positive()));
        assert_eq!(
            state.liquidations[0].model,
            SHORT_OPTION_LIQUIDATION_SIMULATION_MODEL
        );
    }

    #[test]
    fn maintenance_leaves_funded_shorts_untouched() {
        let mut state = directed_state(
            Some(100),
            1_000_000,
            0,
            vec![DirectedRow {
                symbol: "OPTA",
                meta: directed_option("SPY", OptionKind::Call, 100, None),
                position: -2,
                mark: Some(3),
            }],
        );
        let model = ShortOptionMarginModel::default();
        liquidate_short_option_maintenance(&mut state, NOW, &model);
        assert!(state.liquidations.is_empty());
        let ix = state.registry.index_of(&iid("OPTA")).expect("row").0;
        assert_eq!(state.positions[ix], dec(-2));
    }
}
