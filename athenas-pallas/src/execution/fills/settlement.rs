//! One derivation of how a fill moves cash; the pre-fill balance check and the
//! post-fill balance events consume the same derivation.

use super::FillEngine;
use crate::events::AccountEvent;
use crate::events::Side;
use crate::events::{Error, Result};
use crate::execution::AccountEvents;
use crate::instrument::pricing::margin_required;
use crate::instrument::ticks::{notional_decimal, PriceTicks, QtyLots};
use crate::instrument::AssetClass;
use crate::state::{GlobalState, InstrumentMeta};
use rust_decimal::prelude::Signed;
use rust_decimal::Decimal;

/// How one fill moves money. Derived once per fill; consumed by both the
/// pre-fill balance check and the post-fill balance events.
pub(super) enum FillSettlement {
    /// Cash regime: quote cash moves by the signed notional, base inventory by the signed qty.
    Spot {
        /// Signed cash delta to the quote balance (negative for Buy, positive for Sell).
        quote_cash: Decimal,
        /// Signed inventory delta to the base balance (`+qty` Buy, `-qty` Sell).
        base_delta: Decimal,
    },
    /// Margin regime (futures/perps): only realized PnL and fees move cash; margin is a constraint.
    Margin {
        /// PnL realized by the closing portion of the fill.
        realized_pnl: Decimal,
        /// Signed position delta (`+qty` Buy, `-qty` Sell).
        base_delta: Decimal,
        /// Whether the fill opens or grows exposure (including a flip through zero).
        opens_exposure: bool,
        /// Initial margin on the projected position; `None` = no `margin_initial_rate`
        /// configured (legacy branch).
        initial_margin: Option<Decimal>,
    },
}

impl FillSettlement {
    /// Derive how one fill at `price` for `qty` moves money under the current state.
    pub(super) fn of(
        state: &GlobalState,
        meta: &InstrumentMeta,
        instrument: &crate::instrument::InstrumentId,
        side: Side,
        price: Decimal,
        qty: Decimal,
    ) -> Self {
        let base_delta = match side {
            Side::Buy => qty,
            Side::Sell => -qty,
        };
        if FillEngine::uses_derivative_margin(meta) {
            let current = state.position_qty(instrument);
            let projected = current + base_delta;
            let realized_pnl =
                FillEngine::realized_derivative_pnl(state, meta, instrument, side, price, qty);
            let opens_exposure = opens_exposure(current, base_delta, projected);
            let initial_margin = meta
                .margin_initial_rate
                .map(|_| margin_required(meta, price, projected));
            Self::Margin {
                realized_pnl,
                base_delta,
                opens_exposure,
                initial_margin,
            }
        } else {
            let quote_cash = match side {
                Side::Buy => -FillEngine::notional(meta, price, qty),
                Side::Sell => FillEngine::notional(meta, price, qty),
            };
            Self::Spot {
                quote_cash,
                base_delta,
            }
        }
    }
}

/// One fill's identity and economics as seen by the pre-fill balance gate.
#[derive(Clone, Copy)]
pub(super) struct FillCheck<'a> {
    /// State snapshot the fill would settle against.
    pub state: &'a GlobalState,
    /// Instrument metadata.
    pub meta: &'a InstrumentMeta,
    /// Instrument id (borrow-terms and short-ledger lookups).
    pub instrument: &'a crate::instrument::InstrumentId,
    /// Fill side.
    pub side: Side,
    /// Execution price.
    pub px: Decimal,
    /// Executed quantity.
    pub qty: Decimal,
    /// Fee charged in quote units.
    pub fee: Decimal,
}

/// Whether a fill with `base_delta` opens or grows exposure (including a flip through zero).
fn opens_exposure(current: Decimal, base_delta: Decimal, projected: Decimal) -> bool {
    current.is_zero()
        || current.signum() == base_delta.signum()
        || (!projected.is_zero() && projected.signum() != current.signum())
}

