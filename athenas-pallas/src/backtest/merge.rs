//! Merge multiple historical sources by event timestamp.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::events::Event;

use crate::series::source::HistoricalSource;

fn event_ts(ev: &Event) -> time::OffsetDateTime {
    // Non-timestamped events sort to the front of the merge rather than reading wall-clock time.
    ev.timestamp().unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}

struct HeapItem {
    ts: time::OffsetDateTime,
    source_ix: usize,
    /// Global arrival sequence, making `(ts, source_ix, arrival_seq)` a total order so ties
    /// can never fall back to heap-internal (arbitrary) ordering.
    arrival_seq: u64,
    event: Event,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.ts == other.ts
            && self.source_ix == other.source_ix
            && self.arrival_seq == other.arrival_seq
    }
}

impl Eq for HeapItem {}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed for the max-heap: earliest timestamp first, then lowest source index,
        // then arrival order within a source.
        other
            .ts
            .cmp(&self.ts)
            .then_with(|| other.source_ix.cmp(&self.source_ix))
            .then_with(|| other.arrival_seq.cmp(&self.arrival_seq))
    }
}

/// K-way merge events from multiple sources ordered by timestamp.
pub struct MergedSources<'a> {
    sources: &'a mut [Box<dyn HistoricalSource>],
    heap: BinaryHeap<HeapItem>,
    next_arrival_seq: u64,
}

impl<'a> MergedSources<'a> {
    /// Build a streaming merger with one pending event per source.
    pub fn new(sources: &'a mut [Box<dyn HistoricalSource>]) -> Self {
        let mut merged = Self {
            sources,
            heap: BinaryHeap::new(),
            next_arrival_seq: 0,
        };
        for ix in 0..merged.sources.len() {
            merged.buffer_next(ix);
        }
        merged
    }

    /// Pull the next event from source `ix` into the heap, stamping its arrival sequence.
    fn buffer_next(&mut self, ix: usize) {
        if let Some(ev) = self.sources[ix].next_event() {
            let ts = event_ts(&ev);
            let arrival_seq = self.next_arrival_seq;
            self.next_arrival_seq += 1;
            self.heap.push(HeapItem {
                ts,
                source_ix: ix,
                arrival_seq,
                event: ev,
            });
        }
    }
}

impl Iterator for MergedSources<'_> {
    type Item = Event;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.heap.pop()?;
        self.buffer_next(item.source_ix);
        Some(item.event)
    }
}

/// Stream events from multiple sources ordered by timestamp.
pub fn merge_sources_iter(sources: &mut [Box<dyn HistoricalSource>]) -> MergedSources<'_> {
    MergedSources::new(sources)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::MarketEvent;
    use crate::instrument::{ExchangeId, Symbol};
    use crate::series::bar::{default_tick_size, BarSeries, BarSeriesSource};
    use std::path::{Path, PathBuf};

    fn source(base: &Path, file: &str, exchange: &str, symbol: &str) -> BarSeriesSource {
        let series = BarSeries::from_csv_path(&base.join(file), default_tick_size()).unwrap();
        BarSeriesSource::new(series, ExchangeId::new(exchange), Symbol::new(symbol))
    }

    #[test]
    fn merge_two_csvs_by_ts() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data");
        let a = source(&base, "BTCUSDT_1d.csv", "test", "BTCUSDT");
        let b = source(&base, "EXAMPLE_1d.csv", "test", "EXAMPLE");
        let mut sources: Vec<Box<dyn HistoricalSource>> = vec![Box::new(a), Box::new(b)];
        let merged: Vec<_> = merge_sources_iter(&mut sources).collect();
        assert!(!merged.is_empty());
        for w in merged.windows(2) {
            let t0 = event_ts(&w[0]);
            let t1 = event_ts(&w[1]);
            assert!(t0 <= t1);
        }
        assert!(merged
            .iter()
            .any(|e| matches!(e, Event::Market(MarketEvent::Bar { .. }))));
    }

    #[test]
    fn equal_timestamp_events_keep_source_order() {
        use crate::events::MarketEvent;
        use crate::instrument::InstrumentId;
        use rust_decimal::Decimal;

        struct VecSource(std::vec::IntoIter<Event>);
        impl HistoricalSource for VecSource {
            fn next_event(&mut self) -> Option<Event> {
                self.0.next()
            }
        }

        let ts = |hour: u8| {
            time::macros::datetime!(2024-01-02 00:00 UTC) + time::Duration::hours(i64::from(hour))
        };
        let bar = |symbol: &str, at: time::OffsetDateTime| {
            Event::Market(MarketEvent::Bar {
                instrument: InstrumentId::new("test", symbol),
                ts: at,
                open: Decimal::ONE,
                high: Decimal::ONE,
                low: Decimal::ONE,
                close: Decimal::ONE,
                volume: Decimal::ONE,
            })
        };
        // Both sources share every timestamp; the lower source index must always win the tie.
        let a =
            VecSource(vec![bar("AAA", ts(0)), bar("AAA", ts(1)), bar("AAA", ts(2))].into_iter());
        let b =
            VecSource(vec![bar("BBB", ts(0)), bar("BBB", ts(1)), bar("BBB", ts(2))].into_iter());
        let mut sources: Vec<Box<dyn HistoricalSource>> = vec![Box::new(a), Box::new(b)];

        let symbols: Vec<String> = merge_sources_iter(&mut sources)
            .map(|event| match event {
                Event::Market(MarketEvent::Bar { instrument, .. }) => instrument.symbol.clone(),
                _ => unreachable!("only bars were supplied"),
            })
            .collect();

        assert_eq!(symbols, ["AAA", "BBB", "AAA", "BBB", "AAA", "BBB"]);
    }

    #[test]
    fn merge_iterator_streams_in_order() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data");
        let a = source(&base, "BTCUSDT_1d.csv", "test", "BTCUSDT");
        let b = source(&base, "EXAMPLE_1d.csv", "test", "EXAMPLE");
        let mut sources: Vec<Box<dyn HistoricalSource>> = vec![Box::new(a), Box::new(b)];
        let mut prev = None;
        let mut count = 0usize;
        for ev in merge_sources_iter(&mut sources) {
            let ts = event_ts(&ev);
            if let Some(prev) = prev {
                assert!(prev <= ts);
            }
            prev = Some(ts);
            count += 1;
        }
        assert!(count > 0);
    }
}
