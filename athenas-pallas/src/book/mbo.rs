//! Reset-aware MBO/L3 reconstruction with the named `void_position` queue model.
//!
//! Reconstructs resting orders from add/modify/cancel/trade/clear events. Snapshot batches,
//! explicit clears, sequence gaps, and `maybe_bad_book` flags wipe the book and void any
//! simulated queue claim. Aggressive fills against a valid book stamp
//! [`VOID_POSITION_SIMULATION_MODEL`] — no FIFO priority is claimed for simulated resting orders.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::ControlFlow;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::events::{Error, Result};
use crate::instrument::InstrumentId;

/// Simulation model label stamped on every L3-simulated fill.
///
/// Queue position for simulated resting orders is treated as unknown (void) after any
/// reset/reconnect/snapshot boundary; aggressive fills only consume reconstructed displayed
/// size and never claim a specific queue rank.
pub const VOID_POSITION_SIMULATION_MODEL: &str = "void_position";

/// Bid or ask side of the book.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookSide {
    /// Bid (buy) resting side.
    Bid,
    /// Ask (sell) resting side.
    Ask,
}

impl BookSide {
    /// Book side an aggressive `taker` order consumes: buys lift asks, sells hit bids.
    pub fn taken_by(taker: crate::events::Side) -> Self {
        match taker {
            crate::events::Side::Buy => Self::Ask,
            crate::events::Side::Sell => Self::Bid,
        }
    }
}

/// Normalized MBO action (Databento-compatible letters).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MboAction {
    /// New resting order.
    Add,
    /// Replace price and/or size of an existing order.
    Modify,
    /// Full or partial cancel.
    Cancel,
    /// Clear all resting orders for the instrument.
    Clear,
    /// Aggressing trade (does not itself remove resting size; paired cancel/fill does).
    Trade,
    /// Fill report that does not mutate the book.
    Fill,
    /// Informational record with no book effect.
    None,
}

/// Quality / framing flags carried on an MBO event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MboFlags {
    /// Record is part of a synthetic or live snapshot replay.
    pub snapshot: bool,
    /// Last record of a venue event (or of a snapshot batch when combined with [`Self::snapshot`]).
    pub last: bool,
    /// Unrecoverable gap detected; book must be reset.
    pub maybe_bad_book: bool,
}

/// One normalized MBO/L3 book event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MboEvent {
    /// Instrument the book belongs to.
    pub instrument: InstrumentId,
    /// Event time.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Venue order id (ignored for clear/trade-only rows).
    pub order_id: u64,
    /// Price (ignored for clear).
    pub price: Decimal,
    /// Size (remaining size on modify; cancel qty on cancel; ignored for clear).
    pub size: Decimal,
    /// Book action.
    pub action: MboAction,
    /// Resting side for add/modify/cancel; aggressor side for trade when known.
    pub side: Option<BookSide>,
    /// Venue sequence when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// Snapshot / gap flags.
    #[serde(default)]
    pub flags: MboFlags,
}

/// One resting order tracked in FIFO order at its price.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestingOrder {
    /// Venue order id.
    pub order_id: u64,
    /// Limit price.
    pub price: Decimal,
    /// Remaining size.
    pub size: Decimal,
    /// Bid or ask.
    pub side: BookSide,
}

/// Reset-aware reconstructed L3 book for a single instrument.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MboBook {
    /// Resting orders by venue id.
    orders: HashMap<u64, RestingOrder>,
    /// Bid price → FIFO order ids (best = highest price).
    bids: BTreeMap<Decimal, VecDeque<u64>>,
    /// Ask price → FIFO order ids (best = lowest price).
    asks: BTreeMap<Decimal, VecDeque<u64>>,
    /// Last accepted sequence number.
    last_sequence: Option<u64>,
    /// True while consuming a snapshot-flagged batch that wiped prior state.
    in_snapshot: bool,
    /// False after a gap/bad-book until a clear or completed snapshot restores trust.
    book_valid: bool,
    /// Simulated queue claims are void until a non-snapshot incremental stream resumes.
    queue_void: bool,
}