/// Which margin regime governs one instrument row's fills.
///
/// `Cash`: spot inventory accounting (quote cash moves by notional). `FuturesStyle`:
/// positions-authoritative margin (only realized PnL and fees move cash). `PremiumStyle`:
/// options — premiums settle spot-style, but sells beyond inventory require the configured
/// short-option margin model (missing model = short options rejected, fail closed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MarginRegime {
    /// Spot inventory accounting.
    Cash,
    /// Futures/perps margin accounting.
    FuturesStyle,
    /// Listed options: premium cash regime plus short-option margin gates.
    PremiumStyle,
}

/// Margin regime for a row (exhaustive over asset classes).
pub(super) fn margin_regime(meta: &InstrumentMeta) -> MarginRegime {
    match meta.asset_class {
        AssetClass::Future | AssetClass::Perpetual => MarginRegime::FuturesStyle,
        AssetClass::Option => MarginRegime::PremiumStyle,
        AssetClass::Crypto
        | AssetClass::Equity
        | AssetClass::Forex
        | AssetClass::Bond
        | AssetClass::Hybrid => MarginRegime::Cash,
    }
}

impl FillEngine {
    pub(super) fn uses_derivative_margin(meta: &InstrumentMeta) -> bool {
        margin_regime(meta) == MarginRegime::FuturesStyle
    }

    /// Contract multiplier applied to notional for contract-sized asset classes; `1` otherwise.
    fn class_multiplier(meta: &InstrumentMeta) -> Decimal {
        match meta.asset_class {
            AssetClass::Future | AssetClass::Perpetual | AssetClass::Option => {
                meta.contract_multiplier.unwrap_or(Decimal::ONE)
            }
            _ => Decimal::ONE,
        }
    }

    pub(super) fn notional(meta: &InstrumentMeta, price: Decimal, qty: Decimal) -> Decimal {
        let tick = meta.tick_size.unwrap_or(Decimal::new(1, 8));
        let lot = meta.lot_size.unwrap_or(Decimal::ONE);
        let mult = Self::class_multiplier(meta);
        if PriceTicks::is_exact(price, tick) && QtyLots::is_exact(qty, lot) {
            if let (Some(pt), Some(ql)) = (
                PriceTicks::from_decimal(price, tick),
                QtyLots::from_decimal(qty, lot),
            ) {
                return notional_decimal(pt, ql, tick, lot) * mult;
            }
        }
        price * qty * mult
    }

    fn realized_derivative_pnl(
        state: &GlobalState,
        meta: &InstrumentMeta,
        instrument: &crate::instrument::InstrumentId,
        side: Side,
        price: Decimal,
        qty: Decimal,
    ) -> Decimal {
        let Some(ix) = state.registry.index_of(instrument).map(|index| index.0) else {
            return Decimal::ZERO;
        };
        let current = state.positions[ix];
        let delta = if side == Side::Buy { qty } else { -qty };
        if current.is_zero() || current.signum() == delta.signum() {
            return Decimal::ZERO;
        }
        let close_qty = current.abs().min(qty);
        let entry = state.average_entry_price[ix].unwrap_or(price);
        let multiplier = meta.contract_multiplier.unwrap_or(Decimal::ONE);
        (price - entry) * current.signum() * close_qty * multiplier
    }

    pub(super) fn check_balance_for_fill(
        &self,
        check: &FillCheck<'_>,
        settlement: &FillSettlement,
    ) -> Result<()> {
        let FillCheck {
            state,
            meta,
            side,
            qty,
            fee,
            ..
        } = *check;
        let base_free = *state.balances.get(&meta.base).unwrap_or(&Decimal::ZERO);
        let quote_free = *state.balances.get(&meta.quote).unwrap_or(&Decimal::ZERO);
        match settlement {
            FillSettlement::Margin {
                realized_pnl,
                opens_exposure,
                initial_margin,
                ..
            } => {
                let margin_due = if *opens_exposure {
                    *initial_margin
                } else {
                    None
                };
                Self::margin_check(quote_free, *realized_pnl, margin_due, fee)
            }
            FillSettlement::Spot { quote_cash, .. } => {
                if self.cfg.short_selling.enabled && meta.asset_class == AssetClass::Equity {
                    self.equity_short_policy_check(check, *quote_cash)
                } else if let Some(model) = self.cfg.options.short_margin {
                    self.option_aware_spot_check(check, *quote_cash, &model)
                } else {
                    Self::spot_check(quote_free, base_free, side, *quote_cash, qty, fee)
                }
            }
        }
    }

