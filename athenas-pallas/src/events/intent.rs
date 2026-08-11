//! Strategy order requests before risk/execution.

use super::order::{ClientOrderId, OrderType, Side, StrategyId, TimeInForce};
use crate::instrument::InstrumentId;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Origin of an [`OrderIntent`] (risk / pause semantics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderIntentSource {
    /// Strategy or operator-initiated.
    #[default]
    User,
    /// Emergency flatten path after [`crate::events::ControlEvent::Flatten`] (may bypass pause).
    Flatten,
    /// Lender-recall forced buy-in synthesized by the short-selling lifecycle (bypasses
    /// pause/daily-loss gates like [`Self::Flatten`]: returning recalled borrow must not be
    /// blocked by operator state).
    ForcedBuyIn,
}

impl OrderIntentSource {
    /// Whether this source bypasses pause/daily-loss risk gates (engine-mandated closes).
    pub fn bypasses_operational_gates(&self) -> bool {
        matches!(self, Self::Flatten | Self::ForcedBuyIn)
    }
}

/// Strategy order request (before risk/execution).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrderIntent {
    /// Target instrument.
    pub instrument: InstrumentId,
    /// Side.
    pub side: Side,
    /// Limit or market.
    pub order_type: OrderType,
    /// Limit price (required for limit / stop-limit).
    pub price: Option<Decimal>,
    /// Stop trigger (required for stop market / stop limit).
    #[serde(default)]
    pub stop_price: Option<Decimal>,
    /// Base quantity.
    pub qty: Decimal,
    /// Optional client id.
    pub client_order_id: Option<ClientOrderId>,
    /// One-cancels-other group shared by sibling orders.
    #[serde(default)]
    pub oco_group: Option<String>,
    /// Source for risk rules (e.g. flatten bypasses [`crate::engine::risk::PauseCheck`]).
    #[serde(default)]
    pub source: OrderIntentSource,
    /// Optional sub-strategy label for attributed position tracking (see [`crate::state::GlobalState::strategy_position_qty`] and [`crate::metrics::strategy_position_report`]).
    #[serde(default)]
    pub strategy_id: Option<StrategyId>,
    /// How long the resulting order stays eligible to execute.
    #[serde(default)]
    pub time_in_force: TimeInForce,
    /// When true, the fill may only shrink the absolute position (see
    /// [`crate::engine::risk::ReduceOnlyCheck`]).
    #[serde(default)]
    pub reduce_only: bool,
    /// Multi-leg structure id shared by sibling legs; stamped onto fills for attribution
    /// and consumed by the configured multi-leg policy. Legs always account per-leg —
    /// there is no synthetic combined instrument.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_group: Option<String>,
    /// Optional net-debit cap for the whole leg group under the
    /// `all_or_none_net_debit` policy (quote units at current marks; the smallest cap
    /// across a group's legs applies). Ignored by `legs_sequential_same_bar`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_limit: Option<Decimal>,
}
