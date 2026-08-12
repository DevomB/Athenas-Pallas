//! Cox-Ross-Rubinstein binomial pricing for American options.

use super::{DomainError, OptionValue};
use crate::instrument::OptionKind;

/// Maximum supported CRR step count.
pub const CRR_MAX_STEPS: u32 = 2000;

/// Coherent CRR input set (all `f64` except the step count; time in ACT/365-fixed years).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrrInputs {
    /// Current underlying spot price.
    pub spot: f64,
    /// Option strike.
    pub strike: f64,
    /// Time to expiry in years (must be positive).
    pub t_years: f64,
    /// Continuously-compounded annualized risk-free rate.
    pub rate: f64,
    /// Continuously-compounded annualized dividend yield.
    pub div_yield: f64,
    /// Annualized volatility (must be positive).
    pub vol: f64,
    /// Tree steps, validated `1..=2000` (config default 200).
    pub steps: u32,
}

impl CrrInputs {
    /// Fail closed on any domain violation before building the tree.
    pub fn validate(&self) -> Result<(), DomainError> {
        let all = [
            self.spot,
            self.strike,
            self.t_years,
            self.rate,
            self.div_yield,
            self.vol,
        ];
        if all.iter().any(|value| !value.is_finite()) {
            return Err(DomainError::NonFinite);
        }
        if self.t_years <= 0.0 {
            return Err(DomainError::NonPositiveTime);
        }
        if self.vol <= 0.0 {
            return Err(DomainError::NonPositiveVol);
        }
        if self.spot <= 0.0 {
            return Err(DomainError::NonPositiveUnderlying);
        }
        if self.strike <= 0.0 {
            return Err(DomainError::NonPositiveStrike);
        }
        if self.steps == 0 || self.steps > CRR_MAX_STEPS {
            return Err(DomainError::StepsOutOfRange(self.steps));
        }
        Ok(())
    }
}

/// Named model string recorded wherever a CRR value reaches a report: `crr_binomial_{steps}`.
pub fn crr_model_name(steps: u32) -> String {
    format!("crr_binomial_{steps}")
}

/// Intrinsic exercise value at a tree node.
fn exercise_value(kind: OptionKind, spot: f64, strike: f64) -> f64 {
    match kind {
        OptionKind::Call => (spot - strike).max(0.0),
        OptionKind::Put => (strike - spot).max(0.0),
    }
}

/// Reusable CRR valuation buffers: the rollback value lattice and the `up^k` power table.
/// One scratch serves every valuation in a bump-and-revalue pass (capacity is retained
/// across valuations; contents are rebuilt from scratch each time).
#[derive(Debug, Default)]
struct CrrScratch {
    /// Rollback lattice, `steps + 1` slots.
    values: Vec<f64>,
    /// `up.powi(k)` for `k in -steps..=steps`, indexed `k + steps`.
    powers: Vec<f64>,
}

/// American option price on a Cox-Ross-Rubinstein binomial tree (deterministic).
///
/// `u = exp(vol sqrt(dt))`, `d = 1/u`, risk-neutral probability
/// `p = (exp((r - q) dt) - d) / (u - d)`; early exercise checked at every node.
pub fn crr_price(kind: OptionKind, inputs: &CrrInputs) -> Result<f64, DomainError> {
    crr_price_with_scratch(kind, inputs, &mut CrrScratch::default())
}

/// [`crr_price`] over caller-owned buffers so repeated valuations (the greeks bump set)
/// reuse allocations. Every node spot is `S * up^(2j - step)` looked up from a table
/// filled with `up.powi(k)` itself — one `powi` per distinct exponent (`2*steps + 1`
/// calls instead of one per node) and BIT-IDENTICAL to calling `powi` at each node.
fn crr_price_with_scratch(
    kind: OptionKind,
    inputs: &CrrInputs,
    scratch: &mut CrrScratch,
) -> Result<f64, DomainError> {
    inputs.validate()?;
    let steps = inputs.steps as usize;
    let dt = inputs.t_years / steps as f64;
    let up = (inputs.vol * dt.sqrt()).exp();
    let down = 1.0 / up;
    let p_up = (((inputs.rate - inputs.div_yield) * dt).exp() - down) / (up - down);
    if !(0.0..=1.0).contains(&p_up) || !p_up.is_finite() {
        return Err(DomainError::UnstableTree);
    }
    let discount = (-inputs.rate * dt).exp();
    let CrrScratch { values, powers } = scratch;
    powers.clear();
    powers.extend((-(steps as i32)..=steps as i32).map(|k| up.powi(k)));
    // Terminal payoffs at node j: S * u^(2j - steps), table index (2j - steps) + steps.
    values.clear();
    values.extend((0..=steps).map(|j| {
        let spot = inputs.spot * powers[2 * j];
        exercise_value(kind, spot, inputs.strike)
    }));
    for step in (0..steps).rev() {
        // Node exponent at this step is 2j - step; table index 2j + (steps - step).
        let offset = steps - step;
        for j in 0..=step {
            let continuation = discount * (p_up * values[j + 1] + (1.0 - p_up) * values[j]);
            let spot = inputs.spot * powers[2 * j + offset];
            values[j] = continuation.max(exercise_value(kind, spot, inputs.strike));
        }
    }
    Ok(values[0])
}