    /// Spot-regime gate while a short-option margin model is configured.
    ///
    /// **Option sells beyond inventory** (`PremiumStyle`): the projected post-trade
    /// collateral (covered calls reserve underlying, cash-secured puts restrict cash,
    /// verticals carry max-loss, naked remainders carry `premium_plus_pct_underlying`
    /// margin) must fit inside free quote cash; premium is excluded from both sides
    /// because the sale itself funds it. **Underlying sells** cannot consume inventory
    /// reserved by covered calls. **Buys** spend purchasing power net of restricted cash
    /// and margin (projected post-trade for option rows so covering buys are never
    /// blocked by the margin they release).
    fn option_aware_spot_check(
        &self,
        check: &FillCheck<'_>,
        quote_cash: Decimal,
        model: &crate::execution::ShortOptionMarginModel,
    ) -> Result<()> {
        let FillCheck {
            state,
            meta,
            instrument,
            side,
            qty,
            fee,
            ..
        } = *check;
        let base_free = *state.balances.get(&meta.base).unwrap_or(&Decimal::ZERO);
        let quote_free = *state.balances.get(&meta.quote).unwrap_or(&Decimal::ZERO);
        let ix = state.registry.index_of(instrument).map(|index| index.0);
        let is_option = margin_regime(meta) == MarginRegime::PremiumStyle;
        let projection = match (is_option, ix) {
            (true, Some(ix)) => match side {
                Side::Sell => Some((ix, (qty - base_free.max(Decimal::ZERO)).max(Decimal::ZERO))),
                Side::Buy => Some((ix, -qty)),
            },
            _ => None,
        };
        match side {
            Side::Sell => {
                let naked = projection.map_or(Decimal::ZERO, |(_, extra)| extra);
                if !is_option || naked <= Decimal::ZERO {
                    let collateral =
                        crate::state::options::compute_option_collateral(state, model, None);
                    let reserved =
                        ix.map_or(Decimal::ZERO, |ix| collateral.reserved_underlying_qty(ix));
                    if base_free - reserved < qty {
                        return Err(Error::ExecutionRejected(
                            "insufficient base balance net of option collateral reservations"
                                .into(),
                        ));
                    }
                    return Ok(());
                }
                let post =
                    crate::state::options::compute_option_collateral(state, model, projection);
                let ix = ix.expect("option projection carries a registry index");
                if post.margin_by_row.get(&ix).copied().flatten().is_none() {
                    return Err(Error::ExecutionRejected(format!(
                        "short option {instrument}: no underlying mark for {} margin",
                        model.name()
                    )));
                }
                let free =
                    quote_free - state.short.restricted_total() - post.charged_against(&meta.quote);
                if free < fee {
                    return Err(Error::ExecutionRejected(format!(
                        "insufficient short-option collateral for {instrument}: free {free} \
                         after {} margin and reservations (model {}, a {}, b {})",
                        post.charged_against(&meta.quote),
                        model.name(),
                        model.a(),
                        model.b()
                    )));
                }
                Ok(())
            }
            Side::Buy => {
                let post =
                    crate::state::options::compute_option_collateral(state, model, projection);
                let purchasing_power =
                    quote_free - state.short.restricted_total() - post.charged_against(&meta.quote);
                if purchasing_power < -quote_cash + fee {
                    return Err(Error::ExecutionRejected(
                        "insufficient quote balance net of option collateral".into(),
                    ));
                }
                Ok(())
            }
        }
    }

