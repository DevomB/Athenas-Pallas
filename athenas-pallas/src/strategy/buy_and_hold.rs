//! Built-in buy-on-first-bar strategy.

use rust_decimal::Decimal;

use super::{Strategy, StrategyContext};
use crate::events::{Event, OrderIntent};
use crate::events::{OrderType, Side};
use crate::instrument::InstrumentId;

/// Built-in buy-on-first-bar strategy when no external script is given.
pub struct BuyAndHold {
    instrument: InstrumentId,
    done: bool,
    qty: Decimal,
}

impl BuyAndHold {
    /// Buy `qty` base on the first bar with a price.
    pub fn new(instrument: InstrumentId, qty: Decimal) -> Self {
        Self {
            instrument,
            done: false,
            qty,
        }
    }
}

impl BuyAndHold {
    fn maybe_buy(&mut self, ctx: &StrategyContext, out: &mut Vec<OrderIntent>) {
        if self.done || ctx.state.mid_or_last(&self.instrument).is_none() {
            return;
        }
        self.done = true;
        out.push(OrderIntent {
            instrument: self.instrument.clone(),
            side: Side::Buy,
            order_type: OrderType::Market,
            price: None,
            stop_price: None,
            qty: self.qty,
            client_order_id: None,
            oco_group: None,
            source: crate::events::OrderIntentSource::User,
            time_in_force: crate::events::TimeInForce::Gtc,
            reduce_only: false,
            strategy_id: None,
            leg_group: None,
            net_limit: None,
        });
    }
}

impl Strategy for BuyAndHold {
    fn on_event(&mut self, ctx: &StrategyContext, _event: &Event, out: &mut Vec<OrderIntent>) {
        self.maybe_buy(ctx, out);
    }

    fn on_replay_event(
        &mut self,
        ctx: &StrategyContext<'_>,
        _event: &crate::events::ReplayEvent<'_>,
        out: &mut Vec<OrderIntent>,
    ) {
        self.maybe_buy(ctx, out);
    }

    fn uses_tick_replay(&self) -> bool {
        true
    }
}
