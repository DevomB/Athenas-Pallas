//! Equity short-selling side-ledger: borrowed shares, restricted proceeds, borrow costs.
//!
//! Shorts stay in the cash regime: a negative `balances[base]` is the borrowed-share
//! liability and `positions[ix]` mirrors it, so PnL falls out of ordinary cash accounting.
//! This ledger is the bookkeeping overlay the short-selling policy needs on top of that:
//! per-row borrowed quantity, short-sale proceeds held as collateral (cash stays in
//! `balances`; the restriction only reduces buying power), and accrued borrow cost. It is
//! inert (`active == false`) unless a run enables the short-selling policy, so default runs
//! carry only one extra `Vec<Option<..>>` in snapshot clones.

use crate::instrument::{Asset, InstrumentId};
use rust_decimal::Decimal;
use serde::Serialize;
use time::{Date, OffsetDateTime};

/// Model label stamped on open/cover/return borrow events (cash-regime short accounting).
pub const CASH_REGIME_SHORT_MODEL: &str = "cash_regime_short";

/// Why the borrow ledger changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BorrowEventKind {
    /// Borrow opened or increased by a short-sale fill (quantity).
    Open,
    /// Borrow partially returned by a covering fill (quantity).
    Cover,
    /// Daily borrow-fee accrual (quote amount, recorded positive).
    Accrual,
    /// Lender recall became due (recalled quantity, capped later by the open borrow).
    Recall,
    /// Forced buy-in executed against an open borrow (covered quantity).
    ForcedBuyIn,
    /// Borrow fully returned to the lender (final covered quantity).
    Return,
}

/// One auditable borrow-ledger movement (serialized into the report's `short_selling` block).
#[derive(Clone, Debug, Serialize)]
pub struct BorrowEvent {
    /// Replay time the movement was applied.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Instrument whose borrow changed.
    pub instrument: InstrumentId,
    /// Movement kind.
    pub kind: BorrowEventKind,
    /// Share quantity for borrow movements; quote amount for accruals.
    #[serde(with = "rust_decimal::serde::str")]
    pub qty_or_amount: Decimal,
    /// Named model that produced the movement.
    pub model: &'static str,
}

/// Per-instrument short-borrow state (dense side-vector row).
#[derive(Clone, Debug, Default)]
pub struct ShortRowState {
    /// Shares currently borrowed; equals `max(-positions[ix], 0)` under the policy
    /// (asserted by [`crate::state::GlobalState::debug_assert_reconciled`]).
    pub borrowed_qty: Decimal,
    /// Short-sale proceeds held as collateral. The cash itself stays in `balances`; this
    /// overlay only reduces buying power. Released pro-rata as the borrow is covered.
    pub restricted_proceeds: Decimal,
    /// Cumulative borrow cost accrued against this row (quote units, positive).
    pub accrued_borrow_cost: Decimal,
    /// Last UTC date a daily accrual was applied (guards single application per day).
    pub last_accrual_date: Option<Date>,
}

/// Dense per-instrument borrow ledger owned by [`crate::state::GlobalState`].
///
/// Inactive by default; the backtest runner activates it (recording the named margin
/// model) when the short-selling policy is enabled. All mutation goes through
/// [`Self::apply_fill_delta`] (the single fill choke point) and the lifecycle sweeps.
#[derive(Clone, Debug, Default)]
pub struct ShortLedger {
    active: bool,
    model: Option<&'static str>,
    initial_pct: Decimal,
    maintenance_pct: Decimal,
    rows: Vec<Option<ShortRowState>>,
    /// Auditable borrow movements, oldest first (reported under `short_selling`).
    pub events: Vec<BorrowEvent>,
    last_recall_sweep: Option<Date>,
}

impl ShortLedger {
    /// Inert ledger sized for `n` registry rows.
    pub fn new(n: usize) -> Self {
        Self {
            rows: vec![None; n],
            ..Self::default()
        }
    }

    /// Activate short tracking under a named margin model (e.g. `reg_t_simple`).
    pub fn activate(
        &mut self,
        model: &'static str,
        initial_pct: Decimal,
        maintenance_pct: Decimal,
    ) {
        self.active = true;
        self.model = Some(model);
        self.initial_pct = initial_pct;
        self.maintenance_pct = maintenance_pct;
    }

