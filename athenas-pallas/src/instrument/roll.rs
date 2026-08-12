//! Explicit dated-futures roll policies and an auditable close/open ledger.
//!
//! Continuous/parent vendor symbology stays rejected at the data boundary. Rolls happen only when
//! a configured [`DatedFuturesRollPolicy`] names the from/to contracts and the roll instant.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::events::FillRecord;
use crate::events::{Error, Result};
use crate::events::{OrderId, Side};
use crate::instrument::registry::InstrumentId;
use crate::state::GlobalState;

/// One dated contract in a roll chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatedContractLeg {
    /// Dated instrument (raw symbol, e.g. `ESZ4`).
    pub instrument: InstrumentId,
    /// Quote value of one price point (must match registry meta when applied to state).
    pub contract_multiplier: Decimal,
    /// Contract expiry / last trade date (audit metadata).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<String>,
}

/// Explicit front→back roll at a fixed UTC instant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollTransition {
    /// Instant the roll executes (inclusive: front is closed at this timestamp).
    #[serde(with = "time::serde::rfc3339")]
    pub roll_at: OffsetDateTime,
    /// Contract closed.
    pub from: InstrumentId,
    /// Contract opened.
    pub to: InstrumentId,
}

/// Configured dated-futures roll rule: legs plus an explicit transition schedule.
///
/// No vendor-implied continuous/parent mapping. The schedule must name every close/open pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatedFuturesRollPolicy {
    /// Product root label for audit (e.g. `ES`).
    pub root: String,
    /// Dated contracts in chronological front-to-back order.
    pub legs: Vec<DatedContractLeg>,
    /// Ordered roll transitions; each `from`/`to` must appear in [`Self::legs`].
    pub transitions: Vec<RollTransition>,
}

/// One side of a roll (close of front or open of next).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollFillLeg {
    /// Contract traded.
    pub instrument: InstrumentId,
    /// Close uses the opposite of the open position; open restores the same exposure side.
    pub side: Side,
    /// Absolute contract quantity rolled.
    pub qty: Decimal,
    /// Explicit fill price for this leg.
    pub price: Decimal,
    /// Multiplier used for realized PnL on the close (and recorded on the open for audit).
    pub contract_multiplier: Decimal,
}

/// One auditable close/open roll.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollLedgerEntry {
    /// Policy root label.
    pub root: String,
    /// Roll timestamp.
    #[serde(with = "time::serde::rfc3339")]
    pub roll_at: OffsetDateTime,
    /// Close of the front contract.
    pub close: RollFillLeg,
    /// Open of the next contract.
    pub open: RollFillLeg,
    /// Realized PnL on the close leg: `(close_price - entry) * signed_qty * multiplier`.
    pub realized_pnl: Decimal,
}

/// Append-only close/open roll audit trail.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollLedger {
    /// Chronological roll entries.
    pub entries: Vec<RollLedgerEntry>,
}

/// Simulation model label stamped on fill-log rows produced by a roll.
pub const FUTURES_ROLL_SIMULATION_MODEL: &str = "futures_roll";

impl DatedFuturesRollPolicy {
    /// Validate legs and transitions (non-empty, known ids, chronological, no duplicate instants).
    pub fn validate(&self) -> Result<()> {
        let known = self.validate_legs()?;
        self.validate_transitions(&known)
    }

