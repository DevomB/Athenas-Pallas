//! DBN record to engine event normalization.

use rust_decimal::Decimal;
use time::OffsetDateTime;

use super::request::DatabentoFetchConfig;
use crate::events::{Error, Result};

pub(super) fn trade_event(
    record: &databento::dbn::TradeMsg,
    cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::Trade {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            price: required_dbn_price(record.price, "trade price")?,
            qty: Decimal::from(record.size),
            provenance: Some(feed_provenance(
                cfg,
                &record.hd,
                record.ts_recv,
                Some(u64::from(record.sequence)),
            )?),
        },
    )))
}

pub(super) fn mbp1_event(
    record: &databento::dbn::Mbp1Msg,
    cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    let level = &record.levels[0];
    let (Some(bid), Some(ask)) = (
        optional_dbn_price(level.bid_px),
        optional_dbn_price(level.ask_px),
    ) else {
        return Ok(None);
    };
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::BookL1 {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            bid,
            ask,
            provenance: Some(feed_provenance(
                cfg,
                &record.hd,
                record.ts_recv,
                Some(u64::from(record.sequence)),
            )?),
        },
    )))
}

pub(super) fn mbp10_event(
    record: &databento::dbn::Mbp10Msg,
    cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    let bids = record
        .levels
        .iter()
        .filter_map(|level| {
            optional_dbn_price(level.bid_px).map(|price| (price, Decimal::from(level.bid_sz)))
        })
        .collect();
    let asks = record
        .levels
        .iter()
        .filter_map(|level| {
            optional_dbn_price(level.ask_px).map(|price| (price, Decimal::from(level.ask_sz)))
        })
        .collect();
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::BookL2Snapshot(crate::events::BookL2Snapshot {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            bids,
            asks,
            provenance: Some(feed_provenance(
                cfg,
                &record.hd,
                record.ts_recv,
                Some(u64::from(record.sequence)),
            )?),
        }),
    )))
}

pub(super) fn mbo_event(
    record: &databento::dbn::MboMsg,
    _cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    let action = record
        .action()
        .map_err(|error| Error::Invalid(format!("malformed Databento mbo action: {error}")))?;
    let side = record
        .side()
        .map_err(|error| Error::Invalid(format!("malformed Databento mbo side: {error}")))?;
    let price = optional_dbn_price(record.price).unwrap_or(Decimal::ZERO);
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::BookMbo(crate::book::MboEvent {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            order_id: record.order_id,
            price,
            size: Decimal::from(record.size),
            action: mbo_action(action),
            side: mbo_side(side),
            sequence: Some(u64::from(record.sequence)),
            flags: mbo_flags(&record.flags),
        }),
    )))
}

fn mbo_action(action: databento::dbn::Action) -> crate::book::MboAction {
    use crate::book::MboAction;
    use databento::dbn::Action;
    match action {
        Action::Add => MboAction::Add,
        Action::Modify => MboAction::Modify,
        Action::Cancel => MboAction::Cancel,
        Action::Clear => MboAction::Clear,
        Action::Trade => MboAction::Trade,
        Action::Fill => MboAction::Fill,
        Action::None => MboAction::None,
    }
}

fn mbo_side(side: databento::dbn::Side) -> Option<crate::book::BookSide> {
    use crate::book::BookSide;
    use databento::dbn::Side as DbnSide;
    match side {
        DbnSide::Bid => Some(BookSide::Bid),
        DbnSide::Ask => Some(BookSide::Ask),
        DbnSide::None => None,
    }
}

fn mbo_flags(flags: &databento::dbn::FlagSet) -> crate::book::MboFlags {
    crate::book::MboFlags {
        snapshot: flags.is_snapshot(),
        last: flags.is_last(),
        maybe_bad_book: flags.is_maybe_bad_book(),
    }
}

pub(super) fn status_event(
    record: &databento::dbn::StatusMsg,
    cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::Status(crate::events::MarketStatusEvent {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            action: record.action,
            reason: record.reason,
            trading_event: record.trading_event,
            is_trading: record.is_trading(),
            is_quoting: record.is_quoting(),
            is_short_sell_restricted: record.is_short_sell_restricted(),
            provenance: feed_provenance(cfg, &record.hd, record.ts_recv, None)?,
        }),
    )))
}

