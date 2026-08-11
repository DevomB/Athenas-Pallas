//! Public vocabulary prelude.
//!
//! Stable re-export surface for the core domain types. The definitions live in
//! their owning modules ([`crate::events`] for the order vocabulary,
//! [`crate::instrument`] for identifiers); external code can keep importing
//! everything from `athenas_pallas::types`.

/// Order-domain vocabulary (defined in [`crate::events`]).
pub use crate::events::{
    ClientOrderId, EquityPoint, OpenOrder, OrderId, OrderStatus, OrderType, Side, StrategyId,
    TradingState,
};

/// Asset code for balances (e.g. USDT, BTC).
pub use crate::instrument::Asset;

/// Exchange / symbol newtypes (config & data crates).
pub use crate::instrument::{ExchangeId, Symbol};

/// Instrument = exchange + symbol (engine hot path).
pub use crate::instrument::InstrumentId;