/// CRR price plus greeks via central finite differences (bump-and-revalue on the same tree
/// parameters; deterministic). Conventions match [`super::bsm::bsm_greeks`].
pub fn crr_greeks(kind: OptionKind, inputs: &CrrInputs) -> Result<OptionValue, DomainError> {
    // One scratch across the base valuation and all eight bumps: the lattice and power
    // table are allocated once instead of nine times per greeks call.
    let mut scratch = CrrScratch::default();
    let price = crr_price_with_scratch(kind, inputs, &mut scratch)?;
    let mut reprice = |inputs: CrrInputs| crr_price_with_scratch(kind, &inputs, &mut scratch);
    let h_spot = inputs.spot * 1e-3;
    let spot_up = reprice(CrrInputs {
        spot: inputs.spot + h_spot,
        ..*inputs
    })?;
    let spot_down = reprice(CrrInputs {
        spot: inputs.spot - h_spot,
        ..*inputs
    })?;
    let h_vol = (inputs.vol * 0.5).min(1e-4);
    let vega = (reprice(CrrInputs {
        vol: inputs.vol + h_vol,
        ..*inputs
    })? - reprice(CrrInputs {
        vol: inputs.vol - h_vol,
        ..*inputs
    })?) / (2.0 * h_vol);
    let h_t = (inputs.t_years * 0.5).min(1.0 / 365.0);
    let theta = -(reprice(CrrInputs {
        t_years: inputs.t_years + h_t,
        ..*inputs
    })? - reprice(CrrInputs {
        t_years: inputs.t_years - h_t,
        ..*inputs
    })?) / (2.0 * h_t);
    let h_rate = 1e-4;
    let rho = (reprice(CrrInputs {
        rate: inputs.rate + h_rate,
        ..*inputs
    })? - reprice(CrrInputs {
        rate: inputs.rate - h_rate,
        ..*inputs
    })?) / (2.0 * h_rate);
    Ok(OptionValue {
        price,
        delta: (spot_up - spot_down) / (2.0 * h_spot),
        gamma: (spot_up - 2.0 * price + spot_down) / (h_spot * h_spot),
        vega,
        theta,
        rho,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::bsm::{bsm_price, BsmInputs};

    fn inputs(steps: u32) -> CrrInputs {
        CrrInputs {
            spot: 100.0,
            strike: 100.0,
            t_years: 0.25,
            rate: 0.05,
            div_yield: 0.0,
            vol: 0.2,
            steps,
        }
    }

    /// On a non-dividend call (never optimal to exercise early) CRR must converge to the
    /// European BSM price: within 1e-2 at 200 steps, 1e-3 at 2000, and loosely monotone.
    #[test]
    fn crr_converges_to_bsm_european() {
        let reference = bsm_price(
            OptionKind::Call,
            &BsmInputs {
                spot: 100.0,
                strike: 100.0,
                t_years: 0.25,
                rate: 0.05,
                div_yield: 0.0,
                vol: 0.2,
            },
        )
        .unwrap();
        let error_at =
            |steps| (crr_price(OptionKind::Call, &inputs(steps)).unwrap() - reference).abs();
        let coarse = error_at(50);
        let mid = error_at(200);
        let fine = error_at(2000);
        assert!(mid < 1e-2, "200-step error {mid}");
        assert!(fine < 1e-3, "2000-step error {fine}");
        // Loose monotone convergence: finer trees do not get meaningfully worse.
        assert!(mid <= coarse * 1.5, "coarse {coarse} -> mid {mid}");
        assert!(fine <= mid, "mid {mid} -> fine {fine}");
    }

    /// American put on a non-dividend underlying carries an early-exercise premium over the
    /// European value and never falls below intrinsic.
    #[test]
    fn american_put_premium_over_european() {
        let crr_inputs = CrrInputs {
            spot: 90.0,
            strike: 100.0,
            ..inputs(500)
        };
        let american = crr_price(OptionKind::Put, &crr_inputs).unwrap();
        let european = bsm_price(
            OptionKind::Put,
            &BsmInputs {
                spot: 90.0,
                strike: 100.0,
                t_years: 0.25,
                rate: 0.05,
                div_yield: 0.0,
                vol: 0.2,
            },
        )
        .unwrap();
        assert!(american > european, "{american} <= {european}");
        assert!(american >= 10.0, "below intrinsic: {american}");
    }

    #[test]
    fn crr_greeks_are_close_to_bsm_for_european_like_call() {
        let greeks = crr_greeks(OptionKind::Call, &inputs(500)).unwrap();
        let reference = crate::analytics::bsm::bsm_greeks(
            OptionKind::Call,
            &BsmInputs {
                spot: 100.0,
                strike: 100.0,
                t_years: 0.25,
                rate: 0.05,
                div_yield: 0.0,
                vol: 0.2,
            },
        )
        .unwrap();
        assert!((greeks.delta - reference.delta).abs() < 5e-3);
        assert!((greeks.vega - reference.vega).abs() < 0.1);
        assert!((greeks.rho - reference.rho).abs() < 0.05);
    }

    #[test]
    fn steps_validated_and_model_name_stable() {
        assert_eq!(
            crr_price(OptionKind::Call, &inputs(0)).unwrap_err(),
            DomainError::StepsOutOfRange(0)
        );
        assert_eq!(
            crr_price(OptionKind::Call, &inputs(2001)).unwrap_err(),
            DomainError::StepsOutOfRange(2001)
        );
        assert_eq!(crr_model_name(200), "crr_binomial_200");
    }

    #[test]
    fn deterministic_across_calls() {
        let a = crr_price(OptionKind::Put, &inputs(200)).unwrap();
        let b = crr_price(OptionKind::Put, &inputs(200)).unwrap();
        assert_eq!(a.to_bits(), b.to_bits());
    }

    /// Reference copy of the pre-power-table `crr_price` (direct `up.powi` at every node,
    /// fresh `Vec` per valuation) kept as the bit-identity oracle for the table-based path.
    fn reference_crr_price(kind: OptionKind, inputs: &CrrInputs) -> Result<f64, DomainError> {
        inputs.validate()?;
        let steps = inputs.steps as usize;
        let dt = inputs.t_years / steps as f64;
        let up = (inputs.vol * dt.sqrt()).exp();
        let down = 1.0 / up;
        let p_up = (((inputs.rate - inputs.div_yield) * dt).exp() - down) / (up - down);
        if !(0.0..=1.0).contains(&p_up) || !p_up.is_finite() {
            return Err(DomainError::UnstableTree);
        }
        let discount = (-inputs.rate * dt).exp();
        let mut values: Vec<f64> = (0..=steps)
            .map(|j| {
                let spot = inputs.spot * up.powi(2 * j as i32 - steps as i32);
                exercise_value(kind, spot, inputs.strike)
            })
            .collect();
        for step in (0..steps).rev() {
            for j in 0..=step {
                let continuation = discount * (p_up * values[j + 1] + (1.0 - p_up) * values[j]);
                let spot = inputs.spot * up.powi(2 * j as i32 - step as i32);
                values[j] = continuation.max(exercise_value(kind, spot, inputs.strike));
            }
        }
        Ok(values[0])
    }

    /// The power-table lattice must reproduce the direct-`powi` formulation EXACTLY
    /// (`f64::to_bits` equality) across step counts, moneyness, vols, tenors, and rates —
    /// the table is filled with `up.powi(k)` itself, so every node spot is the same value.
    #[test]
    fn power_table_price_bit_identical_to_direct_powi() {
        for steps in [1u32, 2, 3, 7, 50, 200] {
            for kind in [OptionKind::Call, OptionKind::Put] {
                for spot in [80.0, 100.0, 123.45] {
                    for vol in [0.05, 0.2, 0.8] {
                        for t_years in [0.05, 0.25, 2.0] {
                            for (rate, div_yield) in [(0.0, 0.0), (0.05, 0.0), (0.03, 0.06)] {
                                let case = CrrInputs {
                                    spot,
                                    strike: 100.0,
                                    t_years,
                                    rate,
                                    div_yield,
                                    vol,
                                    steps,
                                };
                                let table = crr_price(kind, &case);
                                let direct = reference_crr_price(kind, &case);
                                match (table, direct) {
                                    (Ok(a), Ok(b)) => assert_eq!(
                                        a.to_bits(),
                                        b.to_bits(),
                                        "{kind:?} {case:?}: {a} != {b}"
                                    ),
                                    (a, b) => assert_eq!(a, b, "{kind:?} {case:?}"),
                                }
                            }
                        }
                    }
                }
            }
        }
        // One spot check at the maximum step count (kept out of the grid for test runtime).
        let case = inputs(CRR_MAX_STEPS);
        assert_eq!(
            crr_price(OptionKind::Put, &case).unwrap().to_bits(),
            reference_crr_price(OptionKind::Put, &case)
                .unwrap()
                .to_bits()
        );
    }
}
