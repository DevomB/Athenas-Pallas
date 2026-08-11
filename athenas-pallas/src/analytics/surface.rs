//! Volatility surface built from observed option quotes.
//!
//! v1 boundary: surfaces are exercised through this API and its tests only — replay carries
//! no options quote feed yet, so nothing builds a surface during a backtest (see the module
//! root docs). Replay-integrated greeks use the sourced `[analytics] vol` input instead.

use std::collections::BTreeMap;

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use time::OffsetDateTime;

use super::bsm::BsmInputs;
use super::iv::{implied_vol_bsm, IvError, IvParams};
use super::year_fraction;
use crate::instrument::{InstrumentId, OptionKind};

/// The one NAMED interpolation policy this surface supports: linear in strike within an
/// expiry, nearest expiry in time, and NO extrapolation. This string accompanies every
/// surface-derived number that reaches a report.
pub const SURFACE_INTERPOLATION_POLICY: &str = "linear_strike_nearest_expiry";

/// One observed option quote used to build a surface point.
#[derive(Clone, Copy, Debug)]
pub struct SurfaceQuote {
    /// Exact expiration instant of the quoted contract.
    pub expiry_ts: OffsetDateTime,
    /// Contract strike.
    pub strike: Decimal,
    /// Call or put.
    pub kind: OptionKind,
    /// Observed option price (per unit of underlying).
    pub price: f64,
}

/// A surface-derived volatility plus the policy string that must accompany it in reports.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SurfaceVol {
    /// Interpolated implied volatility.
    pub vol: f64,
    /// Always [`SURFACE_INTERPOLATION_POLICY`].
    pub policy: &'static str,
}

/// Typed surface failure; out-of-range lookups fail closed instead of extrapolating.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum SurfaceError {
    /// The surface holds no point for the requested option kind.
    #[error("surface has no points for this option kind")]
    Empty,
    /// The requested strike lies outside the observed strike range of the chosen expiry.
    #[error(
        "strike {strike} outside observed range [{min}, {max}] for expiry {expiry}; \
         policy {SURFACE_INTERPOLATION_POLICY} never extrapolates"
    )]
    Extrapolation {
        /// Requested strike.
        strike: Decimal,
        /// Smallest observed strike at the chosen expiry.
        min: Decimal,
        /// Largest observed strike at the chosen expiry.
        max: Decimal,
        /// The nearest expiry the lookup resolved to.
        expiry: OffsetDateTime,
    },
    /// A quote failed implied-volatility inversion while building the surface.
    #[error("quote (expiry {expiry}, strike {strike}) failed iv inversion: {source}")]
    Quote {
        /// Expiry of the failing quote.
        expiry: OffsetDateTime,
        /// Strike of the failing quote.
        strike: Decimal,
        /// Underlying solver failure.
        source: IvError,
    },
    /// A quote expires at or before the observation instant.
    #[error("quote (expiry {expiry}, strike {strike}) is expired at the observation ts")]
    ExpiredQuote {
        /// Expiry of the failing quote.
        expiry: OffsetDateTime,
        /// Strike of the failing quote.
        strike: Decimal,
    },
}

/// Pricing context shared by every quote when building a surface from BSM inversions.
#[derive(Clone, Copy, Debug)]
pub struct SurfaceContext {
    /// Underlying spot at the observation instant.
    pub spot: f64,
    /// Continuously-compounded annualized rate.
    pub rate: f64,
    /// Continuously-compounded annualized dividend yield.
    pub div_yield: f64,
    /// Implied-volatility solver parameters.
    pub iv: IvParams,
}

/// Implied-volatility surface for one underlying at one observation instant.
///
/// Points are keyed `(expiry_ts, kind, strike)` — [`Decimal`] is `Ord`, so strikes order
/// exactly with no float keys.
#[derive(Clone, Debug)]
pub struct VolSurface {
    /// Underlying the quotes were observed against.
    pub underlying: InstrumentId,
    /// Observation instant every quote shares.
    pub observed_ts: OffsetDateTime,
    points: BTreeMap<(OffsetDateTime, OptionKind, Decimal), f64>,
}

impl VolSurface {
    /// Empty surface for `underlying` observed at `observed_ts`.
    pub fn new(underlying: InstrumentId, observed_ts: OffsetDateTime) -> Self {
        Self {
            underlying,
            observed_ts,
            points: BTreeMap::new(),
        }
    }

