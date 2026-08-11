//! Corporate-action cash-flow ledger: dividends, splits, and related events that move
//! actual positions and cash—not adjusted OHLCV bars.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};

use crate::instrument::InstrumentId;
use crate::state::GlobalState;

/// Kind of corporate action applied to a held position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum CorpActionKind {
    /// Cash dividend (or distribution) paid per share held on the ex-date.
    ///
    /// Longs receive `amount_per_share * qty`; shorts pay the same amount.
    CashDividend {
        /// Quote currency paid per share.
        #[serde(with = "rust_decimal::serde::str")]
        amount_per_share: Decimal,
    },
    /// Share split or reverse split.
    ///
    /// New quantity = old × `numerator` / `denominator` (e.g. 2-for-1 → num=2, den=1).
    Split {
        /// Shares received per `denominator` old shares.
        #[serde(with = "rust_decimal::serde::str")]
        numerator: Decimal,
        /// Old shares exchanged.
        #[serde(with = "rust_decimal::serde::str")]
        denominator: Decimal,
    },
    /// Flat special cash distribution per share (spin-off cash stub, merger consideration, etc.).
    SpecialCash {
        /// Quote currency paid per share.
        #[serde(with = "rust_decimal::serde::str")]
        amount_per_share: Decimal,
    },
    /// Stock dividend that adds shares without changing the quote balance.
    StockDividend {
        /// Additional shares issued per share held.
        #[serde(with = "rust_decimal::serde::str")]
        shares_per_share: Decimal,
    },
}

/// One scheduled corporate action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpAction {
    /// Stable id for idempotent application (e.g. vendor event id).
    pub id: String,
    /// Instrument whose holdings are affected.
    pub instrument: InstrumentId,
    /// First session date the action takes effect (UTC calendar date of the bar).
    pub ex_date: Date,
    /// Economic effect.
    pub kind: CorpActionKind,
}

/// Auditable settlement written when an action is applied to state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpActionSettlement {
    /// Action id.
    pub action_id: String,
    /// Instrument settled.
    pub instrument: InstrumentId,
    /// Timestamp of the bar that triggered settlement.
    #[serde(with = "time::serde::rfc3339")]
    pub applied_at: OffsetDateTime,
    /// Kind that was applied.
    pub kind: CorpActionKind,
    /// Net base position immediately before settlement.
    #[serde(with = "rust_decimal::serde::str")]
    pub position_before: Decimal,
    /// Quote cash delta applied (signed).
    #[serde(with = "rust_decimal::serde::str")]
    pub cash_delta: Decimal,
    /// Base position delta applied (signed).
    #[serde(with = "rust_decimal::serde::str")]
    pub position_delta: Decimal,
}

/// Pending corporate actions plus applied settlement ledger.
#[derive(Clone, Debug, Default)]
pub struct CorpActionLedger {
    pending: Vec<CorpAction>,
    applied: Vec<CorpActionSettlement>,
}

impl CorpActionLedger {
    /// Empty ledger.
    pub fn new() -> Self {
        Self::default()
    }

    /// Schedule actions (order does not matter; applied by `ex_date` then id).
    pub fn schedule(&mut self, actions: impl IntoIterator<Item = CorpAction>) {
        self.pending.extend(actions);
    }

    /// Settlements already applied (oldest first).
    pub fn settlements(&self) -> &[CorpActionSettlement] {
        &self.applied
    }

    /// Apply every pending action whose `ex_date` is on or before `ts`'s UTC date.
    ///
    /// Each action id is applied at most once. Returns how many settlements were written.
    pub fn apply_due(&mut self, state: &mut GlobalState, ts: OffsetDateTime) -> usize {
        let today = ts.date();
        let mut due: Vec<CorpAction> = Vec::new();
        self.pending.retain(|action| {
            if action.ex_date <= today {
                due.push(action.clone());
                false
            } else {
                true
            }
        });
        due.sort_by(|a, b| a.ex_date.cmp(&b.ex_date).then_with(|| a.id.cmp(&b.id)));
        let mut n = 0;
        for action in due {
            if self.applied.iter().any(|s| s.action_id == action.id) {
                continue;
            }
            if let Some(settlement) = settle_one(state, &action, ts) {
                self.applied.push(settlement);
                n += 1;
            }
        }
        n
    }
}

