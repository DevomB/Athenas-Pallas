//! Risk checks applied before execution.

use crate::events::OrderIntent;
use crate::events::Result;
use crate::instrument::Asset;
use crate::state::GlobalState;
use rust_decimal::Decimal;

/// Single risk rule.
pub trait RiskCheck: Send + Sync {
    /// Validate intent against current snapshot.
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()>;
}

/// Max absolute position size (base units) per instrument.
#[derive(Clone, Debug)]
pub struct MaxPositionSize {
    /// Instrument.
    pub instrument: crate::instrument::InstrumentId,
    /// Max absolute base position after intent.
    pub max_abs: Decimal,
}

impl RiskCheck for MaxPositionSize {
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        if intent.instrument != self.instrument {
            return Ok(());
        }
        let current = state.position_qty(&self.instrument);
        let sign = match intent.side {
            crate::events::Side::Buy => Decimal::ONE,
            crate::events::Side::Sell => -Decimal::ONE,
        };
        let projected = current + sign * intent.qty;
        if projected.abs() > self.max_abs {
            return Err(crate::events::Error::RiskRejected(format!(
                "position {projected} exceeds max {}",
                self.max_abs
            )));
        }
        Ok(())
    }
}

/// Block all new orders when paused flag is set.
#[derive(Clone, Debug, Default)]
pub struct PauseCheck;

impl RiskCheck for PauseCheck {
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        if intent.source.bypasses_operational_gates() {
            return Ok(());
        }
        if state.paused {
            return Err(crate::events::Error::RiskRejected("engine paused".into()));
        }
        Ok(())
    }
}

/// Block new orders when daily mark-to-market equity loss (UTC day, vs day-start anchor) exceeds limit.
#[derive(Clone, Debug)]
pub struct MaxDailyLossQuote {
    /// Equity denominator asset (must match [`crate::state::GlobalState::daily_risk_quote`]).
    pub quote: Asset,
    /// Maximum allowed drop from day-start equity in `quote` units.
    pub max_loss: Decimal,
}

impl RiskCheck for MaxDailyLossQuote {
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        if intent.source.bypasses_operational_gates() {
            return Ok(());
        }
        let Some((_, day_start_eq)) = state.risk_day_anchor else {
            return Ok(());
        };
        let current = state.mark_equity_quote(&self.quote);
        let loss = day_start_eq - current;
        if loss > self.max_loss {
            return Err(crate::events::Error::RiskRejected(format!(
                "max daily loss exceeded: {loss} {} (limit {})",
                self.quote.0, self.max_loss
            )));
        }
        Ok(())
    }
}

/// Reject reduce-only intents whose fill could increase the absolute position.
///
/// The closable quantity is the current opposite-side exposure minus the remainders of
/// working same-side reduce-only orders, which already claim part of that exposure; an
/// intent asking for more than what is left would grow (or flip) the position.
#[derive(Clone, Debug, Default)]
pub struct ReduceOnlyCheck;

impl RiskCheck for ReduceOnlyCheck {
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        if !intent.reduce_only {
            return Ok(());
        }
        let current = state.position_qty(&intent.instrument);
        let working_same_side: Decimal = state
            .open_orders
            .values()
            .filter(|order| {
                order.instrument == intent.instrument
                    && order.reduce_only
                    && order.side == intent.side
            })
            .map(|order| order.remaining_qty)
            .sum();
        let closable = match intent.side {
            crate::events::Side::Buy => -current - working_same_side,
            crate::events::Side::Sell => current - working_same_side,
        }
        .max(Decimal::ZERO);
        if intent.qty > closable {
            return Err(crate::events::Error::RiskRejected(format!(
                "reduce-only {} {} exceeds closable {closable} (position {current}, working reduce-only {working_same_side})",
                intent.qty, intent.instrument
            )));
        }
        Ok(())
    }
}

/// Block short sales for equity instruments.
#[derive(Clone, Debug, Default)]
pub struct RejectShort;

impl RiskCheck for RejectShort {
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        if intent.side != crate::events::Side::Sell {
            return Ok(());
        }
        let Some(meta) = state.registry.meta_by_id(&intent.instrument) else {
            return Ok(());
        };
        if meta.asset_class != crate::instrument::AssetClass::Equity {
            return Ok(());
        }
        let current = state.position_qty(&intent.instrument);
        if current - intent.qty < Decimal::ZERO {
            return Err(crate::events::Error::RiskRejected(
                "short selling not allowed for equity".into(),
            ));
        }
        Ok(())
    }
}

