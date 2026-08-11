//! Instrument identifiers, metadata, and dense indexing.

mod asset;
pub mod calendar;
mod index;
pub mod pricing;
mod registry;
pub mod roll;
pub mod ticks;

pub use asset::{Asset, ExchangeId, Symbol};
pub use index::InstrumentIndex;
pub use pricing::{
    apply_perp_funding, bond_coupon_cash, margin_required, option_intrinsic_value,
    should_exercise_european, OptionKind,
};
pub use registry::{
    AssetClass, InstrumentId, InstrumentMeta, InstrumentRegistry, OptionContractMeta,
    OptionExerciseStyle, OptionSettlement,
};
pub use roll::{
    apply_due_rolls, apply_scheduled_roll, build_roll_entry, DatedContractLeg,
    DatedFuturesRollPolicy, RollFillLeg, RollLedger, RollLedgerEntry, RollTransition,
    FUTURES_ROLL_SIMULATION_MODEL,
};
pub use ticks::{notional_decimal, notional_steps, PriceTicks, QtyLots};
