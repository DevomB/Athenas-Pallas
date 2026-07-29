//! Walk-forward runner with locked train/test windows and parameter provenance.
//!
//! Builds on `pallas-sweep`: for each fold, sweep the training window, lock the
//! winning parameters, then evaluate once on the held-out test window.

use athenas_pallas::backtest::{BacktestConfig, BacktestReport};
use athenas_pallas::{parse_timestamp, OhlcvRow};
use athenas_pallas_tools::{run_configured, run_parallel};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use time::{Duration, OffsetDateTime};

#[derive(Parser, Debug)]
#[command(
    name = "pallas-walkforward",
    about = "Walk-forward sweep with locked train/test windows and parameter provenance"
)]
struct Args {
    /// Base TOML config (same schema as pallas-backtest / pallas-sweep).
    #[arg(long)]
    config: PathBuf,
    /// TOML with `[[sweep]]` rows (same schema as pallas-sweep).
    #[arg(long)]
    sweep: PathBuf,
    /// TOML with `[[fold]]` rows defining locked train/test windows.
    #[arg(long)]
    schedule: PathBuf,
    /// Maximum train-window backtests to run concurrently.
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    /// CSV summary of out-of-sample fold results.
    #[arg(short, long)]
    output: PathBuf,
    /// JSON provenance (selected parameters + locked windows per fold).
    #[arg(long)]
    provenance: Option<PathBuf>,
    /// Directory for materialized locked window CSVs.
    #[arg(long)]
    work_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct SweepFile {
    sweep: Vec<SweepRow>,
}

#[derive(Debug, Clone, Deserialize)]
struct SweepRow {
    name: String,
    #[serde(flatten)]
    overrides: toml::Table,
}

#[derive(Debug, Deserialize)]
struct ScheduleFile {
    /// Metric used to pick the winner on each training window.
    #[serde(default = "default_metric")]
    metric: SelectionMetric,
    fold: Vec<FoldRow>,
}

fn default_metric() -> SelectionMetric {
    SelectionMetric::Sharpe
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SelectionMetric {
    Sharpe,
    Sortino,
    Pnl,
    PnlPct,
}

#[derive(Debug, Deserialize)]
struct FoldRow {
    name: String,
    train_start: String,
    train_end: String,
    test_start: String,
    test_end: String,
    /// Days of embargo after `train_end` before `test_start` may begin.
    #[serde(default)]
    embargo_days: u32,
}

#[derive(Debug, Clone)]
struct LockedWindow {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(Debug, Clone)]
struct LockedFold {
    name: String,
    train: LockedWindow,
    test: LockedWindow,
    embargo_days: u32,
}

#[derive(Debug, Serialize)]
struct ProvenanceReport {
    selection_metric: SelectionMetric,
    folds: Vec<FoldProvenance>,
}

#[derive(Debug, Serialize)]
struct FoldProvenance {
    fold: String,
    train_start: String,
    train_end: String,
    test_start: String,
    test_end: String,
    embargo_days: u32,
    train_bars: usize,
    test_bars: usize,
    train_data: String,
    test_data: String,
    selected_name: String,
    selected_overrides: toml::Table,
    selection_metric: SelectionMetric,
    selection_value: f64,
    train_candidates: usize,
    test_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_pnl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_pnl_pct: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_sharpe: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_sortino: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_max_drawdown: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_closed_trades: Option<usize>,
}

struct Job {
    index: usize,
    name: String,
    overrides: toml::Table,
    config: BacktestConfig,
}

struct JobResult {
    index: usize,
    report: Result<BacktestReport, String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if args.jobs == 0 {
        return Err("--jobs must be at least 1".into());
    }

    let base_text = std::fs::read_to_string(&args.config)?;
    let base_table: toml::Table = toml::from_str(&base_text)?;
    let base_dir = args.config.parent();
    let base_config = BacktestConfig::load_toml_text(&base_text, base_dir)?;
    let source_path = base_config.data_path.clone();
    if source_path.as_os_str().is_empty() {
        return Err("base config must set [backtest].data".into());
    }

    let sweep_file: SweepFile = toml::from_str(&std::fs::read_to_string(&args.sweep)?)?;
    if sweep_file.sweep.is_empty() {
        return Err("sweep has no rows".into());
    }
    let schedule: ScheduleFile = toml::from_str(&std::fs::read_to_string(&args.schedule)?)?;
    if schedule.fold.is_empty() {
        return Err("schedule has no folds".into());
    }
    let folds = schedule
        .fold
        .into_iter()
        .map(lock_fold)
        .collect::<Result<Vec<_>, _>>()?;

    let work_dir = args.work_dir.unwrap_or_else(|| {
        args.output
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("walkforward-windows")
    });
    std::fs::create_dir_all(&work_dir)?;

    let all_rows = load_ohlcv_rows(&source_path)?;
    let provenance_path = args.provenance.unwrap_or_else(|| {
        let stem = args
            .output
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("walkforward");
        args.output
            .with_file_name(format!("{stem}.provenance.json"))
    });

    let mut fold_rows = Vec::new();
    let mut provenance = ProvenanceReport {
        selection_metric: schedule.metric,
        folds: Vec::new(),
    };
    let mut failures = Vec::new();

    for fold in &folds {
        let train_rows = slice_rows(&all_rows, &fold.train);
        let test_rows = slice_rows(&all_rows, &fold.test);
        if train_rows.is_empty() {
            return Err(format!("fold `{}`: training window produced no bars", fold.name).into());
        }
        if test_rows.is_empty() {
            return Err(format!("fold `{}`: test window produced no bars", fold.name).into());
        }

        let train_path = work_dir.join(format!("{}_train.csv", sanitize_name(&fold.name)));
        let test_path = work_dir.join(format!("{}_test.csv", sanitize_name(&fold.name)));
        write_ohlcv(&train_path, &train_rows)?;
        write_ohlcv(&test_path, &test_rows)?;

        let train_jobs = build_sweep_jobs(&base_table, base_dir, &sweep_file.sweep, &train_path)?;
        let train_results = run_jobs(&train_jobs, args.jobs);
        let winner = select_winner(&train_jobs, &train_results, schedule.metric)?;
        let mut test_config = winner.config.clone();
        test_config.data_path = test_path.clone();
        test_config.record_equity_curve = false;

        let test_report = run_configured(&test_config).map_err(|error| error.to_string());
        let (test_status, test_error, test_metrics) = match test_report {
            Ok(report) => (
                "ok".to_owned(),
                None,
                Some(OosMetrics {
                    pnl: report.pnl,
                    pnl_pct: report.pnl_pct,
                    sharpe: report.sharpe,
                    sortino: report.sortino,
                    max_drawdown: report.max_drawdown,
                    closed_trades: report.closed_trades,
                }),
            ),
            Err(error) => ("error".to_owned(), Some(error), None),
        };
        if let Some(error) = &test_error {
            failures.push(format!("{}: {}", fold.name, error));
        }

        println!(
            "{} selected={} train_{}={:.4} test_status={}",
            fold.name,
            winner.name,
            metric_label(schedule.metric),
            winner.selection_value,
            test_status
        );

        fold_rows.push(FoldCsvRow {
            fold: fold.name.clone(),
            selected_name: winner.name.clone(),
            selection_metric: metric_label(schedule.metric).to_owned(),
            selection_value: winner.selection_value,
            train_start: format_ts(fold.train.start),
            train_end: format_ts(fold.train.end),
            test_start: format_ts(fold.test.start),
            test_end: format_ts(fold.test.end),
            status: test_status.clone(),
            error: test_error.clone().unwrap_or_default(),
            pnl: test_metrics
                .as_ref()
                .map(|m| m.pnl.clone())
                .unwrap_or_default(),
            pnl_pct: test_metrics
                .as_ref()
                .map(|m| m.pnl_pct.clone())
                .unwrap_or_default(),
            sharpe: test_metrics.as_ref().map(|m| m.sharpe),
            sortino: test_metrics.as_ref().map(|m| m.sortino),
            max_drawdown: test_metrics.as_ref().map(|m| m.max_drawdown),
            closed_trades: test_metrics.as_ref().map(|m| m.closed_trades),
        });

        provenance.folds.push(FoldProvenance {
            fold: fold.name.clone(),
            train_start: format_ts(fold.train.start),
            train_end: format_ts(fold.train.end),
            test_start: format_ts(fold.test.start),
            test_end: format_ts(fold.test.end),
            embargo_days: fold.embargo_days,
            train_bars: train_rows.len(),
            test_bars: test_rows.len(),
            train_data: train_path.display().to_string(),
            test_data: test_path.display().to_string(),
            selected_name: winner.name,
            selected_overrides: winner.overrides,
            selection_metric: schedule.metric,
            selection_value: winner.selection_value,
            train_candidates: train_results.len(),
            test_status,
            test_error,
            test_pnl: test_metrics.as_ref().map(|m| m.pnl.clone()),
            test_pnl_pct: test_metrics.as_ref().map(|m| m.pnl_pct.clone()),
            test_sharpe: test_metrics.as_ref().map(|m| m.sharpe),
            test_sortino: test_metrics.as_ref().map(|m| m.sortino),
            test_max_drawdown: test_metrics.as_ref().map(|m| m.max_drawdown),
            test_closed_trades: test_metrics.as_ref().map(|m| m.closed_trades),
        });
    }

    write_fold_csv(&args.output, &fold_rows)?;
    serde_json::to_writer_pretty(
        std::io::BufWriter::new(std::fs::File::create(&provenance_path)?),
        &provenance,
    )?;
    println!("wrote results to {}", args.output.display());
    println!("wrote provenance to {}", provenance_path.display());

    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} fold(s) failed OOS: {}",
            failures.len(),
            failures.join("; ")
        )
        .into())
    }
}

