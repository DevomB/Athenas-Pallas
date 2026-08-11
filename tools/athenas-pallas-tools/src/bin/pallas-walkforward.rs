//! Walk-forward runner with locked train/test windows and parameter provenance.
//!
//! Builds on `pallas-sweep`: for each fold, sweep the training window, lock the
//! winning parameters, then evaluate once on the held-out test window.

use athenas_pallas::backtest::{BacktestConfig, BacktestReport};
use athenas_pallas::{parse_timestamp, OhlcvRow};
use athenas_pallas_tools::jobs::{run_jobs, validate_jobs_flag, Job, JobResult};
use athenas_pallas_tools::ohlcv_csv::write_ohlcv;
use athenas_pallas_tools::run_configured;
use athenas_pallas_tools::sweep::{build_sweep_jobs, SweepFile, SweepRow};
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    validate_jobs_flag(args.jobs)?;

    let base_text = std::fs::read_to_string(&args.config)?;
    let base_table: toml::Table = toml::from_str(&base_text)?;
    let base_dir = args.config.parent();
    let source_path = source_data_path(&base_text, base_dir)?;
    let sweep_rows = load_sweep_rows(&args.sweep)?;
    let (metric, folds) = load_and_lock_folds(&args.schedule)?;

    let work_dir = args
        .work_dir
        .clone()
        .unwrap_or_else(|| default_work_dir(&args.output));
    std::fs::create_dir_all(&work_dir)?;
    let all_rows = load_ohlcv_rows(&source_path)?;
    let provenance_path = args
        .provenance
        .clone()
        .unwrap_or_else(|| default_provenance_path(&args.output));

    let base = BaseSource {
        table: &base_table,
        dir: base_dir,
    };
    let run = run_folds(
        &folds,
        &all_rows,
        &work_dir,
        &base,
        &sweep_rows,
        metric,
        args.jobs,
    )?;
    write_outputs(
        &args.output,
        &provenance_path,
        &run.fold_rows,
        &run.provenance,
    )?;
    report_failures(run.failures)
}

/// Base config TOML plus the directory relative paths resolve against.
struct BaseSource<'a> {
    table: &'a toml::Table,
    dir: Option<&'a Path>,
}

struct FoldOutcome {
    csv_row: FoldCsvRow,
    provenance: FoldProvenance,
    failure: Option<String>,
}

/// Aggregated results across every fold of one walk-forward run.
struct WalkforwardRun {
    fold_rows: Vec<FoldCsvRow>,
    provenance: ProvenanceReport,
    failures: Vec<String>,
}

struct TestOutcome {
    status: String,
    error: Option<String>,
    metrics: Option<OosMetrics>,
}