    /// Build a surface by inverting each quote through BSM ([`implied_vol_bsm`]); any
    /// failing quote fails the whole build (no silently thinner surface).
    pub fn from_quotes(
        underlying: InstrumentId,
        observed_ts: OffsetDateTime,
        quotes: &[SurfaceQuote],
        ctx: &SurfaceContext,
    ) -> Result<Self, SurfaceError> {
        let mut surface = Self::new(underlying, observed_ts);
        for quote in quotes {
            let t_years = year_fraction(observed_ts, quote.expiry_ts);
            if t_years <= 0.0 {
                return Err(SurfaceError::ExpiredQuote {
                    expiry: quote.expiry_ts,
                    strike: quote.strike,
                });
            }
            let strike = quote.strike.to_f64().unwrap_or(f64::NAN);
            let inputs = BsmInputs {
                spot: ctx.spot,
                strike,
                t_years,
                rate: ctx.rate,
                div_yield: ctx.div_yield,
                vol: f64::NAN, // solver-owned
            };
            let vol =
                implied_vol_bsm(quote.kind, &inputs, quote.price, &ctx.iv).map_err(|source| {
                    SurfaceError::Quote {
                        expiry: quote.expiry_ts,
                        strike: quote.strike,
                        source,
                    }
                })?;
            surface.insert(quote.expiry_ts, quote.kind, quote.strike, vol);
        }
        Ok(surface)
    }

    /// Insert (or overwrite) one implied-volatility point.
    pub fn insert(
        &mut self,
        expiry_ts: OffsetDateTime,
        kind: OptionKind,
        strike: Decimal,
        vol: f64,
    ) {
        self.points.insert((expiry_ts, kind, strike), vol);
    }

    /// Number of stored points.
    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// Whether the surface holds no points.
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Look up a volatility under the `linear_strike_nearest_expiry` policy: choose the
    /// stored expiry nearest in time (earlier expiry wins ties), then interpolate linearly
    /// in strike within it. Out-of-range strikes are [`SurfaceError::Extrapolation`].
    pub fn vol(
        &self,
        expiry_ts: OffsetDateTime,
        strike: Decimal,
        kind: OptionKind,
    ) -> Result<SurfaceVol, SurfaceError> {
        let expiry = self.nearest_expiry(expiry_ts, kind)?;
        let smile: Vec<(Decimal, f64)> = self
            .points
            .range((expiry, kind, Decimal::MIN)..=(expiry, kind, Decimal::MAX))
            .map(|((_, _, strike), vol)| (*strike, *vol))
            .collect();
        let (min, max) = (smile[0].0, smile[smile.len() - 1].0);
        if strike < min || strike > max {
            return Err(SurfaceError::Extrapolation {
                strike,
                min,
                max,
                expiry,
            });
        }
        Ok(SurfaceVol {
            vol: interpolate_strike(&smile, strike),
            policy: SURFACE_INTERPOLATION_POLICY,
        })
    }

    /// Stored expiry nearest in time to `expiry_ts` among points of `kind` (earlier wins ties).
    fn nearest_expiry(
        &self,
        expiry_ts: OffsetDateTime,
        kind: OptionKind,
    ) -> Result<OffsetDateTime, SurfaceError> {
        self.points
            .keys()
            .filter(|(_, point_kind, _)| *point_kind == kind)
            .map(|(expiry, _, _)| *expiry)
            .min_by_key(|expiry| ((*expiry - expiry_ts).abs(), *expiry))
            .ok_or(SurfaceError::Empty)
    }
}

