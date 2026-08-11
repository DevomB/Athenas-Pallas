//! Parameter sweep and strategy catalog runner.

use athenas_pallas::backtest::BacktestConfig;
use athenas_pallas_tools::jobs::{run_jobs, validate_jobs_flag, Job, JobResult};
use athenas_pallas_tools::sweep::{build_sweep_jobs, SweepFile};
use clap::Parser;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(
    name = "pallas-sweep",
    about = "Run a parameter grid or strategy catalog"
)]
struct Args {
    /// Base TOML config (same schema as pallas-backtest).
    #[arg(long)]
    config: PathBuf,
    /// TOML with `[[sweep]]` rows overriding base fields.
    #[arg(long, required_unless_present = "catalog", conflicts_with = "catalog")]
    sweep: Option<PathBuf>,
    /// TOML with `[[strategy]]` rows naming strategy paths and parameters.
    #[arg(long, required_unless_present = "sweep", conflicts_with = "sweep")]
    catalog: Option<PathBuf>,
    /// Maximum backtests to run concurrently.
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    #[arg(short, long)]
    output: PathBuf,
    /// Provenance seed stamp (overrides the sweep file's `seed`), recorded as a
    /// `# seed = N` comment above the CSV header. The engine replay is deterministic and
    /// consumes no randomness; the seed is recorded for future stochastic components only.
    #[arg(long)]
    seed: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    strategy: Vec<CatalogRow>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogRow {
    name: String,
    path: PathBuf,
    #[serde(default)]
    parameters: HashMap<String, serde_json::Value>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    validate_jobs_flag(args.jobs)?;
    let base_text = std::fs::read_to_string(&args.config)?;
    let base_table: toml::Table = toml::from_str(&base_text)?;
    let base_dir = args.config.parent();
    let mut file_seed = None;
    let jobs = if let Some(path) = &args.sweep {
        let sweep_file: SweepFile = toml::from_str(&std::fs::read_to_string(path)?)?;
        file_seed = sweep_file.seed;
        build_sweep_jobs(&base_table, base_dir, &sweep_file.sweep, None)?
    } else {
        build_catalog_jobs(&base_text, base_dir, args.catalog.as_deref().unwrap())?
    };
    if jobs.is_empty() {
        return Err("sweep/catalog has no rows".into());
    }

    let results = run_jobs(&jobs, args.jobs);
    // CLI wins over the sweep file's seed; either way it is a provenance stamp only —
    // the engine replay is deterministic and consumes no randomness.
    write_results(&args.output, results, args.seed.or(file_seed))?;
    println!("wrote results to {}", args.output.display());
    Ok(())
}

fn build_catalog_jobs(
    base_text: &str,
    base_dir: Option<&Path>,
    path: &Path,
) -> Result<Vec<Job>, Box<dyn std::error::Error>> {
    let catalog: CatalogFile = toml::from_str(&std::fs::read_to_string(path)?)?;
    let catalog_dir = path.parent().unwrap_or_else(|| Path::new("."));
    catalog
        .strategy
        .into_iter()
        .map(|row| {
            let mut config = BacktestConfig::load_toml_text(base_text, base_dir)?;
            config.strategy_path = Some(if row.path.is_absolute() {
                row.path
            } else {
                catalog_dir.join(row.path)
            });
            config.strategy_parameters.extend(row.parameters);
            Ok(Job {
                name: row.name,
                config,
            })
        })
        .collect()
}

/// Write the results CSV. A configured seed is recorded as a `# seed = N` comment line
/// ABOVE the header (provenance stamp only); without one the output is byte-identical to
/// earlier versions.
fn write_results(
    output: &Path,
    results: Vec<JobResult>,
    seed: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = std::fs::File::create(output)?;
    if let Some(seed) = seed {
        use std::io::Write;
        writeln!(file, "# seed = {seed}")?;
    }
    let mut writer = csv::Writer::from_writer(file);
    writer.write_record([
        "name",
        "status",
        "error",
        "pnl",
        "pnl_pct",
        "sharpe",
        "sortino",
        "max_drawdown",
        "closed_trades",
        "win_rate",
        "profit_factor",
    ])?;

    let mut failures = Vec::new();
    for result in results {
        match result.report {
            Ok(report) => {
                println!("{} pnl={}", result.name, report.pnl);
                writer.write_record([
                    result.name,
                    "ok".to_owned(),
                    String::new(),
                    report.pnl,
                    report.pnl_pct,
                    format!("{:.4}", report.sharpe),
                    format!("{:.4}", report.sortino),
                    format!("{:.4}", report.max_drawdown),
                    report.closed_trades.to_string(),
                    format!("{:.4}", report.win_rate),
                    format!("{:.4}", report.profit_factor),
                ])?;
            }
            Err(error) => {
                eprintln!("{} failed: {}", result.name, error);
                writer.write_record([
                    result.name.clone(),
                    "error".to_owned(),
                    error.clone(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ])?;
                failures.push(format!("{}: {}", result.name, error));
            }
        }
    }
    writer.flush()?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} backtest(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    fn temp_file(name: &str, contents: &str) -> PathBuf {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("pallas-sweep-{}-{id}-{name}", std::process::id()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn seed_recorded() {
        // A configured seed is stamped as a comment line above the CSV header; without
        // one the header is the first line, byte-identical to earlier versions.
        let seeded = temp_file("seeded.csv", "");
        write_results(&seeded, Vec::new(), Some(7)).unwrap();
        let text = std::fs::read_to_string(&seeded).unwrap();
        assert!(text.starts_with("# seed = 7\nname,status,"), "{text}");
        std::fs::remove_file(&seeded).unwrap();

        let unseeded = temp_file("unseeded.csv", "");
        write_results(&unseeded, Vec::new(), None).unwrap();
        let text = std::fs::read_to_string(&unseeded).unwrap();
        assert!(text.starts_with("name,status,"), "{text}");
        std::fs::remove_file(&unseeded).unwrap();

        // The sweep file's top-level seed parses; CLI precedence is applied in main.
        let file: SweepFile = toml::from_str("seed = 11\n[[sweep]]\nname = \"a\"\n").unwrap();
        assert_eq!(file.seed, Some(11));
    }

    #[test]
    fn catalog_builds_external_strategy_jobs_and_merges_parameters() {
        let catalog = temp_file(
            "catalog.toml",
            r#"
[[strategy]]
name = "fast"
path = "fast/strategy.py"
parameters = { window = 5 }

[[strategy]]
name = "slow"
path = "slow/strategy.py"
"#,
        );
        let jobs = build_catalog_jobs(
            "[backtest]\ndata = \"bars.csv\"\n[strategy_parameters]\nrisk = 0.1\n",
            Some(Path::new("config")),
            &catalog,
        )
        .unwrap();
        std::fs::remove_file(&catalog).unwrap();

        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].name, "fast");
        assert_eq!(jobs[0].config.strategy_parameters["window"], 5);
        assert_eq!(jobs[0].config.strategy_parameters["risk"], 0.1);
        assert!(jobs[0]
            .config
            .strategy_path
            .as_ref()
            .unwrap()
            .ends_with("fast/strategy.py"));
    }
}
