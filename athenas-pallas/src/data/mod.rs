//! Market-data acquisition: optional provider integrations and cache provenance hashing.

pub(crate) mod hash;

#[cfg(feature = "databento")]
pub mod databento;
