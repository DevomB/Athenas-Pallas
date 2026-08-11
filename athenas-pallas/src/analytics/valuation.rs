//! Model dispatch: one option, one named model, one value-plus-greeks result.

use super::american::{crr_greeks, crr_model_name, CrrInputs};
use super::black76::{black76_greeks, Black76Inputs};
use super::bsm::{bsm_greeks, BsmInputs};
use super::{DomainError, OptionValue};
use crate::instrument::{OptionExerciseStyle, OptionKind};

/// Named model string for European spot-underlying options.
pub const MODEL_BSM: &str = "black_scholes_merton";
/// Named model string for European forward-underlying (futures) options.
pub const MODEL_BLACK76: &str = "black_76";

/// Everything needed to value one option row (pure data; no engine state).
#[derive(Clone, Copy, Debug)]
pub struct ValuationRequest {
    /// Call or put.
    pub kind: OptionKind,
    /// European or American.
    pub exercise_style: OptionExerciseStyle,
    /// Whether the underlying is margin-regime (future/perpetual): its mark is treated as a
    /// FORWARD (Black-76 for European; zero-carry CRR for American).
    pub underlying_is_forward: bool,
    /// Current underlying mark (spot, or forward when `underlying_is_forward`).
    pub underlying_mark: f64,
    /// Option strike.
    pub strike: f64,
    /// Time to expiry in ACT/365-fixed years.
    pub t_years: f64,
    /// Sourced annualized risk-free rate.
    pub rate: f64,
    /// Sourced annualized dividend yield (ignored for forward underlyings).
    pub div_yield: f64,
    /// Sourced annualized volatility.
    pub vol: f64,
    /// CRR steps for American contracts.
    pub crr_steps: u32,
}

/// One valued option: the NAMED model that produced it plus price and greeks.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionValuation {
    /// `black_scholes_merton`, `black_76`, or `crr_binomial_{steps}`.
    pub model: String,
    /// Price and greeks under that model.
    pub value: OptionValue,
}

/// Value one option with the model its style/underlying pair selects:
///
/// - European + spot underlying: Black-Scholes-Merton.
/// - European + forward underlying (future/perp): Black-76 on the mark as forward.
/// - American: CRR binomial; forward underlyings use zero carry (`div_yield = rate`), so
///   the tree drifts like a forward.
pub fn value_option(request: &ValuationRequest) -> Result<OptionValuation, DomainError> {
    match (request.exercise_style, request.underlying_is_forward) {
        (OptionExerciseStyle::European, false) => Ok(OptionValuation {
            model: MODEL_BSM.to_owned(),
            value: bsm_greeks(
                request.kind,
                &BsmInputs {
                    spot: request.underlying_mark,
                    strike: request.strike,
                    t_years: request.t_years,
                    rate: request.rate,
                    div_yield: request.div_yield,
                    vol: request.vol,
                },
            )?,
        }),
        (OptionExerciseStyle::European, true) => Ok(OptionValuation {
            model: MODEL_BLACK76.to_owned(),
            value: black76_greeks(
                request.kind,
                &Black76Inputs {
                    forward: request.underlying_mark,
                    strike: request.strike,
                    t_years: request.t_years,
                    rate: request.rate,
                    vol: request.vol,
                },
            )?,
        }),
        (OptionExerciseStyle::American, forward) => {
            let div_yield = if forward {
                request.rate
            } else {
                request.div_yield
            };
            Ok(OptionValuation {
                model: crr_model_name(request.crr_steps),
                value: crr_greeks(
                    request.kind,
                    &CrrInputs {
                        spot: request.underlying_mark,
                        strike: request.strike,
                        t_years: request.t_years,
                        rate: request.rate,
                        div_yield,
                        vol: request.vol,
                        steps: request.crr_steps,
                    },
                )?,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ValuationRequest {
        ValuationRequest {
            kind: OptionKind::Call,
            exercise_style: OptionExerciseStyle::European,
            underlying_is_forward: false,
            underlying_mark: 100.0,
            strike: 100.0,
            t_years: 0.25,
            rate: 0.05,
            div_yield: 0.0,
            vol: 0.2,
            crr_steps: 200,
        }
    }

    #[test]
    fn dispatch_selects_named_models() {
        let bsm = value_option(&request()).unwrap();
        assert_eq!(bsm.model, MODEL_BSM);
        assert!((bsm.value.price - 4.615).abs() < 1e-3);

        let b76 = value_option(&ValuationRequest {
            underlying_is_forward: true,
            ..request()
        })
        .unwrap();
        assert_eq!(b76.model, MODEL_BLACK76);

        let crr = value_option(&ValuationRequest {
            exercise_style: OptionExerciseStyle::American,
            ..request()
        })
        .unwrap();
        assert_eq!(crr.model, "crr_binomial_200");
        // Non-dividend American call ~= European call.
        assert!((crr.value.price - bsm.value.price).abs() < 1e-2);
    }

    #[test]
    fn domain_errors_propagate() {
        let expired = ValuationRequest {
            t_years: 0.0,
            ..request()
        };
        assert_eq!(
            value_option(&expired).unwrap_err(),
            DomainError::NonPositiveTime
        );
    }
}
