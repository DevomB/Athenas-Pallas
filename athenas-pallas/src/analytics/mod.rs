//! Option analytics: pricing models, greeks, implied volatility, parity checks, and
//! volatility surfaces.
//!
//! # Execution independence (hard boundary)
//!
//! Analytics NEVER feeds execution. Market prices drive every fill, settlement, and margin
//! decision; theoretical values computed here are reporting and strategy inputs only. No
//! module under `execution/`, `engine/`, or `state/` may import this module — the layering
//! guard test in `tests/analytics_report.rs` greps the source tree and fails the build on
//! any such import.
//!
//! # Decimal/f64 bridge
//!
//! Settlement, cash, and position arithmetic stay [`rust_decimal::Decimal`] everywhere else
//! in the engine (option intrinsic value lives in [`crate::instrument::pricing`]). Analytics
//! is `f64` throughout: model prices and greeks are approximations by nature, and `f64`
//! keeps the numeric code honest about that. Callers convert `Decimal` marks/strikes at the
//! boundary and never write an `f64` back into settlement state.
//!
//! # v1 volatility boundary
//!
//! Greeks need a volatility input. Replay data today carries no options market quotes, so
//! there is no implied-volatility feed to build a surface from during a run. The v1
//! contract: replay-integrated greeks use the volatility RESOLVED from the explicit
//! `[analytics] vol = { value | csv }` sourced input, exactly like `rate` and `div_yield`.
//! [`surface::VolSurface`] (surface-from-quotes via [`iv`]) is fully exercised by tests and
//! available to programmatic callers, but is NOT wired into replay yet.
//!
//! # Conventions
//!
//! - Time is in years, ACT/365-fixed: see [`year_fraction`].
//! - Theta is per YEAR (annualized decay, `-dV/dt_years`); divide by 365 for per-day.
//! - Rho is per unit rate (a move of 1.0 in the annualized rate); vega per unit vol.

pub mod american;
pub mod black76;
pub mod bsm;
pub mod inputs;
pub mod iv;
pub mod math;
pub mod parity;
pub mod surface;
pub mod valuation;

pub use american::{crr_greeks, crr_model_name, crr_price, CrrInputs};
pub use black76::{black76_greeks, black76_price, Black76Inputs};
pub use bsm::{bsm_greeks, bsm_price, BsmInputs};
pub use inputs::{AnalyticsConfig, InputError, InputSource, MarketInputs, SourcedF64};
pub use iv::{implied_vol_black76, implied_vol_bsm, IvError, IvParams, IV_MAX_VOL, IV_MIN_VOL};
pub use math::{norm_cdf, norm_pdf};
pub use parity::{check_put_call_parity_forward, check_put_call_parity_spot, ParityReport};
pub use surface::{
    SurfaceContext, SurfaceError, SurfaceQuote, SurfaceVol, VolSurface,
    SURFACE_INTERPOLATION_POLICY,
};
pub use valuation::{value_option, OptionValuation, ValuationRequest};

/// Seconds per year under the ACT/365-fixed convention used by every analytics time input.
pub const SECONDS_PER_YEAR: f64 = 365.0 * 24.0 * 60.0 * 60.0;

/// Year fraction between two instants, ACT/365-fixed (negative when `to` precedes `from`).
pub fn year_fraction(from: time::OffsetDateTime, to: time::OffsetDateTime) -> f64 {
    (to - from).as_seconds_f64() / SECONDS_PER_YEAR
}

/// Model price and greeks for one option (theta per year, rho per unit rate).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct OptionValue {
    /// Theoretical price in quote units per unit of underlying.
    pub price: f64,
    /// dV/dS (dV/dF for forward models).
    pub delta: f64,
    /// d²V/dS².
    pub gamma: f64,
    /// dV/dvol, per unit volatility.
    pub vega: f64,
    /// -dV/dt in years (per-YEAR decay convention).
    pub theta: f64,
    /// dV/dr, per unit rate.
    pub rho: f64,
}

/// Domain violation in pricing inputs; analytics fails closed instead of guessing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    /// Time to expiry must be strictly positive.
    #[error("t_years must be positive")]
    NonPositiveTime,
    /// Volatility must be strictly positive.
    #[error("vol must be positive")]
    NonPositiveVol,
    /// Spot/forward must be strictly positive.
    #[error("spot/forward must be positive")]
    NonPositiveUnderlying,
    /// Strike must be strictly positive.
    #[error("strike must be positive")]
    NonPositiveStrike,
    /// Inputs must be finite numbers.
    #[error("inputs must be finite")]
    NonFinite,
    /// CRR step count outside the supported range.
    #[error("crr steps must be in 1..=2000, got {0}")]
    StepsOutOfRange(u32),
    /// Risk-neutral probability left (0, 1); increase steps or check rate/vol inputs.
    #[error("crr tree is unstable for these inputs (risk-neutral probability outside (0, 1))")]
    UnstableTree,
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn year_fraction_act_365() {
        let from = datetime!(2024-01-01 00:00:00 UTC);
        let to = datetime!(2025-01-01 00:00:00 UTC);
        // 2024 is a leap year: 366 days of elapsed time over a 365-day denominator.
        assert!((year_fraction(from, to) - 366.0 / 365.0).abs() < 1e-12);
        assert!(year_fraction(to, from) < 0.0);
    }
}
