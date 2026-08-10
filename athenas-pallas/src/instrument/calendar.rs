//! Trading session filters for bar replay.

use time::{Date, Month, OffsetDateTime, Weekday};

/// Which session calendar to apply when filtering historical bars.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionFilter {
    /// No filtering (crypto 24/7 default).
    #[default]
    None,
    /// US equity regular trading hours (Mon–Fri 09:30–16:00 America/New_York, NYSE holidays
    /// closed; early closes end at 13:00 ET).
    EquityRth,
    /// FX 24/5 (Sun 17:00 ET open through Fri 17:00 ET close, simplified).
    Forex245,
    /// CME Globex equity-index futures (ES/NQ-style): Sun 18:00–Fri 17:00 ET with a daily
    /// 17:00–18:00 ET maintenance break; major US full closures; early-close days halt 13:00–18:00.
    CmeEquityIndex,
}

impl SessionFilter {
    /// Parse from config string (`none`, `equity_rth`, `forex_245`, `cme_equity_index`).
    pub fn parse(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "equity" | "equity_rth" | "rth" | "nyse" => Self::EquityRth,
            "forex" | "forex_245" | "fx" | "24_5" => Self::Forex245,
            "cme" | "cme_equity" | "cme_equity_index" | "globex_equity" | "es" | "nq" => {
                Self::CmeEquityIndex
            }
            _ => Self::None,
        }
    }
}

/// Whether `ts` falls inside the configured session.
pub fn is_session_open(filter: SessionFilter, ts: OffsetDateTime) -> bool {
    match filter {
        SessionFilter::None => true,
        SessionFilter::EquityRth => equity_rth_open(ts),
        SessionFilter::Forex245 => forex_245_open(ts),
        SessionFilter::CmeEquityIndex => cme_equity_index_open(ts),
    }
}

/// Filter helper for iterators of timestamped rows.
pub fn filter_bar_timestamp(filter: SessionFilter, ts: OffsetDateTime) -> bool {
    is_session_open(filter, ts)
}

fn et_secs(local: OffsetDateTime) -> u32 {
    local.hour() as u32 * 3_600 + local.minute() as u32 * 60 + local.second() as u32
}

fn equity_rth_open(ts: OffsetDateTime) -> bool {
    let local = ts.to_offset(time::macros::offset!(-5));
    match local.weekday() {
        Weekday::Saturday | Weekday::Sunday => return false,
        _ => {}
    }
    if is_us_market_holiday(local.date()) {
        return false;
    }
    let secs = et_secs(local);
    let open = 9 * 3_600 + 30 * 60;
    let close = if is_us_equity_early_close(local.date()) {
        13 * 3_600
    } else {
        16 * 3_600
    };
    secs >= open && secs < close
}

/// True when `date` is a full NYSE market holiday (regular-session close).
///
/// Covers the standard recurring closures with weekend "observed" shifts: New Year's Day, MLK Day,
/// Washington's Birthday, Good Friday, Memorial Day, Juneteenth (2022+), Independence Day, Labor
/// Day, Thanksgiving, and Christmas. One-off closures (e.g. national days of mourning) are not
/// modeled.
pub fn is_us_market_holiday(date: Date) -> bool {
    let year = date.year();

    let fixed_observed = [
        (Month::January, 1u8),
        (Month::July, 4),
        (Month::December, 25),
    ];
    for (m, d) in fixed_observed {
        if let Some(h) = Date::from_calendar_date(year, m, d).ok().map(observed) {
            if h == date {
                return true;
            }
        }
    }

    // Juneteenth became a federal/market holiday in 2022.
    if year >= 2022 {
        if let Some(h) = Date::from_calendar_date(year, Month::June, 19)
            .ok()
            .map(observed)
        {
            if h == date {
                return true;
            }
        }
    }

    let floating = [
        nth_weekday(year, Month::January, Weekday::Monday, 3), // MLK Day
        nth_weekday(year, Month::February, Weekday::Monday, 3), // Washington's Birthday
        last_weekday(year, Month::May, Weekday::Monday),       // Memorial Day
        nth_weekday(year, Month::September, Weekday::Monday, 1), // Labor Day
        nth_weekday(year, Month::November, Weekday::Thursday, 4), // Thanksgiving
        good_friday(year),
    ];
    floating.into_iter().flatten().any(|h| h == date)
}

