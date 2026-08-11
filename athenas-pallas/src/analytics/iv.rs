//! Implied volatility: bracketed bisection to tolerance, then a Newton polish.

use super::black76::Black76Inputs;
use super::bsm::BsmInputs;
use super::{black76_price, bsm_price, DomainError};
use crate::instrument::OptionKind;

/// Lower volatility bracket for the solver.
pub const IV_MIN_VOL: f64 = 1e-4;
/// Upper volatility bracket for the solver.
pub const IV_MAX_VOL: f64 = 5.0;

/// Solver parameters (defaults: `tol = 1e-8`, `max_iter = 100`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IvParams {
    /// Volatility-interval tolerance the bisection narrows to.
    pub tol: f64,
    /// Maximum bisection iterations before failing closed.
    pub max_iter: u32,
}

impl Default for IvParams {
    fn default() -> Self {
        Self {
            tol: 1e-8,
            max_iter: 100,
        }
    }
}

/// Typed implied-volatility failure; never silently substituted with a default.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
pub enum IvError {
    /// The target price is not attainable within `[IV_MIN_VOL, IV_MAX_VOL]`.
    #[error("implied vol outside [{IV_MIN_VOL}, {IV_MAX_VOL}]")]
    OutOfBounds,
    /// The solver exhausted its iteration budget.
    #[error("implied vol failed to converge after {iters} iterations")]
    NoConvergence {
        /// Iterations consumed before giving up.
        iters: u32,
    },
    /// The quoted price violates static no-arbitrage bounds (below discounted intrinsic or
    /// above the discounted-underlying upper bound).
    #[error("price violates no-arbitrage bounds")]
    ArbitrageViolation,
    /// Pricing inputs violate the model domain.
    #[error("invalid pricing inputs: {0}")]
    Domain(#[from] DomainError),
}

/// Implied BSM volatility from a spot-model option price. `inputs.vol` is ignored (the
/// solver owns it).
pub fn implied_vol_bsm(
    kind: OptionKind,
    inputs: &BsmInputs,
    price: f64,
    params: &IvParams,
) -> Result<f64, IvError> {
    BsmInputs {
        vol: IV_MIN_VOL,
        ..*inputs
    }
    .validate()?;
    let df_r = (-inputs.rate * inputs.t_years).exp();
    let df_q = (-inputs.div_yield * inputs.t_years).exp();
    let (lower, upper) = match kind {
        OptionKind::Call => (
            (inputs.spot * df_q - inputs.strike * df_r).max(0.0),
            inputs.spot * df_q,
        ),
        OptionKind::Put => (
            (inputs.strike * df_r - inputs.spot * df_q).max(0.0),
            inputs.strike * df_r,
        ),
    };
    check_arbitrage(price, lower, upper)?;
    solve(
        |vol| bsm_price(kind, &BsmInputs { vol, ..*inputs }).unwrap_or(f64::NAN),
        price,
        params,
    )
}

/// Implied Black-76 volatility from a forward-model option price. `inputs.vol` is ignored
/// (the solver owns it).
pub fn implied_vol_black76(
    kind: OptionKind,
    inputs: &Black76Inputs,
    price: f64,
    params: &IvParams,
) -> Result<f64, IvError> {
    Black76Inputs {
        vol: IV_MIN_VOL,
        ..*inputs
    }
    .validate()?;
    let df = (-inputs.rate * inputs.t_years).exp();
    let (lower, upper) = match kind {
        OptionKind::Call => (
            (df * (inputs.forward - inputs.strike)).max(0.0),
            df * inputs.forward,
        ),
        OptionKind::Put => (
            (df * (inputs.strike - inputs.forward)).max(0.0),
            df * inputs.strike,
        ),
    };
    check_arbitrage(price, lower, upper)?;
    solve(
        |vol| black76_price(kind, &Black76Inputs { vol, ..*inputs }).unwrap_or(f64::NAN),
        price,
        params,
    )
}

/// Static no-arbitrage gate: prices below discounted intrinsic or above the discounted
/// underlying/strike upper bound can never be inverted and fail closed.
fn check_arbitrage(price: f64, lower: f64, upper: f64) -> Result<(), IvError> {
    if !price.is_finite() || price < lower || price > upper {
        return Err(IvError::ArbitrageViolation);
    }
    Ok(())
}

/// Bracketed bisection on `[IV_MIN_VOL, IV_MAX_VOL]` down to `params.tol`, then a short
/// Newton polish with a numerical derivative. Option prices are strictly increasing in vol,
/// so an unbracketed target means the implied vol lies outside the supported bounds.
fn solve(price_at: impl Fn(f64) -> f64, target: f64, params: &IvParams) -> Result<f64, IvError> {
    let (mut lo, mut hi) = (IV_MIN_VOL, IV_MAX_VOL);
    if price_at(lo) - target > 0.0 || price_at(hi) - target < 0.0 {
        return Err(IvError::OutOfBounds);
    }
    let mut iters = 0u32;
    let mut mid = 0.5 * (lo + hi);
    while hi - lo > params.tol {
        iters += 1;
        if iters > params.max_iter {
            return Err(IvError::NoConvergence { iters });
        }
        mid = 0.5 * (lo + hi);
        let diff = price_at(mid) - target;
        if diff == 0.0 {
            return Ok(mid);
        }
        if diff < 0.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(newton_polish(&price_at, target, mid, params.tol))
}

/// Up to three damped Newton steps with a central-difference vega; steps that leave the
/// bracket or fail to reduce the pricing error are rejected (keeps the bisection answer).
fn newton_polish(price_at: &impl Fn(f64) -> f64, target: f64, start: f64, tol: f64) -> f64 {
    let h = tol.max(1e-9);
    let mut vol = start;
    let mut error = (price_at(vol) - target).abs();
    for _ in 0..3 {
        let derivative = (price_at(vol + h) - price_at(vol - h)) / (2.0 * h);
        if !derivative.is_finite() || derivative.abs() < f64::EPSILON {
            break;
        }
        let candidate = vol - (price_at(vol) - target) / derivative;
        if !(IV_MIN_VOL..=IV_MAX_VOL).contains(&candidate) {
            break;
        }
        let candidate_error = (price_at(candidate) - target).abs();
        if candidate_error >= error {
            break;
        }
        vol = candidate;
        error = candidate_error;
    }
    vol
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bsm_inputs() -> BsmInputs {
        BsmInputs {
            spot: 100.0,
            strike: 105.0,
            t_years: 0.5,
            rate: 0.03,
            div_yield: 0.01,
            vol: f64::NAN, // ignored by the solver
        }
    }

    #[test]
    fn iv_roundtrip_price_vol_price() {
        for (kind, vol) in [
            (OptionKind::Call, 0.2),
            (OptionKind::Put, 0.2),
            (OptionKind::Call, 0.55),
            (OptionKind::Put, 1.5),
        ] {
            let inputs = BsmInputs {
                vol,
                ..bsm_inputs()
            };
            let price = bsm_price(kind, &inputs).unwrap();
            let solved = implied_vol_bsm(kind, &inputs, price, &IvParams::default()).unwrap();
            assert!(
                (solved - vol).abs() < 1e-6,
                "{kind:?} vol {vol} -> {solved}"
            );
        }
        // Black-76 roundtrip through the second entry point.
        let b76 = Black76Inputs {
            forward: 102.0,
            strike: 100.0,
            t_years: 0.25,
            rate: 0.05,
            vol: 0.3,
        };
        let price = black76_price(OptionKind::Call, &b76).unwrap();
        let solved =
            implied_vol_black76(OptionKind::Call, &b76, price, &IvParams::default()).unwrap();
        assert!((solved - 0.3).abs() < 1e-6, "{solved}");
    }

    #[test]
    fn iv_fails_closed_out_of_bounds() {
        // A price above the vol-5.0 value but still below the arbitrage cap.
        let inputs = bsm_inputs();
        let almost_cap = bsm_price(
            OptionKind::Call,
            &BsmInputs {
                vol: IV_MAX_VOL,
                ..inputs
            },
        )
        .unwrap()
            + 1e-6;
        assert_eq!(
            implied_vol_bsm(OptionKind::Call, &inputs, almost_cap, &IvParams::default()),
            Err(IvError::OutOfBounds)
        );
        // A price below the vol-1e-4 value: ATM (so the vol-floor price is well above
        // zero) quoted at a fraction of it.
        let at_money = BsmInputs {
            strike: 100.0,
            rate: 0.0,
            div_yield: 0.0,
            ..inputs
        };
        assert_eq!(
            implied_vol_bsm(OptionKind::Call, &at_money, 1e-6, &IvParams::default()),
            Err(IvError::OutOfBounds)
        );
    }

    #[test]
    fn iv_arbitrage_violation_detected() {
        let inputs = bsm_inputs();
        // Above the discounted-spot upper bound.
        assert_eq!(
            implied_vol_bsm(OptionKind::Call, &inputs, 1e9, &IvParams::default()),
            Err(IvError::ArbitrageViolation)
        );
        // Deep ITM put quoted below discounted intrinsic.
        let itm_put = BsmInputs {
            strike: 200.0,
            ..inputs
        };
        assert_eq!(
            implied_vol_bsm(OptionKind::Put, &itm_put, 50.0, &IvParams::default()),
            Err(IvError::ArbitrageViolation)
        );
        // Negative prices are arbitrage violations, not solver failures.
        assert_eq!(
            implied_vol_bsm(OptionKind::Call, &inputs, -1.0, &IvParams::default()),
            Err(IvError::ArbitrageViolation)
        );
    }

    #[test]
    fn iv_domain_errors_are_typed() {
        let expired = BsmInputs {
            t_years: 0.0,
            ..bsm_inputs()
        };
        assert_eq!(
            implied_vol_bsm(OptionKind::Call, &expired, 1.0, &IvParams::default()),
            Err(IvError::Domain(DomainError::NonPositiveTime))
        );
    }

    #[test]
    fn iv_no_convergence_reports_iterations() {
        let inputs = BsmInputs {
            vol: 0.2,
            ..bsm_inputs()
        };
        let price = bsm_price(OptionKind::Call, &inputs).unwrap();
        let starved = IvParams {
            tol: 1e-12,
            max_iter: 3,
        };
        assert_eq!(
            implied_vol_bsm(OptionKind::Call, &inputs, price, &starved),
            Err(IvError::NoConvergence { iters: 4 })
        );
    }
}
