//! Equity short-selling policy: named margin model, per-instrument borrow terms, recalls.
//!
//! Disabled by default; every gate it feeds (risk, settlement, lifecycle) is byte-identical
//! to the pre-policy engine while `enabled == false`. Missing economics fail closed: a short
//! on an instrument with no borrow entry and no explicit general-collateral fallback is
//! rejected rather than silently borrowed for free.

use crate::instrument::InstrumentId;
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use time::Date;

/// Margin model applied to equity shorts.
///
/// `RegTSimple` is a **simplified** Regulation-T-style model, NOT regulation-exact: the
/// short sale requires `initial_pct` of short market value as free collateral on top of the
/// restricted 100% sale proceeds, and a row is maintenance-deficient when its equity falls
/// below `maintenance_pct` of short market value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortMarginModel {
    /// Simplified Reg-T: `initial_pct` (default 0.50) initial, `maintenance_pct`
    /// (default 0.30) maintenance. Serialized name: `reg_t_simple`.
    RegTSimple {
        /// Initial margin as a fraction of short market value.
        initial_pct: Decimal,
        /// Maintenance margin as a fraction of short market value.
        maintenance_pct: Decimal,
    },
}

impl ShortMarginModel {
    /// Stable serialized name recorded in reports and parameters.
    pub fn name(&self) -> &'static str {
        match self {
            Self::RegTSimple { .. } => "reg_t_simple",
        }
    }

    /// Initial margin fraction.
    pub fn initial_pct(&self) -> Decimal {
        match self {
            Self::RegTSimple { initial_pct, .. } => *initial_pct,
        }
    }

    /// Maintenance margin fraction.
    pub fn maintenance_pct(&self) -> Decimal {
        match self {
            Self::RegTSimple {
                maintenance_pct, ..
            } => *maintenance_pct,
        }
    }
}

impl Default for ShortMarginModel {
    fn default() -> Self {
        Self::RegTSimple {
            initial_pct: Decimal::new(5, 1),
            maintenance_pct: Decimal::new(3, 1),
        }
    }
}

/// One scheduled lender recall: `qty` shares are recalled on `date`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorrowRecall {
    /// First UTC session date the recall is due.
    pub date: Date,
    /// Recalled share quantity (capped by the open borrow at sweep time).
    pub qty: Decimal,
}

/// Borrow economics for one instrument (or the general-collateral fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorrowTerms {
    /// Maximum borrowable quantity; `None` = unlimited.
    pub available_qty: Option<Decimal>,
    /// Annual borrow fee in basis points (accrued `act360_daily_close`).
    pub annual_rate_bps: Decimal,
    /// Scheduled lender recalls forcing buy-ins at market.
    pub recalls: Vec<BorrowRecall>,
}

/// Run-level equity short-selling policy.
#[derive(Clone, Debug, Default)]
pub struct ShortSellingPolicy {
    /// Master switch; `false` (default) keeps legacy behavior byte-identical.
    pub enabled: bool,
    /// Named margin model.
    pub margin_model: ShortMarginModel,
    /// Per-instrument borrow terms.
    pub borrow: FxHashMap<InstrumentId, BorrowTerms>,
    /// Explicit opt-in fallback for instruments without a borrow entry; `None` (default)
    /// means unknown symbols fail closed.
    pub general_collateral: Option<BorrowTerms>,
}

impl ShortSellingPolicy {
    /// Borrow terms for `instrument`: its entry, else the general-collateral fallback.
    pub fn terms_for(&self, instrument: &InstrumentId) -> Option<&BorrowTerms> {
        self.borrow
            .get(instrument)
            .or(self.general_collateral.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_disabled_reg_t_simple() {
        let policy = ShortSellingPolicy::default();
        assert!(!policy.enabled);
        assert_eq!(policy.margin_model.name(), "reg_t_simple");
        assert_eq!(policy.margin_model.initial_pct(), Decimal::new(5, 1));
        assert_eq!(policy.margin_model.maintenance_pct(), Decimal::new(3, 1));
        assert!(policy.general_collateral.is_none());
        assert!(policy
            .terms_for(&InstrumentId::new("test", "AAPL"))
            .is_none());
    }

    #[test]
    fn terms_fall_back_to_general_collateral_only_when_present() {
        let id = InstrumentId::new("test", "AAPL");
        let mut policy = ShortSellingPolicy {
            enabled: true,
            ..ShortSellingPolicy::default()
        };
        assert!(policy.terms_for(&id).is_none());
        policy.general_collateral = Some(BorrowTerms {
            available_qty: None,
            annual_rate_bps: Decimal::from(50u64),
            recalls: Vec::new(),
        });
        assert_eq!(
            policy.terms_for(&id).unwrap().annual_rate_bps,
            Decimal::from(50u64)
        );
        policy.borrow.insert(
            id.clone(),
            BorrowTerms {
                available_qty: Some(Decimal::from(100u64)),
                annual_rate_bps: Decimal::from(30u64),
                recalls: Vec::new(),
            },
        );
        assert_eq!(
            policy.terms_for(&id).unwrap().annual_rate_bps,
            Decimal::from(30u64)
        );
    }
}