impl MboBook {
    /// Empty invalid book (must clear or complete a snapshot before use).
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the reconstructed book may be used for L3 fill simulation.
    pub fn is_valid(&self) -> bool {
        self.book_valid && !self.in_snapshot
    }

    /// Whether simulated resting queue positions are void (unknown).
    pub fn queue_is_void(&self) -> bool {
        self.queue_void || !self.book_valid
    }

    /// Number of resting orders.
    pub fn order_count(&self) -> usize {
        self.orders.len()
    }

    /// Best bid/ask when both sides have size.
    pub fn best_bid_ask(&self) -> Option<(Decimal, Decimal)> {
        let bid = self.best_price(BookSide::Bid)?;
        let ask = self.best_price(BookSide::Ask)?;
        Some((bid, ask))
    }

    /// Best displayed price for one side (max bid / min ask).
    fn best_price(&self, side: BookSide) -> Option<Decimal> {
        match side {
            BookSide::Bid => self.bids.keys().next_back().copied(),
            BookSide::Ask => self.asks.keys().next().copied(),
        }
    }

    /// Mutable FIFO queue for one side at one price, if the level exists.
    fn side_queue_mut(&mut self, side: BookSide, price: Decimal) -> Option<&mut VecDeque<u64>> {
        match side {
            BookSide::Bid => self.bids.get_mut(&price),
            BookSide::Ask => self.asks.get_mut(&price),
        }
    }

    /// Aggregate displayed size per price (best first) for one side.
    pub fn depth(&self, side: BookSide) -> Vec<(Decimal, Decimal)> {
        match side {
            BookSide::Bid => self.depth_levels(self.bids.iter().rev()),
            BookSide::Ask => self.depth_levels(self.asks.iter()),
        }
    }

