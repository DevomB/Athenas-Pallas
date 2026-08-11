//! # Athena's Pallas
//!
//! Event-driven **backtest** engine with optional external C++/Python strategies.
//!
//! ## Extension
//! - Implement [`strategy::Strategy`] for in-process logic.
//! - Run Python/C++ strategies via newline-delimited JSON ([`strategy::ExternalStrategy`]).
//! - Customize fill simulation via [`execution::PaperConfig`] and [`execution::PaperExecution`].

#![warn(missing_docs)]

pub mod analytics;
pub mod backtest;
pub mod book;
pub mod data;
pub mod engine;
pub mod error;
pub mod events;
pub mod execution;
pub mod instrument;
pub mod metrics;
mod series;
pub mod state;
pub mod strategy;
pub mod types;

pub use engine::risk;
pub use instrument::calendar;
pub use state::oms;

pub use book::{
    apply_mbo_event, BookSide, MboAction, MboBook, MboEvent, MboFlags, RestingOrder,
    VOID_POSITION_SIMULATION_MODEL,
};
pub use engine::risk::RiskEngine;
pub use engine::{
    dispatch_event_sync, dispatch_replay_sync, dispatch_strategy_sync, replay_events_sync,
};
pub use error::{Error, Result};
pub use events::{
    AuctionImbalanceEvent, BookL2Snapshot, Event, MarketDataProvenance, MarketStatisticEvent,
    MarketStatusEvent, OrderIntentSource,
};
pub use series::bar::{
    decimal_to_ticks, default_tick_size, parse_timestamp, ticks_to_decimal, Bar, BarSeries,
    BarSeriesSource, OhlcvRow,
};
pub use types::{EquityPoint, ExchangeId, InstrumentId, Side, StrategyId, Symbol, TradingState};

pub use execution::{
    BorrowRecall, BorrowTerms, FeeSchedule, PaperConfig, PaperExecution, ParticipationModel,
    ShortMarginModel, ShortSellingPolicy, SyncExecutionGateway,
};
pub use instrument::{
    apply_due_rolls, apply_scheduled_roll, build_roll_entry, DatedContractLeg,
    DatedFuturesRollPolicy, InstrumentIndex, InstrumentMeta, InstrumentRegistry, RollFillLeg,
    RollLedger, RollLedgerEntry, RollTransition, FUTURES_ROLL_SIMULATION_MODEL,
};
pub use metrics::{strategy_position_report, StrategyPositionRow};
pub use series::source::HistoricalSource;
pub use state::oms::OrderStore;
pub use state::GlobalState;
pub use state::{BorrowEvent, BorrowEventKind, ShortLedger, ShortRowState};
pub use strategy::Strategy;
