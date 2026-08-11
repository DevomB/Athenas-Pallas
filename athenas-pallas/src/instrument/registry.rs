//! Dense instrument registry (engine hot path).

use crate::instrument::asset::Asset;
use crate::instrument::index::InstrumentIndex;
use crate::instrument::pricing::OptionKind;
use rustc_hash::FxHashMap;
use std::collections::HashMap;

/// Broad asset class for sizing and risk defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssetClass {
    /// Crypto spot / perp.
    #[default]
    Crypto,
    /// Listed equity.
    Equity,
    /// FX pair.
    Forex,
    /// Dated future.
    Future,
    /// Listed option.
    Option,
    /// Perpetual swap.
    Perpetual,
    /// Fixed-income bond.
    Bond,
    /// Multi-leg or mixed structure.
    Hybrid,
}

impl AssetClass {
    /// Canonical lowercase name (wire format for reports and strategy protocol).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Crypto => "crypto",
            Self::Equity => "equity",
            Self::Forex => "forex",
            Self::Future => "future",
            Self::Option => "option",
            Self::Perpetual => "perpetual",
            Self::Bond => "bond",
            Self::Hybrid => "hybrid",
        }
    }

    /// Parse user-facing asset-class aliases.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "crypto" | "crypto_spot" | "spot" => Ok(Self::Crypto),
            "equity" | "equities" => Ok(Self::Equity),
            "forex" | "fx" => Ok(Self::Forex),
            "future" | "futures" => Ok(Self::Future),
            "option" | "options" => Ok(Self::Option),
            "perpetual" | "perp" => Ok(Self::Perpetual),
            "bond" | "bonds" => Ok(Self::Bond),
            "hybrid" => Ok(Self::Hybrid),
            _ => Err(format!("unsupported asset class `{s}`")),
        }
    }
}

/// Supported option exercise conventions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionExerciseStyle {
    /// Exercise only at expiration.
    European,
    /// Exercise before expiration is allowed.
    American,
}

impl OptionExerciseStyle {
    /// Canonical lowercase name (wire format for reports and strategy protocol).
    pub fn name(&self) -> &'static str {
        match self {
            Self::European => "european",
            Self::American => "american",
        }
    }

    /// Parse an explicit user-facing exercise-style label (no symbol inference).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "european" => Ok(Self::European),
            "american" => Ok(Self::American),
            other => Err(format!(
                "unsupported option exercise style `{other}`; use european or american"
            )),
        }
    }
}

/// How an option contract settles when exercised or assigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionSettlement {
    /// Intrinsic value settles in the quote currency.
    Cash,
    /// The deliverable quantity of the underlying moves at the strike.
    Physical,
}

impl OptionSettlement {
    /// Canonical lowercase name (wire format for reports and strategy protocol).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Cash => "cash",
            Self::Physical => "physical",
        }
    }

    /// Parse an explicit user-facing settlement label (no symbol inference).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cash" => Ok(Self::Cash),
            "physical" => Ok(Self::Physical),
            other => Err(format!(
                "unsupported option settlement `{other}`; use cash or physical"
            )),
        }
    }
}

/// How a dated future settles when its expiry instant is reached during replay.
///
/// Only cash settlement is supported; naming `physical` in config is a hard error (fail
/// closed, never a silent downgrade to cash).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuturesSettlement {
    /// The position cash-settles at the final mark in the quote currency.
    Cash,
}

impl FuturesSettlement {
    /// Canonical lowercase name (wire format for reports).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Cash => "cash",
        }
    }

    /// Parse an explicit user-facing settlement label; `physical` is named unsupported.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cash" => Ok(Self::Cash),
            "physical" => Err(
                "futures settlement `physical` is unsupported: the engine has no delivery \
                 mechanics; only cash settlement is supported"
                    .to_owned(),
            ),
            other => Err(format!(
                "unsupported futures settlement `{other}`; only cash is supported"
            )),
        }
    }
}

/// Model name recorded when a dated future's expiry instant was configured explicitly
/// (`expiry_ts`, or `expiry` plus `expiry_time_utc`).
pub const FUTURE_EXPIRY_EXPLICIT_MODEL: &str = "expiry_ts_explicit";