pub(super) fn imbalance_event(
    record: &databento::dbn::ImbalanceMsg,
    cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::AuctionImbalance(crate::events::AuctionImbalanceEvent {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            reference_price: optional_dbn_price(record.ref_price),
            indicative_match_price: optional_dbn_price(record.ind_match_price),
            paired_qty: optional_dbn_qty(record.paired_qty),
            total_imbalance_qty: optional_dbn_qty(record.total_imbalance_qty),
            side: dbn_char(record.side),
            auction_type: dbn_char(record.auction_type),
            auction_status: record.auction_status,
            provenance: feed_provenance(cfg, &record.hd, record.ts_recv, None)?,
        }),
    )))
}

pub(super) fn statistic_event(
    record: &databento::dbn::StatMsg,
    cfg: &DatabentoFetchConfig,
    instrument: &crate::instrument::InstrumentId,
) -> Result<Option<crate::events::Event>> {
    Ok(Some(crate::events::Event::Market(
        crate::events::MarketEvent::Statistic(crate::events::MarketStatisticEvent {
            instrument: instrument.clone(),
            ts: event_timestamp(&record.hd)?,
            ts_ref: optional_dbn_timestamp(record.ts_ref)?,
            stat_type: record.stat_type,
            price: optional_dbn_price(record.price),
            quantity: (record.quantity != databento::dbn::UNDEF_STAT_QUANTITY)
                .then_some(record.quantity),
            update_action: record.update_action,
            provenance: feed_provenance(
                cfg,
                &record.hd,
                record.ts_recv,
                Some(u64::from(record.sequence)),
            )?,
        }),
    )))
}

fn feed_provenance(
    cfg: &DatabentoFetchConfig,
    header: &databento::dbn::RecordHeader,
    ts_recv: u64,
    sequence: Option<u64>,
) -> Result<crate::events::MarketDataProvenance> {
    Ok(crate::events::MarketDataProvenance {
        dataset: cfg.dataset.clone(),
        publisher_id: header.publisher_id,
        instrument_id: header.instrument_id,
        ts_recv: optional_dbn_timestamp(ts_recv)?,
        sequence,
    })
}

fn event_timestamp(header: &databento::dbn::RecordHeader) -> Result<OffsetDateTime> {
    header
        .ts_event()
        .ok_or_else(|| Error::Invalid("malformed Databento event: missing ts_event".into()))
}

fn optional_dbn_timestamp(value: u64) -> Result<Option<OffsetDateTime>> {
    if value == databento::dbn::UNDEF_TIMESTAMP {
        return Ok(None);
    }
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(value))
        .map(Some)
        .map_err(|error| Error::Invalid(format!("malformed Databento timestamp: {error}")))
}

fn required_dbn_price(value: i64, field: &str) -> Result<Decimal> {
    optional_dbn_price(value)
        .ok_or_else(|| Error::Invalid(format!("malformed Databento event: missing {field}")))
}

fn optional_dbn_price(value: i64) -> Option<Decimal> {
    (value != databento::dbn::UNDEF_PRICE)
        .then(|| Decimal::from_i128_with_scale(i128::from(value), 9))
}

fn optional_dbn_qty(value: u32) -> Option<u32> {
    (value != databento::dbn::UNDEF_ORDER_SIZE).then_some(value)
}

fn dbn_char(value: std::os::raw::c_char) -> Option<String> {
    let value = value as u8 as char;
    (!matches!(value, '\0' | '~')).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::databento::schema::DatabentoOhlcvSchema;
    use crate::data::databento::test_util::cfg;

    #[test]
    fn trade_records_map_to_replay_events_with_feed_identity() {
        use databento::dbn::TradeMsg;
        use time::macros::datetime;

        let mut record = TradeMsg::default();
        record.hd.publisher_id = 7;
        record.hd.instrument_id = 99;
        record.hd.ts_event = datetime!(2025-01-02 14:30 UTC).unix_timestamp_nanos() as u64;
        record.ts_recv = datetime!(2025-01-02 14:30:00.000001 UTC).unix_timestamp_nanos() as u64;
        record.price = 6_000_250_000_000;
        record.size = 3;
        record.sequence = 42;
        let mut config = cfg();
        config.dataset = "GLBX.MDP3".into();
        config.schema = DatabentoOhlcvSchema::Trades;
        let instrument = crate::instrument::InstrumentId::new("databento", "ESZ5");

        let crate::events::Event::Market(crate::events::MarketEvent::Trade {
            price,
            qty,
            provenance: Some(provenance),
            ..
        }) = trade_event(&record, &config, &instrument).unwrap().unwrap()
        else {
            panic!("expected normalized trade");
        };
        assert_eq!(price.to_string(), "6000.250000000");
        assert_eq!(qty, Decimal::from(3));
        assert_eq!(provenance.dataset, "GLBX.MDP3");
        assert_eq!(provenance.sequence, Some(42));
    }
}