fn settle_one(
    state: &mut GlobalState,
    action: &CorpAction,
    ts: OffsetDateTime,
) -> Option<CorpActionSettlement> {
    let ix = state.registry.index_of(&action.instrument)?.0;
    let meta = state.registry.meta(crate::state::InstrumentIndex(ix))?;
    let quote = meta.quote.clone();
    let base = meta.base.clone();
    let position_before = state.positions.get(ix).copied().unwrap_or(Decimal::ZERO);
    let (cash_delta, position_delta) = match &action.kind {
        CorpActionKind::CashDividend { amount_per_share }
        | CorpActionKind::SpecialCash { amount_per_share } => {
            let cash = *amount_per_share * position_before;
            (cash, Decimal::ZERO)
        }
        CorpActionKind::Split {
            numerator,
            denominator,
        } => {
            if denominator.is_zero() {
                return None;
            }
            let factor = *numerator / *denominator;
            let new_pos = position_before * factor;
            (Decimal::ZERO, new_pos - position_before)
        }
        CorpActionKind::StockDividend { shares_per_share } => {
            let add = position_before * *shares_per_share;
            (Decimal::ZERO, add)
        }
    };

    if !cash_delta.is_zero() {
        state.apply_cash_flow(crate::state::CashFlowRecord {
            ts,
            kind: crate::state::CashFlowKind::Dividend,
            instrument: Some(action.instrument.clone()),
            asset: quote.clone(),
            amount: cash_delta,
            model: "corp_action_schedule",
        });
    }
    if !position_delta.is_zero() {
        apply_position_delta(state, ix, &base, position_delta, &action.kind);
    }

    Some(CorpActionSettlement {
        action_id: action.id.clone(),
        instrument: action.instrument.clone(),
        applied_at: ts,
        kind: action.kind.clone(),
        position_before,
        cash_delta,
        position_delta,
    })
}

fn apply_position_delta(
    state: &mut GlobalState,
    ix: usize,
    base: &crate::instrument::Asset,
    position_delta: Decimal,
    kind: &CorpActionKind,
) {
    if let Some(p) = state.positions.get_mut(ix) {
        *p += position_delta;
    }
    state.apply_balance_delta(base, position_delta);

    match kind {
        CorpActionKind::Split {
            numerator,
            denominator,
        } if !denominator.is_zero() => {
            apply_split_attribution(state, ix, *numerator / *denominator);
        }
        CorpActionKind::StockDividend { shares_per_share } => {
            apply_stock_dividend_attribution(state, ix, *shares_per_share);
        }
        _ => {}
    }
}

/// Strategy-attributed rows for instrument `ix` (aggregate and per-strategy stay in ratio).
fn attributed_keys(state: &GlobalState, ix: usize) -> Vec<(usize, crate::events::StrategyId)> {
    state
        .strategy_positions
        .keys()
        .filter(|(row, _)| *row == ix)
        .cloned()
        .collect()
}

/// Split: scale per-strategy rows by `factor` and divide the average entry to keep cost basis.
fn apply_split_attribution(state: &mut GlobalState, ix: usize, factor: Decimal) {
    for key in attributed_keys(state, ix) {
        if let Some(qty) = state.strategy_positions.get_mut(&key) {
            *qty *= factor;
        }
    }
    if let Some(entry) = state.average_entry_price.get_mut(ix) {
        *entry = entry.map(|price| price / factor);
    }
}

