//! Time-series primitives: fixed-width tick bars, bar-interval math, the
//! [`source::HistoricalSource`] replay trait, and the shared `ts,value` CSV series reader.

pub(crate) mod bar;
pub(crate) mod interval;
pub(crate) mod source;
pub(crate) mod values;
