//! # Athena's Pallas
//!
//! Event-driven **backtest** engine with optional external C++/Python strategies.
//!
//! ## Extension
//! - Implement [`strategy::Strategy`] for in-process logic.
//! - Run Python/C++ strategies via newline-delimited JSON ([`strategy::ExternalStrategy`]).
//! - Customize fill simulation via [`execution::PaperConfig`] and [`execution::PaperExecution`].

#![warn(missing_docs)]

pub mod backtest;
mod bar;
pub mod book;
pub mod calendar;
#[cfg(feature = "databento")]
pub mod data;
pub mod engine;
pub mod error;
pub mod events;
pub mod execution;
mod hash;
pub mod instrument;
mod interval;
pub mod metrics;
pub mod oms;
pub mod risk;
mod source;
pub mod state;
pub mod strategy;
pub mod types;

pub use bar::{
    decimal_to_ticks, default_tick_size, parse_timestamp, ticks_to_decimal, Bar, BarSeries,
    BarSeriesSource, OhlcvRow,
};
pub use book::{
    apply_mbo_event, BookSide, MboAction, MboBook, MboEvent, MboFlags, RestingOrder,
    VOID_POSITION_SIMULATION_MODEL,
};
pub use engine::{
    dispatch_event_sync, dispatch_replay_sync, dispatch_strategy_sync, replay_events_sync,
};
pub use error::{Error, Result};
pub use events::{
    AuctionImbalanceEvent, BookL2Snapshot, Event, MarketDataProvenance, MarketStatisticEvent,
    MarketStatusEvent, OrderIntentSource,
};
pub use risk::RiskEngine;
pub use types::{EquityPoint, ExchangeId, InstrumentId, Side, StrategyId, Symbol, TradingState};

pub use execution::{
    FeeSchedule, PaperConfig, PaperExecution, ParticipationModel, SyncExecutionGateway,
};
pub use instrument::{
    apply_due_rolls, apply_scheduled_roll, build_roll_entry, DatedContractLeg,
    DatedFuturesRollPolicy, InstrumentIndex, InstrumentMeta, InstrumentRegistry, RollFillLeg,
    RollLedger, RollLedgerEntry, RollTransition, FUTURES_ROLL_SIMULATION_MODEL,
};
pub use metrics::{strategy_position_report, StrategyPositionRow};
pub use oms::OrderStore;
pub use source::HistoricalSource;
pub use state::GlobalState;
pub use strategy::Strategy;