/// Initial-margin gate for equity short sales when the short-selling policy is enabled
/// (the backtest runner swaps [`RejectShort`] for this check).
///
/// `reg_t_simple`: a sell that would leave the instrument net short must be covered by free
/// collateral at `initial_pct` of the projected short market value, where the projection
/// includes the working same-side (sell) order remainders on the instrument:
/// `projected_short = max(-(position - intent.qty - working_sell_remainders), 0)` and
/// `free_collateral = quote_free - sum(restricted_proceeds) - margin reserved by other
/// borrow rows` (see [`crate::state::GlobalState::short_free_collateral`]). The reference
/// price is the intent limit price, else the current mid/last; an unpriceable short sale
/// fails closed.
#[derive(Clone, Debug)]
pub struct ShortMarginCheck {
    /// Initial margin fraction of the `reg_t_simple` model.
    pub initial_pct: Decimal,
}

impl RiskCheck for ShortMarginCheck {
    fn check(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        if intent.side != crate::events::Side::Sell {
            return Ok(());
        }
        let Some(meta) = state.registry.meta_by_id(&intent.instrument) else {
            return Ok(());
        };
        if meta.asset_class != crate::instrument::AssetClass::Equity {
            return Ok(());
        }
        let current = state.position_qty(&intent.instrument);
        let working_sell: Decimal = state
            .open_orders
            .values()
            .filter(|order| {
                order.instrument == intent.instrument && order.side == crate::events::Side::Sell
            })
            .map(|order| order.remaining_qty)
            .sum();
        let projected_short = (-(current - intent.qty - working_sell)).max(Decimal::ZERO);
        if projected_short.is_zero() {
            return Ok(());
        }
        let Some(price) = intent
            .price
            .or_else(|| state.mid_or_last(&intent.instrument))
        else {
            return Err(crate::events::Error::RiskRejected(format!(
                "short sale {}: no reference price for initial margin check",
                intent.instrument
            )));
        };
        let ix = state.registry.index_of(&intent.instrument).map(|i| i.0);
        let free_collateral = state.short_free_collateral(&meta.quote, self.initial_pct, ix);
        let required = self.initial_pct * projected_short * price;
        if free_collateral < required {
            return Err(crate::events::Error::RiskRejected(format!(
                "short initial margin for {}: required {required} exceeds free collateral {free_collateral} (reg_t_simple initial {}, working sells {working_sell})",
                intent.instrument, self.initial_pct
            )));
        }
        Ok(())
    }
}

/// Ordered risk checks shared by replay and backtest execution.
#[derive(Clone)]
pub struct RiskEngine {
    checks: std::sync::Arc<Vec<Box<dyn RiskCheck + Send + Sync>>>,
    max_positions: Vec<MaxPositionSize>,
    max_daily_loss: Option<MaxDailyLossQuote>,
}

impl Default for RiskEngine {
    fn default() -> Self {
        Self::new(vec![
            Box::new(PauseCheck),
            Box::new(RejectShort),
            Box::new(ReduceOnlyCheck),
        ])
    }
}

impl RiskEngine {
    /// Build an engine from ordered checks.
    pub fn new(checks: Vec<Box<dyn RiskCheck + Send + Sync>>) -> Self {
        Self {
            checks: std::sync::Arc::new(checks),
            max_positions: Vec::new(),
            max_daily_loss: None,
        }
    }

    /// Attach a max-position rule for backtest replay.
    pub fn with_max_position(mut self, rule: MaxPositionSize) -> Self {
        self.max_positions.push(rule);
        self
    }

    /// Attach max daily loss in quote units.
    pub fn with_max_daily_loss(mut self, rule: MaxDailyLossQuote) -> Self {
        self.max_daily_loss = Some(rule);
        self
    }