/// Model name recorded when a date-only `expiry` was defaulted to 00:00:00 UTC
/// (permissive mode only; strict mode rejects the derivation).
pub const FUTURE_EXPIRY_MIDNIGHT_MODEL: &str = "expiry_midnight_utc";

/// Typed economics required for one listed option.
///
/// Every field is explicit: nothing here is ever inferred from a symbol, and the
/// engine fails closed when config leaves a required field unset.
#[derive(Clone, Debug)]
pub struct OptionContractMeta {
    /// Quote value of one price point.
    pub contract_multiplier: rust_decimal::Decimal,
    /// Minimum premium increment.
    pub tick_size: rust_decimal::Decimal,
    /// Optional short-option margin rate.
    pub margin_initial_rate: Option<rust_decimal::Decimal>,
    /// Expiration date (`YYYY-MM-DD`, informational; settlement keys off [`Self::expiry_ts`]).
    pub expiry: String,
    /// Exact expiration instant (drives the placement gate and expiry settlement).
    pub expiry_ts: time::OffsetDateTime,
    /// Exercise convention.
    pub exercise_style: OptionExerciseStyle,
    /// Cash or physical settlement (required; no default).
    pub settlement: OptionSettlement,
    /// Base units of underlying delivered per contract (required iff physical settlement).
    pub deliverable_qty: Option<rust_decimal::Decimal>,
    /// Currency the premium settles in (must match the option row's quote asset).
    pub premium_currency: Asset,
    /// Minimum intrinsic value per unit at which the holder exercises (required explicit).
    pub auto_exercise_threshold: rust_decimal::Decimal,
    /// Call or put.
    pub kind: OptionKind,
    /// Strike in quote units.
    pub strike: rust_decimal::Decimal,
    /// Linked underlying instrument.
    pub underlying: InstrumentId,
    /// Instant this metadata snapshot became effective (Unix epoch = statically configured
    /// for the whole run).
    pub effective_ts: time::OffsetDateTime,
    /// Where the metadata came from (`toml` for TOML-configured contracts).
    pub provenance: String,
}

/// Static metadata for an instrument.
#[derive(Clone, Debug)]
pub struct InstrumentMeta {
    /// Base asset.
    pub base: Asset,
    /// Quote asset.
    pub quote: Asset,
    /// Asset class.
    pub asset_class: AssetClass,
    /// Minimum order increment in base units.
    pub lot_size: Option<rust_decimal::Decimal>,
    /// Quote currency per one point of price move (futures).
    pub contract_multiplier: Option<rust_decimal::Decimal>,
    /// Minimum price increment.
    pub tick_size: Option<rust_decimal::Decimal>,
    /// Contract month (e.g. `2025-03`).
    pub expiry: Option<String>,
    /// Initial margin as fraction of notional (e.g. `0.1` = 10%).
    pub margin_initial_rate: Option<rust_decimal::Decimal>,
    /// Bond face / par value in quote currency.
    pub face_value: Option<rust_decimal::Decimal>,
    /// Annual coupon rate as decimal (e.g. `0.05` = 5%).
    pub coupon_rate: Option<rust_decimal::Decimal>,
    /// Coupon payments per calendar year.
    pub coupon_payments_per_year: Option<u32>,
    /// Bond maturity date string.
    pub maturity: Option<String>,
    /// Explicit option right.
    pub option_kind: Option<OptionKind>,
    /// Explicit option exercise convention.
    pub option_exercise_style: Option<OptionExerciseStyle>,
    /// Option strike in quote units.
    pub option_strike: Option<rust_decimal::Decimal>,
    /// Linked underlying instrument for option settlement.
    pub option_underlying: Option<InstrumentId>,
    /// Cash or physical option settlement.
    pub option_settlement: Option<OptionSettlement>,
    /// Base units of underlying delivered per contract (physical settlement).
    pub option_deliverable_qty: Option<rust_decimal::Decimal>,
    /// Currency the option premium settles in.
    pub option_premium_currency: Option<Asset>,
    /// Minimum intrinsic per unit at which the holder auto-exercises.
    pub option_auto_exercise_threshold: Option<rust_decimal::Decimal>,
    /// Exact option expiration instant.
    pub option_expiry_ts: Option<time::OffsetDateTime>,
    /// Instant the option metadata snapshot became effective.
    pub option_effective_ts: Option<time::OffsetDateTime>,
    /// Where the option metadata came from (e.g. `toml`).
    pub option_provenance: Option<String>,
    /// Historical perp funding-rate source (`csv:<path>`, `ts,rate` rows, rate per 8h
    /// interval). `None` = the named constant default under permissive economics.
    pub funding_source: Option<String>,
    /// Explicit flat maintenance margin as a fraction of notional (derivatives).
    pub margin_maintenance_rate: Option<rust_decimal::Decimal>,
    /// Tiered maintenance margin (ascending ceilings; overrides the flat rate).
    pub margin_tiers: Option<Vec<crate::instrument::pricing::MarginTier>>,
    /// Penalty fee in bps of liquidated notional charged on forced liquidation.
    pub liquidation_fee_bps: Option<rust_decimal::Decimal>,
    /// Exact expiry instant for a dated future (drives cash settlement and the
    /// placement gate).
    pub future_expiry_ts: Option<time::OffsetDateTime>,
    /// How [`Self::future_expiry_ts`] was resolved: [`FUTURE_EXPIRY_EXPLICIT_MODEL`] or
    /// the derived [`FUTURE_EXPIRY_MIDNIGHT_MODEL`].
    pub future_expiry_model: Option<&'static str>,
    /// Explicit dated-futures settlement kind (`None` = permissive cash default).
    pub future_settlement: Option<FuturesSettlement>,
}