struct FoldCsvRow {
    fold: String,
    selected_name: String,
    selection_metric: String,
    selection_value: f64,
    train_start: String,
    train_end: String,
    test_start: String,
    test_end: String,
    status: String,
    error: String,
    pnl: String,
    pnl_pct: String,
    sharpe: Option<f64>,
    sortino: Option<f64>,
    max_drawdown: Option<f64>,
    closed_trades: Option<usize>,
}

struct OosMetrics {
    pnl: String,
    pnl_pct: String,
    sharpe: f64,
    sortino: f64,
    max_drawdown: f64,
    closed_trades: usize,
}

struct Winner {
    name: String,
    overrides: toml::Table,
    config: BacktestConfig,
    selection_value: f64,
}

fn lock_fold(row: FoldRow) -> Result<LockedFold, Box<dyn std::error::Error>> {
    let train = LockedWindow {
        start: parse_bound(&row.train_start, "train_start")?,
        end: parse_bound(&row.train_end, "train_end")?,
    };
    let test = LockedWindow {
        start: parse_bound(&row.test_start, "test_start")?,
        end: parse_bound(&row.test_end, "test_end")?,
    };
    validate_locked_windows(&train, &test, row.embargo_days)?;
    Ok(LockedFold {
        name: row.name,
        train,
        test,
        embargo_days: row.embargo_days,
    })
}