    /// Equity balance gate while the short-selling policy is active.
    ///
    /// **Sell**: quantity beyond held inventory (`qty - max(base_free, 0)`) is a short sale
    /// and requires (a) borrow availability from the instrument's [`super::super::BorrowTerms`]
    /// (no entry and no general-collateral fallback fails closed), and (b) free collateral
    /// covering the `reg_t_simple` initial requirement on the post-trade short:
    /// `free_collateral = quote_free - sum(restricted_proceeds) - margin reserved by other
    /// borrow rows` must be at least `initial_pct x (borrowed + newly_short) x px`. The sale
    /// proceeds themselves are excluded from both sides (they become restricted on fill).
    ///
    /// **Buy**: purchasing power is `quote_free - sum(restricted_proceeds) + released`,
    /// where `released` is the pro-rata restricted-proceeds release of the covering portion
    /// (`min(qty, borrowed)`), and must cover notional plus fee. This is what makes
    /// restricted proceeds reduce buying power while still funding covers.
    fn equity_short_policy_check(&self, check: &FillCheck<'_>, quote_cash: Decimal) -> Result<()> {
        let FillCheck {
            state,
            meta,
            instrument,
            side,
            px,
            qty,
            fee,
        } = *check;
        let policy = &self.cfg.short_selling;
        let initial_pct = policy.margin_model.initial_pct();
        let base_free = *state.balances.get(&meta.base).unwrap_or(&Decimal::ZERO);
        let ix = state.registry.index_of(instrument).map(|index| index.0);
        let borrowed = ix.map_or(Decimal::ZERO, |ix| state.short.borrowed_qty(ix));
        match side {
            Side::Sell => {
                let short_qty = qty - base_free.max(Decimal::ZERO);
                if short_qty <= Decimal::ZERO {
                    return Ok(());
                }
                let Some(terms) = policy.terms_for(instrument) else {
                    return Err(Error::ExecutionRejected(format!(
                        "no borrow available for {instrument}"
                    )));
                };
                if let Some(available) = terms.available_qty {
                    if borrowed + short_qty > available {
                        return Err(Error::ExecutionRejected(format!(
                            "borrow availability exhausted for {instrument}: requested {short_qty} with {borrowed} already borrowed, available {available}"
                        )));
                    }
                }
                let free_collateral = state.short_free_collateral(&meta.quote, initial_pct, ix);
                let required = initial_pct * (borrowed + short_qty) * px;
                if free_collateral < required {
                    return Err(Error::ExecutionRejected(format!(
                        "insufficient short-sale collateral for {instrument}: free {free_collateral} < required {required} (reg_t_simple initial {initial_pct})"
                    )));
                }
                Ok(())
            }
            Side::Buy => {
                let restricted_row =
                    ix.map_or(Decimal::ZERO, |ix| state.short.restricted_proceeds(ix));
                let released = if borrowed.is_zero() {
                    Decimal::ZERO
                } else {
                    restricted_row * qty.min(borrowed) / borrowed
                };
                let quote_free = *state.balances.get(&meta.quote).unwrap_or(&Decimal::ZERO);
                let purchasing_power = quote_free - state.short.restricted_total() + released;
                if purchasing_power < -quote_cash + fee {
                    return Err(Error::ExecutionRejected(
                        "insufficient quote balance net of restricted short proceeds".into(),
                    ));
                }
                Ok(())
            }
        }
    }

    /// Spot-regime balance check: buys need free quote for notional plus fee, sells need free base.
    fn spot_check(
        quote_free: Decimal,
        base_free: Decimal,
        side: Side,
        quote_cash: Decimal,
        qty: Decimal,
        fee: Decimal,
    ) -> Result<()> {
        match side {
            Side::Buy if quote_free < -quote_cash + fee => Err(Error::ExecutionRejected(
                "insufficient quote balance".into(),
            )),
            Side::Sell if base_free < qty => {
                Err(Error::ExecutionRejected("insufficient base balance".into()))
            }
            _ => Ok(()),
        }
    }

