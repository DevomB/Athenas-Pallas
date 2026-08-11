//! Standard-normal density and distribution functions (no external dependencies).

use std::f64::consts::PI;

/// Standard normal probability density function.
pub fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / (2.0 * PI).sqrt()
}

/// Standard normal cumulative distribution function.
///
/// Uses the Abramowitz & Stegun 7.1.26 rational approximation of `erf` (max absolute error
/// 1.5e-7 in `erf`, hence at most ~7.5e-8 in the CDF), with the symmetry
/// `N(-x) = 1 - N(x)` for negative arguments.
pub fn norm_cdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

/// Abramowitz & Stegun 7.1.26: `erf(x) ~= 1 - (a1 t + ... + a5 t^5) e^(-x^2)`,
/// `t = 1 / (1 + p x)` for `x >= 0`, extended by odd symmetry. Max abs error 1.5e-7.
fn erf(x: f64) -> f64 {
    const P: f64 = 0.327_591_1;
    const A1: f64 = 0.254_829_592;
    const A2: f64 = -0.284_496_736;
    const A3: f64 = 1.421_413_741;
    const A4: f64 = -1.453_152_027;
    const A5: f64 = 1.061_405_429;
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + P * x);
    let poly = ((((A5 * t + A4) * t + A3) * t + A2) * t + A1) * t;
    sign * (1.0 - poly * (-x * x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_known_values() {
        assert!((norm_pdf(0.0) - 0.398_942_280_401_432_7).abs() < 1e-12);
        assert!((norm_pdf(1.0) - 0.241_970_724_519_143_37).abs() < 1e-12);
        assert!((norm_pdf(-1.0) - norm_pdf(1.0)).abs() < 1e-15);
    }

    /// CDF against tabulated values within the documented approximation error (1e-7).
    #[test]
    fn cdf_known_values() {
        let cases = [
            (0.0, 0.5),
            (1.0, 0.841_344_746_1),
            (-1.0, 0.158_655_253_9),
            (2.0, 0.977_249_868_1),
            (-2.0, 0.022_750_131_9),
            (1.96, 0.975_002_104_9),
            (0.5, 0.691_462_461_3),
        ];
        for (x, expected) in cases {
            let got = norm_cdf(x);
            assert!(
                (got - expected).abs() < 1e-7,
                "norm_cdf({x}) = {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn cdf_tails_and_symmetry() {
        assert!(norm_cdf(8.0) > 1.0 - 1e-9);
        assert!(norm_cdf(-8.0) < 1e-9);
        for x in [0.1, 0.7, 1.3, 2.9] {
            assert!((norm_cdf(x) + norm_cdf(-x) - 1.0).abs() < 1e-12);
        }
    }
}
