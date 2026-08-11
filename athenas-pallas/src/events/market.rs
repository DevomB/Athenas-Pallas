//! Public market-data events.

use super::rfc3339_compat;
use crate::instrument::InstrumentId;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Public market update.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum MarketEvent {
    /// Last trade (price, qty).
    Trade {
        /// Instrument.
        instrument: InstrumentId,
        /// When.
        #[serde(with = "rfc3339_compat")]
        ts: OffsetDateTime,
        /// Price.
        price: Decimal,
        /// Base quantity.
        qty: Decimal,
        /// Vendor/source identity and ordering fields when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<MarketDataProvenance>,
    },
    /// Best bid/ask.
    BookL1 {
        /// Instrument.
        instrument: InstrumentId,
        /// When.
        #[serde(with = "rfc3339_compat")]
        ts: OffsetDateTime,
        /// Best bid.
        bid: Decimal,
        /// Best ask.
        ask: Decimal,
        /// Vendor/source identity and ordering fields when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<MarketDataProvenance>,
    },
    /// Shallow L2 snapshot (bounded depth; venue-specific limit).
    BookL2Snapshot(BookL2Snapshot),
    /// Single MBO/L3 order-book event (add/modify/cancel/clear/trade).
    BookMbo(crate::book::MboEvent),
    /// Venue trading/quoting state.
    Status(MarketStatusEvent),
    /// Venue auction imbalance state.
    AuctionImbalance(AuctionImbalanceEvent),
    /// Official exchange statistic such as settlement or open interest.
    Statistic(MarketStatisticEvent),
    /// OHLCV bar.
    Bar {
        /// Instrument.
        instrument: InstrumentId,
        /// When.
        #[serde(with = "rfc3339_compat")]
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

/// Top-of-book depth snapshot (price, qty) levels.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookL2Snapshot {
    /// Instrument.
    pub instrument: InstrumentId,
    /// When.
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Bid levels, best first.
    pub bids: Vec<(Decimal, Decimal)>,
    /// Ask levels, best first.
    pub asks: Vec<(Decimal, Decimal)>,
    /// Vendor/source identity and ordering fields when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MarketDataProvenance>,
}

/// Optional source timestamps and sequence identity retained from a market-data feed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketDataProvenance {
    /// Vendor dataset code.
    pub dataset: String,
    /// Vendor publisher/venue id.
    pub publisher_id: u16,
    /// Vendor numeric instrument id.
    pub instrument_id: u32,
    /// Capture/receive timestamp.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub ts_recv: Option<OffsetDateTime>,
    /// Feed sequence number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
}

/// Venue trading status retained as a first-class replay event.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketStatusEvent {
    /// Instrument whose status changed.
    pub instrument: InstrumentId,
    /// Event time.
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Vendor-normalized status action code.
    pub action: u16,
    /// Vendor-normalized reason code.
    pub reason: u16,
    /// Vendor-normalized trading-event code.
    pub trading_event: u16,
    /// Whether trading is active, when supplied.
    pub is_trading: Option<bool>,
    /// Whether quoting is active, when supplied.
    pub is_quoting: Option<bool>,
    /// Whether short sales are restricted, when supplied.
    pub is_short_sell_restricted: Option<bool>,
    /// Feed identity and receive time.
    pub provenance: MarketDataProvenance,
}

/// Auction imbalance fields required by session/auction strategies.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuctionImbalanceEvent {
    /// Instrument in the auction.
    pub instrument: InstrumentId,
    /// Event time.
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Venue reference price.
    pub reference_price: Option<Decimal>,
    /// Indicative clearing/match price.
    pub indicative_match_price: Option<Decimal>,
    /// Quantity paired at the reference price.
    pub paired_qty: Option<u32>,
    /// Unpaired imbalance quantity.
    pub total_imbalance_qty: Option<u32>,
    /// Imbalance side code.
    pub side: Option<String>,
    /// Venue auction type code.
    pub auction_type: Option<String>,
    /// Venue auction status code.
    pub auction_status: u8,
    /// Feed identity and receive time.
    pub provenance: MarketDataProvenance,
}

/// Official venue statistic kept separate from trade-built bars.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketStatisticEvent {
    /// Instrument the statistic describes.
    pub instrument: InstrumentId,
    /// Feed event time.
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Reference time of the statistic.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub ts_ref: Option<OffsetDateTime>,
    /// Vendor-normalized statistic type code.
    pub stat_type: u16,
    /// Price value for price statistics.
    pub price: Option<Decimal>,
    /// Quantity value for non-price statistics.
    pub quantity: Option<i64>,
    /// Add/delete update action.
    pub update_action: u8,
    /// Feed identity and sequence.
    pub provenance: MarketDataProvenance,
}