    /// Margin-regime balance check: fees always settle from free quote (plus realized PnL);
    /// initial margin is due only when the fill opens or grows exposure.
    fn margin_check(
        quote_free: Decimal,
        realized_pnl: Decimal,
        margin_due: Option<Decimal>,
        fee: Decimal,
    ) -> Result<()> {
        match margin_due {
            // Definitions without a rate keep the permissive legacy no-margin behavior
            // (recorded as `margin_check -> no_margin_rate_legacy` in the run's economic
            // models); `economics = "strict"` rejects such rows at config validation, so
            // leverage constraints are enforceable by opting into strict mode.
            None => (quote_free + realized_pnl >= fee)
                .then_some(())
                .ok_or_else(|| {
                    Error::ExecutionRejected("insufficient quote balance for fee".into())
                }),
            Some(required) => (quote_free + realized_pnl >= required + fee)
                .then_some(())
                .ok_or_else(|| Error::ExecutionRejected("insufficient derivative margin".into())),
        }
    }

    /// Append balance adjustment events after a fill (quote spent/received, fee).
    pub(super) fn push_balance_updates_after_fill(
        state: &GlobalState,
        meta: &InstrumentMeta,
        settlement: &FillSettlement,
        fee: Decimal,
        evs: &mut AccountEvents,
    ) {
        let base_free = *state.balances.get(&meta.base).unwrap_or(&Decimal::ZERO);
        let quote_free = *state.balances.get(&meta.quote).unwrap_or(&Decimal::ZERO);
        let (base_delta, quote_delta) = match settlement {
            FillSettlement::Spot {
                quote_cash,
                base_delta,
            } => (*base_delta, *quote_cash - fee),
            FillSettlement::Margin {
                realized_pnl,
                base_delta,
                ..
            } => (*base_delta, *realized_pnl - fee),
        };
        evs.push(AccountEvent::Balance {
            asset: meta.base.clone(),
            free: base_free + base_delta,
        });
        evs.push(AccountEvent::Balance {
            asset: meta.quote.clone(),
            free: quote_free + quote_delta,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use rust_decimal::Decimal;
    use time::OffsetDateTime;

    use crate::events::Error;
    use crate::events::{MarketEvent, OrderIntent};
    use crate::events::{OrderType, Side};
    use crate::execution::{FillEngine, PaperConfig};
    use crate::instrument::InstrumentRegistry;
    use crate::instrument::{Asset, InstrumentId};
    use crate::state::{GlobalState, InstrumentMeta};

    #[test]
    fn market_fill_updates_balances_and_fee() {
        let inst = InstrumentId::new("test", "BTCUSDT");
        let mut instruments = HashMap::new();
        instruments.insert(
            inst.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut balances = HashMap::new();
        balances.insert(Asset("USDT".into()), Decimal::new(10_000, 0));
        let mut st = GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        st.apply_market(&MarketEvent::BookL1 {
            instrument: inst.clone(),
            ts: OffsetDateTime::now_utc(),
            bid: Decimal::new(100, 0),
            ask: Decimal::new(101, 0),
            provenance: None,
        });
        let gw = FillEngine::new(PaperConfig {
            fee_bps: Decimal::from(100u64),
            market_slippage_bps: Decimal::ZERO,
            ..PaperConfig::default()
        });
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let evs = gw.place_market_sync(&st, &intent).unwrap();
        for ev in evs {
            st.apply_account(&ev);
        }
        let quote = *st.balances.get(&Asset("USDT".into())).unwrap();
        assert!(quote < Decimal::new(10_000, 0));
        let base = *st
            .balances
            .get(&Asset("BTC".into()))
            .unwrap_or(&Decimal::ZERO);
        assert_eq!(base, Decimal::ONE);
    }

    #[test]
    fn market_buy_rejects_insufficient_quote() {
        let inst = InstrumentId::new("test", "BTCUSDT");
        let mut instruments = HashMap::new();
        instruments.insert(
            inst.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut balances = HashMap::new();
        balances.insert(Asset("USDT".into()), Decimal::ONE);
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        state.apply_market(&MarketEvent::BookL1 {
            instrument: inst.clone(),
            ts: OffsetDateTime::now_utc(),
            bid: Decimal::new(40_000, 0),
            ask: Decimal::new(40_010, 0),
            provenance: None,
        });
        let gw = FillEngine::new(PaperConfig::default());
        let intent = OrderIntent {
            instrument: inst,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        };
        let err = gw.place_market_sync(&state, &intent).unwrap_err();
        assert!(matches!(err, Error::ExecutionRejected(_)));
    }
}
