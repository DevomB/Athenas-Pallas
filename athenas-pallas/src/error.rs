//! Error types.
//!
//! Stable re-export surface: the definitions live in the domain layer
//! ([`crate::events`]); external code can keep importing from
//! `athenas_pallas::error`.

pub use crate::events::{Error, Result};