    /// Whether the short-selling policy is active for this run.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Named margin model recorded at activation.
    pub fn model(&self) -> Option<&'static str> {
        self.model
    }

    /// Initial margin fraction recorded at activation.
    pub fn initial_pct(&self) -> Decimal {
        self.initial_pct
    }

    /// Maintenance margin fraction recorded at activation.
    pub fn maintenance_pct(&self) -> Decimal {
        self.maintenance_pct
    }

    /// Row state for a registry index, if a borrow was ever opened there.
    pub fn row(&self, ix: usize) -> Option<&ShortRowState> {
        self.rows.get(ix).and_then(Option::as_ref)
    }

    /// Mutable row state (lifecycle accrual bookkeeping).
    pub(crate) fn row_mut(&mut self, ix: usize) -> Option<&mut ShortRowState> {
        self.rows.get_mut(ix).and_then(Option::as_mut)
    }

    /// Currently borrowed quantity for a registry row (zero when no borrow).
    pub fn borrowed_qty(&self, ix: usize) -> Decimal {
        self.row(ix).map_or(Decimal::ZERO, |row| row.borrowed_qty)
    }

    /// Restricted short-sale proceeds for a registry row (zero when no borrow).
    pub fn restricted_proceeds(&self, ix: usize) -> Decimal {
        self.row(ix)
            .map_or(Decimal::ZERO, |row| row.restricted_proceeds)
    }

    /// Sum of restricted short-sale proceeds across all rows.
    pub fn restricted_total(&self) -> Decimal {
        self.rows
            .iter()
            .flatten()
            .map(|row| row.restricted_proceeds)
            .sum()
    }

    /// Total borrow cost accrued across all rows (quote units, positive).
    pub fn total_borrow_cost(&self) -> Decimal {
        self.rows
            .iter()
            .flatten()
            .map(|row| row.accrued_borrow_cost)
            .sum()
    }

    /// Last UTC date the recall sweep ran (recalls with dates at or before it are consumed).
    pub(crate) fn last_recall_sweep(&self) -> Option<Date> {
        self.last_recall_sweep
    }

    /// Mark the recall sweep as run through `date`.
    pub(crate) fn set_recall_sweep(&mut self, date: Date) {
        self.last_recall_sweep = Some(date);
    }

    /// Record one auditable borrow movement.
    pub(crate) fn record(
        &mut self,
        ts: OffsetDateTime,
        instrument: InstrumentId,
        kind: BorrowEventKind,
        qty_or_amount: Decimal,
        model: &'static str,
    ) {
        self.events.push(BorrowEvent {
            ts,
            instrument,
            kind,
            qty_or_amount,
            model,
        });
    }

    /// Apply one equity fill's signed position delta to the borrow ledger.
    ///
    /// The single fill choke point ([`crate::state::GlobalState::apply_fill`]) calls this
    /// for equity rows while the policy is active. Crossing zero downward opens or grows
    /// the borrow and restricts the short portion's sale proceeds; covering returns borrow
    /// and releases restricted proceeds pro-rata; a long->short (or short->long) reversal
    /// splits into its cover and open parts through the same `max(-position, 0)` algebra.
    pub(crate) fn apply_fill_delta(
        &mut self,
        ts: OffsetDateTime,
        instrument: &InstrumentId,
        ix: usize,
        position_before: Decimal,
        delta: Decimal,
        price: Decimal,
    ) {
        if !self.active {
            return;
        }
        let short_before = (-position_before).max(Decimal::ZERO);
        let short_after = (-(position_before + delta)).max(Decimal::ZERO);
        if short_after > short_before {
            let opened = short_after - short_before;
            if self.rows.len() <= ix {
                self.rows.resize(ix + 1, None);
            }
            let row = self.rows[ix].get_or_insert_with(ShortRowState::default);
            row.borrowed_qty = short_after;
            row.restricted_proceeds += opened * price;
            self.record(
                ts,
                instrument.clone(),
                BorrowEventKind::Open,
                opened,
                CASH_REGIME_SHORT_MODEL,
            );
        } else if short_after < short_before {
            let covered = short_before - short_after;
            let Some(row) = self.rows.get_mut(ix).and_then(Option::as_mut) else {
                return;
            };
            if short_after.is_zero() {
                row.restricted_proceeds = Decimal::ZERO;
            } else {
                row.restricted_proceeds -= row.restricted_proceeds * covered / short_before;
            }
            row.borrowed_qty = short_after;
            let kind = if short_after.is_zero() {
                BorrowEventKind::Return
            } else {
                BorrowEventKind::Cover
            };
            self.record(
                ts,
                instrument.clone(),
                kind,
                covered,
                CASH_REGIME_SHORT_MODEL,
            );
        }
    }
}

