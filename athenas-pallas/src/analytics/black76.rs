//! Black-76 price and greeks on forwards (futures options).
//!
//! Callers must pass a forward price — this module never derives one from spot/carry.

use super::math::{norm_cdf, norm_pdf};
use super::{DomainError, OptionValue};
use crate::instrument::OptionKind;

/// Coherent Black-76 input set (all `f64`, time in ACT/365-fixed years).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Black76Inputs {
    /// Forward price of the underlying for the option expiry.
    pub forward: f64,
    /// Option strike.
    pub strike: f64,
    /// Time to expiry in years (must be positive).
    pub t_years: f64,
    /// Continuously-compounded annualized discount rate.
    pub rate: f64,
    /// Annualized volatility of the forward (must be positive).
    pub vol: f64,
}

impl Black76Inputs {
    /// Fail closed on any domain violation before pricing.
    pub fn validate(&self) -> Result<(), DomainError> {
        let all = [self.forward, self.strike, self.t_years, self.rate, self.vol];
        if all.iter().any(|value| !value.is_finite()) {
            return Err(DomainError::NonFinite);
        }
        if self.t_years <= 0.0 {
            return Err(DomainError::NonPositiveTime);
        }
        if self.vol <= 0.0 {
            return Err(DomainError::NonPositiveVol);
        }
        if self.forward <= 0.0 {
            return Err(DomainError::NonPositiveUnderlying);
        }
        if self.strike <= 0.0 {
            return Err(DomainError::NonPositiveStrike);
        }
        Ok(())
    }

    /// `(d1, d2)` of the Black-76 formula.
    fn d1_d2(&self) -> (f64, f64) {
        let vol_sqrt_t = self.vol * self.t_years.sqrt();
        let d1 = ((self.forward / self.strike).ln() + 0.5 * self.vol * self.vol * self.t_years)
            / vol_sqrt_t;
        (d1, d1 - vol_sqrt_t)
    }
}

/// Black-76 price for a call or put on a forward.
pub fn black76_price(kind: OptionKind, inputs: &Black76Inputs) -> Result<f64, DomainError> {
    inputs.validate()?;
    let (d1, d2) = inputs.d1_d2();
    let df = (-inputs.rate * inputs.t_years).exp();
    let price = match kind {
        OptionKind::Call => df * (inputs.forward * norm_cdf(d1) - inputs.strike * norm_cdf(d2)),
        OptionKind::Put => df * (inputs.strike * norm_cdf(-d2) - inputs.forward * norm_cdf(-d1)),
    };
    Ok(price)
}

/// Black-76 price plus analytic greeks (delta/gamma with respect to the FORWARD).
///
/// Conventions match [`super::bsm::bsm_greeks`]: theta per YEAR, rho per unit rate (with the
/// forward held fixed, `rho = -t_years * price` for both calls and puts).
pub fn black76_greeks(
    kind: OptionKind,
    inputs: &Black76Inputs,
) -> Result<OptionValue, DomainError> {
    let price = black76_price(kind, inputs)?;
    let (d1, _) = inputs.d1_d2();
    let sqrt_t = inputs.t_years.sqrt();
    let df = (-inputs.rate * inputs.t_years).exp();
    let pdf_d1 = norm_pdf(d1);
    let delta = match kind {
        OptionKind::Call => df * norm_cdf(d1),
        OptionKind::Put => df * (norm_cdf(d1) - 1.0),
    };
    let gamma = df * pdf_d1 / (inputs.forward * inputs.vol * sqrt_t);
    let vega = df * inputs.forward * pdf_d1 * sqrt_t;
    let theta = inputs.rate * price - df * inputs.forward * pdf_d1 * inputs.vol / (2.0 * sqrt_t);
    let rho = -inputs.t_years * price;
    Ok(OptionValue {
        price,
        delta,
        gamma,
        vega,
        theta,
        rho,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Black76Inputs {
        Black76Inputs {
            forward: 105.0,
            strike: 100.0,
            t_years: 0.5,
            rate: 0.04,
            vol: 0.25,
        }
    }

    /// Forward-form put-call parity: `C - P = e^(-rT) (F - K)` holds exactly.
    #[test]
    fn black76_forward_parity() {
        let inputs = sample();
        let call = black76_price(OptionKind::Call, &inputs).unwrap();
        let put = black76_price(OptionKind::Put, &inputs).unwrap();
        let rhs = (-inputs.rate * inputs.t_years).exp() * (inputs.forward - inputs.strike);
        assert!((call - put - rhs).abs() < 1e-12, "{call} - {put} != {rhs}");
    }

    /// With `q = r`, BSM on spot equals Black-76 on `F = S` (zero-carry equivalence).
    #[test]
    fn black76_matches_bsm_with_rate_carry() {
        let inputs = sample();
        let bsm = super::super::bsm::bsm_price(
            OptionKind::Call,
            &super::super::bsm::BsmInputs {
                spot: inputs.forward,
                strike: inputs.strike,
                t_years: inputs.t_years,
                rate: inputs.rate,
                div_yield: inputs.rate,
                vol: inputs.vol,
            },
        )
        .unwrap();
        let b76 = black76_price(OptionKind::Call, &inputs).unwrap();
        assert!((bsm - b76).abs() < 1e-12);
    }

    /// Delta/rho meet 1e-5 against finite differences; theta is asserted at the A&S CDF
    /// approximation floor (see the tolerance note on the BSM greeks test).
    #[test]
    fn black76_greeks_match_finite_differences() {
        for kind in [OptionKind::Call, OptionKind::Put] {
            let inputs = sample();
            let greeks = black76_greeks(kind, &inputs).unwrap();
            let price = |inputs: Black76Inputs| black76_price(kind, &inputs).unwrap();
            let h = 1e-4;
            let delta_fd = (price(Black76Inputs {
                forward: inputs.forward + h,
                ..inputs
            }) - price(Black76Inputs {
                forward: inputs.forward - h,
                ..inputs
            })) / (2.0 * h);
            assert!((greeks.delta - delta_fd).abs() < 1e-5);
            let theta_fd = -(price(Black76Inputs {
                t_years: inputs.t_years + h,
                ..inputs
            }) - price(Black76Inputs {
                t_years: inputs.t_years - h,
                ..inputs
            })) / (2.0 * h);
            assert!((greeks.theta - theta_fd).abs() < 1e-4);
            let rho_fd = (price(Black76Inputs {
                rate: inputs.rate + h,
                ..inputs
            }) - price(Black76Inputs {
                rate: inputs.rate - h,
                ..inputs
            })) / (2.0 * h);
            assert!((greeks.rho - rho_fd).abs() < 1e-5);
        }
    }

    #[test]
    fn domain_violations_fail_closed() {
        let inputs = Black76Inputs {
            forward: -1.0,
            ..sample()
        };
        assert_eq!(
            black76_price(OptionKind::Put, &inputs).unwrap_err(),
            DomainError::NonPositiveUnderlying
        );
    }
}
