//! Order-domain vocabulary: sides, order types, ids, statuses, and working-order snapshots.

use crate::instrument::InstrumentId;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use time::OffsetDateTime;
use uuid::Uuid;

/// Whether the strategy may submit new orders (market/account/control still run).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TradingState {
    /// Algorithmic order flow from [`crate::strategy::Strategy`] is allowed (subject to risk).
    #[default]
    Enabled,
    /// Strategy hook is skipped; market and account updates still run.
    Disabled,
}

/// Order side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    /// Buy base asset.
    Buy,
    /// Sell base asset.
    Sell,
}

impl Side {
    /// Opposite side.
    pub fn opposite(self) -> Self {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

/// Limit vs market vs stop variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderType {
    /// Limit order.
    Limit,
    /// Market order.
    Market,
    /// Stop market - triggers at stop price, then fills at market.
    StopMarket,
    /// Stop limit - triggers at stop price, then rests as limit.
    StopLimit,
}

/// Stable order id (paper/sim).
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderId(pub Uuid);

impl OrderId {
    /// Random id.
    pub fn new_v4() -> Self {
        Self(Uuid::new_v4())
    }

    /// Deterministic id from a venue numeric order id string.
    pub fn from_venue_u64(id: u64) -> Self {
        Self(Uuid::from_u128(u128::from(id)))
    }

    /// Deterministic id for engine-synthesized blotter rows (dated-futures rolls, option
    /// expiry settlement, margin liquidation).
    ///
    /// Bit 64 tags the synthetic id space so these ids can never collide with the
    /// [`Self::from_venue_u64`] sequence used by simulated order placement.
    pub fn from_synthetic_u64(id: u64) -> Self {
        Self(Uuid::from_u128((1u128 << 64) | u128::from(id)))
    }
}

/// Logical sub-strategy / sleeve id for **per-strategy position attribution** (optional on each order).
///
/// When [`OrderIntent::strategy_id`](crate::events::OrderIntent) is `None`, fills update aggregate
/// [`crate::state::GlobalState::positions`] only. When `Some`, fills also update
/// [`crate::state::GlobalState::strategy_positions`] (see
/// [`GlobalState::strategy_position_qty`](crate::state::GlobalState::strategy_position_qty)).
/// Bindings (e.g. Python) can expose this as a `strategy_id=` keyword on order requests.
#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StrategyId(pub String);

impl StrategyId {
    /// New id from a string label (e.g. `"momentum"`).
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
}

impl fmt::Display for StrategyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Client-supplied correlation id.
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientOrderId(pub String);

/// Order status in local state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderStatus {
    /// Accepted, resting or pending.
    Open,
    /// Some quantity executed; the remainder is still working.
    #[serde(rename = "partially_filled")]
    PartiallyFilled,
    /// Fully filled.
    Filled,
    /// User/system canceled.
    Canceled,
    /// Rejected by venue or simulator.
    Rejected,
}

/// How long an order stays eligible to execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeInForce {
    /// Good till canceled: rests until filled or explicitly canceled (default).
    #[default]
    Gtc,
    /// Good for the placement day: expires at UTC-date rollover (or session close when a
    /// session filter defines the trading day).
    Day,
    /// Immediate-or-cancel: fill whatever crosses now, cancel the remainder; never rests.
    Ioc,
    /// Fill-or-kill: reject the whole order unless the full quantity fills immediately.
    Fok,
}

/// Working order snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenOrder {
    /// Id.
    pub id: OrderId,
    /// Instrument.
    pub instrument: InstrumentId,
    /// Side.
    pub side: Side,
    /// Type.
    pub order_type: OrderType,
    /// Limit price (required for limit / stop-limit resting price).
    pub price: Option<Decimal>,
    /// Stop trigger price (required for stop market / stop limit).
    #[serde(default)]
    pub stop_price: Option<Decimal>,
    /// Remaining base quantity.
    pub remaining_qty: Decimal,
    /// Original quantity.
    pub original_qty: Decimal,
    /// Status.
    pub status: OrderStatus,
    /// Client-supplied correlation id, if any.
    #[serde(default)]
    pub client_order_id: Option<ClientOrderId>,
    /// One-cancels-other group shared by sibling orders.
    #[serde(default)]
    pub oco_group: Option<String>,
    /// Sub-strategy attribution (if any); copied from the originating [`crate::events::OrderIntent`].
    #[serde(default)]
    pub strategy_id: Option<StrategyId>,
    /// How long the order stays eligible to execute.
    #[serde(default)]
    pub time_in_force: TimeInForce,
    /// When true, fills may only shrink the absolute position (see
    /// [`crate::engine::risk::ReduceOnlyCheck`]).
    #[serde(default)]
    pub reduce_only: bool,
    /// Predecessor canceled by the cancel/replace that created this order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<OrderId>,
    /// Multi-leg structure id copied from the originating intent (fill attribution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_group: Option<String>,
    /// Replay time when the order was accepted (drives Day expiry).
    #[serde(default = "placed_at_epoch", with = "super::rfc3339_compat")]
    pub placed_at: OffsetDateTime,
}

/// Serde default for [`OpenOrder::placed_at`] (pre-existing snapshots never expire early).
pub(super) fn placed_at_epoch() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
}

/// Point on equity curve for metrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EquityPoint {
    /// Timestamp.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Mark-to-market equity in quote (e.g. USDT).
    pub equity_quote: Decimal,
}