impl InstrumentMeta {
    /// All-`None` metadata base shared by every constructor.
    fn empty(base: Asset, quote: Asset, asset_class: AssetClass) -> Self {
        Self {
            base,
            quote,
            asset_class,
            lot_size: None,
            contract_multiplier: None,
            tick_size: None,
            expiry: None,
            margin_initial_rate: None,
            face_value: None,
            coupon_rate: None,
            coupon_payments_per_year: None,
            maturity: None,
            option_kind: None,
            option_exercise_style: None,
            option_strike: None,
            option_underlying: None,
            option_settlement: None,
            option_deliverable_qty: None,
            option_premium_currency: None,
            option_auto_exercise_threshold: None,
            option_expiry_ts: None,
            option_effective_ts: None,
            option_provenance: None,
            funding_source: None,
            margin_maintenance_rate: None,
            margin_tiers: None,
            liquidation_fee_bps: None,
            future_expiry_ts: None,
            future_expiry_model: None,
            future_settlement: None,
        }
    }

    /// Crypto-style spot pair.
    pub fn spot(base: impl Into<Asset>, quote: impl Into<Asset>) -> Self {
        Self::empty(base.into(), quote.into(), AssetClass::Crypto)
    }

    /// Listed future (qty = contracts).
    pub fn future(
        base: impl Into<Asset>,
        quote: impl Into<Asset>,
        contract_multiplier: rust_decimal::Decimal,
        tick_size: rust_decimal::Decimal,
        lot_size: Option<rust_decimal::Decimal>,
        expiry: Option<String>,
    ) -> Self {
        Self {
            lot_size,
            contract_multiplier: Some(contract_multiplier),
            tick_size: Some(tick_size),
            expiry,
            ..Self::empty(base.into(), quote.into(), AssetClass::Future)
        }
    }

    /// Perpetual swap (qty = contracts or base units).
    pub fn perpetual(
        base: impl Into<Asset>,
        quote: impl Into<Asset>,
        contract_multiplier: Option<rust_decimal::Decimal>,
        margin_initial_rate: Option<rust_decimal::Decimal>,
    ) -> Self {
        Self {
            contract_multiplier,
            margin_initial_rate,
            ..Self::empty(base.into(), quote.into(), AssetClass::Perpetual)
        }
    }

