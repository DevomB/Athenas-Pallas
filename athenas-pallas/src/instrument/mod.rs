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
    apply_perp_funding, bond_coupon_cash, maintenance_margin, margin_required,
    option_intrinsic_value, MaintenanceMargin, MarginTier, OptionKind,
};
pub use registry::{
    AssetClass, FuturesSettlement, InstrumentId, InstrumentMeta, InstrumentRegistry,
    OptionContractMeta, OptionExerciseStyle, OptionSettlement, FUTURE_EXPIRY_EXPLICIT_MODEL,
    FUTURE_EXPIRY_MIDNIGHT_MODEL,
};
pub use roll::{
    apply_due_rolls, apply_scheduled_roll, build_roll_entry, DatedContractLeg,
    DatedFuturesRollPolicy, RollFillLeg, RollLedger, RollLedgerEntry, RollTransition,
    FUTURES_ROLL_SIMULATION_MODEL,
};
pub use ticks::{notional_decimal, notional_steps, PriceTicks, QtyLots};
