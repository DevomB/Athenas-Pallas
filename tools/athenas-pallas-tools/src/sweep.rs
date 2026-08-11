//! `[[sweep]]` file schema and job construction shared by sweep and walk-forward.

use std::path::Path;

use athenas_pallas::backtest::BacktestConfig;
use serde::Deserialize;

use crate::jobs::Job;

/// Parsed `--sweep` TOML file.
#[derive(Debug, Deserialize)]
pub struct SweepFile {
    /// Optional provenance seed stamp recorded in sweep output (CLI `--seed` wins). The
    /// engine replay is deterministic and consumes no randomness; the seed exists for
    /// future stochastic components only.
    #[serde(default)]
    pub seed: Option<u64>,
    /// Sweep rows, in file order.
    pub sweep: Vec<SweepRow>,
}

/// One `[[sweep]]` row: a name plus top-level overrides of the base config.
#[derive(Debug, Clone, Deserialize)]
pub struct SweepRow {
    /// Row name echoed in output CSVs.
    pub name: String,
    /// Top-level TOML keys overriding the base config.
    #[serde(flatten)]
    pub overrides: toml::Table,
}

/// Build one job per sweep row by overlaying row overrides on the base table.
///
/// With `locked_data_path` set (walk-forward), each merged config's
/// `[backtest].data` is forced to that path and equity-curve recording is
/// disabled, so every row runs against the same locked window slice.
pub fn build_sweep_jobs(
    base: &toml::Table,
    base_dir: Option<&Path>,
    rows: &[SweepRow],
    locked_data_path: Option<&Path>,
) -> Result<Vec<Job>, Box<dyn std::error::Error>> {
    rows.iter()
        .map(|row| {
            let mut table = base.clone();
            for (key, value) in &row.overrides {
                table.insert(key.clone(), value.clone());
                // A scalar override must WIN over a `[backtest]`-scoped copy of the same
                // key; leaving both would trip the engine's dual-scope conflict error.
                if !value.is_table() {
                    if let Some(toml::Value::Table(backtest)) = table.get_mut("backtest") {
                        backtest.remove(key);
                    }
                }
            }
            if let Some(data_path) = locked_data_path {
                // Locked training slice overrides any data path from base/sweep.
                ensure_backtest_data(&mut table, data_path)?;
            }
            let text = toml::to_string(&table)?;
            let mut config = BacktestConfig::load_toml_text(&text, base_dir)?;
            if let Some(data_path) = locked_data_path {
                config.data_path = data_path.to_path_buf();
                config.record_equity_curve = false;
            }
            Ok(Job {
                name: row.name.clone(),
                config,
            })
        })
        .collect()
}

fn ensure_backtest_data(
    table: &mut toml::Table,
    data_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let data = data_path
        .to_str()
        .ok_or("data path is not valid UTF-8")?
        .to_owned();
    match table.get_mut("backtest") {
        Some(toml::Value::Table(backtest)) => {
            backtest.insert("data".into(), toml::Value::String(data));
        }
        Some(_) => return Err("[backtest] must be a table".into()),
        None => {
            let mut backtest = toml::Table::new();
            backtest.insert("data".into(), toml::Value::String(data));
            table.insert("backtest".into(), toml::Value::Table(backtest));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_override_wins_over_backtest_scoped_key() {
        let base: toml::Table = toml::from_str(
            r#"
            [backtest]
            data = "ignored.csv"
            fee_bps = "10"
            "#,
        )
        .unwrap();
        let rows = vec![SweepRow {
            name: "fast".into(),
            overrides: toml::from_str(r#"fee_bps = "5""#).unwrap(),
        }];
        let jobs = build_sweep_jobs(&base, None, &rows, None).expect("no dual-scope conflict");
        assert_eq!(jobs[0].config.fee_bps, rust_decimal::Decimal::from(5));
    }
}
