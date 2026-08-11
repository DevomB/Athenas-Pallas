//! Historical replay, configuration, and reporting.

pub mod capsule;
pub mod config;
pub mod corp_actions;
pub mod cpp_build;
pub mod economics;
pub mod lifecycle;
pub mod merge;
pub mod pbar;
pub mod replay;
pub mod report;
pub mod runner;
pub mod session;
pub mod source_loader;
pub mod sources;

pub use config::resolver as strategy_resolver;

pub(crate) use crate::series::bar::{parse_ts, parse_ts_required_err};
pub use crate::series::interval::{
    default_periods_per_year, infer_periods_per_year_from_spacing, periods_per_year_from_interval,
    periods_per_year_from_interval_for_class,
};
pub use crate::strategy::BuyAndHold;
pub use capsule::{
    engine_version, AuxiliaryInputHash, ManifestHashEntry, ReproducibilityCapsule,
    ResolvedExtraInstrument, ResolvedRunConfig,
};
pub use config::{
    parse_asset_class, parse_base_quote, parse_data_format, parse_economics_mode, parse_instrument,
    BacktestConfig, DataFormat, EconomicsMode, ExtraInstrument, FxFinancingSources,
    InstrumentEconomics, VariationMarginModel,
};
pub use corp_actions::{CorpAction, CorpActionKind, CorpActionLedger, CorpActionSettlement};
pub use cpp_build::build_cpp_strategy;
pub use economics::EconomicsRuntime;
pub use merge::{merge_sources_iter, MergedSources};
pub use pbar::{is_pbar_path, read_pbar, write_pbar};
pub use replay::read_events_jsonl;
pub use report::{
    BacktestParameters, BacktestReport, DataMetadata, DataSourceMetadata, FinalPosition,
    PendingOrder, ShortSellingReport,
};
pub use runner::BacktestRunner;
pub use session::{
    run_backtest, run_backtest_with_cancel, run_external_backtest,
    run_external_backtest_with_cancel,
};
pub use strategy_resolver::{detect_strategy, resolve_strategy_path, ResolvedStrategy};
