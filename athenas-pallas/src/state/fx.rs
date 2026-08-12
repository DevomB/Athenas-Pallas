//! FX conversion table bound to registered forex rows (no triangulation).

use crate::instrument::{Asset, AssetClass, InstrumentRegistry};
use crate::state::GlobalState;
use rust_decimal::Decimal;
use std::collections::HashMap;

/// One bound conversion: a registry row read directly (base→quote) or inverted (quote→base).
#[derive(Clone, Copy, Debug)]
struct FxBinding {
    row: usize,
    inverse: bool,
}

/// `(from, to)` asset-pair conversions sourced from registered forex rows.
///
/// Each forex row binds its pair in both directions (direct mid, inverse `1/mid`). There is no
/// triangulation: a pair without its own registered row has no rate. Two rows covering the same
/// pair are rejected at build time as a configuration error.
///
/// Bindings nest as `from -> (to -> binding)` so lookups borrow the caller's assets directly;
/// the flat `(Asset, Asset)` key would force two owned-key clones per lookup (cheap inline
/// `SmolStr` copies for short codes, but pure overhead on the per-row conversion hot path).
#[derive(Clone, Debug, Default)]
pub struct FxTable {
    bindings: HashMap<Asset, HashMap<Asset, FxBinding>>,
}

impl FxTable {
    /// Bind every registered forex row; ambiguous coverage of one pair is a config error.
    pub fn from_registry(registry: &InstrumentRegistry) -> crate::Result<Self> {
        let mut bindings: HashMap<Asset, HashMap<Asset, FxBinding>> = HashMap::new();
        for (ix, id, meta) in registry.iter() {
            if meta.asset_class != AssetClass::Forex {
                continue;
            }
            let row = FxBinding {
                row: ix.0,
                inverse: false,
            };
            let inv = FxBinding {
                row: ix.0,
                inverse: true,
            };
            if bindings
                .entry(meta.base.clone())
                .or_default()
                .insert(meta.quote.clone(), row)
                .is_some()
                || bindings
                    .entry(meta.quote.clone())
                    .or_default()
                    .insert(meta.base.clone(), inv)
                    .is_some()
            {
                return Err(crate::Error::Invalid(format!(
                    "ambiguous FX pair {}/{}: more than one registered forex instrument covers it (including {id})",
                    meta.base, meta.quote
                )));
            }
        }
        Ok(Self { bindings })
    }

    /// True when a `from`→`to` conversion is bound (identity pairs always convert).
    pub fn binds(&self, from: &Asset, to: &Asset) -> bool {
        from == to
            || self
                .bindings
                .get(from)
                .is_some_and(|targets| targets.contains_key(to))
    }

    /// Current `from`→`to` conversion rate from the bound row's mid (or last-trade fallback).
    ///
    /// Identity pairs return `1`. Inverse bindings return `1/mid` and guard a zero mid. `None`
    /// means the pair is unbound or the bound row has no mark yet.
    pub fn rate(&self, state: &GlobalState, from: &Asset, to: &Asset) -> Option<Decimal> {
        if from == to {
            return Some(Decimal::ONE);
        }
        let binding = self.bindings.get(from)?.get(to)?;
        let mid = state.mid_or_last_ix(binding.row)?;
        if binding.inverse {
            if mid.is_zero() {
                return None;
            }
            Some(Decimal::ONE / mid)
        } else {
            Some(mid)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::{InstrumentId, InstrumentMeta};
    use std::collections::HashMap;

    fn forex_meta(base: &str, quote: &str) -> InstrumentMeta {
        let mut meta = InstrumentMeta::spot(base, quote);
        meta.asset_class = AssetClass::Forex;
        meta
    }

    fn eurusd_state(mid: Decimal) -> GlobalState {
        let id = InstrumentId::new("fx", "EURUSD");
        let instruments = HashMap::from([(id, forex_meta("EUR", "USD"))]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let mut state = GlobalState::new(registry, HashMap::new());
        state.bar_close[0] = Some(mid);
        state
    }

    #[test]
    fn direct_and_inverse_rates_from_one_row() {
        let state = eurusd_state(Decimal::new(125, 2)); // 1.25
        let fx = FxTable::from_registry(&state.registry).unwrap();
        let eur = Asset::new("EUR");
        let usd = Asset::new("USD");
        assert_eq!(
            fx.rate(&state, &eur, &usd),
            Some(Decimal::new(125, 2)),
            "direct base->quote uses mid"
        );
        assert_eq!(
            fx.rate(&state, &usd, &eur),
            Some(Decimal::new(8, 1)),
            "inverse quote->base uses 1/mid"
        );
        assert_eq!(fx.rate(&state, &usd, &usd), Some(Decimal::ONE));
        assert!(fx.binds(&eur, &usd));
        assert!(fx.binds(&usd, &eur));
        assert!(!fx.binds(&eur, &Asset::new("GBP")));
    }

    #[test]
    fn unmarked_row_and_zero_mid_yield_no_rate() {
        let mut state = eurusd_state(Decimal::ZERO);
        let fx = FxTable::from_registry(&state.registry).unwrap();
        let eur = Asset::new("EUR");
        let usd = Asset::new("USD");
        assert_eq!(fx.rate(&state, &usd, &eur), None, "zero mid cannot invert");
        state.bar_close[0] = None;
        assert_eq!(fx.rate(&state, &eur, &usd), None, "no mark, no rate");
        assert_eq!(fx.rate(&state, &eur, &Asset::new("GBP")), None);
    }

    #[test]
    fn two_rows_covering_one_pair_are_rejected() {
        let instruments = HashMap::from([
            (InstrumentId::new("fx", "EURUSD"), forex_meta("EUR", "USD")),
            (InstrumentId::new("fx", "USDEUR"), forex_meta("USD", "EUR")),
        ]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let error = FxTable::from_registry(&registry).unwrap_err().to_string();
        assert!(error.contains("ambiguous FX pair"), "{error}");
    }

    #[test]
    fn non_forex_rows_do_not_bind() {
        let instruments = HashMap::from([(
            InstrumentId::new("test", "BTCUSDT"),
            InstrumentMeta::spot("BTC", "USDT"),
        )]);
        let registry = InstrumentRegistry::from_instruments(instruments);
        let fx = FxTable::from_registry(&registry).unwrap();
        assert!(!fx.binds(&Asset::new("BTC"), &Asset::new("USDT")));
    }
}
