//! Normalized events fed into the engine, plus the shared domain vocabulary
//! (order types, ids, errors) they are built from.

mod account;
mod control;
mod error;
mod intent;
mod market;
mod metadata;
mod order;
mod replay;

pub use account::{AccountEvent, FillRecord, RejectionKind, RejectionRecord};
pub use control::{ControlEvent, TimerEvent};
pub use error::{Error, Result};
pub use intent::{OrderIntent, OrderIntentSource};
pub use market::{
    AuctionImbalanceEvent, BookL2Snapshot, MarketDataProvenance, MarketEvent, MarketStatisticEvent,
    MarketStatusEvent,
};
pub use order::{
    ClientOrderId, EquityPoint, OpenOrder, OrderId, OrderStatus, OrderType, Side, StrategyId,
    TimeInForce, TradingState,
};
pub use replay::ReplayEvent;

use serde::{Deserialize, Serialize};

/// Unified engine input.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Event {
    /// Market data.
    Market(MarketEvent),
    /// Account / execution feedback.
    Account(AccountEvent),
    /// Control.
    Control(ControlEvent),
    /// Timer.
    Timer(TimerEvent),
}

mod rfc3339_compat {
    use serde::{de::Error as _, Deserialize, Deserializer, Serializer};
    use time::OffsetDateTime;

    pub fn serialize<S>(value: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        time::serde::rfc3339::serialize(value, serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<OffsetDateTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(text) => {
                OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
                    .map_err(D::Error::custom)
            }
            legacy => OffsetDateTime::deserialize(legacy).map_err(D::Error::custom),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::InstrumentId;
    use rust_decimal::Decimal;
    use time::macros::datetime;

    #[test]
    fn market_event_timestamps_are_rfc3339_strings() {
        let event = Event::Market(MarketEvent::Bar {
            instrument: InstrumentId::new("test", "ES"),
            ts: datetime!(2025-01-02 14:30:00 UTC),
            open: Decimal::ONE,
            high: Decimal::ONE,
            low: Decimal::ONE,
            close: Decimal::ONE,
            volume: Decimal::ONE,
        });

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json["Market"]["Bar"]["ts"],
            serde_json::Value::String("2025-01-02T14:30:00Z".into())
        );
        assert_eq!(
            serde_json::from_value::<Event>(json).unwrap().timestamp(),
            Some(datetime!(2025-01-02 14:30:00 UTC))
        );
    }

    #[test]
    fn market_events_accept_legacy_timestamp_arrays() {
        let json = r#"{"Market":{"Bar":{"instrument":{"exchange":"test","symbol":"ES"},"ts":[2025,2,14,30,0,0,0,0,0],"open":"1","high":"1","low":"1","close":"1","volume":"1"}}}"#;
        assert_eq!(
            serde_json::from_str::<Event>(json).unwrap().timestamp(),
            Some(datetime!(2025-01-02 14:30:00 UTC))
        );
    }
}
