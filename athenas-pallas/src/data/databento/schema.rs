//! Adjustment policy and schema/symbology vocabularies for Databento requests.

use databento::dbn::{SType, Schema};

use crate::events::{Error, Result};

pub(super) const PRICE_SCALE: i128 = 1_000_000_000;

/// Explicit Databento OHLCV adjustment policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdjustmentMode {
    /// Preserve vendor OHLCV without modification.
    #[default]
    Raw,
    /// Back-adjust prices and volume for subdivisions and consolidations only.
    SplitAdjusted,
    /// Back-adjust prices for all active factors and volume for splits only.
    TotalReturnAdjusted,
}

impl AdjustmentMode {
    /// Parse a CLI adjustment policy.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "raw" => Ok(Self::Raw),
            "split-adjusted" => Ok(Self::SplitAdjusted),
            "total-return-adjusted" => Ok(Self::TotalReturnAdjusted),
            other => Err(Error::Invalid(format!(
                "unsupported adjustment mode '{other}'; use raw, split-adjusted, or total-return-adjusted"
            ))),
        }
    }

    /// Stable manifest/CLI name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::SplitAdjusted => "split-adjusted",
            Self::TotalReturnAdjusted => "total-return-adjusted",
        }
    }

    pub(super) fn accepts_reason(self, reason: u32) -> bool {
        match self {
            Self::Raw => false,
            Self::SplitAdjusted => matches!(reason, 5 | 6),
            Self::TotalReturnAdjusted => true,
        }
    }
}

/// Historical Databento schemas accepted by the engine cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabentoOhlcvSchema {
    /// One-second bars.
    Ohlcv1S,
    /// One-minute bars.
    Ohlcv1M,
    /// One-hour bars.
    Ohlcv1H,
    /// One-day bars.
    Ohlcv1D,
    /// Tick-by-tick trades.
    Trades,
    /// Top-of-book updates.
    Mbp1,
    /// Ten-level depth snapshots.
    Mbp10,
    /// Market-by-order / L3 book updates.
    Mbo,
    /// Venue trading status.
    Status,
    /// Auction imbalance updates.
    Imbalance,
    /// Official exchange statistics.
    Statistics,
}

const SCHEMA_TABLE: [(DatabentoOhlcvSchema, &str, Schema); 11] = [
    (DatabentoOhlcvSchema::Ohlcv1S, "ohlcv-1s", Schema::Ohlcv1S),
    (DatabentoOhlcvSchema::Ohlcv1M, "ohlcv-1m", Schema::Ohlcv1M),
    (DatabentoOhlcvSchema::Ohlcv1H, "ohlcv-1h", Schema::Ohlcv1H),
    (DatabentoOhlcvSchema::Ohlcv1D, "ohlcv-1d", Schema::Ohlcv1D),
    (DatabentoOhlcvSchema::Trades, "trades", Schema::Trades),
    (DatabentoOhlcvSchema::Mbp1, "mbp-1", Schema::Mbp1),
    (DatabentoOhlcvSchema::Mbp10, "mbp-10", Schema::Mbp10),
    (DatabentoOhlcvSchema::Mbo, "mbo", Schema::Mbo),
    (DatabentoOhlcvSchema::Status, "status", Schema::Status),
    (
        DatabentoOhlcvSchema::Imbalance,
        "imbalance",
        Schema::Imbalance,
    ),
    (
        DatabentoOhlcvSchema::Statistics,
        "statistics",
        Schema::Statistics,
    ),
];

impl DatabentoOhlcvSchema {
    /// Parse a CLI schema string.
    pub fn parse(value: &str) -> Result<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        SCHEMA_TABLE
            .iter()
            .find(|(_, name, _)| *name == normalized)
            .map(|(schema, _, _)| *schema)
            .ok_or_else(|| Error::Invalid(format!(
                "unsupported databento schema '{normalized}'; use ohlcv-1s/1m/1h/1d, trades, mbp-1, mbp-10, mbo, status, imbalance, or statistics"
            )))
    }

    /// Databento DBN schema value.
    pub fn as_dbn(self) -> Schema {
        self.row().2
    }

    /// CLI/cache string value.
    pub fn as_str(self) -> &'static str {
        self.row().1
    }

    /// Whether this schema materializes the engine OHLCV CSV contract.
    pub fn is_ohlcv(self) -> bool {
        matches!(
            self,
            Self::Ohlcv1S | Self::Ohlcv1M | Self::Ohlcv1H | Self::Ohlcv1D
        )
    }

    fn row(self) -> (Self, &'static str, Schema) {
        *SCHEMA_TABLE
            .iter()
            .find(|(schema, _, _)| *schema == self)
            .expect("every DatabentoOhlcvSchema variant has a SCHEMA_TABLE row")
    }
}

/// Databento input symbology type accepted at the CLI boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabentoSType {
    /// Publisher/raw symbol.
    RawSymbol,
    /// Numeric Databento instrument id.
    InstrumentId,
    /// Continuous symbology.
    Continuous,
    /// Parent symbology.
    Parent,
    /// Nasdaq equity suffix symbology.
    NasdaqSymbol,
    /// CMS equity suffix symbology.
    CmsSymbol,
}

const STYPE_TABLE: [(DatabentoSType, &str, SType); 6] = [
    (DatabentoSType::RawSymbol, "raw_symbol", SType::RawSymbol),
    (
        DatabentoSType::InstrumentId,
        "instrument_id",
        SType::InstrumentId,
    ),
    (DatabentoSType::Continuous, "continuous", SType::Continuous),
    (DatabentoSType::Parent, "parent", SType::Parent),
    (
        DatabentoSType::NasdaqSymbol,
        "nasdaq_symbol",
        SType::NasdaqSymbol,
    ),
    (DatabentoSType::CmsSymbol, "cms_symbol", SType::CmsSymbol),
];

impl DatabentoSType {
    /// Parse a CLI stype string.
    pub fn parse(value: &str) -> Result<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        STYPE_TABLE
            .iter()
            .find(|(_, name, _)| *name == normalized)
            .map(|(stype, _, _)| *stype)
            .ok_or_else(|| Error::Invalid(format!(
                "unsupported databento stype_in '{normalized}'; supported values are raw_symbol, instrument_id, continuous, parent, nasdaq_symbol, cms_symbol"
            )))
    }

    /// Databento DBN symbology value.
    pub fn as_dbn(self) -> SType {
        self.row().2
    }

    /// CLI/cache string value.
    pub fn as_str(self) -> &'static str {
        self.row().1
    }

    fn row(self) -> (Self, &'static str, SType) {
        *STYPE_TABLE
            .iter()
            .find(|(stype, _, _)| *stype == self)
            .expect("every DatabentoSType variant has an STYPE_TABLE row")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_ohlcv_schemas() {
        assert_eq!(
            DatabentoOhlcvSchema::parse("ohlcv-1d").unwrap(),
            DatabentoOhlcvSchema::Ohlcv1D
        );
        assert_eq!(
            DatabentoOhlcvSchema::parse("trades").unwrap(),
            DatabentoOhlcvSchema::Trades
        );
        assert_eq!(
            DatabentoOhlcvSchema::parse("mbo").unwrap(),
            DatabentoOhlcvSchema::Mbo
        );
    }

    #[test]
    fn parses_supported_stype_in_values() {
        assert_eq!(
            DatabentoSType::parse("raw_symbol").unwrap(),
            DatabentoSType::RawSymbol
        );
        assert!(DatabentoSType::parse("bad").is_err());
    }
}