/// True when NYSE ends the cash equity session at 13:00 ET instead of 16:00 ET.
///
/// Recurring early closes: day before Independence Day (with weekend adjacency rules),
/// Black Friday (day after Thanksgiving), and Christmas Eve when it is a weekday session.
pub fn is_us_equity_early_close(date: Date) -> bool {
    if is_us_market_holiday(date) {
        return false;
    }
    match date.weekday() {
        Weekday::Saturday | Weekday::Sunday => return false,
        _ => {}
    }
    let year = date.year();
    if independence_day_early_close(year) == Some(date) {
        return true;
    }
    if let Some(tg) = nth_weekday(year, Month::November, Weekday::Thursday, 4) {
        if shift_days(tg, 1) == date {
            return true;
        }
    }
    if date.month() == Month::December && date.day() == 24 {
        return true;
    }
    false
}

/// Independence Day early-close date for `year`, if any.
fn independence_day_early_close(year: i32) -> Option<Date> {
    let july3 = Date::from_calendar_date(year, Month::July, 3).ok()?;
    let july4 = Date::from_calendar_date(year, Month::July, 4).ok()?;

    if !matches!(july3.weekday(), Weekday::Saturday | Weekday::Sunday)
        && !is_us_market_holiday(july3)
    {
        return Some(july3);
    }
    // July 4 on Monday → Friday July 1 early close (July 3 is Sunday).
    if july4.weekday() == Weekday::Monday {
        let july1 = Date::from_calendar_date(year, Month::July, 1).ok()?;
        if !is_us_market_holiday(july1) {
            return Some(july1);
        }
    }
    // July 4 on Sunday → Friday July 2 early close (July 3 is Saturday).
    if july4.weekday() == Weekday::Sunday {
        let july2 = Date::from_calendar_date(year, Month::July, 2).ok()?;
        if !matches!(july2.weekday(), Weekday::Saturday | Weekday::Sunday)
            && !is_us_market_holiday(july2)
        {
            return Some(july2);
        }
    }
    None
}

/// CME Globex equity-index products are fully closed on these US dates (observed).
fn is_cme_equity_index_holiday(date: Date) -> bool {
    let year = date.year();
    let closures = [
        Date::from_calendar_date(year, Month::January, 1)
            .ok()
            .map(observed),
        good_friday(year),
        Date::from_calendar_date(year, Month::December, 25)
            .ok()
            .map(observed),
    ];
    closures.into_iter().flatten().any(|h| h == date)
}

/// Daily Globex maintenance break starts 17:00 ET.
const CME_MAINTAIN_START_SECS: u32 = 17 * 3_600;
/// Sessions re-open 18:00 ET (also the Sunday weekend open).
const CME_MAINTAIN_END_SECS: u32 = 18 * 3_600;
/// Early-close days halt equity-index futures at 13:00 ET.
const CME_EARLY_CLOSE_SECS: u32 = 13 * 3_600;

fn cme_equity_index_open(ts: OffsetDateTime) -> bool {
    let local = ts.to_offset(time::macros::offset!(-5));
    let date = local.date();
    let secs = et_secs(local);

    match local.weekday() {
        Weekday::Saturday => false,
        // Weekend open Sunday 18:00 ET.
        Weekday::Sunday => secs >= CME_MAINTAIN_END_SECS,
        Weekday::Friday => cme_friday_open(date, secs),
        _ => cme_mon_thu_open(date, secs),
    }
}