    /// Fixed-income bond.
    pub fn bond(
        base: impl Into<Asset>,
        quote: impl Into<Asset>,
        face_value: rust_decimal::Decimal,
        coupon_rate: rust_decimal::Decimal,
        coupon_payments_per_year: u32,
        maturity: Option<String>,
    ) -> Self {
        Self {
            face_value: Some(face_value),
            coupon_rate: Some(coupon_rate),
            coupon_payments_per_year: Some(coupon_payments_per_year),
            maturity,
            ..Self::empty(base.into(), quote.into(), AssetClass::Bond)
        }
    }

    /// Listed option contract metadata.
    pub fn option_meta(
        base: impl Into<Asset>,
        quote: impl Into<Asset>,
        contract: OptionContractMeta,
    ) -> Self {
        Self {
            contract_multiplier: Some(contract.contract_multiplier),
            tick_size: Some(contract.tick_size),
            expiry: Some(contract.expiry),
            margin_initial_rate: contract.margin_initial_rate,
            option_kind: Some(contract.kind),
            option_exercise_style: Some(contract.exercise_style),
            option_strike: Some(contract.strike),
            option_underlying: Some(contract.underlying),
            option_settlement: Some(contract.settlement),
            option_deliverable_qty: contract.deliverable_qty,
            option_premium_currency: Some(contract.premium_currency),
            option_auto_exercise_threshold: Some(contract.auto_exercise_threshold),
            option_expiry_ts: Some(contract.expiry_ts),
            option_effective_ts: Some(contract.effective_ts),
            option_provenance: Some(contract.provenance),
            ..Self::empty(base.into(), quote.into(), AssetClass::Option)
        }
    }
}

/// Exchange and symbol key used by engine state vectors.
#[derive(
    Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct InstrumentId {
    /// Exchange.
    pub exchange: String,
    /// Symbol.
    pub symbol: String,
}

impl std::fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.exchange, self.symbol)
    }
}

impl InstrumentId {
    /// Construct from exchange and symbol strings.
    pub fn new(exchange: impl Into<String>, symbol: impl Into<String>) -> Self {
        Self {
            exchange: exchange.into(),
            symbol: symbol.into(),
        }
    }
}

/// O(1) lookup from instrument id to dense index.
#[derive(Clone, Debug)]
pub struct InstrumentRegistry {
    ids: Vec<InstrumentId>,
    metas: Vec<InstrumentMeta>,
    // Internal, trusted, small-key map: a faster non-DoS-resistant hasher is fine here.
    by_id: FxHashMap<InstrumentId, InstrumentIndex>,
}

impl InstrumentRegistry {
    /// Build from a map (sorted for determinism).
    pub fn from_instruments(map: HashMap<InstrumentId, InstrumentMeta>) -> Self {
        let mut pairs: Vec<_> = map.into_iter().collect();
        pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut ids = Vec::with_capacity(pairs.len());
        let mut metas = Vec::with_capacity(pairs.len());
        let mut by_id = FxHashMap::with_capacity_and_hasher(pairs.len(), rustc_hash::FxBuildHasher);
        for (i, (id, meta)) in pairs.into_iter().enumerate() {
            let ix = InstrumentIndex(i);
            by_id.insert(id.clone(), ix);
            ids.push(id);
            metas.push(meta);
        }
        Self { ids, metas, by_id }
    }

    /// Count.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Empty check.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Index lookup.
    pub fn index_of(&self, id: &InstrumentId) -> Option<InstrumentIndex> {
        self.by_id.get(id).copied()
    }

    /// Id at index.
    pub fn id(&self, ix: InstrumentIndex) -> Option<&InstrumentId> {
        self.ids.get(ix.0)
    }

    /// Dense id/meta rows in index order.
    pub fn iter(&self) -> impl Iterator<Item = (InstrumentIndex, &InstrumentId, &InstrumentMeta)> {
        self.ids
            .iter()
            .zip(&self.metas)
            .enumerate()
            .map(|(ix, (id, meta))| (InstrumentIndex(ix), id, meta))
    }

    /// Meta at index.
    pub fn meta(&self, ix: InstrumentIndex) -> Option<&InstrumentMeta> {
        self.metas.get(ix.0)
    }

    /// Meta by id.
    pub fn meta_by_id(&self, id: &InstrumentId) -> Option<&InstrumentMeta> {
        let ix = self.index_of(id)?;
        self.meta(ix)
    }
}