/// Linear interpolation across a non-empty, strike-sorted smile (exact hits short-circuit).
fn interpolate_strike(smile: &[(Decimal, f64)], strike: Decimal) -> f64 {
    let position = smile.partition_point(|(point, _)| *point < strike);
    if smile[position].0 == strike {
        return smile[position].1;
    }
    let (left_strike, left_vol) = smile[position - 1];
    let (right_strike, right_vol) = smile[position];
    let left = left_strike.to_f64().unwrap_or(f64::NAN);
    let right = right_strike.to_f64().unwrap_or(f64::NAN);
    let at = strike.to_f64().unwrap_or(f64::NAN);
    let weight = (at - left) / (right - left);
    left_vol + weight * (right_vol - left_vol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::bsm::bsm_price;
    use time::macros::datetime;

    const OBSERVED: OffsetDateTime = datetime!(2024-06-03 15:00:00 UTC);
    const NEAR: OffsetDateTime = datetime!(2024-06-21 20:00:00 UTC);
    const FAR: OffsetDateTime = datetime!(2024-09-20 20:00:00 UTC);

    fn spy() -> InstrumentId {
        InstrumentId::new("test", "SPY")
    }

    fn ctx() -> SurfaceContext {
        SurfaceContext {
            spot: 100.0,
            rate: 0.05,
            div_yield: 0.01,
            iv: IvParams::default(),
        }
    }

    /// Quotes generated from known vols invert back into the same surface points.
    #[test]
    fn from_quotes_roundtrips_known_vols() {
        let context = ctx();
        let quote = |expiry, strike_int: u64, vol| {
            let strike = Decimal::from(strike_int);
            let price = bsm_price(
                OptionKind::Call,
                &BsmInputs {
                    spot: context.spot,
                    strike: strike_int as f64,
                    t_years: year_fraction(OBSERVED, expiry),
                    rate: context.rate,
                    div_yield: context.div_yield,
                    vol,
                },
            )
            .unwrap();
            SurfaceQuote {
                expiry_ts: expiry,
                strike,
                kind: OptionKind::Call,
                price,
            }
        };
        let quotes = [
            quote(NEAR, 90, 0.25),
            quote(NEAR, 100, 0.20),
            quote(NEAR, 110, 0.22),
            quote(FAR, 100, 0.18),
        ];
        let surface = VolSurface::from_quotes(spy(), OBSERVED, &quotes, &context).unwrap();
        assert_eq!(surface.len(), 4);
        let at_money = surface
            .vol(NEAR, Decimal::from(100u64), OptionKind::Call)
            .unwrap();
        assert!((at_money.vol - 0.20).abs() < 1e-6);
        assert_eq!(at_money.policy, SURFACE_INTERPOLATION_POLICY);
    }

    /// Hand-computed linear interpolation: vols 0.25 @ 90 and 0.20 @ 100 give
    /// 0.23 at strike 94 (weight 0.4), and the nearest-expiry rule picks NEAR for a
    /// requested expiry between NEAR and FAR but closer to NEAR.
    #[test]
    fn surface_linear_interpolation_hand_computed() {
        let mut surface = VolSurface::new(spy(), OBSERVED);
        surface.insert(NEAR, OptionKind::Call, Decimal::from(90u64), 0.25);
        surface.insert(NEAR, OptionKind::Call, Decimal::from(100u64), 0.20);
        surface.insert(FAR, OptionKind::Call, Decimal::from(100u64), 0.30);

        let interpolated = surface
            .vol(NEAR, Decimal::from(94u64), OptionKind::Call)
            .unwrap();
        assert!(
            (interpolated.vol - 0.23).abs() < 1e-12,
            "{}",
            interpolated.vol
        );

        // Requested expiry five days after NEAR resolves to NEAR, not FAR.
        let requested = datetime!(2024-06-26 20:00:00 UTC);
        let near_pick = surface
            .vol(requested, Decimal::from(95u64), OptionKind::Call)
            .unwrap();
        assert!((near_pick.vol - 0.225).abs() < 1e-12);

        // A requested expiry near FAR resolves to FAR's single-strike smile.
        let far_pick = surface
            .vol(FAR, Decimal::from(100u64), OptionKind::Call)
            .unwrap();
        assert!((far_pick.vol - 0.30).abs() < 1e-12);
    }

    #[test]
    fn surface_no_extrapolation() {
        let mut surface = VolSurface::new(spy(), OBSERVED);
        surface.insert(NEAR, OptionKind::Call, Decimal::from(90u64), 0.25);
        surface.insert(NEAR, OptionKind::Call, Decimal::from(110u64), 0.22);

        let below = surface.vol(NEAR, Decimal::from(80u64), OptionKind::Call);
        assert!(
            matches!(below, Err(SurfaceError::Extrapolation { .. })),
            "{below:?}"
        );
        let above = surface.vol(NEAR, Decimal::from(120u64), OptionKind::Call);
        assert!(
            matches!(above, Err(SurfaceError::Extrapolation { .. })),
            "{above:?}"
        );
        // Puts have no points at all: typed Empty, not an interpolated guess.
        assert_eq!(
            surface.vol(NEAR, Decimal::from(100u64), OptionKind::Put),
            Err(SurfaceError::Empty)
        );
    }

    #[test]
    fn expired_or_arbitrage_quotes_fail_the_build() {
        let quotes = [SurfaceQuote {
            expiry_ts: OBSERVED,
            strike: Decimal::from(100u64),
            kind: OptionKind::Call,
            price: 1.0,
        }];
        assert!(matches!(
            VolSurface::from_quotes(spy(), OBSERVED, &quotes, &ctx()),
            Err(SurfaceError::ExpiredQuote { .. })
        ));

        let rich = [SurfaceQuote {
            expiry_ts: NEAR,
            strike: Decimal::from(100u64),
            kind: OptionKind::Call,
            price: 1e9,
        }];
        assert!(matches!(
            VolSurface::from_quotes(spy(), OBSERVED, &rich, &ctx()),
            Err(SurfaceError::Quote {
                source: IvError::ArbitrageViolation,
                ..
            })
        ));
    }
}