fn parse_bound(value: &str, field: &str) -> Result<OffsetDateTime, Box<dyn std::error::Error>> {
    parse_timestamp(value).ok_or_else(|| format!("invalid {field}: {value}").into())
}

fn validate_locked_windows(
    train: &LockedWindow,
    test: &LockedWindow,
    embargo_days: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    if train.start >= train.end {
        return Err("training window must satisfy train_start < train_end".into());
    }
    if test.start >= test.end {
        return Err("test window must satisfy test_start < test_end".into());
    }
    // Half-open windows; train must finish at or before test begins.
    if train.end > test.start {
        return Err(
            "locked windows overlap: train_end must be <= test_start (no test peek into train)"
                .into(),
        );
    }
    let embargo = Duration::days(i64::from(embargo_days));
    let earliest_test = train.end.checked_add(embargo).ok_or("embargo overflow")?;
    if test.start < earliest_test {
        return Err(format!(
            "embargo violated: test_start must be >= train_end + {embargo_days} day(s)"
        )
        .into());
    }
    Ok(())
}

fn load_ohlcv_rows(
    path: &Path,
) -> Result<Vec<(OffsetDateTime, OhlcvRow)>, Box<dyn std::error::Error>> {
    let file = std::fs::File::open(path)?;
    let mut rdr = csv::Reader::from_reader(std::io::BufReader::new(file));
    let mut rows = Vec::new();
    for (i, rec) in rdr.deserialize::<OhlcvRow>().enumerate() {
        let row = rec?;
        let ts = parse_timestamp(&row.ts)
            .ok_or_else(|| format!("invalid timestamp at row {}: {}", i + 2, row.ts))?;
        rows.push((ts, row));
    }
    if rows.is_empty() {
        return Err("source CSV has no rows".into());
    }
    if rows.windows(2).any(|pair| pair[0].0 > pair[1].0) {
        return Err("source CSV timestamps must be sorted ascending".into());
    }
    Ok(rows)
}