    /// Validate an order intent against all configured rules.
    #[inline]
    pub fn validate(&self, state: &GlobalState, intent: &OrderIntent) -> Result<()> {
        for check in self.checks.iter() {
            check.check(state, intent)?;
        }
        for rule in &self.max_positions {
            rule.check(state, intent)?;
        }
        if let Some(rule) = &self.max_daily_loss {
            rule.check(state, intent)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::OrderIntentSource;
    use crate::events::{OrderType, Side};
    use crate::instrument::InstrumentRegistry;
    use crate::instrument::{Asset, InstrumentId};
    use std::collections::HashMap;

    #[test]
    fn max_position_rejects() {
        let i = InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            crate::state::InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USDT".into()), Decimal::from(10_000u64));
        let st = GlobalState::new(InstrumentRegistry::from_instruments(inst), bal);
        let rule = MaxPositionSize {
            instrument: i.clone(),
            max_abs: Decimal::ONE,
        };
        let intent = OrderIntent {
            instrument: i,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::from(5u64),
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
        };
        assert!(rule.check(&st, &intent).is_err());
    }

    #[test]
    fn pause_blocks_user_not_flatten() {
        let i = InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            crate::state::InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USDT".into()), Decimal::from(10_000u64));
        let mut st = GlobalState::new(InstrumentRegistry::from_instruments(inst), bal);
        st.paused = true;
        let pause = PauseCheck;
        let mut intent = OrderIntent {
            instrument: i.clone(),
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
        };
        assert!(pause.check(&st, &intent).is_err());
        intent.source = OrderIntentSource::Flatten;
        assert!(pause.check(&st, &intent).is_ok());
    }

    #[test]
    fn reduce_only_cannot_increase_exposure() {
        let i = InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            crate::state::InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let bal = HashMap::from([(Asset("USDT".into()), Decimal::from(10_000u64))]);
        let mut st = GlobalState::new(InstrumentRegistry::from_instruments(inst), bal);
        let ix = st.registry.index_of(&i).unwrap().0;
        st.positions[ix] = Decimal::from(10u64);

        let check = ReduceOnlyCheck;
        let mut intent = OrderIntent {
            instrument: i.clone(),
            side: Side::Sell,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::from(10u64),
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            strategy_id: None,
            time_in_force: crate::events::TimeInForce::Gtc,
            reduce_only: true,
        };
        // Closing the whole long is allowed; one more unit would flip the position.
        assert!(check.check(&st, &intent).is_ok());
        intent.qty = Decimal::from(11u64);
        assert!(check.check(&st, &intent).is_err());
        // Reduce-only buys against a long can only increase exposure.
        intent.side = Side::Buy;
        intent.qty = Decimal::ONE;
        assert!(check.check(&st, &intent).is_err());
        // Non-reduce-only intents pass through untouched.
        intent.reduce_only = false;
        assert!(check.check(&st, &intent).is_ok());
    }

    #[test]
    fn reduce_only_counts_working_same_side_orders() {
        let i = InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            crate::state::InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let bal = HashMap::from([(Asset("USDT".into()), Decimal::from(10_000u64))]);
        let mut st = GlobalState::new(InstrumentRegistry::from_instruments(inst), bal);
        let ix = st.registry.index_of(&i).unwrap().0;
        st.positions[ix] = Decimal::from(10u64);
        // A working reduce-only sell for 6 already claims part of the closable long.
        st.open_orders.apply_order_update(crate::events::OpenOrder {
            id: crate::events::OrderId::from_venue_u64(7),
            instrument: i.clone(),
            side: Side::Sell,
            order_type: OrderType::Limit,
            price: Some(Decimal::from(120u64)),
            stop_price: None,
            remaining_qty: Decimal::from(6u64),
            original_qty: Decimal::from(6u64),
            status: crate::events::OrderStatus::Open,
            client_order_id: None,
            oco_group: None,
            strategy_id: None,
            time_in_force: crate::events::TimeInForce::Gtc,
            reduce_only: true,
            replaces: None,
            placed_at: time::OffsetDateTime::UNIX_EPOCH,
        });

        let check = ReduceOnlyCheck;
        let mut intent = OrderIntent {
            instrument: i,
            side: Side::Sell,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::from(4u64),
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            strategy_id: None,
            time_in_force: crate::events::TimeInForce::Gtc,
            reduce_only: true,
        };
        // 10 long - 6 working reduce-only = 4 closable.
        assert!(check.check(&st, &intent).is_ok());
        intent.qty = Decimal::from(5u64);
        assert!(check.check(&st, &intent).is_err());
    }

    #[test]
    fn max_daily_loss_blocks_after_anchor_drop() {
        let i = InstrumentId::new("test", "BTCUSDT");
        let mut inst = HashMap::new();
        inst.insert(
            i.clone(),
            crate::state::InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut bal = HashMap::new();
        bal.insert(Asset("USDT".into()), Decimal::from(8500u64));
        let mut st = GlobalState::new(InstrumentRegistry::from_instruments(inst), bal);
        st.daily_risk_quote = Some(Asset("USDT".into()));
        st.risk_day_anchor = Some((
            time::OffsetDateTime::now_utc().date(),
            Decimal::from(10_000u64),
        ));

        let rule = MaxDailyLossQuote {
            quote: Asset("USDT".into()),
            max_loss: Decimal::from(1000u64),
        };
        let intent = OrderIntent {
            instrument: i,
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: Decimal::ONE,
            client_order_id: None,
            oco_group: None,
            source: OrderIntentSource::User,
            time_in_force: Default::default(),
            reduce_only: false,
            strategy_id: None,
        };
        assert!(rule.check(&st, &intent).is_err());

        let mut intent_f = intent.clone();
        intent_f.source = OrderIntentSource::Flatten;
        assert!(rule.check(&st, &intent_f).is_ok());
    }
}