    /// Leg invariants: non-empty root and legs, positive multipliers, unique instruments.
    ///
    /// Returns the set of known leg instruments for transition validation.
    fn validate_legs(&self) -> Result<std::collections::BTreeSet<InstrumentId>> {
        if self.root.trim().is_empty() {
            return Err(Error::Invalid(
                "dated futures roll policy requires a non-empty root".into(),
            ));
        }
        if self.legs.is_empty() {
            return Err(Error::Invalid(format!(
                "dated futures roll policy '{}': at least one dated leg is required",
                self.root
            )));
        }
        for leg in &self.legs {
            if !leg.contract_multiplier.is_sign_positive() {
                return Err(Error::Invalid(format!(
                    "dated futures roll policy '{}': leg {} requires a positive contract_multiplier",
                    self.root, leg.instrument
                )));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for leg in &self.legs {
            if !seen.insert(leg.instrument.clone()) {
                return Err(Error::Invalid(format!(
                    "dated futures roll policy '{}': duplicate leg {}",
                    self.root, leg.instrument
                )));
            }
        }
        Ok(seen)
    }

    /// Transition invariants: known from/to legs, contract change, strictly increasing instants.
    fn validate_transitions(&self, known: &std::collections::BTreeSet<InstrumentId>) -> Result<()> {
        let mut prev_at: Option<OffsetDateTime> = None;
        for transition in &self.transitions {
            if !known.contains(&transition.from) {
                return Err(Error::Invalid(format!(
                    "dated futures roll policy '{}': transition from unknown leg {}",
                    self.root, transition.from
                )));
            }
            if !known.contains(&transition.to) {
                return Err(Error::Invalid(format!(
                    "dated futures roll policy '{}': transition to unknown leg {}",
                    self.root, transition.to
                )));
            }
            if transition.from == transition.to {
                return Err(Error::Invalid(format!(
                    "dated futures roll policy '{}': roll must change contract (got {})",
                    self.root, transition.from
                )));
            }
            if let Some(prev) = prev_at {
                if transition.roll_at <= prev {
                    return Err(Error::Invalid(format!(
                        "dated futures roll policy '{}': transitions must be strictly increasing in time",
                        self.root
                    )));
                }
            }
            prev_at = Some(transition.roll_at);
        }
        Ok(())
    }

    /// Active dated contract at `ts` (before the first roll → first leg; after a roll → its `to`).
    pub fn active_at(&self, ts: OffsetDateTime) -> Result<&InstrumentId> {
        self.validate()?;
        self.active_at_validated(ts)
    }

    /// [`Self::active_at`] for a policy already checked by [`Self::validate`].
    fn active_at_validated(&self, ts: OffsetDateTime) -> Result<&InstrumentId> {
        let mut active = &self.legs[0].instrument;
        for transition in &self.transitions {
            if ts < transition.roll_at {
                break;
            }
            if active != &transition.from {
                return Err(Error::Invalid(format!(
                    "dated futures roll policy '{}': schedule broken at {}: active {} but rolling from {}",
                    self.root, transition.roll_at, active, transition.from
                )));
            }
            active = &transition.to;
        }
        Ok(active)
    }

    /// Transition that fires exactly at `ts`, if any.
    pub fn transition_at(&self, ts: OffsetDateTime) -> Result<Option<&RollTransition>> {
        self.validate()?;
        Ok(self.transition_at_validated(ts))
    }

    /// [`Self::transition_at`] for a policy already checked by [`Self::validate`].
    fn transition_at_validated(&self, ts: OffsetDateTime) -> Option<&RollTransition> {
        self.transitions.iter().find(|t| t.roll_at == ts)
    }

    /// Leg metadata for `instrument`.
    pub fn leg(&self, instrument: &InstrumentId) -> Option<&DatedContractLeg> {
        self.legs.iter().find(|leg| &leg.instrument == instrument)
    }
}

impl RollLedger {
    /// Append a completed roll entry.
    pub fn push(&mut self, entry: RollLedgerEntry) {
        self.entries.push(entry);
    }

    /// Number of recorded rolls.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no rolls have been recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Build the close/open ledger entry for one roll without mutating account state.
///
/// `signed_qty` is the open front position (positive long / negative short). Realized PnL uses
/// `(close_price - average_entry) * signed_qty * multiplier`.
pub fn build_roll_entry(
    policy: &DatedFuturesRollPolicy,
    transition: &RollTransition,
    signed_qty: Decimal,
    average_entry: Decimal,
    close_price: Decimal,
    open_price: Decimal,
) -> Result<RollLedgerEntry> {
    policy.validate()?;
    build_roll_entry_validated(
        policy,
        transition,
        signed_qty,
        average_entry,
        close_price,
        open_price,
    )
}

/// [`build_roll_entry`] for a policy already checked by [`DatedFuturesRollPolicy::validate`].
fn build_roll_entry_validated(
    policy: &DatedFuturesRollPolicy,
    transition: &RollTransition,
    signed_qty: Decimal,
    average_entry: Decimal,
    close_price: Decimal,
    open_price: Decimal,
) -> Result<RollLedgerEntry> {
    if signed_qty.is_zero() {
        return Err(Error::Invalid(format!(
            "dated futures roll '{}': cannot roll a flat position",
            policy.root
        )));
    }
    let from_leg = policy.leg(&transition.from).ok_or_else(|| {
        Error::Invalid(format!(
            "dated futures roll '{}': missing from-leg {}",
            policy.root, transition.from
        ))
    })?;
    let to_leg = policy.leg(&transition.to).ok_or_else(|| {
        Error::Invalid(format!(
            "dated futures roll '{}': missing to-leg {}",
            policy.root, transition.to
        ))
    })?;
    if from_leg.contract_multiplier != to_leg.contract_multiplier {
        return Err(Error::Invalid(format!(
            "dated futures roll '{}': close/open multipliers must match ({} vs {})",
            policy.root, from_leg.contract_multiplier, to_leg.contract_multiplier
        )));
    }
    let qty = signed_qty.abs();
    let mult = from_leg.contract_multiplier;
    let close_side = if signed_qty.is_sign_positive() {
        Side::Sell
    } else {
        Side::Buy
    };
    let open_side = close_side.opposite();
    let realized_pnl = (close_price - average_entry) * signed_qty * mult;
    Ok(RollLedgerEntry {
        root: policy.root.clone(),
        roll_at: transition.roll_at,
        close: RollFillLeg {
            instrument: transition.from.clone(),
            side: close_side,
            qty,
            price: close_price,
            contract_multiplier: mult,
        },
        open: RollFillLeg {
            instrument: transition.to.clone(),
            side: open_side,
            qty,
            price: open_price,
            contract_multiplier: mult,
        },
        realized_pnl,
    })
}

/// Apply every transition with `roll_at <= ts` that has not yet been considered.
///
/// `applied_through` is the count of transitions already processed (including flat skips).
/// Flat front positions skip the transition without writing a ledger entry. Prices come from
/// `price_for`; missing quotes fall back across legs and error only when neither leg has a mark.
pub fn apply_due_rolls(
    state: &mut GlobalState,
    ledger: &mut RollLedger,
    policy: &DatedFuturesRollPolicy,
    applied_through: &mut usize,
    ts: OffsetDateTime,
    price_for: impl FnMut(&InstrumentId) -> Option<Decimal>,
) -> Result<usize> {
    policy.validate()?;
    apply_due_rolls_validated(state, ledger, policy, applied_through, ts, price_for)
}

/// [`apply_due_rolls`] for a policy already checked by [`DatedFuturesRollPolicy::validate`]
/// (e.g. validated once at replay startup).
#[inline]
pub(crate) fn apply_due_rolls_validated(
    state: &mut GlobalState,
    ledger: &mut RollLedger,
    policy: &DatedFuturesRollPolicy,
    applied_through: &mut usize,
    ts: OffsetDateTime,
    mut price_for: impl FnMut(&InstrumentId) -> Option<Decimal>,
) -> Result<usize> {
    let mut recorded = 0usize;
    while *applied_through < policy.transitions.len() {
        let transition = &policy.transitions[*applied_through];
        if ts < transition.roll_at {
            break;
        }
        let close_price = price_for(&transition.from)
            .or_else(|| price_for(&transition.to))
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "dated futures roll '{}': no mark for {} or {} at {}",
                    policy.root, transition.from, transition.to, transition.roll_at
                ))
            })?;
        let open_price = price_for(&transition.to).unwrap_or(close_price);
        if apply_scheduled_roll_validated(
            state,
            ledger,
            policy,
            transition.roll_at,
            close_price,
            open_price,
        )?
        .is_some()
        {
            recorded += 1;
        }
        *applied_through += 1;
    }
    Ok(recorded)
}