    fn depth_levels<'a>(
        &'a self,
        levels: impl Iterator<Item = (&'a Decimal, &'a VecDeque<u64>)>,
    ) -> Vec<(Decimal, Decimal)> {
        levels
            .filter_map(|(price, ids)| {
                let size = ids
                    .iter()
                    .filter_map(|id| self.orders.get(id).map(|o| o.size))
                    .sum::<Decimal>();
                (size > Decimal::ZERO).then_some((*price, size))
            })
            .collect()
    }

    /// Aggressive VWAP against reconstructed depth. Stamps [`VOID_POSITION_SIMULATION_MODEL`].
    ///
    /// Returns `(vwap, model_name)`. Rejects when displayed size is insufficient or the book
    /// is not yet valid after a reset.
    pub fn aggressive_vwap(&self, side: BookSide, qty: Decimal) -> Result<(Decimal, &'static str)> {
        if qty <= Decimal::ZERO {
            return Err(Error::Invalid(
                "L3 aggressive fill requires positive qty".into(),
            ));
        }
        if !self.is_valid() {
            return Err(Error::ExecutionRejected(
                "L3 book not valid after reset/reconnect; wait for clear or completed snapshot"
                    .into(),
            ));
        }
        let (remaining, notional) = match side {
            BookSide::Bid => self.walk_depth(self.bids.iter().rev(), qty),
            BookSide::Ask => self.walk_depth(self.asks.iter(), qty),
        };
        if remaining.is_zero() {
            return Ok((notional / qty, VOID_POSITION_SIMULATION_MODEL));
        }
        Err(Error::ExecutionRejected(format!(
            "insufficient displayed L3 liquidity: requested {qty}, available {}",
            qty - remaining
        )))
    }

    fn walk_depth<'a>(
        &'a self,
        levels: impl Iterator<Item = (&'a Decimal, &'a VecDeque<u64>)>,
        qty: Decimal,
    ) -> (Decimal, Decimal) {
        let mut remaining = qty;
        let mut notional = Decimal::ZERO;
        for (price, ids) in levels {
            let available = ids
                .iter()
                .filter_map(|id| self.orders.get(id).map(|order| order.size))
                .sum::<Decimal>();
            let filled = remaining.min(available);
            notional += *price * filled;
            remaining -= filled;
            if remaining.is_zero() {
                break;
            }
        }
        (remaining, notional)
    }

    /// Consume displayed resting size after an aggressive L3 fill (FIFO within each price).
    pub fn consume(&mut self, side: BookSide, qty: Decimal) {
        let mut remaining = qty;
        while remaining > Decimal::ZERO {
            let Some(price) = self.best_price(side) else {
                break;
            };
            self.consume_level(side, price, &mut remaining);
        }
    }

    /// FIFO-consume displayed size within one price level, pruning the level when emptied.
    ///
    /// Always removes an emptied level so the caller's best-price loop advances.
    fn consume_level(&mut self, side: BookSide, price: Decimal, remaining: &mut Decimal) {
        // Borrow the level queue by field so `self.orders` stays independently mutable.
        let ids = match side {
            BookSide::Bid => self.bids.get_mut(&price),
            BookSide::Ask => self.asks.get_mut(&price),
        };
        if let Some(ids) = ids {
            while *remaining > Decimal::ZERO {
                let Some(front) = ids.front().copied() else {
                    break;
                };
                let Some(order) = self.orders.get_mut(&front) else {
                    ids.pop_front();
                    continue;
                };
                let take = (*remaining).min(order.size);
                order.size -= take;
                *remaining -= take;
                if order.size.is_zero() {
                    ids.pop_front();
                    self.orders.remove(&front);
                }
            }
        }
        self.prune_level_if_empty(side, price);
    }

    /// Drop the level's queue when emptied so the caller's best-price loop advances.
    fn prune_level_if_empty(&mut self, side: BookSide, price: Decimal) {
        let empty = self
            .side_queue_mut(side, price)
            .map(|q| q.is_empty())
            .unwrap_or(true);
        if empty {
            match side {
                BookSide::Bid => {
                    self.bids.remove(&price);
                }
                BookSide::Ask => {
                    self.asks.remove(&price);
                }
            }
        }
    }

    /// Apply one MBO event. Handles clear, snapshot framing, and sequence-gap reconnect.
    pub fn apply(&mut self, event: &MboEvent) -> Result<()> {
        if self.gate_bad_book(event).is_break() {
            return Ok(());
        }
        if self.gate_sequence(event).is_break() {
            return Ok(());
        }
        self.begin_snapshot_if_needed(event);

        match event.action {
            MboAction::Clear => {
                self.clear_orders();
                self.in_snapshot = false;
                self.book_valid = true;
                self.queue_void = true;
            }
            MboAction::Add => self.add_order(event)?,
            MboAction::Modify => self.modify_order(event)?,
            MboAction::Cancel => self.cancel_order(event)?,
            MboAction::Trade | MboAction::Fill | MboAction::None => {}
        }

        self.finish_snapshot_or_void_queue(event);
        Ok(())
    }

    /// Invariant: a bad-book record never seeds incremental state.
    ///
    /// Clear and snapshot-flagged records still fall through to rebuild the book.
    fn gate_bad_book(&mut self, event: &MboEvent) -> ControlFlow<()> {
        if event.flags.maybe_bad_book {
            self.invalidate_reconnect("maybe_bad_book");
            // Gap/bad-book records themselves must not seed incremental state.
            if !event.flags.snapshot && event.action != MboAction::Clear {
                if let Some(seq) = event.sequence {
                    self.last_sequence = Some(seq);
                }
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    /// Invariant: a gapped incremental stream is dropped until a clear or snapshot.
    ///
    /// `last_sequence` advances on both the drop path and fall-through.
    fn gate_sequence(&mut self, event: &MboEvent) -> ControlFlow<()> {
        if let Some(seq) = event.sequence {
            if let Some(prev) = self.last_sequence {
                if seq > prev.saturating_add(1) && !event.flags.snapshot && !self.in_snapshot {
                    self.invalidate_reconnect("sequence gap");
                    // Drop the gapped incremental event; wait for clear or snapshot.
                    if event.action != MboAction::Clear {
                        self.last_sequence = Some(seq);
                        return ControlFlow::Break(());
                    }
                }
            }
            self.last_sequence = Some(seq);
        }
        ControlFlow::Continue(())
    }

    /// Invariant: snapshot start wipes prior book state.
    fn begin_snapshot_if_needed(&mut self, event: &MboEvent) {
        if event.flags.snapshot && !self.in_snapshot {
            // Snapshot start: wipe prior state and rebuild from snapshot adds.
            self.clear_orders();
            self.in_snapshot = true;
            self.book_valid = false;
            self.queue_void = true;
        }
    }

    /// Invariant: queue claims stay void after any rebuild.
    fn finish_snapshot_or_void_queue(&mut self, event: &MboEvent) {
        if event.flags.snapshot && event.flags.last {
            self.in_snapshot = false;
            self.book_valid = true;
            // Snapshot rebuild restores book state but keeps simulated queue claims void.
            self.queue_void = true;
        } else if !event.flags.snapshot && self.book_valid && !self.in_snapshot {
            // Incremental stream after a valid book: queue remains void under this model
            // (no simulated resting rank is tracked).
            self.queue_void = true;
        }
    }

    fn invalidate_reconnect(&mut self, _reason: &str) {
        self.clear_orders();
        self.in_snapshot = false;
        self.book_valid = false;
        self.queue_void = true;
        self.last_sequence = None;
    }

    fn clear_orders(&mut self) {
        self.orders.clear();
        self.bids.clear();
        self.asks.clear();
    }

    fn add_order(&mut self, event: &MboEvent) -> Result<()> {
        let side = event
            .side
            .ok_or_else(|| Error::Invalid("MBO add requires a book side".into()))?;
        if event.size <= Decimal::ZERO {
            return Err(Error::Invalid("MBO add requires positive size".into()));
        }
        if self.orders.contains_key(&event.order_id) {
            // Replace in place (some venues re-add after modify).
            self.remove_order(event.order_id);
        }
        let order = RestingOrder {
            order_id: event.order_id,
            price: event.price,
            size: event.size,
            side,
        };
        self.orders.insert(event.order_id, order);
        match side {
            BookSide::Bid => self
                .bids
                .entry(event.price)
                .or_default()
                .push_back(event.order_id),
            BookSide::Ask => self
                .asks
                .entry(event.price)
                .or_default()
                .push_back(event.order_id),
        }
        Ok(())
    }

    fn modify_order(&mut self, event: &MboEvent) -> Result<()> {
        let Some(existing) = self.orders.get(&event.order_id).cloned() else {
            // Modify without prior add during incremental stream after gap → ignore if invalid.
            if !self.book_valid {
                return Ok(());
            }
            return Err(Error::Invalid(format!(
                "MBO modify for unknown order {}",
                event.order_id
            )));
        };
        let side = event.side.unwrap_or(existing.side);
        let price = if event.price > Decimal::ZERO {
            event.price
        } else {
            existing.price
        };
        let size = event.size;
        // O(1) fast path: a same-side/same-price modify to a positive size <= existing keeps
        // queue priority at the SAME index (the venue priority rule), so the former
        // queue_index + remove_order + insert-at-index round trip provably reproduced the
        // original queue — mutate the resting size in place and leave the queue untouched.
        if side == existing.side
            && price == existing.price
            && size > Decimal::ZERO
            && size <= existing.size
        {
            if let Some(order) = self.orders.get_mut(&event.order_id) {
                order.size = size;
            }
            return Ok(());
        }
        self.remove_order(event.order_id);
        if size <= Decimal::ZERO {
            return Ok(());
        }
        let order = RestingOrder {
            order_id: event.order_id,
            price,
            size,
            side,
        };
        self.orders.insert(event.order_id, order);
        // Reaching here means a size increase or price/side change (priority-keeping
        // modifies took the in-place fast path above), which loses queue priority.
        let queue = match side {
            BookSide::Bid => self.bids.entry(price).or_default(),
            BookSide::Ask => self.asks.entry(price).or_default(),
        };
        queue.push_back(event.order_id);
        Ok(())
    }

    fn cancel_order(&mut self, event: &MboEvent) -> Result<()> {
        let Some(existing) = self.orders.get_mut(&event.order_id) else {
            return Ok(());
        };
        if event.size <= Decimal::ZERO || event.size >= existing.size {
            let id = event.order_id;
            self.remove_order(id);
        } else {
            existing.size -= event.size;
        }
        Ok(())
    }

    fn remove_order(&mut self, order_id: u64) {
        let Some(order) = self.orders.remove(&order_id) else {
            return;
        };
        if let Some(q) = self.side_queue_mut(order.side, order.price) {
            if let Some(pos) = q.iter().position(|id| *id == order_id) {
                q.remove(pos);
            }
            if q.is_empty() {
                match order.side {
                    BookSide::Bid => {
                        self.bids.remove(&order.price);
                    }
                    BookSide::Ask => {
                        self.asks.remove(&order.price);
                    }
                }
            }
        }
    }
}

/// Apply an MBO event to a book, creating one if needed.
pub fn apply_mbo_event(book: &mut Option<MboBook>, event: &MboEvent) -> Result<()> {
    let book = book.get_or_insert_with(MboBook::new);
    book.apply(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;

    fn instrument() -> InstrumentId {
        InstrumentId::new("test", "ESM6")
    }

    fn ts(secs: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs)
    }

    fn add(id: u64, side: BookSide, price: i64, size: i64, seq: u64) -> MboEvent {
        MboEvent {
            instrument: instrument(),
            ts: ts(seq as i64),
            order_id: id,
            price: Decimal::from(price),
            size: Decimal::from(size),
            action: MboAction::Add,
            side: Some(side),
            sequence: Some(seq),
            flags: MboFlags::default(),
        }
    }

    fn seed_valid(book: &mut MboBook, seq: u64) {
        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(seq as i64),
            order_id: 0,
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            action: MboAction::Clear,
            side: None,
            sequence: Some(seq),
            flags: MboFlags::default(),
        })
        .unwrap();
    }

    fn modify(id: u64, side: BookSide, price: i64, size: i64, seq: u64) -> MboEvent {
        MboEvent {
            instrument: instrument(),
            ts: ts(seq as i64),
            order_id: id,
            price: Decimal::from(price),
            size: Decimal::from(size),
            action: MboAction::Modify,
            side: Some(side),
            sequence: Some(seq),
            flags: MboFlags::default(),
        }
    }

    /// FIFO order ids at one price level (empty when the level does not exist).
    fn queue_ids(book: &MboBook, side: BookSide, price: i64) -> Vec<u64> {
        let levels = match side {
            BookSide::Bid => &book.bids,
            BookSide::Ask => &book.asks,
        };
        levels
            .get(&Decimal::from(price))
            .map(|q| q.iter().copied().collect())
            .unwrap_or_default()
    }

    #[test]
    fn modify_size_decrease_keeps_queue_position_in_place() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Bid, 100, 5, 2)).unwrap();
        book.apply(&add(2, BookSide::Bid, 100, 7, 3)).unwrap();
        book.apply(&add(3, BookSide::Bid, 100, 9, 4)).unwrap();
        assert_eq!(queue_ids(&book, BookSide::Bid, 100), vec![1, 2, 3]);

        // Middle order decreases size: queue position preserved, size updated.
        book.apply(&modify(2, BookSide::Bid, 100, 4, 5)).unwrap();
        assert_eq!(queue_ids(&book, BookSide::Bid, 100), vec![1, 2, 3]);
        assert_eq!(book.orders.get(&2).unwrap().size, Decimal::from(4));
        assert_eq!(book.orders.get(&2).unwrap().price, Decimal::from(100));
        assert_eq!(book.orders.get(&2).unwrap().side, BookSide::Bid);

        // Aggregate depth reflects the in-place decrease: 5 + 4 + 9 = 18.
        assert_eq!(
            book.depth(BookSide::Bid),
            vec![(Decimal::from(100), Decimal::from(18))]
        );
        assert_eq!(book.order_count(), 3);
    }

    #[test]
    fn modify_equal_size_keeps_queue_position() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Ask, 101, 5, 2)).unwrap();
        book.apply(&add(2, BookSide::Ask, 101, 7, 3)).unwrap();
        book.apply(&add(3, BookSide::Ask, 101, 9, 4)).unwrap();

        book.apply(&modify(2, BookSide::Ask, 101, 7, 5)).unwrap();
        assert_eq!(queue_ids(&book, BookSide::Ask, 101), vec![1, 2, 3]);
        assert_eq!(book.orders.get(&2).unwrap().size, Decimal::from(7));
        assert_eq!(
            book.depth(BookSide::Ask),
            vec![(Decimal::from(101), Decimal::from(21))]
        );
    }

    #[test]
    fn modify_size_increase_loses_queue_priority() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Bid, 100, 5, 2)).unwrap();
        book.apply(&add(2, BookSide::Bid, 100, 7, 3)).unwrap();
        book.apply(&add(3, BookSide::Bid, 100, 9, 4)).unwrap();

        book.apply(&modify(2, BookSide::Bid, 100, 8, 5)).unwrap();
        assert_eq!(queue_ids(&book, BookSide::Bid, 100), vec![1, 3, 2]);
        assert_eq!(book.orders.get(&2).unwrap().size, Decimal::from(8));
        assert_eq!(
            book.depth(BookSide::Bid),
            vec![(Decimal::from(100), Decimal::from(22))]
        );
    }

    #[test]
    fn modify_price_change_moves_level_and_loses_priority() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Bid, 100, 5, 2)).unwrap();
        book.apply(&add(2, BookSide::Bid, 100, 7, 3)).unwrap();
        book.apply(&add(3, BookSide::Bid, 99, 9, 4)).unwrap();

        // Order 2 reprices to 99 (even with a smaller size): joins the back of 99.
        book.apply(&modify(2, BookSide::Bid, 99, 3, 5)).unwrap();
        assert_eq!(queue_ids(&book, BookSide::Bid, 100), vec![1]);
        assert_eq!(queue_ids(&book, BookSide::Bid, 99), vec![3, 2]);
        assert_eq!(book.orders.get(&2).unwrap().price, Decimal::from(99));
        assert_eq!(
            book.depth(BookSide::Bid),
            vec![
                (Decimal::from(100), Decimal::from(5)),
                (Decimal::from(99), Decimal::from(12)),
            ]
        );
    }

    #[test]
    fn modify_to_zero_size_removes_order_and_prunes_level() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Ask, 101, 5, 2)).unwrap();
        book.apply(&modify(1, BookSide::Ask, 101, 0, 3)).unwrap();
        assert_eq!(book.order_count(), 0);
        assert!(queue_ids(&book, BookSide::Ask, 101).is_empty());
        assert!(book.asks.is_empty());
    }

    #[test]
    fn clear_voids_queue_and_wipes_book() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Bid, 100, 5, 2)).unwrap();
        book.apply(&add(2, BookSide::Ask, 101, 5, 3)).unwrap();
        assert_eq!(book.order_count(), 2);
        assert!(book.is_valid());

        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(4),
            order_id: 0,
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            action: MboAction::Clear,
            side: None,
            sequence: Some(4),
            flags: MboFlags::default(),
        })
        .unwrap();

        assert_eq!(book.order_count(), 0);
        assert!(book.is_valid());
        assert!(book.queue_is_void());
    }

    #[test]
    fn snapshot_batch_rebuilds_then_marks_queue_void() {
        let mut book = MboBook::new();
        book.apply(&add(9, BookSide::Bid, 99, 1, 1)).unwrap();

        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(10),
            order_id: 1,
            price: Decimal::from(100),
            size: Decimal::from(2),
            action: MboAction::Add,
            side: Some(BookSide::Bid),
            sequence: Some(10),
            flags: MboFlags {
                snapshot: true,
                last: false,
                maybe_bad_book: false,
            },
        })
        .unwrap();
        assert!(!book.is_valid());
        assert_eq!(book.order_count(), 1); // prior wiped; only snapshot add

        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(11),
            order_id: 2,
            price: Decimal::from(101),
            size: Decimal::from(3),
            action: MboAction::Add,
            side: Some(BookSide::Ask),
            sequence: Some(11),
            flags: MboFlags {
                snapshot: true,
                last: true,
                maybe_bad_book: false,
            },
        })
        .unwrap();

        assert!(book.is_valid());
        assert!(book.queue_is_void());
        assert_eq!(
            book.best_bid_ask(),
            Some((Decimal::from(100), Decimal::from(101)))
        );
        assert_eq!(
            book.depth(BookSide::Ask),
            vec![(Decimal::from(101), Decimal::from(3))]
        );
    }

    #[test]
    fn sequence_gap_invalidates_until_clear() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Bid, 100, 1, 2)).unwrap();
        book.apply(&add(2, BookSide::Ask, 101, 1, 3)).unwrap();
        assert!(book.is_valid());

        // Gap 3 → 5
        book.apply(&add(3, BookSide::Bid, 99, 1, 5)).unwrap();
        assert!(!book.is_valid());
        assert!(book.queue_is_void());
        assert_eq!(book.order_count(), 0);

        book.aggressive_vwap(BookSide::Ask, Decimal::ONE)
            .expect_err("invalid book rejects L3 fills");

        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(6),
            order_id: 0,
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            action: MboAction::Clear,
            side: None,
            sequence: Some(6),
            flags: MboFlags::default(),
        })
        .unwrap();
        book.apply(&add(10, BookSide::Ask, 101, 4, 7)).unwrap();
        assert!(book.is_valid());

        let (vwap, model) = book
            .aggressive_vwap(BookSide::Ask, Decimal::from(2))
            .unwrap();
        assert_eq!(vwap, Decimal::from(101));
        assert_eq!(model, VOID_POSITION_SIMULATION_MODEL);
    }

    #[test]
    fn maybe_bad_book_flag_reconnects() {
        let mut book = MboBook::new();
        seed_valid(&mut book, 1);
        book.apply(&add(1, BookSide::Ask, 101, 2, 2)).unwrap();
        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(3),
            order_id: 0,
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            action: MboAction::None,
            side: None,
            sequence: Some(3),
            flags: MboFlags {
                snapshot: false,
                last: true,
                maybe_bad_book: true,
            },
        })
        .unwrap();
        assert!(!book.is_valid());
        assert_eq!(book.order_count(), 0);
        assert!(book.queue_is_void());
    }

    #[test]
    fn aggressive_vwap_names_void_position_and_walks_fifo() {
        let mut book = MboBook::new();
        book.apply(&MboEvent {
            instrument: instrument(),
            ts: ts(1),
            order_id: 0,
            price: Decimal::ZERO,
            size: Decimal::ZERO,
            action: MboAction::Clear,
            side: None,
            sequence: Some(1),
            flags: MboFlags::default(),
        })
        .unwrap();
        book.apply(&add(1, BookSide::Ask, 101, 1, 2)).unwrap();
        book.apply(&add(2, BookSide::Ask, 102, 2, 3)).unwrap();

        let (vwap, model) = book
            .aggressive_vwap(BookSide::Ask, Decimal::from(2))
            .unwrap();
        // 1@101 + 1@102 → 101.5
        assert_eq!(vwap, Decimal::new(1015, 1));
        assert_eq!(model, VOID_POSITION_SIMULATION_MODEL);

        book.consume(BookSide::Ask, Decimal::from(2));
        assert_eq!(
            book.depth(BookSide::Ask),
            vec![(Decimal::from(102), Decimal::ONE)]
        );
    }
}