/// Materialized locked-window CSVs and training stats for one fold.
struct WindowArtifacts {
    train_bars: usize,
    test_bars: usize,
    train_path: PathBuf,
    test_path: PathBuf,
    train_candidates: usize,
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

fn source_data_path(
    base_text: &str,
    base_dir: Option<&Path>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let base_config = BacktestConfig::load_toml_text(base_text, base_dir)?;
    let source_path = base_config.data_path;
    if source_path.as_os_str().is_empty() {
        return Err("base config must set [backtest].data".into());
    }
    Ok(source_path)
}

fn load_sweep_rows(path: &Path) -> Result<Vec<SweepRow>, Box<dyn std::error::Error>> {
    let sweep_file: SweepFile = toml::from_str(&std::fs::read_to_string(path)?)?;
    if sweep_file.sweep.is_empty() {
        return Err("sweep has no rows".into());
    }
    Ok(sweep_file.sweep)
}

fn load_and_lock_folds(
    path: &Path,
) -> Result<(SelectionMetric, Vec<LockedFold>), Box<dyn std::error::Error>> {
    let schedule: ScheduleFile = toml::from_str(&std::fs::read_to_string(path)?)?;
    if schedule.fold.is_empty() {
        return Err("schedule has no folds".into());
    }
    let folds = schedule
        .fold
        .into_iter()
        .map(lock_fold)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((schedule.metric, folds))
}

fn default_work_dir(output: &Path) -> PathBuf {
    output
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("walkforward-windows")
}

fn default_provenance_path(output: &Path) -> PathBuf {
    let stem = output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("walkforward");
    output.with_file_name(format!("{stem}.provenance.json"))
}

fn run_folds(
    folds: &[LockedFold],
    all_rows: &[(OffsetDateTime, OhlcvRow)],
    work_dir: &Path,
    base: &BaseSource<'_>,
    sweep_rows: &[SweepRow],
    metric: SelectionMetric,
    jobs: usize,
) -> Result<WalkforwardRun, Box<dyn std::error::Error>> {
    let mut fold_rows = Vec::new();
    let mut provenance = ProvenanceReport {
        selection_metric: metric,
        folds: Vec::new(),
    };
    let mut failures = Vec::new();
    for fold in folds {
        let outcome = run_fold(fold, all_rows, work_dir, base, sweep_rows, metric, jobs)?;
        if let Some(failure) = outcome.failure {
            failures.push(failure);
        }
        fold_rows.push(outcome.csv_row);
        provenance.folds.push(outcome.provenance);
    }
    Ok(WalkforwardRun {
        fold_rows,
        provenance,
        failures,
    })
}

fn run_fold(
    fold: &LockedFold,
    all_rows: &[(OffsetDateTime, OhlcvRow)],
    work_dir: &Path,
    base: &BaseSource<'_>,
    sweep_rows: &[SweepRow],
    metric: SelectionMetric,
    jobs: usize,
) -> Result<FoldOutcome, Box<dyn std::error::Error>> {
    let train_rows = slice_rows(all_rows, &fold.train);
    let test_rows = slice_rows(all_rows, &fold.test);
    if train_rows.is_empty() {
        return Err(format!("fold `{}`: training window produced no bars", fold.name).into());
    }
    if test_rows.is_empty() {
        return Err(format!("fold `{}`: test window produced no bars", fold.name).into());
    }

    let train_path = work_dir.join(format!("{}_train.csv", sanitize_name(&fold.name)));
    let test_path = work_dir.join(format!("{}_test.csv", sanitize_name(&fold.name)));
    write_window_csv(&train_path, &train_rows)?;
    write_window_csv(&test_path, &test_rows)?;

    let train_jobs = build_sweep_jobs(base.table, base.dir, sweep_rows, Some(&train_path))?;
    let train_results = run_jobs(&train_jobs, jobs);
    let winner = select_winner(&train_jobs, sweep_rows, &train_results, metric)?;
    let mut test_config = winner.config.clone();
    test_config.data_path = test_path.clone();
    test_config.record_equity_curve = false;

    let test = evaluate_test(&test_config);
    let failure = test
        .error
        .as_ref()
        .map(|error| format!("{}: {}", fold.name, error));

    println!(
        "{} selected={} train_{}={:.4} test_status={}",
        fold.name,
        winner.name,
        metric_label(metric),
        winner.selection_value,
        test.status
    );

    let csv_row = fold_csv_row(fold, &winner, metric, &test);
    let windows = WindowArtifacts {
        train_bars: train_rows.len(),
        test_bars: test_rows.len(),
        train_path,
        test_path,
        train_candidates: train_results.len(),
    };
    Ok(FoldOutcome {
        csv_row,
        provenance: fold_provenance(fold, winner, metric, windows, test),
        failure,
    })
}

fn evaluate_test(config: &BacktestConfig) -> TestOutcome {
    match run_configured(config) {
        Ok(report) => TestOutcome {
            status: "ok".to_owned(),
            error: None,
            metrics: Some(OosMetrics {
                pnl: report.pnl,
                pnl_pct: report.pnl_pct,
                sharpe: report.sharpe,
                sortino: report.sortino,
                max_drawdown: report.max_drawdown,
                closed_trades: report.closed_trades,
            }),
        },
        Err(error) => TestOutcome {
            status: "error".to_owned(),
            error: Some(error.to_string()),
            metrics: None,
        },
    }
}

fn fold_csv_row(
    fold: &LockedFold,
    winner: &Winner,
    metric: SelectionMetric,
    test: &TestOutcome,
) -> FoldCsvRow {
    FoldCsvRow {
        fold: fold.name.clone(),
        selected_name: winner.name.clone(),
        selection_metric: metric_label(metric).to_owned(),
        selection_value: winner.selection_value,
        train_start: format_ts(fold.train.start),
        train_end: format_ts(fold.train.end),
        test_start: format_ts(fold.test.start),
        test_end: format_ts(fold.test.end),
        status: test.status.clone(),
        error: test.error.clone().unwrap_or_default(),
        pnl: test
            .metrics
            .as_ref()
            .map(|m| m.pnl.clone())
            .unwrap_or_default(),
        pnl_pct: test
            .metrics
            .as_ref()
            .map(|m| m.pnl_pct.clone())
            .unwrap_or_default(),
        sharpe: test.metrics.as_ref().map(|m| m.sharpe),
        sortino: test.metrics.as_ref().map(|m| m.sortino),
        max_drawdown: test.metrics.as_ref().map(|m| m.max_drawdown),
        closed_trades: test.metrics.as_ref().map(|m| m.closed_trades),
    }
}

fn fold_provenance(
    fold: &LockedFold,
    winner: Winner,
    metric: SelectionMetric,
    windows: WindowArtifacts,
    test: TestOutcome,
) -> FoldProvenance {
    FoldProvenance {
        fold: fold.name.clone(),
        train_start: format_ts(fold.train.start),
        train_end: format_ts(fold.train.end),
        test_start: format_ts(fold.test.start),
        test_end: format_ts(fold.test.end),
        embargo_days: fold.embargo_days,
        train_bars: windows.train_bars,
        test_bars: windows.test_bars,
        train_data: windows.train_path.display().to_string(),
        test_data: windows.test_path.display().to_string(),
        selected_name: winner.name,
        selected_overrides: winner.overrides,
        selection_metric: metric,
        selection_value: winner.selection_value,
        train_candidates: windows.train_candidates,
        test_status: test.status,
        test_error: test.error,
        test_pnl: test.metrics.as_ref().map(|m| m.pnl.clone()),
        test_pnl_pct: test.metrics.as_ref().map(|m| m.pnl_pct.clone()),
        test_sharpe: test.metrics.as_ref().map(|m| m.sharpe),
        test_sortino: test.metrics.as_ref().map(|m| m.sortino),
        test_max_drawdown: test.metrics.as_ref().map(|m| m.max_drawdown),
        test_closed_trades: test.metrics.as_ref().map(|m| m.closed_trades),
    }
}

fn write_outputs(
    output: &Path,
    provenance_path: &Path,
    fold_rows: &[FoldCsvRow],
    provenance: &ProvenanceReport,
) -> Result<(), Box<dyn std::error::Error>> {
    write_fold_csv(output, fold_rows)?;
    serde_json::to_writer_pretty(
        std::io::BufWriter::new(std::fs::File::create(provenance_path)?),
        provenance,
    )?;
    println!("wrote results to {}", output.display());
    println!("wrote provenance to {}", provenance_path.display());
    Ok(())
}

fn report_failures(failures: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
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

fn write_window_csv(path: &Path, rows: &[&OhlcvRow]) -> Result<(), Box<dyn std::error::Error>> {
    write_ohlcv(
        path,
        rows.iter().map(|row| {
            [
                row.ts.clone(),
                row.open.to_string(),
                row.high.to_string(),
                row.low.to_string(),
                row.close.to_string(),
                row.volume.to_string(),
            ]
        }),
    )
}

fn select_winner(
    jobs: &[Job],
    sweep_rows: &[SweepRow],
    results: &[JobResult],
    metric: SelectionMetric,
) -> Result<Winner, Box<dyn std::error::Error>> {
    let mut best: Option<(usize, f64)> = None;
    for (index, result) in results.iter().enumerate() {
        let Ok(report) = &result.report else {
            continue;
        };
        let value = metric_value(report, metric)?;
        match best {
            Some((_, best_value)) if value <= best_value => {}
            _ => best = Some((index, value)),
        }
    }
    let Some((index, selection_value)) = best else {
        return Err("no successful training backtests to select from".into());
    };
    let job = jobs
        .get(index)
        .ok_or("selected training job index out of range")?;
    let row = sweep_rows
        .get(index)
        .ok_or("selected training job index out of range")?;
    Ok(Winner {
        name: job.name.clone(),
        overrides: row.overrides.clone(),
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

    fn bar(ts: &str) -> OhlcvRow {
        OhlcvRow {
            ts: ts.into(),
            open: Decimal::ONE,
            high: Decimal::ONE,
            low: Decimal::ONE,
            close: Decimal::ONE,
            volume: Decimal::ONE,
        }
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
            (datetime!(2020-01-01 0:00 UTC), bar("2020-01-01")),
            (datetime!(2020-01-02 0:00 UTC), bar("2020-01-02")),
            (datetime!(2020-01-03 0:00 UTC), bar("2020-01-03")),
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
                name: "a".into(),
                config: BacktestConfig::default(),
            },
            Job {
                name: "b".into(),
                config: BacktestConfig::default(),
            },
        ];
        let sweep_rows = vec![
            SweepRow {
                name: "a".into(),
                overrides: toml::Table::new(),
            },
            SweepRow {
                name: "b".into(),
                overrides: {
                    let mut table = toml::Table::new();
                    table.insert("fee_bps".into(), toml::Value::Integer(5));
                    table
                },
            },
        ];
        let results = vec![
            JobResult {
                name: "a".into(),
                report: Ok(sample_report(0.5)),
            },
            JobResult {
                name: "b".into(),
                report: Ok(sample_report(1.2)),
            },
        ];
        let winner = select_winner(&jobs, &sweep_rows, &results, SelectionMetric::Sharpe).unwrap();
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
            cash_flows: Vec::new(),
            short_selling: None,
            options: None,
            analytics: None,
            risk: None,
            liquidations: Vec::new(),
            max_drawdown_duration_days: None,
            max_drawdown_recovery_days: None,
            research_metrics: None,
            cost_attribution: None,
            attribution: None,
            reproducibility: None,
        }
    }
}
