//! Listed-option run policies: exercise shortfall handling and scheduled early assignment.
//!
//! Every behavior here is a NAMED model configured explicitly; missing economics fail
//! closed elsewhere (metadata validation, margin gates). There is deliberately no
//! behavioral early-assignment model: shorts are early-assigned only via the explicit
//! `[[options.assignments]]` schedule, and never otherwise before expiry.

use crate::instrument::InstrumentId;
use rust_decimal::Decimal;
use time::Date;

/// What happens when a physical exercise/assignment cannot fund or source its delivery leg.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExerciseShortfallPolicy {
    /// Settle the affected contracts in cash at intrinsic value instead of delivering.
    #[default]
    CashSettleIntrinsic,
}

impl ExerciseShortfallPolicy {
    /// Stable model name recorded on ledger events and in reports.
    pub fn name(&self) -> &'static str {
        match self {
            Self::CashSettleIntrinsic => "cash_settle_intrinsic",
        }
    }

    /// Parse an explicit user-facing policy label.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cash_settle_intrinsic" => Ok(Self::CashSettleIntrinsic),
            other => Err(format!(
                "unsupported exercise_shortfall `{other}`; only cash_settle_intrinsic is supported"
            )),
        }
    }
}

/// Initial/maintenance margin model for short options beyond inventory.
///
/// `PremiumPlusPctUnderlying` is a **simplified broker-style** model, NOT
/// regulation-exact: initial requirement per contract is
/// `premium_received + max(a x U x mult - OTM_amount x mult, b x U x mult)` where `U` is
/// the underlying mark and `OTM_amount` the per-unit out-of-the-money distance. The
/// premium leg is funded by the sale itself, so gates compare free collateral against the
/// `max(...)` term. Maintenance is the same formula recomputed at current marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortOptionMarginModel {
    /// Serialized name: `premium_plus_pct_underlying` (defaults a = 0.20, b = 0.10).
    PremiumPlusPctUnderlying {
        /// Fraction of underlying notional, reduced by the OTM amount.
        a: Decimal,
        /// Minimum fraction of underlying notional.
        b: Decimal,
    },
}

impl ShortOptionMarginModel {
    /// Stable model name recorded in reports and parameters.
    pub fn name(&self) -> &'static str {
        match self {
            Self::PremiumPlusPctUnderlying { .. } => "premium_plus_pct_underlying",
        }
    }

    /// `a` parameter (fraction of underlying notional net of OTM amount).
    pub fn a(&self) -> Decimal {
        match self {
            Self::PremiumPlusPctUnderlying { a, .. } => *a,
        }
    }

    /// `b` parameter (minimum fraction of underlying notional).
    pub fn b(&self) -> Decimal {
        match self {
            Self::PremiumPlusPctUnderlying { b, .. } => *b,
        }
    }
}

impl Default for ShortOptionMarginModel {
    fn default() -> Self {
        Self::PremiumPlusPctUnderlying {
            a: Decimal::new(2, 1),
            b: Decimal::new(1, 1),
        }
    }
}

/// How order intents sharing a `leg_group` execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MultiLegPolicy {
    /// Each leg fills independently at its own market on the same bar (per-leg fills and
    /// fees; the group id is stamped on each fill for attribution).
    #[default]
    LegsSequentialSameBar,
    /// Pre-check every leg fillable at current marks and the group's net debit within the
    /// smallest `net_limit` any leg carries; otherwise reject ALL legs (one rejection
    /// record per leg sharing the group).
    AllOrNoneNetDebit,
}

impl MultiLegPolicy {
    /// Stable policy name recorded in reports and parameters.
    pub fn name(&self) -> &'static str {
        match self {
            Self::LegsSequentialSameBar => "legs_sequential_same_bar",
            Self::AllOrNoneNetDebit => "all_or_none_net_debit",
        }
    }

    /// Parse an explicit user-facing policy label.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "legs_sequential_same_bar" => Ok(Self::LegsSequentialSameBar),
            "all_or_none_net_debit" => Ok(Self::AllOrNoneNetDebit),
            other => Err(format!(
                "unsupported multi_leg `{other}`; use legs_sequential_same_bar or all_or_none_net_debit"
            )),
        }
    }
}

/// One explicit early-assignment event for a short American option position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledAssignment {
    /// Option instrument whose short position is assigned.
    pub instrument: InstrumentId,
    /// First UTC session date the assignment is due.
    pub date: Date,
    /// Assigned contract quantity (capped by the open short at sweep time).
    pub qty: Decimal,
}

/// Run-level listed-option policies (`[options]` in TOML).
#[derive(Clone, Debug, Default)]
pub struct OptionsPolicy {
    /// Named fallback when a physical delivery leg cannot be funded or sourced.
    pub exercise_shortfall: ExerciseShortfallPolicy,
    /// Explicit early-assignment schedule; empty means shorts are never early-assigned.
    pub assignments: Vec<ScheduledAssignment>,
    /// Short-option margin model; `None` (default) means short options beyond inventory
    /// stay REJECTED (fail closed, preserving pre-options behavior).
    pub short_margin: Option<ShortOptionMarginModel>,
    /// How order intents sharing a `leg_group` execute.
    pub multi_leg: MultiLegPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_cash_settle_intrinsic_with_no_assignments() {
        let policy = OptionsPolicy::default();
        assert_eq!(policy.exercise_shortfall.name(), "cash_settle_intrinsic");
        assert!(policy.assignments.is_empty());
        assert!(policy.short_margin.is_none(), "short options fail closed");
        assert_eq!(policy.multi_leg.name(), "legs_sequential_same_bar");
    }

    #[test]
    fn short_margin_defaults_and_multi_leg_parse() {
        let model = ShortOptionMarginModel::default();
        assert_eq!(model.name(), "premium_plus_pct_underlying");
        assert_eq!(model.a(), Decimal::new(2, 1));
        assert_eq!(model.b(), Decimal::new(1, 1));
        assert_eq!(
            MultiLegPolicy::parse("all_or_none_net_debit"),
            Ok(MultiLegPolicy::AllOrNoneNetDebit)
        );
        assert!(MultiLegPolicy::parse("combo").is_err());
    }

    #[test]
    fn shortfall_policy_parses_and_rejects_unknown() {
        assert_eq!(
            ExerciseShortfallPolicy::parse("cash_settle_intrinsic"),
            Ok(ExerciseShortfallPolicy::CashSettleIntrinsic)
        );
        let error = ExerciseShortfallPolicy::parse("walk_away").unwrap_err();
        assert!(error.contains("cash_settle_intrinsic"), "{error}");
    }
}
