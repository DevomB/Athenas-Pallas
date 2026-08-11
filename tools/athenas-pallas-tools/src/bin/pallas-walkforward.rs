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
use rust_decimal::Decimal;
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
    /// Default purge_days for folds that do not set one: the effective train window end
    /// becomes min(train_end, test_start - embargo_days - purge_days).
    #[arg(long)]
    purge_days: Option<u32>,
    /// Provenance seed stamp (overrides the schedule's `seed`). The engine replay is
    /// deterministic and consumes no randomness; the seed is recorded for future
    /// stochastic components only.
    #[arg(long)]
    seed: Option<u64>,
}

/// Exact purged-window algebra recorded in provenance whenever a fold purges.
const WINDOW_ALGEBRA: &str = "effective_train_end = min(train_end, test_start - embargo_days \
     - purge_days); train slice = [train_start, effective_train_end); embargo separately \
     requires test_start >= train_end + embargo_days";

/// Benchmark methodology recorded in provenance: per-fold close-to-close benchmark return
/// over the locked test window, excess = test pnl_pct - benchmark_return. Alpha, beta, and
/// tracking error are intentionally omitted — they need per-period alignment between the
/// strategy equity curve and the benchmark series, which this tool does not build.
const BENCHMARK_METHODOLOGY: &str = "excess_return_close_to_close";

#[derive(Debug, Deserialize)]
struct ScheduleFile {
    /// Metric used to pick the winner on each training window.
    #[serde(default = "default_metric")]
    metric: SelectionMetric,
    /// Provenance seed stamp (CLI `--seed` wins). Recorded only — replay is deterministic.
    #[serde(default)]
    seed: Option<u64>,
    /// Optional benchmark OHLCV CSV; enables the trailing `excess_return` fold column.
    #[serde(default)]
    benchmark: Option<BenchmarkConfig>,
    fold: Vec<FoldRow>,
}

/// `benchmark = { data = "path.csv" }`: OHLCV series loaded through the same reader as the
/// source data; a missing file fails the run closed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BenchmarkConfig {
    data: PathBuf,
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
    /// Extra purge days trimming the effective train end (defaults to the CLI
    /// `--purge-days`, else 0). See [`WINDOW_ALGEBRA`].
    #[serde(default)]
    purge_days: Option<u32>,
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
    purge_days: u32,
    /// `min(train_end, test_start - embargo_days - purge_days)`; equals `train.end` when
    /// nothing purges. The train slice always uses this bound.
    train_effective_end: OffsetDateTime,
}

#[derive(Debug, Serialize)]
struct ProvenanceReport {
    selection_metric: SelectionMetric,
    /// Provenance seed stamp; replay is deterministic and consumes no randomness.
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<u64>,
    /// Benchmark OHLCV path when `benchmark = { data }` is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    benchmark_data: Option<String>,
    /// Named benchmark methodology (see [`BENCHMARK_METHODOLOGY`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    benchmark_methodology: Option<&'static str>,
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
    /// Emitted only when non-zero so no-purge provenance stays byte-identical.
    #[serde(skip_serializing_if = "is_zero_days")]
    purge_days: u32,
    /// Effective train end actually used for the train slice (emitted with `purge_days`).
    #[serde(skip_serializing_if = "Option::is_none")]
    train_effective_end: Option<String>,
    /// Exact window algebra (see [`WINDOW_ALGEBRA`]; emitted with `purge_days`).
    #[serde(skip_serializing_if = "Option::is_none")]
    window_algebra: Option<&'static str>,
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
    /// Benchmark close-to-close return over the locked test window (benchmark runs only).
    #[serde(skip_serializing_if = "Option::is_none")]
    benchmark_return: Option<f64>,
    /// `test_pnl_pct - benchmark_return` (benchmark runs with a successful test only).
    #[serde(skip_serializing_if = "Option::is_none")]
    excess_return: Option<f64>,
}

/// Skip-if-default helper: keeps no-purge provenance byte-identical.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_days(days: &u32) -> bool {
    *days == 0
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    validate_jobs_flag(args.jobs)?;

    let base_text = std::fs::read_to_string(&args.config)?;
    let base_table: toml::Table = toml::from_str(&base_text)?;
    let base_dir = args.config.parent();
    let source_path = source_data_path(&base_text, base_dir)?;
    let sweep_rows = load_sweep_rows(&args.sweep)?;
    let schedule = load_and_lock_folds(&args.schedule, args.purge_days.unwrap_or(0))?;
    // CLI wins over the schedule's seed; either way it is a provenance stamp only.
    let seed = args.seed.or(schedule.seed);
    let benchmark = schedule
        .benchmark
        .as_deref()
        .map(load_benchmark)
        .transpose()?;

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
        &schedule.folds,
        &all_rows,
        &work_dir,
        &base,
        &sweep_rows,
        schedule.metric,
        args.jobs,
        benchmark.as_ref(),
        seed,
    )?;
    write_outputs(
        &args.output,
        &provenance_path,
        &run.fold_rows,
        &run.provenance,
        benchmark.is_some(),
    )?;
    report_failures(run.failures)
}

