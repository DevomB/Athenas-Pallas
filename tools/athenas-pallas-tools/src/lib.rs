//! Shared execution helpers for the Pallas CLI tools.

pub mod jobs;
pub mod ohlcv_csv;
pub mod sweep;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use athenas_pallas::backtest::{
    run_backtest, run_external_backtest, BacktestConfig, BacktestReport,
};

/// Run one configured in-process or external-strategy backtest.
pub fn run_configured(config: &BacktestConfig) -> athenas_pallas::Result<BacktestReport> {
    match config.strategy_path.as_deref() {
        Some(path) => run_external_backtest(config, path),
        None => run_backtest(config),
    }
}

/// Run jobs with bounded parallelism, returning reports in input order.
pub fn run_parallel<T, F>(
    jobs: &[T],
    requested_workers: usize,
    config_of: F,
) -> Vec<Result<BacktestReport, String>>
where
    T: Sync,
    F: Fn(&T) -> &BacktestConfig + Sync,
{
    if jobs.is_empty() {
        return Vec::new();
    }
    let worker_count = requested_workers.min(jobs.len()).max(1);
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::channel();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let sender = sender.clone();
            let next = &next;
            let config_of = &config_of;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(index) else {
                    break;
                };
                if sender
                    .send((
                        index,
                        run_configured(config_of(job)).map_err(|error| error.to_string()),
                    ))
                    .is_err()
                {
                    break;
                }
            });
        }
    });
    drop(sender);

    let mut reports: Vec<_> = receiver.into_iter().collect();
    reports.sort_by_key(|(index, _)| *index);
    reports.into_iter().map(|(_, report)| report).collect()
}
