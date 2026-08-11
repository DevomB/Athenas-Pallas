//! Named deterministic fee schedules and participation caps for paper fills.

use crate::events::{Error, Result};
use rust_decimal::Decimal;

/// Whether the fill takes or provides liquidity (affects maker/taker schedules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiquidityRole {
    /// Resting limit that later crosses or is touched.
    Maker,
    /// Aggressive market / crossing limit.
    Taker,
}

/// Built-in deterministic fee schedules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeeSchedule {
    /// One basis-point rate for every fill.
    FlatBps(Decimal),
    /// Separate `(maker, taker)` basis-point rates.
    MakerTakerBps(Decimal, Decimal),
}

impl FeeSchedule {
    /// Construct a flat basis-point schedule.
    pub fn flat_bps(bps: Decimal) -> Self {
        Self::FlatBps(bps)
    }

    /// Construct a maker/taker basis-point schedule.
    pub fn maker_taker_bps(maker_bps: Decimal, taker_bps: Decimal) -> Self {
        Self::MakerTakerBps(maker_bps, taker_bps)
    }

    /// Stable label written onto fill records.
    pub fn name(&self) -> &'static str {
        match self {
            Self::FlatBps(_) => "flat_bps",
            Self::MakerTakerBps(_, _) => "maker_taker_bps",
        }
    }

    /// Fee charged on `notional` for the given liquidity role.
    pub fn fee(&self, notional: Decimal, role: LiquidityRole) -> Decimal {
        let bps = match (self, role) {
            (Self::FlatBps(bps), _) => *bps,
            (Self::MakerTakerBps(maker, _), LiquidityRole::Maker) => *maker,
            (Self::MakerTakerBps(_, taker), LiquidityRole::Taker) => *taker,
        };
        notional * bps / Decimal::from(10_000u64)
    }
}

/// When one-cancels-other sibling cancellation fires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OcoTrigger {
    /// Cancel siblings only when a group member fills completely (default).
    #[default]
    FullFill,
    /// Cancel siblings on the first (possibly partial) fill in the group.
    FirstFill,
}

impl OcoTrigger {
    /// Stable label recorded in report parameters.
    pub fn name(&self) -> &'static str {
        match self {
            Self::FullFill => "full_fill",
            Self::FirstFill => "first_fill",
        }
    }

    /// Parse a user-facing label.
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full_fill" => Ok(Self::FullFill),
            "first_fill" => Ok(Self::FirstFill),
            other => Err(format!(
                "unsupported oco_trigger `{other}`; use full_fill or first_fill"
            )),
        }
    }
}

/// Built-in fill-volume policies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ParticipationModel {
    /// Leave requested fill size unchanged.
    #[default]
    Unlimited,
    /// Cap fill size to the given fraction of the latest bar volume.
    MaxBar(Decimal),
}

impl ParticipationModel {
    /// Construct a max-bar participation cap.
    pub fn max_bar(max_fraction: Decimal) -> Result<Self> {
        if max_fraction <= Decimal::ZERO {
            return Err(Error::Invalid(
                "max_bar_participation fraction must be > 0".into(),
            ));
        }
        Ok(Self::MaxBar(max_fraction))
    }

    /// Stable label written onto fill records.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Unlimited => "unlimited",
            Self::MaxBar(_) => "max_bar_participation",
        }
    }

    /// Return the allowed fill quantity given optional bar volume.
    pub fn capped_qty(&self, qty: Decimal, bar_volume: Option<Decimal>) -> Result<Decimal> {
        let Self::MaxBar(max_fraction) = self else {
            return Ok(qty);
        };
        let Some(volume) = bar_volume.filter(|value| *value > Decimal::ZERO) else {
            return Ok(qty);
        };
        Ok(qty.min(volume * *max_fraction))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_fee_ignores_liquidity_role() {
        let schedule = FeeSchedule::flat_bps(Decimal::from(100u64));
        let notional = Decimal::from(1_000u64);
        assert_eq!(
            schedule.fee(notional, LiquidityRole::Maker),
            Decimal::from(10u64)
        );
        assert_eq!(
            schedule.fee(notional, LiquidityRole::Taker),
            Decimal::from(10u64)
        );
        assert_eq!(schedule.name(), "flat_bps");
    }

    #[test]
    fn maker_taker_uses_role_rate() {
        let schedule = FeeSchedule::maker_taker_bps(Decimal::from(5u64), Decimal::from(20u64));
        let notional = Decimal::from(1_000u64);
        assert_eq!(
            schedule.fee(notional, LiquidityRole::Maker),
            Decimal::new(5, 1)
        );
        assert_eq!(
            schedule.fee(notional, LiquidityRole::Taker),
            Decimal::from(2u64)
        );
        assert_eq!(schedule.name(), "maker_taker_bps");
    }

    #[test]
    fn max_bar_participation_caps_qty() {
        let model = ParticipationModel::max_bar(Decimal::new(1, 1)).unwrap();
        let capped = model
            .capped_qty(Decimal::from(50u64), Some(Decimal::from(100u64)))
            .unwrap();
        assert_eq!(capped, Decimal::from(10u64));
        assert_eq!(model.name(), "max_bar_participation");
    }

    #[test]
    fn unlimited_participation_passes_through() {
        assert_eq!(
            ParticipationModel::Unlimited
                .capped_qty(Decimal::from(50u64), Some(Decimal::from(1u64)))
                .unwrap(),
            Decimal::from(50u64)
        );
    }
}