fn slice_rows<'a>(
    rows: &'a [(OffsetDateTime, OhlcvRow)],
    window: &LockedWindow,
) -> Vec<&'a OhlcvRow> {
    let start = rows.partition_point(|(ts, _)| *ts < window.start);
    let end = rows.partition_point(|(ts, _)| *ts < window.end);
    rows[start..end].iter().map(|(_, row)| row).collect()
}

fn write_ohlcv(path: &Path, rows: &[&OhlcvRow]) -> Result<(), Box<dyn std::error::Error>> {
    let mut writer = csv::Writer::from_path(path)?;
    writer.write_record(["ts", "open", "high", "low", "close", "volume"])?;
    for row in rows {
        writer.write_record([
            row.ts.as_str(),
            &row.open.to_string(),
            &row.high.to_string(),
            &row.low.to_string(),
            &row.close.to_string(),
            &row.volume.to_string(),
        ])?;
    }
    writer.flush()?;
    Ok(())
}

fn build_sweep_jobs(
    base: &toml::Table,
    base_dir: Option<&Path>,
    sweep: &[SweepRow],
    data_path: &Path,
) -> Result<Vec<Job>, Box<dyn std::error::Error>> {
    sweep
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let mut table = base.clone();
            for (key, value) in &row.overrides {
                table.insert(key.clone(), value.clone());
            }
            // Locked training slice overrides any data path from base/sweep.
            ensure_backtest_data(&mut table, data_path)?;
            let text = toml::to_string(&table)?;
            let mut config = BacktestConfig::load_toml_text(&text, base_dir)?;
            config.data_path = data_path.to_path_buf();
            config.record_equity_curve = false;
            Ok(Job {
                index,
                name: row.name.clone(),
                overrides: row.overrides.clone(),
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

fn run_jobs(jobs: &[Job], requested_workers: usize) -> Vec<JobResult> {
    jobs.iter()
        .zip(run_parallel(jobs, requested_workers, |job| &job.config))
        .map(|(job, report)| JobResult {
            index: job.index,
            report,
        })
        .collect()
}

fn select_winner(
    jobs: &[Job],
    results: &[JobResult],
    metric: SelectionMetric,
) -> Result<Winner, Box<dyn std::error::Error>> {
    let mut best: Option<(usize, f64)> = None;
    for result in results {
        let Ok(report) = &result.report else {
            continue;
        };
        let value = metric_value(report, metric)?;
        match best {
            Some((_, best_value)) if value <= best_value => {}
            _ => best = Some((result.index, value)),
        }
    }
    let Some((index, selection_value)) = best else {
        return Err("no successful training backtests to select from".into());
    };
    let job = jobs
        .get(index)
        .ok_or("selected training job index out of range")?;
    Ok(Winner {
        name: job.name.clone(),
        overrides: job.overrides.clone(),
        config: job.config.clone(),
        selection_value,
    })
}

fn metric_value(
    report: &BacktestReport,
    metric: SelectionMetric,
) -> Result<f64, Box<dyn std::error::Error>> {
    match metric {
        SelectionMetric::Sharpe => Ok(report.sharpe),
        SelectionMetric::Sortino => Ok(report.sortino),
        SelectionMetric::Pnl => report
            .pnl
            .parse::<f64>()
            .map_err(|error| format!("pnl parse: {error}").into()),
        SelectionMetric::PnlPct => report
            .pnl_pct
            .parse::<f64>()
            .map_err(|error| format!("pnl_pct parse: {error}").into()),
    }
}

fn metric_label(metric: SelectionMetric) -> &'static str {
    match metric {
        SelectionMetric::Sharpe => "sharpe",
        SelectionMetric::Sortino => "sortino",
        SelectionMetric::Pnl => "pnl",
        SelectionMetric::PnlPct => "pnl_pct",
    }
}

fn format_ts(ts: OffsetDateTime) -> String {
    ts.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| ts.to_string())
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_fold_csv(path: &Path, rows: &[FoldCsvRow]) -> Result<(), Box<dyn std::error::Error>> {
    let mut writer = csv::Writer::from_path(path)?;
    writer.write_record([
        "fold",
        "selected_name",
        "selection_metric",
        "selection_value",
        "train_start",
        "train_end",
        "test_start",
        "test_end",
        "status",
        "error",
        "pnl",
        "pnl_pct",
        "sharpe",
        "sortino",
        "max_drawdown",
        "closed_trades",
    ])?;
    for row in rows {
        writer.write_record([
            row.fold.clone(),
            row.selected_name.clone(),
            row.selection_metric.clone(),
            format!("{:.6}", row.selection_value),
            row.train_start.clone(),
            row.train_end.clone(),
            row.test_start.clone(),
            row.test_end.clone(),
            row.status.clone(),
            row.error.clone(),
            row.pnl.clone(),
            row.pnl_pct.clone(),
            row.sharpe.map(|v| format!("{v:.4}")).unwrap_or_default(),
            row.sortino.map(|v| format!("{v:.4}")).unwrap_or_default(),
            row.max_drawdown
                .map(|v| format!("{v:.4}"))
                .unwrap_or_default(),
            row.closed_trades.map(|v| v.to_string()).unwrap_or_default(),
        ])?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use time::macros::datetime;

    fn window(start: OffsetDateTime, end: OffsetDateTime) -> LockedWindow {
        LockedWindow { start, end }
    }

    #[test]
    fn rejects_overlapping_train_and_test() {
        let train = window(
            datetime!(2020-01-01 0:00 UTC),
            datetime!(2020-06-01 0:00 UTC),
        );
        let test = window(
            datetime!(2020-05-01 0:00 UTC),
            datetime!(2020-07-01 0:00 UTC),
        );
        let err = validate_locked_windows(&train, &test, 0).unwrap_err();
        assert!(err.to_string().contains("overlap"));
    }

    #[test]
    fn accepts_abutting_windows() {
        let train = window(
            datetime!(2020-01-01 0:00 UTC),
            datetime!(2020-06-01 0:00 UTC),
        );
        let test = window(
            datetime!(2020-06-01 0:00 UTC),
            datetime!(2020-09-01 0:00 UTC),
        );
        validate_locked_windows(&train, &test, 0).unwrap();
    }

    #[test]
    fn enforces_embargo_gap() {
        let train = window(
            datetime!(2020-01-01 0:00 UTC),
            datetime!(2020-06-01 0:00 UTC),
        );
        let test = window(
            datetime!(2020-06-01 0:00 UTC),
            datetime!(2020-09-01 0:00 UTC),
        );
        let err = validate_locked_windows(&train, &test, 5).unwrap_err();
        assert!(err.to_string().contains("embargo"));

        let test_ok = window(
            datetime!(2020-06-06 0:00 UTC),
            datetime!(2020-09-01 0:00 UTC),
        );
        validate_locked_windows(&train, &test_ok, 5).unwrap();
    }

    #[test]
    fn slice_uses_half_open_bounds() {
        let rows = vec![
            (
                datetime!(2020-01-01 0:00 UTC),
                OhlcvRow {
                    ts: "2020-01-01".into(),
                    open: Decimal::ONE,
                    high: Decimal::ONE,
                    low: Decimal::ONE,
                    close: Decimal::ONE,
                    volume: Decimal::ONE,
                },
            ),
            (
                datetime!(2020-01-02 0:00 UTC),
                OhlcvRow {
                    ts: "2020-01-02".into(),
                    open: Decimal::ONE,
                    high: Decimal::ONE,
                    low: Decimal::ONE,
                    close: Decimal::ONE,
                    volume: Decimal::ONE,
                },
            ),
            (
                datetime!(2020-01-03 0:00 UTC),
                OhlcvRow {
                    ts: "2020-01-03".into(),
                    open: Decimal::ONE,
                    high: Decimal::ONE,
                    low: Decimal::ONE,
                    close: Decimal::ONE,
                    volume: Decimal::ONE,
                },
            ),
        ];
        let window = window(
            datetime!(2020-01-01 0:00 UTC),
            datetime!(2020-01-03 0:00 UTC),
        );
        let sliced = slice_rows(&rows, &window);
        assert_eq!(sliced.len(), 2);
        assert_eq!(sliced[0].ts, "2020-01-01");
        assert_eq!(sliced[1].ts, "2020-01-02");
    }

    #[test]
    fn select_winner_picks_highest_sharpe() {
        let jobs = vec![
            Job {
                index: 0,
                name: "a".into(),
                overrides: toml::Table::new(),
                config: BacktestConfig::default(),
            },
            Job {
                index: 1,
                name: "b".into(),
                overrides: {
                    let mut table = toml::Table::new();
                    table.insert("fee_bps".into(), toml::Value::Integer(5));
                    table
                },
                config: BacktestConfig::default(),
            },
        ];
        let results = vec![
            JobResult {
                index: 0,
                report: Ok(sample_report(0.5)),
            },
            JobResult {
                index: 1,
                report: Ok(sample_report(1.2)),
            },
        ];
        let winner = select_winner(&jobs, &results, SelectionMetric::Sharpe).unwrap();
        assert_eq!(winner.name, "b");
        assert_eq!(winner.selection_value, 1.2);
        assert_eq!(
            winner.overrides.get("fee_bps"),
            Some(&toml::Value::Integer(5))
        );
    }

    fn sample_report(sharpe: f64) -> BacktestReport {
        BacktestReport {
            pnl: "1".into(),
            pnl_pct: "0.1".into(),
            max_drawdown: 0.0,
            sharpe,
            sortino: sharpe,
            fill_count: 0,
            equity_curve: Vec::new(),
            fills: Vec::new(),
            wall_time_ms: 0,
            win_rate: 0.0,
            profit_factor: 0.0,
            closed_trades: 0,
            per_strategy: Vec::new(),
            parameters: Default::default(),
            data: Default::default(),
            total_fees: "0".into(),
            turnover: "0".into(),
            risk_rejection_count: 0,
            execution_rejection_count: 0,
            rejections: Vec::new(),
            pending_orders: Vec::new(),
            final_positions: Vec::new(),
            first_fill_event: None,
            first_fill_ts: None,
            strategy_diagnostics: Default::default(),
            corp_action_settlements: Vec::new(),
            roll_ledger: Default::default(),
            reproducibility: None,
        }
    }
}
