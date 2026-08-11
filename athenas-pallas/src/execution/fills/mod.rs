//! Sync fill simulation for backtest replay. local balances and simple touch / last-trade fill rules.
//!
//! Every order enters, rests, and fills through exactly one dispatch path per
//! [`OrderType`]: the placement entry points handle immediate execution, and the
//! resting-poll family re-evaluates working orders against fresh market data.

mod price_discovery;
mod quantize;
mod settlement;
mod transitions;

use std::sync::Arc;

use super::{apply_slippage, AccountEvents};
use super::{
    FeeSchedule, FillModel, LiquidityRole, OcoTrigger, ParticipationModel, TouchCrossFillModel,
};
use crate::events::{AccountEvent, OrderIntent};
use crate::events::{Error, Result};
use crate::events::{OpenOrder, OrderId, OrderStatus, OrderType, Side, TimeInForce};
use crate::state::{GlobalState, InstrumentMeta};
use rust_decimal::Decimal;
use smallvec::smallvec;

/// Paper trading gateway configuration.
#[derive(Clone)]
pub struct PaperConfig {
    /// Fee in basis points when [`Self::fee_schedule`] is `None`.
    pub fee_bps: Decimal,
    /// Market order slippage in bps applied to mid/last.
    pub market_slippage_bps: Decimal,
    /// Limit crossing model.
    pub fill_model: Arc<dyn FillModel>,
    /// Named deterministic fee schedule reported on every fill.
    pub fee_schedule: Option<FeeSchedule>,
    /// Named volume/participation cap reported on every fill.
    pub participation: ParticipationModel,
    /// When OCO sibling cancellation fires (full fill by default).
    pub oco_trigger: OcoTrigger,
    /// Equity short-selling policy (disabled by default; see
    /// [`crate::execution::ShortSellingPolicy`]).
    pub short_selling: super::ShortSellingPolicy,
    /// Listed-option run policies (short-option margin, multi-leg; see
    /// [`crate::execution::OptionsPolicy`]).
    pub options: super::OptionsPolicy,
}

impl std::fmt::Debug for PaperConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaperConfig")
            .field("fee_bps", &self.fee_bps)
            .field("market_slippage_bps", &self.market_slippage_bps)
            .field("fill_model", &self.fill_model.name())
            .field(
                "fee_schedule",
                &self
                    .fee_schedule
                    .as_ref()
                    .map_or("flat_bps", FeeSchedule::name),
            )
            .field("participation", &self.participation.name())
            .field("oco_trigger", &self.oco_trigger.name())
            .field(
                "short_selling",
                &if self.short_selling.enabled {
                    self.short_selling.margin_model.name()
                } else {
                    "disabled"
                },
            )
            .finish()
    }
}

impl Default for PaperConfig {
    fn default() -> Self {
        let fee_bps = Decimal::from(10u64);
        Self {
            fee_bps,
            market_slippage_bps: Decimal::from(5u64),
            fill_model: Arc::new(TouchCrossFillModel),
            fee_schedule: None,
            participation: ParticipationModel::Unlimited,
            oco_trigger: OcoTrigger::FullFill,
            short_selling: super::ShortSellingPolicy::default(),
            options: super::OptionsPolicy::default(),
        }
    }
}

/// Sync fill engine for backtest and simulation gateways.
pub struct FillEngine {
    cfg: PaperConfig,
    fee_schedule: FeeSchedule,
    /// 1-based deterministic order-id sequence shared by every placement path.
    ///
    /// Replay is single-threaded by design; the atomic only satisfies the
    /// [`SyncExecutionGateway`](super::SyncExecutionGateway) `Sync` bound through `&self`
    /// placement methods, so `Relaxed` ordering is sufficient.
    next_order_seq: std::sync::atomic::AtomicU64,
}