/// Loaded benchmark series plus the path recorded in provenance.
#[derive(Debug)]
struct BenchmarkData {
    path: String,
    rows: Vec<(OffsetDateTime, OhlcvRow)>,
}

/// Load the benchmark OHLCV through the same reader as the source data; a missing or
/// malformed file fails the run closed before any fold executes.
fn load_benchmark(path: &Path) -> Result<BenchmarkData, Box<dyn std::error::Error>> {
    let rows =
        load_ohlcv_rows(path).map_err(|error| format!("benchmark {}: {error}", path.display()))?;
    Ok(BenchmarkData {
        path: path.display().to_string(),
        rows,
    })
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
    /// `test pnl_pct - benchmark return`; written as a TRAILING CSV column only when a
    /// benchmark is configured, so benchmark-less outputs keep the exact legacy bytes.
    excess_return: Option<f64>,
}

struct OosMetrics {
    pnl: String,
    pnl_pct: String,
    sharpe: f64,
    sortino: f64,
    max_drawdown: f64,
    closed_trades: usize,
}

#[derive(Debug)]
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

/// Locked schedule: selection metric, provenance seed, optional benchmark path, folds.
struct Schedule {
    metric: SelectionMetric,
    seed: Option<u64>,
    benchmark: Option<PathBuf>,
    folds: Vec<LockedFold>,
}

