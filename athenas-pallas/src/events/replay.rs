//! Borrowed replay events for the zero-allocation tick-replay fast path.

use super::{Event, MarketEvent};
use crate::instrument::InstrumentId;
use rust_decimal::Decimal;
use time::OffsetDateTime;

/// Borrowed market event for the zero-allocation tick-replay fast path.
///
/// Unlike [`Event`], the bar variant borrows its [`InstrumentId`] from the data source rather than
/// cloning it per bar (and skips the owning `Event`/`MarketEvent` enum allocation in the hottest
/// loop). Strategies opt in by overriding [`crate::strategy::Strategy::on_replay_event`]; the
/// default implementation materializes an owned [`Event`] via [`ReplayEvent::to_event`] and
/// forwards to `on_event`, so existing strategies keep working unchanged.
#[derive(Clone, Debug)]
pub enum ReplayEvent<'a> {
    /// OHLCV bar with the instrument borrowed from the source.
    Bar {
        /// Instrument (borrowed).
        instrument: &'a InstrumentId,
        /// Bar close time.
        ts: OffsetDateTime,
        /// Open.
        open: Decimal,
        /// High.
        high: Decimal,
        /// Low.
        low: Decimal,
        /// Close.
        close: Decimal,
        /// Volume.
        volume: Decimal,
    },
}

impl ReplayEvent<'_> {
    /// Event timestamp.
    pub fn timestamp(&self) -> OffsetDateTime {
        match self {
            ReplayEvent::Bar { ts, .. } => *ts,
        }
    }

    /// Borrowed instrument.
    pub fn instrument(&self) -> &InstrumentId {
        match self {
            ReplayEvent::Bar { instrument, .. } => instrument,
        }
    }

    /// Materialize an owned [`Event`] (clones the instrument). Used by the default
    /// [`crate::strategy::Strategy::on_replay_event`] bridge.
    pub fn to_event(&self) -> Event {
        match self {
            ReplayEvent::Bar {
                instrument,
                ts,
                open,
                high,
                low,
                close,
                volume,
            } => Event::Market(MarketEvent::Bar {
                instrument: (*instrument).clone(),
                ts: *ts,
                open: *open,
                high: *high,
                low: *low,
                close: *close,
                volume: *volume,
            }),
        }
    }
}
