//! Control-plane commands and timer ticks.

use super::rfc3339_compat;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Control-plane commands (also used for in-process control).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ControlEvent {
    /// Pause new orders; engine keeps processing cancels/market data.
    Pause,
    /// Resume.
    Resume,
    /// Cancel all open orders.
    CancelAll,
    /// Flatten: cancel all then market-close net base (optional extension point).
    Flatten,
    /// Turn off algorithmic trading (strategy not invoked); data and control actions still run.
    DisableTrading,
    /// Re-enable algorithmic trading after [`ControlEvent::DisableTrading`].
    EnableTrading,
}

/// Timer tick for periodic strategy logic.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimerEvent {
    /// Wall clock (UTC recommended).
    #[serde(with = "rfc3339_compat")]
    pub ts: OffsetDateTime,
    /// Caller-defined schedule identifier.
    pub id: u32,
}