fn load_and_lock_folds(
    path: &Path,
    default_purge_days: u32,
) -> Result<Schedule, Box<dyn std::error::Error>> {
    let schedule: ScheduleFile = toml::from_str(&std::fs::read_to_string(path)?)?;
    if schedule.fold.is_empty() {
        return Err("schedule has no folds".into());
    }
    let folds = schedule
        .fold
        .into_iter()
        .map(|row| lock_fold(row, default_purge_days))
        .collect::<Result<Vec<_>, _>>()?;
    let schedule_dir = path.parent().unwrap_or_else(|| Path::new("."));
    Ok(Schedule {
        metric: schedule.metric,
        seed: schedule.seed,
        benchmark: schedule.benchmark.map(|benchmark| {
            if benchmark.data.is_absolute() {
                benchmark.data
            } else {
                schedule_dir.join(benchmark.data)
            }
        }),
        folds,
    })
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

#[allow(clippy::too_many_arguments)]
fn run_folds(
    folds: &[LockedFold],
    all_rows: &[(OffsetDateTime, OhlcvRow)],
    work_dir: &Path,
    base: &BaseSource<'_>,
    sweep_rows: &[SweepRow],
    metric: SelectionMetric,
    jobs: usize,
    benchmark: Option<&BenchmarkData>,
    seed: Option<u64>,
) -> Result<WalkforwardRun, Box<dyn std::error::Error>> {
    let mut fold_rows = Vec::new();
    let mut provenance = ProvenanceReport {
        selection_metric: metric,
        seed,
        benchmark_data: benchmark.map(|data| data.path.clone()),
        benchmark_methodology: benchmark.map(|_| BENCHMARK_METHODOLOGY),
        folds: Vec::new(),
    };
    let mut failures = Vec::new();
    for fold in folds {
        let outcome = run_fold(
            fold, all_rows, work_dir, base, sweep_rows, metric, jobs, benchmark,
        )?;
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

#[allow(clippy::too_many_arguments)]
fn run_fold(
    fold: &LockedFold,
    all_rows: &[(OffsetDateTime, OhlcvRow)],
    work_dir: &Path,
    base: &BaseSource<'_>,
    sweep_rows: &[SweepRow],
    metric: SelectionMetric,
    jobs: usize,
    benchmark: Option<&BenchmarkData>,
) -> Result<FoldOutcome, Box<dyn std::error::Error>> {
    // The train slice ends at the purged effective bound, never the raw train_end.
    let train_window = LockedWindow {
        start: fold.train.start,
        end: fold.train_effective_end,
    };
    let train_rows = slice_rows(all_rows, &train_window);
    let test_rows = slice_rows(all_rows, &fold.test);
    if train_rows.is_empty() {
        return Err(format!("fold `{}`: training window produced no bars", fold.name).into());
    }
    if test_rows.is_empty() {
        return Err(format!("fold `{}`: test window produced no bars", fold.name).into());
    }
    let benchmark_return = benchmark
        .map(|data| benchmark_window_return(data, fold))
        .transpose()?;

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

    let excess_return = excess_return(benchmark_return, &test);
    let csv_row = fold_csv_row(fold, &winner, metric, &test, excess_return);
    let windows = WindowArtifacts {
        train_bars: train_rows.len(),
        test_bars: test_rows.len(),
        train_path,
        test_path,
        train_candidates: train_results.len(),
    };
    Ok(FoldOutcome {
        csv_row,
        provenance: fold_provenance(fold, winner, metric, windows, test, benchmark_return),
        failure,
    })
}

/// Benchmark close-to-close return over the fold's locked test window
/// (`excess_return_close_to_close`): last close / first close - 1. An empty benchmark
/// slice fails the fold closed — a configured benchmark that cannot serve is an error,
/// never a silent zero.
fn benchmark_window_return(
    data: &BenchmarkData,
    fold: &LockedFold,
) -> Result<f64, Box<dyn std::error::Error>> {
    let rows = slice_rows(&data.rows, &fold.test);
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return Err(format!(
            "fold `{}`: benchmark has no bars in test window [{}, {})",
            fold.name,
            format_ts(fold.test.start),
            format_ts(fold.test.end)
        )
        .into());
    };
    let first_close = decimal_to_f64(first.close)?;
    let last_close = decimal_to_f64(last.close)?;
    if first_close == 0.0 {
        return Err(format!("fold `{}`: benchmark first close is zero", fold.name).into());
    }
    Ok(last_close / first_close - 1.0)
}

fn decimal_to_f64(value: Decimal) -> Result<f64, Box<dyn std::error::Error>> {
    value
        .to_string()
        .parse::<f64>()
        .map_err(|error| format!("benchmark close parse: {error}").into())
}

/// `fold_return - benchmark_return` where the fold return is the test window's `pnl_pct`;
/// `None` without a benchmark or when the test run failed (failed folds never carry a
/// fabricated excess).
fn excess_return(benchmark_return: Option<f64>, test: &TestOutcome) -> Option<f64> {
    let benchmark_return = benchmark_return?;
    let metrics = test.metrics.as_ref()?;
    let fold_return = metrics.pnl_pct.parse::<f64>().ok()?;
    Some(fold_return - benchmark_return)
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
    excess_return: Option<f64>,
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
        excess_return,
    }
}

fn fold_provenance(
    fold: &LockedFold,
    winner: Winner,
    metric: SelectionMetric,
    windows: WindowArtifacts,
    test: TestOutcome,
    benchmark_return: Option<f64>,
) -> FoldProvenance {
    let excess_return = excess_return(benchmark_return, &test);
    FoldProvenance {
        fold: fold.name.clone(),
        train_start: format_ts(fold.train.start),
        train_end: format_ts(fold.train.end),
        test_start: format_ts(fold.test.start),
        test_end: format_ts(fold.test.end),
        embargo_days: fold.embargo_days,
        purge_days: fold.purge_days,
        train_effective_end: (fold.purge_days > 0).then(|| format_ts(fold.train_effective_end)),
        window_algebra: (fold.purge_days > 0).then_some(WINDOW_ALGEBRA),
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
        benchmark_return,
        excess_return,
    }
}

fn write_outputs(
    output: &Path,
    provenance_path: &Path,
    fold_rows: &[FoldCsvRow],
    provenance: &ProvenanceReport,
    with_benchmark: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    write_fold_csv(output, fold_rows, with_benchmark)?;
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

fn lock_fold(
    row: FoldRow,
    default_purge_days: u32,
) -> Result<LockedFold, Box<dyn std::error::Error>> {
    let train = LockedWindow {
        start: parse_bound(&row.train_start, "train_start")?,
        end: parse_bound(&row.train_end, "train_end")?,
    };
    let test = LockedWindow {
        start: parse_bound(&row.test_start, "test_start")?,
        end: parse_bound(&row.test_end, "test_end")?,
    };
    validate_locked_windows(&train, &test, row.embargo_days)?;
    let purge_days = row.purge_days.unwrap_or(default_purge_days);
    let train_effective_end = effective_train_end(&train, &test, row.embargo_days, purge_days)?;
    if train_effective_end <= train.start {
        return Err(format!(
            "fold `{}`: purged train window is empty (effective train end {} <= train_start; \
             {WINDOW_ALGEBRA})",
            row.name,
            format_ts(train_effective_end)
        )
        .into());
    }
    Ok(LockedFold {
        name: row.name,
        train,
        test,
        embargo_days: row.embargo_days,
        purge_days,
        train_effective_end,
    })
}

/// Purge composition on top of the embargo (see [`WINDOW_ALGEBRA`]): the embargo already
/// requires `test_start >= train_end + embargo_days` (validated above, unchanged); purge
/// additionally trims the TRAIN slice so it ends at least `embargo_days + purge_days`
/// before `test_start`. With `purge_days = 0` this never trims below `train_end`.
fn effective_train_end(
    train: &LockedWindow,
    test: &LockedWindow,
    embargo_days: u32,
    purge_days: u32,
) -> Result<OffsetDateTime, Box<dyn std::error::Error>> {
    let gap = Duration::days(i64::from(embargo_days) + i64::from(purge_days));
    let purged_bound = test.start.checked_sub(gap).ok_or("purge overflow")?;
    Ok(train.end.min(purged_bound))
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

/// Write the fold CSV. With a benchmark configured, ONE `excess_return` column is
/// appended at the END (column-prefix compatible: the legacy columns keep their exact
/// order and bytes); without one the output is byte-identical to earlier versions.
fn write_fold_csv(
    path: &Path,
    rows: &[FoldCsvRow],
    with_benchmark: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut writer = csv::Writer::from_path(path)?;
    let mut header = vec![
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
    ];
    if with_benchmark {
        header.push("excess_return");
    }
    writer.write_record(&header)?;
    for row in rows {
        let mut record = vec![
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
        ];
        if with_benchmark {
            record.push(
                row.excess_return
                    .map(|v| format!("{v:.6}"))
                    .unwrap_or_default(),
            );
        }
        writer.write_record(&record)?;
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

    fn fold_row(embargo_days: u32, purge_days: Option<u32>) -> FoldRow {
        FoldRow {
            name: "f1".into(),
            train_start: "2020-01-01".into(),
            train_end: "2020-06-01".into(),
            test_start: "2020-06-06".into(),
            test_end: "2020-09-01".into(),
            embargo_days,
            purge_days,
        }
    }

    #[test]
    fn purge_trims_train_window() {
        // No purge: the effective end IS the raw train end.
        let fold = lock_fold(fold_row(0, None), 0).unwrap();
        assert_eq!(fold.train_effective_end, fold.train.end);

        // purge 10: effective = min(2020-06-01, 2020-06-06 - 10d) = 2020-05-27, and the
        // raw locked window stays untouched.
        let fold = lock_fold(fold_row(0, Some(10)), 0).unwrap();
        assert_eq!(fold.train_effective_end, datetime!(2020-05-27 0:00 UTC));
        assert_eq!(fold.train.end, datetime!(2020-06-01 0:00 UTC));

        // The CLI default applies only to folds without an explicit purge_days.
        let fold = lock_fold(fold_row(0, None), 10).unwrap();
        assert_eq!(fold.train_effective_end, datetime!(2020-05-27 0:00 UTC));

        // The train slice honors the purged bound.
        let rows = vec![
            (datetime!(2020-05-26 0:00 UTC), bar("2020-05-26")),
            (datetime!(2020-05-28 0:00 UTC), bar("2020-05-28")),
        ];
        let effective = window(fold.train.start, fold.train_effective_end);
        let sliced = slice_rows(&rows, &effective);
        assert_eq!(sliced.len(), 1);
        assert_eq!(sliced[0].ts, "2020-05-26");
    }

    #[test]
    fn purge_plus_embargo_compose() {
        // embargo 5 (satisfied: test starts 5 days after train end) + purge 3:
        // effective = min(2020-06-01, 2020-06-06 - 8d) = 2020-05-29.
        let fold = lock_fold(fold_row(5, Some(3)), 0).unwrap();
        assert_eq!(fold.train_effective_end, datetime!(2020-05-29 0:00 UTC));
        assert_eq!((fold.embargo_days, fold.purge_days), (5, 3));

        // The embargo validation itself is unchanged: purge never relaxes it.
        let err = lock_fold(fold_row(6, None), 0).unwrap_err();
        assert!(err.to_string().contains("embargo"), "{err}");
    }

    #[test]
    fn purged_empty_train_rejected() {
        let mut row = fold_row(0, Some(200));
        row.train_start = "2020-05-30".into();
        let err = lock_fold(row, 0).unwrap_err();
        assert!(
            err.to_string().contains("purged train window is empty"),
            "{err}"
        );
    }

    #[test]
    fn seed_recorded_in_provenance() {
        let report = ProvenanceReport {
            selection_metric: SelectionMetric::Sharpe,
            seed: Some(42),
            benchmark_data: None,
            benchmark_methodology: None,
            folds: Vec::new(),
        };
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["seed"], 42);
        assert!(json.get("benchmark_data").is_none());

        let unseeded = ProvenanceReport {
            seed: None,
            ..report
        };
        let json = serde_json::to_value(&unseeded).unwrap();
        assert!(
            json.get("seed").is_none(),
            "unseeded provenance stays byte-stable"
        );
    }

    fn close_bar(ts: &str, close: i64) -> OhlcvRow {
        OhlcvRow {
            close: Decimal::from(close),
            ..bar(ts)
        }
    }

    fn benchmark_fold() -> LockedFold {
        lock_fold(fold_row(0, None), 0).unwrap()
    }

    #[test]
    fn benchmark_excess_hand_computed() {
        let data = BenchmarkData {
            path: "bench.csv".into(),
            rows: vec![
                (datetime!(2020-06-06 0:00 UTC), close_bar("2020-06-06", 100)),
                (datetime!(2020-07-01 0:00 UTC), close_bar("2020-07-01", 104)),
                (datetime!(2020-08-31 0:00 UTC), close_bar("2020-08-31", 110)),
                // Outside the half-open test window: must not affect the return.
                (datetime!(2020-09-01 0:00 UTC), close_bar("2020-09-01", 500)),
            ],
        };
        let fold = benchmark_fold();
        // Close-to-close over [test_start, test_end): 110/100 - 1 = 0.10.
        let benchmark_return = benchmark_window_return(&data, &fold).unwrap();
        assert!(
            (benchmark_return - 0.10).abs() < 1e-12,
            "{benchmark_return}"
        );

        // excess = fold pnl_pct - benchmark return = 0.02 - 0.10 = -0.08.
        let test = TestOutcome {
            status: "ok".into(),
            error: None,
            metrics: Some(OosMetrics {
                pnl: "200".into(),
                pnl_pct: "0.02".into(),
                sharpe: 1.0,
                sortino: 1.0,
                max_drawdown: 0.0,
                closed_trades: 1,
            }),
        };
        let excess = excess_return(Some(benchmark_return), &test).unwrap();
        assert!((excess - (-0.08)).abs() < 1e-12, "{excess}");

        // A failed test never carries a fabricated excess.
        let failed = TestOutcome {
            status: "error".into(),
            error: Some("boom".into()),
            metrics: None,
        };
        assert!(excess_return(Some(benchmark_return), &failed).is_none());

        // A benchmark with no bars in the test window fails the fold closed.
        let empty = BenchmarkData {
            path: "bench.csv".into(),
            rows: vec![(datetime!(2019-01-01 0:00 UTC), close_bar("2019-01-01", 100))],
        };
        let err = benchmark_window_return(&empty, &fold).unwrap_err();
        assert!(err.to_string().contains("no bars in test window"), "{err}");
    }

    #[test]
    fn missing_benchmark_file_fails_closed() {
        let err = load_benchmark(Path::new("definitely/missing/bench.csv")).unwrap_err();
        assert!(err.to_string().contains("benchmark"), "{err}");
    }

    #[test]
    fn failed_runs_never_selected_as_winner() {
        let jobs = vec![
            Job {
                name: "broken".into(),
                config: BacktestConfig::default(),
            },
            Job {
                name: "ok".into(),
                config: BacktestConfig::default(),
            },
        ];
        let sweep_rows = vec![
            SweepRow {
                name: "broken".into(),
                overrides: toml::Table::new(),
            },
            SweepRow {
                name: "ok".into(),
                overrides: toml::Table::new(),
            },
        ];
        // The failed row sits first with no report at all; a winner must come from the
        // successful rows even when its metric is worse than anything imaginable.
        let results = vec![
            JobResult {
                name: "broken".into(),
                report: Err("data missing".into()),
            },
            JobResult {
                name: "ok".into(),
                report: Ok(sample_report(-5.0)),
            },
        ];
        let winner = select_winner(&jobs, &sweep_rows, &results, SelectionMetric::Sharpe).unwrap();
        assert_eq!(winner.name, "ok");
        assert_eq!(winner.selection_value, -5.0);

        // All-failed training windows select nothing: a hard error, never a failed row.
        let all_failed = vec![
            JobResult {
                name: "broken".into(),
                report: Err("data missing".into()),
            },
            JobResult {
                name: "ok".into(),
                report: Err("also broken".into()),
            },
        ];
        let err =
            select_winner(&jobs, &sweep_rows, &all_failed, SelectionMetric::Sharpe).unwrap_err();
        assert!(err.to_string().contains("no successful"), "{err}");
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