/// Execute one scheduled roll: close front, open next, append ledger + fill-log rows.
///
/// Returns `Ok(None)` when no transition fires at `ts`, or when the front position is flat.
/// Returns `Ok(Some(index))` with the new ledger entry index when a roll is recorded.
pub fn apply_scheduled_roll(
    state: &mut GlobalState,
    ledger: &mut RollLedger,
    policy: &DatedFuturesRollPolicy,
    ts: OffsetDateTime,
    close_price: Decimal,
    open_price: Decimal,
) -> Result<Option<usize>> {
    policy.validate()?;
    apply_scheduled_roll_validated(state, ledger, policy, ts, close_price, open_price)
}

/// [`apply_scheduled_roll`] for a policy already checked by [`DatedFuturesRollPolicy::validate`].
fn apply_scheduled_roll_validated(
    state: &mut GlobalState,
    ledger: &mut RollLedger,
    policy: &DatedFuturesRollPolicy,
    ts: OffsetDateTime,
    close_price: Decimal,
    open_price: Decimal,
) -> Result<Option<usize>> {
    let Some(transition) = policy.transition_at_validated(ts) else {
        return Ok(None);
    };
    let from_ix = state.registry.index_of(&transition.from).ok_or_else(|| {
        Error::Invalid(format!(
            "dated futures roll '{}': front contract {} is not registered",
            policy.root, transition.from
        ))
    })?;
    state.registry.index_of(&transition.to).ok_or_else(|| {
        Error::Invalid(format!(
            "dated futures roll '{}': next contract {} is not registered",
            policy.root, transition.to
        ))
    })?;
    let signed_qty = state.positions[from_ix.0];
    if signed_qty.is_zero() {
        return Ok(None);
    }
    let average_entry = state.average_entry_price[from_ix.0].unwrap_or(close_price);
    let entry = build_roll_entry_validated(
        policy,
        transition,
        signed_qty,
        average_entry,
        close_price,
        open_price,
    )?;

    apply_roll_account_updates(state, policy, transition, &entry, signed_qty, open_price)?;

    state.last_event_ts = Some(ts);
    push_roll_fill(state, &entry.close, ts);
    push_roll_fill(state, &entry.open, ts);

    ledger.push(entry);
    Ok(Some(ledger.len() - 1))
}