impl Clone for FillEngine {
    fn clone(&self) -> Self {
        Self {
            cfg: self.cfg.clone(),
            fee_schedule: self.fee_schedule.clone(),
            next_order_seq: std::sync::atomic::AtomicU64::new(
                self.next_order_seq
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
        }
    }
}

impl FillEngine {
    /// New paper gateway.
    pub fn new(cfg: PaperConfig) -> Self {
        let fee_schedule = cfg
            .fee_schedule
            .clone()
            .unwrap_or_else(|| FeeSchedule::flat_bps(cfg.fee_bps));
        Self {
            cfg,
            fee_schedule,
            next_order_seq: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Next deterministic order id from the placement sequence.
    fn next_order_id(&self) -> OrderId {
        OrderId::from_venue_u64(
            self.next_order_seq
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn meta<'a>(
        state: &'a GlobalState,
        inst: &crate::instrument::InstrumentId,
    ) -> Result<&'a InstrumentMeta> {
        state
            .registry
            .meta_by_id(inst)
            .ok_or_else(|| Error::Invalid("unknown instrument".into()))
    }

    /// Reject placement on an expired option or dated-futures row: one cheap compare per
    /// placement (`option_expiry_ts`/`future_expiry_ts` are `None` for every other row).
    fn reject_if_expired(state: &GlobalState, meta: &InstrumentMeta) -> Result<()> {
        if let Some(expiry_ts) = meta.option_expiry_ts.or(meta.future_expiry_ts) {
            if Self::placement_ts(state) >= expiry_ts {
                return Err(Error::ExecutionRejected(format!(
                    "instrument expired {expiry_ts}"
                )));
            }
        }
        Ok(())
    }

    fn bar_high_low(
        state: &GlobalState,
        inst: &crate::instrument::InstrumentId,
    ) -> Option<(Decimal, Decimal)> {
        let ix = state.registry.index_of(inst)?.0;
        let high = state.bar_high.get(ix).and_then(|c| *c)?;
        let low = state.bar_low.get(ix).and_then(|c| *c)?;
        Some((high, low))
    }

    fn l1_bid_ask(
        state: &GlobalState,
        inst: &crate::instrument::InstrumentId,
    ) -> Option<(Decimal, Decimal)> {
        let ix = state.registry.index_of(inst)?.0;
        state
            .l1
            .get(ix)
            .and_then(|cell| *cell)
            .map(|(_, bid, ask)| (bid, ask))
    }

    /// Sync limit placement (backtest hot path).
    pub(crate) fn place_limit_sync(
        &self,
        state: &GlobalState,
        intent: &OrderIntent,
    ) -> Result<AccountEvents> {
        if intent.order_type != OrderType::Limit {
            return Err(Error::Invalid("place_limit requires limit intent".into()));
        }
        let meta = Self::meta(state, &intent.instrument)?;
        Self::reject_if_expired(state, meta)?;
        let (qty, price, _) =
            Self::normalize_order(meta, intent.qty, intent.price, intent.stop_price)?;
        let price = price.ok_or_else(|| Error::Invalid("limit needs price".into()))?;
        let id = self.next_order_id();
        let o = Self::build_open(
            id,
            intent,
            qty,
            Some(price),
            None,
            OrderType::Limit,
            Self::placement_ts(state),
        );

        if let Some((bid, ask)) = Self::l1_bid_ask(state, &intent.instrument) {
            if let Some(px) =
                Self::crossing_limit(self.cfg.fill_model.as_ref(), intent.side, price, bid, ask)
            {
                if let Some(rejection) = self.fok_precheck(state, meta, &o, qty) {
                    return Ok(rejection);
                }
                let mut evs =
                    self.emit_fill_events(state, &o, meta, px, qty, LiquidityRole::Taker)?;
                if o.time_in_force == TimeInForce::Ioc {
                    Self::cancel_immediate_remainder(&mut evs);
                }
                return Ok(evs);
            }
        }

        Ok(self.place_or_kill(state, &o))
    }

    /// Sync market placement.
    pub(crate) fn place_market_sync(
        &self,
        state: &GlobalState,
        intent: &OrderIntent,
    ) -> Result<AccountEvents> {
        let meta = Self::meta(state, &intent.instrument)?;
        Self::reject_if_expired(state, meta)?;
        let (qty, _, _) = Self::normalize_order(meta, intent.qty, intent.price, intent.stop_price)?;
        let id = self.next_order_id();
        let o = Self::build_open(
            id,
            intent,
            qty,
            None,
            None,
            OrderType::Market,
            Self::placement_ts(state),
        );
        if let Some(rejection) = self.fok_precheck(state, meta, &o, qty) {
            return Ok(rejection);
        }
        // Cap before pricing: the L2/L3 VWAP reference and the displayed-liquidity check must
        // see the executable quantity, not the requested one.
        let fill_qty = self.apply_participation(state, &intent.instrument, meta, qty)?;
        let (reference, simulation_model) = if let Some((reference, model)) =
            Self::l3_market_reference(state, &intent.instrument, intent.side, fill_qty)?
        {
            (reference, model)
        } else if let Some(reference) =
            Self::l2_market_reference(state, &intent.instrument, intent.side, fill_qty)?
        {
            (reference, "l2")
        } else {
            (
                Self::market_reference(state, &intent.instrument, intent.side)
                    .ok_or_else(|| Error::Invalid("no mid/last for market order".into()))?,
                if Self::l1_bid_ask(state, &intent.instrument).is_some() {
                    "bbo"
                } else {
                    "last"
                },
            )
        };
        let px = apply_slippage(intent.side, reference, self.cfg.market_slippage_bps);
        let mut evs = self.emit_fill_events_with_model(
            state,
            &o,
            meta,
            px,
            fill_qty,
            (Some(simulation_model), LiquidityRole::Taker),
        )?;
        // `participation_remainder = cancel_market_carry_resting`: a capped market order fills
        // the capped quantity and its remainder cancels explicitly (resting orders instead
        // carry their remainder to later bars).
        Self::cancel_immediate_remainder(&mut evs);
        Ok(evs)
    }

    /// Sync cancel.
    pub(crate) fn cancel_sync(
        &self,
        state: &GlobalState,
        order_id: OrderId,
    ) -> Result<AccountEvents> {
        let o = state
            .open_orders
            .get(&order_id)
            .cloned()
            .ok_or_else(|| Error::Invalid("unknown order".into()))?;
        let mut c = o;
        c.status = OrderStatus::Canceled;
        c.remaining_qty = Decimal::ZERO;
        Ok(smallvec![Self::emit_order_update(&c)])
    }

    /// Sync cancel all.
    pub(crate) fn cancel_all_sync(&self, state: &GlobalState) -> Result<AccountEvents> {
        let mut out = AccountEvents::new();
        for o in state.open_orders.values() {
            let mut c = o.clone();
            c.status = OrderStatus::Canceled;
            c.remaining_qty = Decimal::ZERO;
            out.push(Self::emit_order_update(&c));
        }
        Ok(out)
    }

    /// Cancel `order_id` and place `intent` as its successor in one atomic step.
    ///
    /// The successor takes the next id from the deterministic placement sequence and carries
    /// `replaces` lineage back to the canceled order on its order updates.
    pub(crate) fn replace_sync(
        &self,
        state: &GlobalState,
        order_id: OrderId,
        intent: &OrderIntent,
    ) -> Result<AccountEvents> {
        let old = state
            .open_orders
            .get(&order_id)
            .cloned()
            .ok_or_else(|| Error::Invalid("unknown order".into()))?;
        let mut canceled = old.clone();
        canceled.status = OrderStatus::Canceled;
        canceled.remaining_qty = Decimal::ZERO;
        let mut evs: AccountEvents = smallvec![Self::emit_order_update(&canceled)];
        let mut placed = match intent.order_type {
            OrderType::Limit => self.place_limit_sync(state, intent)?,
            OrderType::Market => self.place_market_sync(state, intent)?,
            OrderType::StopMarket => self.place_stop_market_sync(state, intent)?,
            OrderType::StopLimit => self.place_stop_limit_sync(state, intent)?,
        };
        Self::stamp_replaces(&mut placed, &old.id);
        evs.extend(placed);
        Ok(evs)
    }

    /// Stamp cancel/replace lineage onto the successor's own order updates.
    ///
    /// Placement results always lead with the placed order's update (see
    /// [`Self::emit_fill_events_with_model`]), so the first update identifies the successor.
    fn stamp_replaces(events: &mut AccountEvents, predecessor: &OrderId) {
        let successor = events.iter().find_map(|event| match event {
            AccountEvent::OrderUpdate { id, .. } => Some(id.clone()),
            _ => None,
        });
        let Some(successor) = successor else {
            return;
        };
        for event in events.iter_mut() {
            if let AccountEvent::OrderUpdate { id, replaces, .. } = event {
                if *id == successor {
                    *replaces = Some(predecessor.clone());
                }
            }
        }
    }

    /// Events for an order that did not execute at placement: GTC/Day rest, IOC cancels with
    /// the whole quantity as the unfilled remainder, FOK rejects.
    fn place_or_kill(&self, state: &GlobalState, o: &OpenOrder) -> AccountEvents {
        match o.time_in_force {
            TimeInForce::Gtc | TimeInForce::Day => smallvec![Self::emit_order_update(o)],
            TimeInForce::Ioc => {
                let mut canceled = o.clone();
                canceled.status = OrderStatus::Canceled;
                smallvec![Self::emit_order_update(&canceled)]
            }
            TimeInForce::Fok => {
                let mut out = AccountEvents::new();
                Self::reject_resting_order(
                    state,
                    o,
                    &Error::ExecutionRejected("fok order not immediately fillable".into()),
                    &mut out,
                );
                out
            }
        }
    }

    /// FOK pre-check: the full quantity must be immediately fillable under the participation
    /// cap. Returns whole-order rejection events when it is not (no partial execution).
    fn fok_precheck(
        &self,
        state: &GlobalState,
        meta: &InstrumentMeta,
        o: &OpenOrder,
        qty: Decimal,
    ) -> Option<AccountEvents> {
        if o.time_in_force != TimeInForce::Fok {
            return None;
        }
        let shortfall = match self.apply_participation(state, &o.instrument, meta, qty) {
            Ok(fillable) if fillable >= qty => None,
            Ok(fillable) => Some(Error::ExecutionRejected(format!(
                "fok requires full quantity: only {fillable} of {qty} fillable under participation cap"
            ))),
            Err(error) => Some(error),
        }?;
        let mut out = AccountEvents::new();
        Self::reject_resting_order(state, o, &shortfall, &mut out);
        Some(out)
    }

    /// Sync stop-market placement (rests until bar high/low crosses trigger).
    pub(crate) fn place_stop_market_sync(
        &self,
        state: &GlobalState,
        intent: &OrderIntent,
    ) -> Result<AccountEvents> {
        if intent.order_type != OrderType::StopMarket {
            return Err(Error::Invalid(
                "place_stop_market requires StopMarket".into(),
            ));
        }
        let meta = Self::meta(state, &intent.instrument)?;
        Self::reject_if_expired(state, meta)?;
        let stop = intent
            .stop_price
            .or(intent.price)
            .ok_or_else(|| Error::Invalid("stop market needs stop_price".into()))?;
        let (qty, _, stop_price) =
            Self::normalize_order(meta, intent.qty, intent.price, Some(stop))?;
        let stop_price = stop_price.unwrap();
        let id = self.next_order_id();
        let o = Self::build_open(
            id,
            intent,
            qty,
            None,
            Some(stop_price),
            OrderType::StopMarket,
            Self::placement_ts(state),
        );

        if let Some((high, low)) = Self::bar_high_low(state, &intent.instrument) {
            if Self::stop_triggered(intent.side, stop_price, high, low) {
                if let Some(rejection) = self.fok_precheck(state, meta, &o, qty) {
                    return Ok(rejection);
                }
                let reference = Self::market_reference(state, &intent.instrument, intent.side)
                    .ok_or_else(|| Error::Invalid("no mid for stop market fill".into()))?;
                let px = apply_slippage(intent.side, reference, self.cfg.market_slippage_bps);
                let mut evs =
                    self.emit_fill_events(state, &o, meta, px, qty, LiquidityRole::Taker)?;
                if o.time_in_force == TimeInForce::Ioc {
                    Self::cancel_immediate_remainder(&mut evs);
                }
                return Ok(evs);
            }
        }

        Ok(self.place_or_kill(state, &o))
    }

    /// Sync stop-limit placement.
    pub(crate) fn place_stop_limit_sync(
        &self,
        state: &GlobalState,
        intent: &OrderIntent,
    ) -> Result<AccountEvents> {
        if intent.order_type != OrderType::StopLimit {
            return Err(Error::Invalid("place_stop_limit requires StopLimit".into()));
        }
        let meta = Self::meta(state, &intent.instrument)?;
        Self::reject_if_expired(state, meta)?;
        let limit = intent
            .price
            .ok_or_else(|| Error::Invalid("stop limit needs limit price".into()))?;
        let stop = intent
            .stop_price
            .ok_or_else(|| Error::Invalid("stop limit needs stop_price".into()))?;
        let (qty, price, stop_price) =
            Self::normalize_order(meta, intent.qty, Some(limit), Some(stop))?;
        let price = price.unwrap();
        let stop_price = stop_price.unwrap();
        let id = self.next_order_id();
        let o = Self::build_open(
            id,
            intent,
            qty,
            Some(price),
            Some(stop_price),
            OrderType::StopLimit,
            Self::placement_ts(state),
        );

        if let Some((high, low)) = Self::bar_high_low(state, &intent.instrument) {
            if Self::stop_triggered(intent.side, stop_price, high, low) {
                if let Some((bid, ask)) = Self::l1_bid_ask(state, &intent.instrument) {
                    if let Some(px) = Self::crossing_limit(
                        self.cfg.fill_model.as_ref(),
                        intent.side,
                        price,
                        bid,
                        ask,
                    ) {
                        if let Some(rejection) = self.fok_precheck(state, meta, &o, qty) {
                            return Ok(rejection);
                        }
                        let mut evs =
                            self.emit_fill_events(state, &o, meta, px, qty, LiquidityRole::Taker)?;
                        if o.time_in_force == TimeInForce::Ioc {
                            Self::cancel_immediate_remainder(&mut evs);
                        }
                        return Ok(evs);
                    }
                }
            }
        }

        Ok(self.place_or_kill(state, &o))
    }

    /// Evaluate one resting order against current market data, appending any resulting fill events.
    ///
    /// Shared by the full-book and instrument-scoped pollers so both apply identical fill rules
    /// (limit cross via the configured [`crate::execution::FillModel`], stop trigger on bar
    /// high/low, then market/limit execution price).
    fn try_fill_resting(&self, state: &GlobalState, o: &OpenOrder, out: &mut AccountEvents) {
        let (price, role) = match o.order_type {
            OrderType::Limit => (self.resting_limit_price(state, o), LiquidityRole::Maker),
            OrderType::StopMarket => (
                self.resting_stop_market_price(state, o),
                LiquidityRole::Taker,
            ),
            OrderType::StopLimit => (
                self.resting_stop_limit_price(state, o),
                LiquidityRole::Taker,
            ),
            OrderType::Market => (None, LiquidityRole::Taker),
        };
        let (Ok(meta), Some(price)) = (Self::meta(state, &o.instrument), price) else {
            return;
        };
        match self.emit_fill_events(state, o, meta, price, o.remaining_qty, role) {
            Ok(events) => out.extend(events),
            Err(error) => Self::reject_resting_order(state, o, &error, out),
        }
    }

    fn resting_limit_price(&self, state: &GlobalState, order: &OpenOrder) -> Option<Decimal> {
        let limit = order.price?;
        let bar_touch =
            Self::bar_high_low(state, &order.instrument).and_then(|(high, low)| match order.side {
                Side::Buy if low <= limit => Some(limit),
                Side::Sell if high >= limit => Some(limit),
                _ => None,
            });
        bar_touch.or_else(|| {
            Self::l1_bid_ask(state, &order.instrument).and_then(|(bid, ask)| {
                Self::crossing_limit(self.cfg.fill_model.as_ref(), order.side, limit, bid, ask)
            })
        })
    }

    fn resting_stop_market_price(&self, state: &GlobalState, order: &OpenOrder) -> Option<Decimal> {
        let stop = order.stop_price?;
        let (high, low) = Self::bar_high_low(state, &order.instrument)?;
        if !Self::stop_triggered(order.side, stop, high, low) {
            return None;
        }
        let reference = Self::market_reference(state, &order.instrument, order.side)?;
        Some(apply_slippage(
            order.side,
            reference,
            self.cfg.market_slippage_bps,
        ))
    }

    fn resting_stop_limit_price(&self, state: &GlobalState, order: &OpenOrder) -> Option<Decimal> {
        let stop = order.stop_price?;
        let limit = order.price?;
        let (high, low) = Self::bar_high_low(state, &order.instrument)?;
        if !Self::stop_triggered(order.side, stop, high, low) {
            return None;
        }
        let (bid, ask) = Self::l1_bid_ask(state, &order.instrument)?;
        Self::crossing_limit(self.cfg.fill_model.as_ref(), order.side, limit, bid, ask)
    }

    /// Sync passive limit fills after market data, scanning the whole book.
    pub(crate) fn poll_after_market_sync(&self, state: &GlobalState) -> Result<AccountEvents> {
        let mut out = AccountEvents::new();
        for instrument in state.open_orders.instruments_with_orders() {
            self.poll_instrument_into(state, instrument, &mut out)?;
        }
        Ok(out)
    }

    /// Sync passive fills restricted to the instrument that just ticked.
    pub(crate) fn poll_after_market_instrument_sync(
        &self,
        state: &GlobalState,
        instrument: &crate::instrument::InstrumentId,
    ) -> Result<AccountEvents> {
        let mut out = AccountEvents::new();
        self.poll_instrument_into(state, instrument, &mut out)?;
        Ok(out)
    }

    fn poll_instrument_into(
        &self,
        state: &GlobalState,
        instrument: &crate::instrument::InstrumentId,
        out: &mut AccountEvents,
    ) -> Result<()> {
        let (mut bid, mut ask) = match Self::l1_bid_ask(state, instrument) {
            Some((b, a)) => (Some(b), Some(a)),
            None => (None, None),
        };
        let (high, low) = match Self::bar_high_low(state, instrument) {
            Some((h, l)) => (Some(h), Some(l)),
            None => (None, None),
        };
        // Bar limits are eligible on an intrabar touch even when the completed close is elsewhere.
        bid = high.or(bid);
        ask = low.or(ask);
        let mut candidate_ids = crate::state::oms::OrderIdBuffer::new();
        state
            .open_orders
            .pollable_ids_into(instrument, bid, ask, high, low, &mut candidate_ids);
        let mut filled_oco_groups = rustc_hash::FxHashSet::default();
        for id in &candidate_ids {
            if let Some(o) = state.open_orders.get(id) {
                self.poll_candidate(state, o, &mut filled_oco_groups, out);
            }
        }
        Ok(())
    }

    /// Evaluate one pollable order, skipping it (and marking its group) per OCO semantics.
    fn poll_candidate(
        &self,
        state: &GlobalState,
        o: &OpenOrder,
        filled_oco_groups: &mut rustc_hash::FxHashSet<String>,
        out: &mut AccountEvents,
    ) {
        if o.oco_group
            .as_ref()
            .is_some_and(|group| filled_oco_groups.contains(group))
        {
            return;
        }
        let before = out.len();
        self.try_fill_resting(state, o, out);
        let had_fill = out[before..]
            .iter()
            .any(|event| matches!(event, AccountEvent::Fill { .. }));
        // Mark the group only when this fill's status triggers OCO cancellation under the
        // configured policy (a partial fill under `full_fill` leaves siblings working).
        let status = out[before..].iter().find_map(|event| match event {
            AccountEvent::OrderUpdate { id, status, .. } if *id == o.id => Some(*status),
            _ => None,
        });
        if had_fill && status.is_some_and(|status| self.oco_cancellation_due(status)) {
            if let Some(group) = &o.oco_group {
                filled_oco_groups.insert(group.clone());
            }
        }
    }
}

#[cfg(test)]
pub(super) mod test_util {
    use std::collections::HashMap;

    use rust_decimal::Decimal;
    use time::OffsetDateTime;

    use crate::events::MarketEvent;
    use crate::instrument::InstrumentRegistry;
    use crate::instrument::{Asset, InstrumentId};
    use crate::state::{GlobalState, InstrumentMeta};

    pub(super) fn setup_l1(bid: Decimal, ask: Decimal) -> (GlobalState, InstrumentId) {
        let inst = InstrumentId::new("test", "BTCUSDT");
        let mut instruments = HashMap::new();
        instruments.insert(
            inst.clone(),
            InstrumentMeta::spot(Asset("BTC".into()), Asset("USDT".into())),
        );
        let mut balances = HashMap::new();
        balances.insert(Asset("USDT".into()), Decimal::new(10_000, 0));
        let mut state =
            GlobalState::new(InstrumentRegistry::from_instruments(instruments), balances);
        state.apply_market(&MarketEvent::BookL1 {
            instrument: inst.clone(),
            ts: OffsetDateTime::now_utc(),
            bid,
            ask,
            provenance: None,
        });
        (state, inst)
    }
}
