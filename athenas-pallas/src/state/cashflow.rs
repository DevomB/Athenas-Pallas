//! Append-only ledger of non-fill cash movements.
//!
//! Fills settle through [`crate::events::AccountEvent`] balance updates and stay out of this
//! ledger. Everything else that moves a balance — funding, coupons, dividends, settlements,
//! liquidations, roll PnL — is recorded here with the model that produced it, so reports can
//! attribute every non-fill cash delta.

use crate::instrument::{Asset, InstrumentId};
use rust_decimal::Decimal;
use serde::Serialize;
use time::OffsetDateTime;

/// Why cash moved outside a trade fill.
///
/// Ordered by declaration so attribution groupings sort deterministically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CashFlowKind {
    /// Standalone fee charge not attached to a fill.
    Fee,
    /// Perpetual funding payment.
    Funding,
    /// Bond coupon payment.
    Coupon,
    /// Corporate-action cash dividend or special cash distribution.
    Dividend,
    /// Short-inventory borrow fee.
    BorrowFee,
    /// Option expiry cash settlement.
    OptionSettlement,
    /// Dated-futures cash settlement at expiry.
    FuturesSettlement,
    /// Forced close of an underwater margin position.
    Liquidation,
    /// Penalty fee charged on liquidation.
    LiquidationFee,
    /// FX financing on non-reporting-currency cash.
    FinancingFx,
    /// Option assignment fee.
    AssignmentFee,
    /// Realized PnL from a scheduled close/open futures roll.
    RollPnl,
}

/// One non-fill cash movement applied to a balance.
#[derive(Clone, Debug, Serialize)]
pub struct CashFlowRecord {
    /// Replay time the movement was applied.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Why the cash moved.
    pub kind: CashFlowKind,
    /// Instrument that produced the movement, when attributable to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<InstrumentId>,
    /// Balance asset the movement was applied to.
    pub asset: Asset,
    /// Signed amount added to the balance.
    #[serde(with = "rust_decimal::serde::str")]
    pub amount: Decimal,
    /// Named model that produced the amount (e.g. `constant_1bp_8h`).
    pub model: &'static str,
}

/// Append-only ledger of non-fill cash movements (reported and used for cost attribution).
#[derive(Clone, Debug, Default)]
pub struct CashFlowLedger(Vec<CashFlowRecord>);

impl CashFlowLedger {
    /// Append one movement (called via [`crate::state::GlobalState::apply_cash_flow`]).
    pub fn push(&mut self, record: CashFlowRecord) {
        self.0.push(record);
    }

    /// Recorded movements, oldest first.
    pub fn records(&self) -> &[CashFlowRecord] {
        &self.0
    }

    /// Number of recorded movements.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when nothing has been recorded.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::{InstrumentMeta, InstrumentRegistry};
    use crate::state::GlobalState;
    use std::collections::HashMap;

    #[test]
    fn apply_cash_flow_moves_balance_and_appends_record() {
        let id = InstrumentId::new("test", "BTCUSDT");
        let instruments = HashMap::from([(id.clone(), InstrumentMeta::spot("BTC", "USDT"))]);
        let balances = HashMap::from([(Asset::new("USDT"), Decimal::from(1_000u64))]);
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        state.apply_cash_flow(CashFlowRecord {
            ts: time::macros::datetime!(2024-06-03 08:00:00 UTC),
            kind: CashFlowKind::Funding,
            instrument: Some(id),
            asset: Asset::new("USDT"),
            amount: -Decimal::from(10u64),
            model: "constant_1bp_8h",
        });
        assert_eq!(
            state.balances.get(&Asset::new("USDT")).copied(),
            Some(Decimal::from(990u64))
        );
        assert_eq!(state.cash_flows.len(), 1);
        assert_eq!(state.cash_flows.records()[0].kind, CashFlowKind::Funding);
    }

    #[test]
    fn record_serializes_snake_case_kind_rfc3339_ts_and_string_amount() {
        let record = CashFlowRecord {
            ts: time::macros::datetime!(2024-06-01 00:00:00 UTC),
            kind: CashFlowKind::OptionSettlement,
            instrument: None,
            asset: Asset::new("USD"),
            amount: Decimal::new(12_345, 2),
            model: "european_cash_intrinsic",
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["kind"], "option_settlement");
        assert_eq!(json["ts"], "2024-06-01T00:00:00Z");
        assert_eq!(json["amount"], "123.45");
        assert_eq!(json["model"], "european_cash_intrinsic");
        assert!(json.get("instrument").is_none());
    }
}