impl crate::state::GlobalState {
    /// Initial margin currently reserved by open equity borrows, excluding `exclude_ix`.
    ///
    /// `reg_t_simple`: `initial_pct x borrowed_qty x mid` summed over borrow rows. Rows
    /// without a price mark contribute zero (they cannot be valued yet).
    pub fn short_margin_reserved(
        &self,
        initial_pct: Decimal,
        exclude_ix: Option<usize>,
    ) -> Decimal {
        let mut total = Decimal::ZERO;
        for (ix, _, _) in self.registry.iter() {
            if Some(ix.0) == exclude_ix {
                continue;
            }
            let borrowed = self.short.borrowed_qty(ix.0);
            if borrowed.is_zero() {
                continue;
            }
            let mid = self.mid_or_last_ix(ix.0).unwrap_or(Decimal::ZERO);
            total += initial_pct * borrowed * mid;
        }
        total
    }

    /// Free collateral in `quote` under the short-selling policy.
    ///
    /// `free_collateral = balances[quote] - sum(restricted_proceeds) - margin reserved by
    /// open borrows` (excluding `exclude_ix`, so a gate can compare against that row's own
    /// post-trade requirement). Restricted proceeds are counted in full because their cash
    /// sits inside `balances[quote]`; the subtraction is what removes them from buying
    /// power.
    pub fn short_free_collateral(
        &self,
        quote: &Asset,
        initial_pct: Decimal,
        exclude_ix: Option<usize>,
    ) -> Decimal {
        let quote_free = self.balances.get(quote).copied().unwrap_or(Decimal::ZERO);
        quote_free
            - self.short.restricted_total()
            - self.short_margin_reserved(initial_pct, exclude_ix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts() -> OffsetDateTime {
        time::macros::datetime!(2024-06-03 14:30:00 UTC)
    }

    #[test]
    fn inactive_ledger_ignores_fills() {
        let mut ledger = ShortLedger::new(1);
        ledger.apply_fill_delta(
            ts(),
            &InstrumentId::new("test", "AAPL"),
            0,
            Decimal::ZERO,
            -Decimal::TEN,
            Decimal::from(100u64),
        );
        assert!(ledger.row(0).is_none());
        assert!(ledger.events.is_empty());
    }

    #[test]
    fn open_cover_and_reversal_track_borrow_and_proceeds() {
        let id = InstrumentId::new("test", "AAPL");
        let mut ledger = ShortLedger::new(1);
        ledger.activate("reg_t_simple", Decimal::new(5, 1), Decimal::new(3, 1));

        // Long 5 -> sell 15 @ 100: 10 borrowed, only the short portion's proceeds restrict.
        ledger.apply_fill_delta(
            ts(),
            &id,
            0,
            Decimal::from(5u64),
            -Decimal::from(15u64),
            Decimal::from(100u64),
        );
        assert_eq!(ledger.borrowed_qty(0), Decimal::from(10u64));
        assert_eq!(ledger.restricted_proceeds(0), Decimal::from(1000u64));
        assert_eq!(ledger.events.last().unwrap().kind, BorrowEventKind::Open);

        // Cover 4 of 10: pro-rata release of 400.
        ledger.apply_fill_delta(
            ts(),
            &id,
            0,
            -Decimal::from(10u64),
            Decimal::from(4u64),
            Decimal::from(90u64),
        );
        assert_eq!(ledger.borrowed_qty(0), Decimal::from(6u64));
        assert_eq!(ledger.restricted_proceeds(0), Decimal::from(600u64));
        assert_eq!(ledger.events.last().unwrap().kind, BorrowEventKind::Cover);

        // Buy 8: covers the remaining 6 (Return) and goes long 2; restriction fully released.
        ledger.apply_fill_delta(
            ts(),
            &id,
            0,
            -Decimal::from(6u64),
            Decimal::from(8u64),
            Decimal::from(90u64),
        );
        assert_eq!(ledger.borrowed_qty(0), Decimal::ZERO);
        assert_eq!(ledger.restricted_proceeds(0), Decimal::ZERO);
        assert_eq!(ledger.events.last().unwrap().kind, BorrowEventKind::Return);
    }
}
