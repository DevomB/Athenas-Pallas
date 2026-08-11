//! Shared `ts,value` CSV series reading.
//!
//! One reader owns the on-disk convention for timestamped scalar series (analytics
//! rate/dividend/vol inputs, perp funding rates, FX financing rates): one `ts,value` row
//! per line, an optional `ts,value` header, timestamps as RFC 3339 or bare `YYYY-MM-DD`
//! dates read as midnight UTC, rows sorted ascending after load. Consumers resolve a
//! series with [`last_at_or_before`] — the LAST observation at-or-before an instant — so
//! lookahead is impossible by construction and a missing observation is an explicit
//! `None` for the caller to fail closed on.

use std::path::Path;

use time::OffsetDateTime;

/// Why a `ts,value` CSV could not be loaded. Messages are stable: config layers embed
/// them verbatim in their own named errors.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SeriesCsvError {
    /// The file could not be read at all.
    #[error("cannot read {path}: {message}")]
    Read {
        /// Configured path.
        path: String,
        /// Underlying I/O failure.
        message: String,
    },
    /// One row failed to parse.
    #[error("row {row} {message}")]
    Row {
        /// One-based row number in the file.
        row: usize,
        /// Human-readable cause.
        message: String,
    },
    /// The file parsed but held no data rows.
    #[error("{path} holds no rows")]
    Empty {
        /// Configured path.
        path: String,
    },
}

/// Load a `ts,value` CSV into ascending `(ts, T)` rows.
///
/// `parse_value` converts one trimmed value cell; its error message is reported as
/// `row N <message>`. An optional leading `ts,value` header row is skipped. The result is
/// sorted ascending by timestamp (stable, so duplicate timestamps keep file order and
/// [`last_at_or_before`] resolves the last duplicate). An unreadable or empty file is an
/// immediate error — sources that cannot serve fail closed at load, never at first use.
pub fn read_ts_value_csv<T>(
    path: &Path,
    parse_value: impl Fn(&str) -> Result<T, String>,
) -> Result<Vec<(OffsetDateTime, T)>, SeriesCsvError> {
    let text = std::fs::read_to_string(path).map_err(|error| SeriesCsvError::Read {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || (index == 0 && line.eq_ignore_ascii_case("ts,value")) {
            continue;
        }
        let row_error = |message: String| SeriesCsvError::Row {
            row: index + 1,
            message,
        };
        let (ts_text, value_text) = line
            .split_once(',')
            .ok_or_else(|| row_error(format!("must be `ts,value`: `{line}`")))?;
        let ts = parse_series_ts(ts_text).ok_or_else(|| {
            row_error(format!(
                "timestamp `{}` must be RFC 3339 or YYYY-MM-DD",
                ts_text.trim()
            ))
        })?;
        let value = parse_value(value_text.trim()).map_err(row_error)?;
        rows.push((ts, value));
    }
    if rows.is_empty() {
        return Err(SeriesCsvError::Empty {
            path: path.display().to_string(),
        });
    }
    rows.sort_by_key(|(ts, _)| *ts);
    Ok(rows)
}

/// RFC 3339 instant, or a bare `YYYY-MM-DD` date read as midnight UTC.
pub fn parse_series_ts(text: &str) -> Option<OffsetDateTime> {
    let text = text.trim();
    if let Ok(ts) = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339) {
        return Some(ts);
    }
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]").ok()?;
    time::Date::parse(text, &format)
        .ok()
        .map(|date| date.midnight().assume_utc())
}

/// LAST observation at-or-before `ts` in ascending `rows` (`None` = nothing observed yet;
/// the caller decides how to fail closed). Binary search; duplicate timestamps resolve to
/// the last duplicate, matching the reader's stable sort.
pub fn last_at_or_before<T: Copy>(rows: &[(OffsetDateTime, T)], ts: OffsetDateTime) -> Option<T> {
    let end = rows.partition_point(|(row_ts, _)| *row_ts <= ts);
    end.checked_sub(1).map(|index| rows[index].1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn reads_header_rfc3339_and_date_rows_sorted() {
        let dir = std::env::temp_dir().join(format!(
            "pallas-series-values-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rates.csv");
        std::fs::write(
            &path,
            "ts,value\n2024-02-01,0.06\n2024-01-01T00:00:00Z,0.05\n",
        )
        .unwrap();
        let rows = read_ts_value_csv(&path, |value| {
            value.parse::<f64>().map_err(|_| "bad".to_string())
        })
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], (datetime!(2024-01-01 00:00:00 UTC), 0.05));
        assert_eq!(rows[1], (datetime!(2024-02-01 00:00:00 UTC), 0.06));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_and_bad_rows_fail_closed() {
        let error = read_ts_value_csv(Path::new("definitely/missing/rates.csv"), |_| {
            Ok::<f64, String>(0.0)
        })
        .unwrap_err();
        assert!(error.to_string().contains("cannot read"), "{error}");

        let dir = std::env::temp_dir().join(format!(
            "pallas-series-values-bad-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.csv");
        std::fs::write(&path, "not-a-ts,0.05\n").unwrap();
        let error = read_ts_value_csv(&path, |value| value.parse::<f64>().map_err(|_| "x".into()))
            .unwrap_err();
        assert!(error.to_string().contains("RFC 3339"), "{error}");

        std::fs::write(&path, "ts,value\n").unwrap();
        let error = read_ts_value_csv(&path, |value| value.parse::<f64>().map_err(|_| "x".into()))
            .unwrap_err();
        assert!(error.to_string().contains("holds no rows"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn last_at_or_before_takes_latest_not_future() {
        let rows = vec![
            (datetime!(2024-01-01 00:00:00 UTC), 1),
            (datetime!(2024-01-02 00:00:00 UTC), 2),
            (datetime!(2024-01-02 00:00:00 UTC), 3),
        ];
        assert_eq!(
            last_at_or_before(&rows, datetime!(2023-12-31 00:00:00 UTC)),
            None
        );
        assert_eq!(
            last_at_or_before(&rows, datetime!(2024-01-01 12:00:00 UTC)),
            Some(1)
        );
        // Duplicate timestamps resolve to the last duplicate.
        assert_eq!(
            last_at_or_before(&rows, datetime!(2024-01-02 00:00:00 UTC)),
            Some(3)
        );
        assert_eq!(
            last_at_or_before(&rows, datetime!(2025-01-01 00:00:00 UTC)),
            Some(3)
        );
    }
}
