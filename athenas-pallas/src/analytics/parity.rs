//! Put-call parity checks (spot/BSM form and forward/Black-76 form).

use super::DomainError;

/// Result of one parity check: both sides, their deviation, and the verdict at `tol`.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct ParityReport {
    /// Whether `|lhs - rhs| <= tol`.
    pub holds: bool,
    /// `call_price - put_price`.
    pub lhs: f64,
    /// Model-implied forward difference (spot or forward form).
    pub rhs: f64,
    /// `lhs - rhs` (signed).
    pub deviation: f64,
}

/// Spot (BSM) form: `C - P = S e^(-qT) - K e^(-rT)`.
#[allow(clippy::too_many_arguments)]
pub fn check_put_call_parity_spot(
    call_price: f64,
    put_price: f64,
    spot: f64,
    strike: f64,
    rate: f64,
    div_yield: f64,
    t_years: f64,
    tol: f64,
) -> Result<ParityReport, DomainError> {
    validate(&[
        call_price, put_price, spot, strike, rate, div_yield, t_years, tol,
    ])?;
    check_domain(spot, strike, t_years)?;
    let rhs = spot * (-div_yield * t_years).exp() - strike * (-rate * t_years).exp();
    Ok(report(call_price - put_price, rhs, tol))
}

/// Forward (Black-76) form: `C - P = e^(-rT) (F - K)`.
#[allow(clippy::too_many_arguments)]
pub fn check_put_call_parity_forward(
    call_price: f64,
    put_price: f64,
    forward: f64,
    strike: f64,
    rate: f64,
    t_years: f64,
    tol: f64,
) -> Result<ParityReport, DomainError> {
    validate(&[call_price, put_price, forward, strike, rate, t_years, tol])?;
    check_domain(forward, strike, t_years)?;
    let rhs = (-rate * t_years).exp() * (forward - strike);
    Ok(report(call_price - put_price, rhs, tol))
}

fn validate(values: &[f64]) -> Result<(), DomainError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(DomainError::NonFinite);
    }
    Ok(())
}

fn check_domain(underlying: f64, strike: f64, t_years: f64) -> Result<(), DomainError> {
    if t_years <= 0.0 {
        return Err(DomainError::NonPositiveTime);
    }
    if underlying <= 0.0 {
        return Err(DomainError::NonPositiveUnderlying);
    }
    if strike <= 0.0 {
        return Err(DomainError::NonPositiveStrike);
    }
    Ok(())
}

fn report(lhs: f64, rhs: f64, tol: f64) -> ParityReport {
    let deviation = lhs - rhs;
    ParityReport {
        holds: deviation.abs() <= tol,
        lhs,
        rhs,
        deviation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::bsm::{bsm_price, BsmInputs};
    use crate::instrument::OptionKind;

    #[test]
    fn model_prices_satisfy_parity() {
        let inputs = BsmInputs {
            spot: 100.0,
            strike: 95.0,
            t_years: 0.75,
            rate: 0.04,
            div_yield: 0.02,
            vol: 0.3,
        };
        let call = bsm_price(OptionKind::Call, &inputs).unwrap();
        let put = bsm_price(OptionKind::Put, &inputs).unwrap();
        let report = check_put_call_parity_spot(
            call,
            put,
            inputs.spot,
            inputs.strike,
            inputs.rate,
            inputs.div_yield,
            inputs.t_years,
            1e-9,
        )
        .unwrap();
        assert!(report.holds, "deviation {}", report.deviation);
    }

    #[test]
    fn parity_violation_detected() {
        // Call quoted 0.50 rich against a parity-consistent put.
        let report =
            check_put_call_parity_spot(10.5, 5.0, 100.0, 95.0, 0.0, 0.0, 1.0, 1e-6).unwrap();
        assert!(!report.holds);
        assert!(
            (report.deviation - 0.5).abs() < 1e-12,
            "{}",
            report.deviation
        );
        assert!((report.lhs - 5.5).abs() < 1e-12);
        assert!((report.rhs - 5.0).abs() < 1e-12);

        // Forward form flags the same style of violation.
        let forward =
            check_put_call_parity_forward(3.0, 3.0, 105.0, 100.0, 0.0, 0.5, 1e-6).unwrap();
        assert!(!forward.holds);
        assert!((forward.deviation + 5.0).abs() < 1e-12);
    }

    #[test]
    fn domain_violations_fail_closed() {
        assert_eq!(
            check_put_call_parity_spot(1.0, 1.0, 100.0, 100.0, 0.0, 0.0, 0.0, 1e-6),
            Err(DomainError::NonPositiveTime)
        );
        assert_eq!(
            check_put_call_parity_forward(1.0, 1.0, f64::NAN, 100.0, 0.0, 1.0, 1e-6),
            Err(DomainError::NonFinite)
        );
    }
}
