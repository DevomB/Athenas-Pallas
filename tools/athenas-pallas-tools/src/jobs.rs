//! Named backtest jobs shared by the sweep-style CLI tools.

use athenas_pallas::backtest::{BacktestConfig, BacktestReport};

use crate::run_parallel;

/// One named backtest to run.
pub struct Job {
    /// Row name from the sweep/catalog file, echoed in output CSVs.
    pub name: String,
    /// Fully-resolved configuration for this backtest.
    pub config: BacktestConfig,
}

/// Outcome of one [`Job`]; results are returned in job order.
pub struct JobResult {
    /// Name of the job that produced this result.
    pub name: String,
    /// Report on success, error string on failure.
    pub report: Result<BacktestReport, String>,
}

/// Validate the shared `--jobs` CLI flag.
pub fn validate_jobs_flag(jobs: usize) -> Result<(), Box<dyn std::error::Error>> {
    if jobs == 0 {
        return Err("--jobs must be at least 1".into());
    }
    Ok(())
}

/// Run jobs with bounded parallelism, pairing each job's name with its report.
pub fn run_jobs(jobs: &[Job], requested_workers: usize) -> Vec<JobResult> {
    jobs.iter()
        .zip(run_parallel(jobs, requested_workers, |job| &job.config))
        .map(|(job, report)| JobResult {
            name: job.name.clone(),
            report,
        })
        .collect()
}