/// Stock dividend: add `shares_per_share` per held share to each per-strategy row.
fn apply_stock_dividend_attribution(state: &mut GlobalState, ix: usize, shares_per_share: Decimal) {
    for key in attributed_keys(state, ix) {
        if let Some(qty) = state.strategy_positions.get_mut(&key) {
            *qty += *qty * shares_per_share;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::Asset;
    use crate::instrument::{InstrumentMeta, InstrumentRegistry};
    use std::collections::HashMap;
    use time::Month;

    fn equity_state(shares: Decimal, cash: Decimal) -> (GlobalState, InstrumentId) {
        let id = InstrumentId::new("XNYS", "AAPL");
        let mut map = HashMap::new();
        map.insert(
            id.clone(),
            InstrumentMeta {
                base: Asset::new("AAPL"),
                quote: Asset::new("USD"),
                asset_class: crate::instrument::AssetClass::Equity,
                lot_size: Some(Decimal::ONE),
                contract_multiplier: None,
                tick_size: Some(Decimal::new(1, 2)),
                expiry: None,
                margin_initial_rate: None,
                face_value: None,
                coupon_rate: None,
                coupon_payments_per_year: None,
                maturity: None,
                option_kind: None,
                option_exercise_style: None,
                option_strike: None,
                option_underlying: None,
            },
        );
        let mut bal = HashMap::new();
        bal.insert(Asset::new("USD"), cash);
        bal.insert(Asset::new("AAPL"), shares);
        let reg = InstrumentRegistry::from_instruments(map);
        let mut state = GlobalState::new(reg, bal);
        state.positions[0] = shares;
        (state, id)
    }

    #[test]
    fn cash_dividend_credits_quote_for_long() {
        let (mut state, id) = equity_state(Decimal::from(100u64), Decimal::from(1_000u64));
        let mut ledger = CorpActionLedger::new();
        ledger.schedule([CorpAction {
            id: "div-1".into(),
            instrument: id,
            ex_date: Date::from_calendar_date(2024, Month::June, 3).unwrap(),
            kind: CorpActionKind::CashDividend {
                amount_per_share: Decimal::new(25, 2), // $0.25
            },
        }]);
        let n = ledger.apply_due(&mut state, time::macros::datetime!(2024-06-03 14:30:00 UTC));
        assert_eq!(n, 1);
        assert_eq!(
            state.balances.get(&Asset::new("USD")).copied().unwrap(),
            Decimal::from(1_025u64)
        );
        assert_eq!(state.positions[0], Decimal::from(100u64));
        assert_eq!(ledger.settlements()[0].cash_delta, Decimal::from(25u64));
    }

    #[test]
    fn cash_dividend_debits_quote_for_short() {
        // Signed position math: a short position PAYS the dividend on the ex-date.
        let (mut state, id) = equity_state(-Decimal::from(10u64), Decimal::from(1_000u64));
        state
            .balances
            .insert(Asset::new("AAPL"), -Decimal::from(10u64));
        let mut ledger = CorpActionLedger::new();
        ledger.schedule([CorpAction {
            id: "div-short".into(),
            instrument: id,
            ex_date: Date::from_calendar_date(2024, Month::June, 3).unwrap(),
            kind: CorpActionKind::CashDividend {
                amount_per_share: Decimal::new(25, 2), // $0.25 x -10 shares = -$2.50
            },
        }]);
        let n = ledger.apply_due(&mut state, time::macros::datetime!(2024-06-03 14:30:00 UTC));
        assert_eq!(n, 1);
        assert_eq!(
            state.balances.get(&Asset::new("USD")).copied().unwrap(),
            Decimal::new(9975, 1) // 1000 - 2.50
        );
        assert_eq!(state.positions[0], -Decimal::from(10u64));
        let settlement = &ledger.settlements()[0];
        assert_eq!(settlement.cash_delta, -Decimal::new(25, 1));
        assert_eq!(settlement.position_before, -Decimal::from(10u64));
        let flows = state.cash_flows.records();
        assert_eq!(flows.len(), 1);
        assert_eq!(flows[0].kind, crate::state::CashFlowKind::Dividend);
        assert_eq!(flows[0].amount, -Decimal::new(25, 1));
    }

    #[test]
    fn split_scales_shares_not_cash() {
        let (mut state, id) = equity_state(Decimal::from(100u64), Decimal::from(5_000u64));
        let mut ledger = CorpActionLedger::new();
        ledger.schedule([CorpAction {
            id: "split-2for1".into(),
            instrument: id,
            ex_date: Date::from_calendar_date(2024, Month::August, 1).unwrap(),
            kind: CorpActionKind::Split {
                numerator: Decimal::from(2u64),
                denominator: Decimal::ONE,
            },
        }]);
        ledger.apply_due(&mut state, time::macros::datetime!(2024-08-01 09:30:00 UTC));
        assert_eq!(state.positions[0], Decimal::from(200u64));
        assert_eq!(
            state.balances.get(&Asset::new("AAPL")).copied().unwrap(),
            Decimal::from(200u64)
        );
        assert_eq!(
            state.balances.get(&Asset::new("USD")).copied().unwrap(),
            Decimal::from(5_000u64)
        );
        assert_eq!(
            ledger.settlements()[0].position_delta,
            Decimal::from(100u64)
        );
    }

    #[test]
    fn action_applies_once_even_if_requeued() {
        let (mut state, id) = equity_state(Decimal::from(10u64), Decimal::from(100u64));
        let mut ledger = CorpActionLedger::new();
        let action = CorpAction {
            id: "div-once".into(),
            instrument: id,
            ex_date: Date::from_calendar_date(2024, Month::January, 2).unwrap(),
            kind: CorpActionKind::CashDividend {
                amount_per_share: Decimal::ONE,
            },
        };
        ledger.schedule([action.clone()]);
        assert_eq!(
            ledger.apply_due(&mut state, time::macros::datetime!(2024-01-02 0:00:00 UTC)),
            1
        );
        ledger.schedule([action]);
        assert_eq!(
            ledger.apply_due(&mut state, time::macros::datetime!(2024-01-03 0:00:00 UTC)),
            0
        );
        assert_eq!(
            state.balances.get(&Asset::new("USD")).copied().unwrap(),
            Decimal::from(110u64)
        );
    }
}