/// Book one validated roll into account state: realized-PnL cash flow, front/back position and
/// average-entry rows, base-balance legs, and per-strategy attribution.
///
/// Fills keep base balances in step with positions (derivative fills push signed base deltas),
/// so the roll's close/open legs must apply the same base-balance updates.
fn apply_roll_account_updates(
    state: &mut GlobalState,
    policy: &DatedFuturesRollPolicy,
    transition: &RollTransition,
    entry: &RollLedgerEntry,
    signed_qty: Decimal,
    open_price: Decimal,
) -> Result<()> {
    let from_ix = state.registry.index_of(&transition.from).expect("checked");
    let to_ix = state.registry.index_of(&transition.to).expect("checked");
    let (quote, from_base, to_base, from_mult, to_mult) = {
        let missing = |leg: &InstrumentId| {
            Error::Invalid(format!(
                "dated futures roll '{}': missing meta for {leg}",
                policy.root
            ))
        };
        let from_meta = state
            .registry
            .meta(from_ix)
            .ok_or_else(|| missing(&transition.from))?;
        let to_meta = state
            .registry
            .meta(to_ix)
            .ok_or_else(|| missing(&transition.to))?;
        (
            from_meta.quote.clone(),
            from_meta.base.clone(),
            to_meta.base.clone(),
            from_meta.contract_multiplier.unwrap_or(Decimal::ONE),
            to_meta.contract_multiplier.unwrap_or(Decimal::ONE),
        )
    };
    let expected_mult = entry.close.contract_multiplier;
    if from_mult != expected_mult || to_mult != expected_mult {
        return Err(Error::Invalid(format!(
            "dated futures roll '{}': registry multipliers must match policy ({expected_mult})",
            policy.root
        )));
    }

    if !entry.realized_pnl.is_zero() {
        state.apply_cash_flow(crate::state::CashFlowRecord {
            ts: entry.roll_at,
            kind: crate::state::CashFlowKind::RollPnl,
            instrument: Some(transition.from.clone()),
            asset: quote,
            amount: entry.realized_pnl,
            model: "close_open_roll",
        });
    }
    state.positions[from_ix.0] = Decimal::ZERO;
    state.average_entry_price[from_ix.0] = None;
    state.positions[to_ix.0] = signed_qty;
    state.average_entry_price[to_ix.0] = Some(open_price);
    state.apply_balance_delta(&from_base, -signed_qty);
    state.apply_balance_delta(&to_base, signed_qty);
    migrate_strategy_attribution(state, from_ix.0, to_ix.0);
    Ok(())
}