/// Friday ends the trading week: no evening re-open after the 17:00 (or early 13:00) close.
fn cme_friday_open(date: Date, secs: u32) -> bool {
    if is_cme_equity_index_holiday(date) {
        return false;
    }
    if is_us_equity_early_close(date) {
        // Early-close days: trade until 13:00, then closed through weekend.
        return secs < CME_EARLY_CLOSE_SECS;
    }
    secs < CME_MAINTAIN_START_SECS
}

/// Mon–Thu: open except the daily maintenance break; early-close days halt from 13:00 until
/// the 18:00 re-open (skip afternoon + maintenance).
fn cme_mon_thu_open(date: Date, secs: u32) -> bool {
    if is_cme_equity_index_holiday(date) {
        return false;
    }
    if is_us_equity_early_close(date) {
        return !(CME_EARLY_CLOSE_SECS..CME_MAINTAIN_END_SECS).contains(&secs);
    }
    !(CME_MAINTAIN_START_SECS..CME_MAINTAIN_END_SECS).contains(&secs)
}

/// Shift a holiday landing on a weekend to the observed weekday (Sat -> Fri, Sun -> Mon).
fn observed(date: Date) -> Date {
    match date.weekday() {
        Weekday::Saturday => shift_days(date, -1),
        Weekday::Sunday => shift_days(date, 1),
        _ => date,
    }
}

fn shift_days(date: Date, days: i64) -> Date {
    Date::from_julian_day((date.to_julian_day() as i64 + days) as i32).unwrap_or(date)
}

fn nth_weekday(year: i32, month: Month, weekday: Weekday, n: u8) -> Option<Date> {
    let first = Date::from_calendar_date(year, month, 1).ok()?;
    let offset = (weekday.number_days_from_monday() as i64
        - first.weekday().number_days_from_monday() as i64)
        .rem_euclid(7);
    let day = 1 + offset + (n as i64 - 1) * 7;
    Date::from_calendar_date(year, month, day as u8).ok()
}

fn last_weekday(year: i32, month: Month, weekday: Weekday) -> Option<Date> {
    let last = Date::from_calendar_date(year, month, month.length(year)).ok()?;
    let back = (last.weekday().number_days_from_monday() as i64
        - weekday.number_days_from_monday() as i64)
        .rem_euclid(7);
    Some(shift_days(last, -back))
}

/// Good Friday = two days before Easter Sunday (Anonymous Gregorian computus).
fn good_friday(year: i32) -> Option<Date> {
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month_num = (h + l - 7 * m + 114) / 31;
    let day = ((h + l - 7 * m + 114) % 31) + 1;
    let month = Month::try_from(month_num as u8).ok()?;
    let easter = Date::from_calendar_date(year, month, day as u8).ok()?;
    Some(shift_days(easter, -2))
}

