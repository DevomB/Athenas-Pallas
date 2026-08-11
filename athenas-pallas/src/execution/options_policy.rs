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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_cash_settle_intrinsic_with_no_assignments() {
        let policy = OptionsPolicy::default();
        assert_eq!(policy.exercise_shortfall.name(), "cash_settle_intrinsic");
        assert!(policy.assignments.is_empty());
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