/// Move per-strategy attribution rows from the closed contract to the opened one, the way
/// corporate actions keep aggregate and per-strategy rows in ratio: the roll preserves each
/// sleeve's exposure one-for-one on the new leg.
fn migrate_strategy_attribution(state: &mut GlobalState, from_ix: usize, to_ix: usize) {
    let keys: Vec<_> = state
        .strategy_positions
        .keys()
        .filter(|(row, _)| *row == from_ix)
        .cloned()
        .collect();
    for (row, strategy_id) in keys {
        let Some(qty) = state.strategy_positions.remove(&(row, strategy_id.clone())) else {
            continue;
        };
        if !qty.is_zero() {
            *state
                .strategy_positions
                .entry((to_ix, strategy_id))
                .or_insert(Decimal::ZERO) += qty;
        }
    }
}

fn push_roll_fill(state: &mut GlobalState, leg: &RollFillLeg, ts: OffsetDateTime) {
    state.fill_count += 1;
    state.fill_log.push(FillRecord {
        ts,
        // Rolls execute outside the fill engine's placement sequence; the synthetic id
        // derives deterministically from the post-increment fill counter.
        order_id: OrderId::from_synthetic_u64(state.fill_count),
        instrument: leg.instrument.clone(),
        side: leg.side,
        qty: leg.qty.to_string(),
        price: leg.price.to_string(),
        fee: "0".into(),
        contract_multiplier: Some(leg.contract_multiplier.to_string()),
        simulation_model: Some(FUTURES_ROLL_SIMULATION_MODEL.into()),
        fee_schedule: None,
        participation_model: None,
        client_order_id: None,
        oco_group: None,
        strategy_id: None,
        leg_group: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::Asset;
    use crate::instrument::{AssetClass, InstrumentMeta, InstrumentRegistry};
    use rust_decimal::Decimal;
    use std::collections::HashMap;
    use time::macros::datetime;

    fn leg(symbol: &str, expiry: &str) -> DatedContractLeg {
        DatedContractLeg {
            instrument: InstrumentId::new("cme", symbol),
            contract_multiplier: Decimal::from(50u64),
            expiry: Some(expiry.into()),
        }
    }

    fn es_policy() -> DatedFuturesRollPolicy {
        DatedFuturesRollPolicy {
            root: "ES".into(),
            legs: vec![leg("ESZ4", "2024-12-20"), leg("ESH5", "2025-03-21")],
            transitions: vec![RollTransition {
                roll_at: datetime!(2024-12-13 0:00 UTC),
                from: InstrumentId::new("cme", "ESZ4"),
                to: InstrumentId::new("cme", "ESH5"),
            }],
        }
    }

    fn es_leg_meta(expiry: &str) -> InstrumentMeta {
        InstrumentMeta::future(
            "ES",
            "USD",
            Decimal::from(50u64),
            Decimal::new(25, 2),
            Some(Decimal::ONE),
            Some(expiry.into()),
        )
    }

    /// State long one front contract (entry 5000) with 5100/5110 closing marks and 100k USD.
    fn two_leg_state(front: &InstrumentId, back: &InstrumentId) -> GlobalState {
        let mut map = HashMap::new();
        map.insert(front.clone(), es_leg_meta("2024-12-20"));
        map.insert(back.clone(), es_leg_meta("2025-03-21"));
        let registry = InstrumentRegistry::from_instruments(map);
        let mut balances = HashMap::new();
        balances.insert(Asset::new("USD"), Decimal::from(100_000u64));
        let mut state = GlobalState::new(registry, balances);
        let front_ix = state.registry.index_of(front).unwrap().0;
        state.positions[front_ix] = Decimal::ONE;
        state.average_entry_price[front_ix] = Some(Decimal::from(5000u64));
        state.bar_close[front_ix] = Some(Decimal::from(5100u64));
        let back_ix = state.registry.index_of(back).unwrap().0;
        state.bar_close[back_ix] = Some(Decimal::from(5110u64));
        state
    }

    /// Assert the entry sells `close_sym` and buys `open_sym` (long roll direction).
    fn assert_close_open(entry: &RollLedgerEntry, close_sym: &str, open_sym: &str) {
        assert_eq!(entry.close.instrument.symbol, close_sym);
        assert_eq!(entry.close.side, Side::Sell);
        assert_eq!(entry.open.instrument.symbol, open_sym);
        assert_eq!(entry.open.side, Side::Buy);
    }

    #[test]
    fn two_contract_policy_resolves_active_leg() {
        let policy = es_policy();
        assert_eq!(
            policy
                .active_at(datetime!(2024-12-01 0:00 UTC))
                .unwrap()
                .symbol,
            "ESZ4"
        );
        assert_eq!(
            policy
                .active_at(datetime!(2024-12-13 0:00 UTC))
                .unwrap()
                .symbol,
            "ESH5"
        );
    }

    #[test]
    fn two_contract_fixture_records_one_close_open_roll() {
        let policy = es_policy();
        let front = InstrumentId::new("cme", "ESZ4");
        let back = InstrumentId::new("cme", "ESH5");
        let mut state = two_leg_state(&front, &back);
        let front_ix = state.registry.index_of(&front).unwrap().0;
        let back_ix = state.registry.index_of(&back).unwrap().0;

        let mut ledger = RollLedger::default();
        let roll_at = datetime!(2024-12-13 0:00 UTC);
        let idx = apply_scheduled_roll(
            &mut state,
            &mut ledger,
            &policy,
            roll_at,
            Decimal::from(5100u64),
            Decimal::from(5110u64),
        )
        .unwrap();

        assert_eq!(idx, Some(0));
        assert_eq!(ledger.len(), 1);
        let entry = &ledger.entries[0];
        assert_close_open(entry, "ESZ4", "ESH5");
        // (5100 - 5000) * 1 * 50
        assert_eq!(entry.realized_pnl, Decimal::from(5_000u64));
        assert_eq!(state.positions[front_ix], Decimal::ZERO);
        assert_eq!(state.positions[back_ix], Decimal::ONE);
        assert_eq!(
            state.average_entry_price[back_ix],
            Some(Decimal::from(5110u64))
        );
        assert_eq!(
            state.balances.get(&Asset::new("USD")).copied(),
            Some(Decimal::from(105_000u64))
        );

        let roll_fills: Vec<_> = state
            .fill_log
            .iter()
            .filter(|f| f.simulation_model.as_deref() == Some(FUTURES_ROLL_SIMULATION_MODEL))
            .collect();
        assert_eq!(roll_fills.len(), 2);
        assert_eq!(roll_fills[0].instrument.symbol, "ESZ4");
        assert_eq!(roll_fills[1].instrument.symbol, "ESH5");
        assert!(roll_fills
            .iter()
            .all(|f| f.contract_multiplier.as_deref() == Some("50")));
        assert_eq!(
            policy.active_at(roll_at).unwrap().symbol,
            roll_fills[1].instrument.symbol
        );
        assert_eq!(
            state
                .registry
                .meta(state.registry.index_of(&back).unwrap())
                .map(|m| m.asset_class),
            Some(AssetClass::Future)
        );

        // Second call at same ts is a no-op (front already flat).
        let again = apply_scheduled_roll(
            &mut state,
            &mut ledger,
            &policy,
            roll_at,
            Decimal::from(5100u64),
            Decimal::from(5110u64),
        )
        .unwrap();
        assert_eq!(again, None);
        assert_eq!(ledger.len(), 1);
    }

    #[test]
    fn due_rolls_fire_after_roll_at_using_marks() {
        let policy = es_policy();
        let front = InstrumentId::new("cme", "ESZ4");
        let back = InstrumentId::new("cme", "ESH5");
        let mut state = two_leg_state(&front, &back);
        let front_ix = state.registry.index_of(&front).unwrap().0;
        let back_ix = state.registry.index_of(&back).unwrap().0;

        let mut ledger = RollLedger::default();
        let mut applied = 0usize;
        let front_px = Decimal::from(5100u64);
        let back_px = Decimal::from(5110u64);
        let price = |id: &InstrumentId| {
            if id == &front {
                Some(front_px)
            } else if id == &back {
                Some(back_px)
            } else {
                None
            }
        };
        let before = apply_due_rolls(
            &mut state,
            &mut ledger,
            &policy,
            &mut applied,
            datetime!(2024-12-12 23:59 UTC),
            price,
        )
        .unwrap();
        assert_eq!(before, 0);
        assert_eq!(applied, 0);

        let recorded = apply_due_rolls(
            &mut state,
            &mut ledger,
            &policy,
            &mut applied,
            datetime!(2024-12-13 15:00 UTC),
            price,
        )
        .unwrap();
        assert_eq!(recorded, 1);
        assert_eq!(applied, 1);
        assert_eq!(ledger.len(), 1);
        assert_eq!(state.positions[front_ix], Decimal::ZERO);
        assert_eq!(state.positions[back_ix], Decimal::ONE);
    }

    #[test]
    fn rejects_transition_to_unknown_leg() {
        let mut policy = es_policy();
        policy.transitions[0].to = InstrumentId::new("cme", "ESM5");
        let err = policy.validate().unwrap_err().to_string();
        assert!(err.contains("unknown leg"));
    }

    fn es_three_leg_policy() -> DatedFuturesRollPolicy {
        DatedFuturesRollPolicy {
            root: "ES".into(),
            legs: vec![
                leg("ESZ4", "2024-12-20"),
                leg("ESH5", "2025-03-21"),
                leg("ESM5", "2025-06-20"),
            ],
            transitions: vec![
                RollTransition {
                    roll_at: datetime!(2024-12-13 0:00 UTC),
                    from: InstrumentId::new("cme", "ESZ4"),
                    to: InstrumentId::new("cme", "ESH5"),
                },
                RollTransition {
                    roll_at: datetime!(2025-03-14 0:00 UTC),
                    from: InstrumentId::new("cme", "ESH5"),
                    to: InstrumentId::new("cme", "ESM5"),
                },
            ],
        }
    }

    /// Registry for the three-leg chain; `front_qty` seeds the ESZ4 position (zero = flat).
    fn es_three_leg_state(front_qty: Decimal) -> GlobalState {
        let mut map = HashMap::new();
        map.insert(InstrumentId::new("cme", "ESZ4"), es_leg_meta("2024-12-20"));
        map.insert(InstrumentId::new("cme", "ESH5"), es_leg_meta("2025-03-21"));
        map.insert(InstrumentId::new("cme", "ESM5"), es_leg_meta("2025-06-20"));
        let registry = InstrumentRegistry::from_instruments(map);
        let mut balances = HashMap::new();
        balances.insert(Asset::new("USD"), Decimal::from(100_000u64));
        let mut state = GlobalState::new(registry, balances);
        if !front_qty.is_zero() {
            let front_ix = state
                .registry
                .index_of(&InstrumentId::new("cme", "ESZ4"))
                .unwrap()
                .0;
            state.positions[front_ix] = front_qty;
            state.average_entry_price[front_ix] = Some(Decimal::from(5000u64));
        }
        state
    }

    fn three_leg_marks(id: &InstrumentId) -> Option<Decimal> {
        if id.symbol == "ESZ4" {
            Some(Decimal::from(5100u64))
        } else if id.symbol == "ESH5" {
            Some(Decimal::from(5110u64))
        } else if id.symbol == "ESM5" {
            Some(Decimal::from(5120u64))
        } else {
            None
        }
    }

    /// The crate-internal `_validated` entry must produce byte-identical results to the
    /// public validating one on idle, single-due, catch-up, and flat-skip fixtures.
    #[test]
    fn validated_path_matches_public_across_fixtures() {
        for (label, ts, front_qty, expect_recorded, expect_applied) in [
            ("idle", datetime!(2024-12-01 0:00 UTC), Decimal::ONE, 0, 0),
            (
                "due_single",
                datetime!(2024-12-13 0:00 UTC),
                Decimal::ONE,
                1,
                1,
            ),
            (
                "catch_up_both",
                datetime!(2025-03-14 0:00 UTC),
                Decimal::ONE,
                2,
                2,
            ),
            (
                "flat_skip",
                datetime!(2025-03-14 0:00 UTC),
                Decimal::ZERO,
                0,
                2,
            ),
        ] {
            let policy = es_three_leg_policy();

            let mut public_state = es_three_leg_state(front_qty);
            let mut public_ledger = RollLedger::default();
            let mut public_applied = 0usize;
            let public_recorded = apply_due_rolls(
                &mut public_state,
                &mut public_ledger,
                &policy,
                &mut public_applied,
                ts,
                three_leg_marks,
            )
            .unwrap();

            let mut validated_state = es_three_leg_state(front_qty);
            let mut validated_ledger = RollLedger::default();
            let mut validated_applied = 0usize;
            let validated_recorded = apply_due_rolls_validated(
                &mut validated_state,
                &mut validated_ledger,
                &policy,
                &mut validated_applied,
                ts,
                three_leg_marks,
            )
            .unwrap();

            assert_eq!(public_recorded, expect_recorded, "{label}");
            assert_eq!(public_applied, expect_applied, "{label}");
            assert_eq!(validated_recorded, public_recorded, "{label}");
            assert_eq!(validated_applied, public_applied, "{label}");
            assert_eq!(validated_ledger, public_ledger, "{label}");
            assert_eq!(validated_state.positions, public_state.positions, "{label}");
            assert_eq!(validated_state.balances, public_state.balances, "{label}");
            assert_eq!(
                serde_json::to_string(&validated_state.fill_log).unwrap(),
                serde_json::to_string(&public_state.fill_log).unwrap(),
                "{label}"
            );
        }
    }

    /// The chained catch-up walks the position front-to-back across both transitions.
    #[test]
    fn catch_up_rolls_chain_position_to_last_leg() {
        let policy = es_three_leg_policy();
        let mut state = es_three_leg_state(Decimal::ONE);
        let mut ledger = RollLedger::default();
        let mut applied = 0usize;
        let recorded = apply_due_rolls(
            &mut state,
            &mut ledger,
            &policy,
            &mut applied,
            datetime!(2025-03-14 0:00 UTC),
            three_leg_marks,
        )
        .unwrap();
        assert_eq!(recorded, 2);
        assert_close_open(&ledger.entries[0], "ESZ4", "ESH5");
        assert_close_open(&ledger.entries[1], "ESH5", "ESM5");
        let last_ix = state
            .registry
            .index_of(&InstrumentId::new("cme", "ESM5"))
            .unwrap()
            .0;
        assert_eq!(state.positions[last_ix], Decimal::ONE);
    }

    /// Missing marks must fail with the exact same message on both entry points.
    #[test]
    fn missing_mark_error_text_matches_public() {
        let policy = es_policy();
        let front = InstrumentId::new("cme", "ESZ4");
        let back = InstrumentId::new("cme", "ESH5");
        let ts = datetime!(2024-12-13 0:00 UTC);

        let mut public_state = two_leg_state(&front, &back);
        let mut public_ledger = RollLedger::default();
        let mut public_applied = 0usize;
        let public_err = apply_due_rolls(
            &mut public_state,
            &mut public_ledger,
            &policy,
            &mut public_applied,
            ts,
            |_| None,
        )
        .unwrap_err()
        .to_string();

        let mut validated_state = two_leg_state(&front, &back);
        let mut validated_ledger = RollLedger::default();
        let mut validated_applied = 0usize;
        let validated_err = apply_due_rolls_validated(
            &mut validated_state,
            &mut validated_ledger,
            &policy,
            &mut validated_applied,
            ts,
            |_| None,
        )
        .unwrap_err()
        .to_string();

        assert_eq!(validated_err, public_err);
        assert!(public_err.contains("no mark for"), "{public_err}");
    }
}