fn forex_245_open(ts: OffsetDateTime) -> bool {
    let local = ts.to_offset(time::macros::offset!(-5));
    match local.weekday() {
        Weekday::Saturday => false,
        Weekday::Sunday => {
            let secs = local.hour() as u32 * 3_600 + local.minute() as u32 * 60;
            secs >= 17 * 3_600
        }
        Weekday::Friday => {
            let secs = local.hour() as u32 * 3_600 + local.minute() as u32 * 60;
            secs < 17 * 3_600
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn equity_closed_on_weekend() {
        let sat = datetime!(2024-01-06 12:00:00 -05:00);
        assert!(!equity_rth_open(sat));
    }

    #[test]
    fn equity_open_midday() {
        let tue = datetime!(2024-01-02 11:00:00 -05:00);
        assert!(equity_rth_open(tue));
    }

    #[test]
    fn forex_closed_saturday() {
        let sat = datetime!(2024-01-06 12:00:00 -05:00);
        assert!(!forex_245_open(sat));
    }

    #[test]
    fn christmas_closed() {
        // 2024-12-25 is a Wednesday.
        let xmas = datetime!(2024-12-25 12:00:00 -05:00);
        assert!(!equity_rth_open(xmas));
    }

    #[test]
    fn thanksgiving_2024_closed() {
        // 4th Thursday of November 2024 = Nov 28.
        let turkey = datetime!(2024-11-28 12:00:00 -05:00);
        assert!(!equity_rth_open(turkey));
    }

    #[test]
    fn good_friday_2024_closed() {
        // Easter 2024 = Mar 31, so Good Friday = Mar 29.
        let gf = datetime!(2024-03-29 12:00:00 -05:00);
        assert!(is_us_market_holiday(gf.date()));
    }

    #[test]
    fn independence_day_observed_2026() {
        // 2026-07-04 is a Saturday; observed close is Friday 2026-07-03.
        let observed_fri = datetime!(2026-07-03 12:00:00 -05:00);
        assert!(is_us_market_holiday(observed_fri.date()));
    }

    #[test]
    fn regular_weekday_open() {
        let tue = datetime!(2024-07-02 11:00:00 -05:00);
        assert!(equity_rth_open(tue));
        assert!(!is_us_market_holiday(tue.date()));
    }

    #[test]
    fn black_friday_2024_early_close() {
        // Thanksgiving 2024-11-28 → Black Friday 2024-11-29 early close at 13:00.
        let am = datetime!(2024-11-29 11:00:00 -05:00);
        let pm = datetime!(2024-11-29 14:00:00 -05:00);
        assert!(is_us_equity_early_close(am.date()));
        assert!(equity_rth_open(am));
        assert!(!equity_rth_open(pm));
    }

    #[test]
    fn christmas_eve_2024_early_close() {
        let am = datetime!(2024-12-24 11:00:00 -05:00);
        let pm = datetime!(2024-12-24 14:00:00 -05:00);
        assert!(is_us_equity_early_close(am.date()));
        assert!(equity_rth_open(am));
        assert!(!equity_rth_open(pm));
    }

    #[test]
    fn july3_2024_independence_early_close() {
        let am = datetime!(2024-07-03 11:00:00 -05:00);
        let pm = datetime!(2024-07-03 14:00:00 -05:00);
        assert!(is_us_equity_early_close(am.date()));
        assert!(equity_rth_open(am));
        assert!(!equity_rth_open(pm));
    }

    #[test]
    fn cme_open_sunday_evening() {
        let sun = datetime!(2024-01-07 18:30:00 -05:00);
        assert!(cme_equity_index_open(sun));
        assert!(is_session_open(SessionFilter::CmeEquityIndex, sun));
    }

    #[test]
    fn cme_closed_during_maintenance() {
        let tue = datetime!(2024-01-02 17:30:00 -05:00);
        assert!(!cme_equity_index_open(tue));
    }

    #[test]
    fn cme_closed_christmas() {
        let xmas = datetime!(2024-12-25 12:00:00 -05:00);
        assert!(!cme_equity_index_open(xmas));
    }

    #[test]
    fn cme_early_close_afternoon_halt() {
        // 2024-07-03 Wednesday early close: halt 13:00, Globex re-open 18:00.
        let am = datetime!(2024-07-03 11:00:00 -05:00);
        let aft = datetime!(2024-07-03 14:00:00 -05:00);
        let eve = datetime!(2024-07-03 18:30:00 -05:00);
        assert!(cme_equity_index_open(am));
        assert!(!cme_equity_index_open(aft));
        assert!(cme_equity_index_open(eve));
    }

    #[test]
    fn cme_friday_early_close_ends_week() {
        // Black Friday: no evening re-open; week already ended at 13:00.
        let aft = datetime!(2024-11-29 14:00:00 -05:00);
        let eve = datetime!(2024-11-29 18:30:00 -05:00);
        assert!(!cme_equity_index_open(aft));
        assert!(!cme_equity_index_open(eve));
    }

    #[test]
    fn parse_cme_aliases() {
        assert_eq!(
            SessionFilter::parse("cme_equity_index"),
            SessionFilter::CmeEquityIndex
        );
        assert_eq!(SessionFilter::parse("es"), SessionFilter::CmeEquityIndex);
    }
}
