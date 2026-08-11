//! Canonical OHLCV CSV emission (`ts,open,high,low,close,volume`).

use std::path::Path;

/// Write the canonical OHLCV header plus one record per row.
pub fn write_ohlcv<I>(path: &Path, rows: I) -> Result<(), Box<dyn std::error::Error>>
where
    I: IntoIterator<Item = [String; 6]>,
{
    let mut writer = csv::Writer::from_path(path)?;
    writer.write_record(["ts", "open", "high", "low", "close", "volume"])?;
    for row in rows {
        writer.write_record(&row)?;
    }
    writer.flush()?;
    Ok(())
}
