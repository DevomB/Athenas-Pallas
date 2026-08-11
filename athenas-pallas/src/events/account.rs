//! Private account-side events and execution records.

use super::order::{ClientOrderId, OrderId, OrderStatus, OrderType, Side, StrategyId, TimeInForce};
use super::rfc3339_compat;
use crate::instrument::{Asset, InstrumentId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Private / account-side update.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AccountEvent {
    /// Balance for asset.
    Balance {
        /// Asset.
        asset: Asset,
        /// Free balance.
        free: Decimal,
    },
    /// Incremental balance change (venue user stream).
    BalanceDelta {
        /// Asset.
        asset: Asset,
        /// Signed delta applied to free balance.
        delta: Decimal,
    },
    /// Order update.
    OrderUpdate {
        /// Id.
        id: OrderId,
        /// Instrument.
        instrument: InstrumentId,
        /// Side.
        side: Side,
        /// Type.
        order_type: OrderType,
        /// Limit price.
        price: Option<Decimal>,
        /// Stop trigger price when applicable.
        #[serde(default)]
        stop_price: Option<Decimal>,
        /// Remaining qty.
        remaining_qty: Decimal,
        /// Original qty.
        original_qty: Decimal,
        /// Status.
        status: OrderStatus,
        /// Client-supplied correlation id.
        #[serde(default)]
        client_order_id: Option<ClientOrderId>,
        /// One-cancels-other group shared by sibling orders.
        #[serde(default)]
        oco_group: Option<String>,
        /// Sub-strategy attribution (if any).
        #[serde(default)]
        strategy_id: Option<StrategyId>,
        /// How long the order stays eligible to execute.
        #[serde(default)]
        time_in_force: TimeInForce,
        /// When true, fills may only shrink the absolute position.
        #[serde(default)]
        reduce_only: bool,
        /// Predecessor canceled by the cancel/replace that created this order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<OrderId>,
        /// Multi-leg structure id copied from the originating intent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leg_group: Option<String>,
        /// Replay time when the order was accepted (drives Day expiry).
        #[serde(
            default = "super::order::placed_at_epoch",
            with = "super::rfc3339_compat"
        )]
        placed_at: OffsetDateTime,
    },
    /// Fill notice (optional detail; state can also infer from OrderUpdate).
    Fill {
        /// Order id.
        order_id: OrderId,
        /// Instrument.
        instrument: InstrumentId,
        /// Side (taker side).
        side: Side,
        /// Fill price.
        price: Decimal,
        /// Filled base qty.
        qty: Decimal,
        /// Fee in fee asset (positive number).
        fee: Decimal,
        /// Fee asset.
        fee_asset: Asset,
        /// Client-supplied correlation id.
        #[serde(default)]
        client_order_id: Option<ClientOrderId>,
        /// One-cancels-other group shared by sibling orders.
        #[serde(default)]
        oco_group: Option<String>,
        /// Sub-strategy attribution when known (paper/sim propagate from working order).
        #[serde(default)]
        strategy_id: Option<StrategyId>,
        /// Execution simulation surface (`bar`, `bbo`, `l2`, `void_position`, or `last`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        simulation_model: Option<String>,
        /// Named fee schedule applied to this fill (e.g. `flat_bps`, `maker_taker_bps`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fee_schedule: Option<String>,
        /// Named participation model applied to this fill (e.g. `unlimited`, `max_bar_participation`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        participation_model: Option<String>,
        /// Multi-leg structure id copied from the originating order (fill attribution).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leg_group: Option<String>,
    },
    /// Risk or execution rejection retained for strategy feedback and reporting.
    Rejection(RejectionRecord),
}

/// Stage at which an order request was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionKind {
    /// Rejected before execution by a risk rule.
    Risk,
    /// Rejected by the execution simulator or venue adapter.
    Execution,
}

/// Structured rejected-order record.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RejectionRecord {
    /// Replay time at which the rejection occurred.
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Risk or execution stage.
    pub kind: RejectionKind,
    /// Target instrument.
    pub instrument: InstrumentId,
    /// Client correlation id, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<ClientOrderId>,
    /// Human-readable rejection reason.
    pub reason: String,
}

/// One executed fill for backtest reports.
#[derive(Clone, Debug, Serialize)]
pub struct FillRecord {
    /// When the fill occurred.
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Engine order id.
    pub order_id: OrderId,
    /// Filled instrument.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// Base quantity.
    pub qty: String,
    /// Fill price.
    pub price: String,
    /// Fee paid.
    pub fee: String,
    /// Quote-currency value of one price point per unit, when contract metadata defines one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_multiplier: Option<String>,
    /// Execution simulation surface used for this fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation_model: Option<String>,
    /// Named fee schedule applied to this fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_schedule: Option<String>,
    /// Named participation model applied to this fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participation_model: Option<String>,
    /// Client correlation id, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_order_id: Option<ClientOrderId>,
    /// OCO group, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oco_group: Option<String>,
    /// Sub-strategy attribution when the originating order carried a [`StrategyId`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy_id: Option<StrategyId>,
    /// Multi-leg structure id shared by sibling legs, when the order carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leg_group: Option<String>,
}
