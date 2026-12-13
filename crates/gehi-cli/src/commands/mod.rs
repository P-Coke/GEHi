pub mod args;
pub mod batch;
pub mod cache;
pub mod catalog;
pub mod dates;
pub mod doctor;
pub mod download;
pub mod dump;
pub mod helpers;
pub mod plan;
pub mod serve;

pub use args::{Cli, Command, GlobalArgs};

use crate::output::CommandOutput;
use gehi_core::{EngineMetrics, ErrorCode, GehiError, Result};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Execution result carrying output/error, warnings, and engine telemetry snapshot.
pub struct CommandExecution {
    pub result: Result<CommandOutput>,
    pub warnings: Vec<String>,
    pub metrics: Option<EngineMetrics>,
}

pub async fn execute(
    global: &GlobalArgs,
    command: &Command,
    cancel: Arc<AtomicBool>,
) -> CommandExecution {
    let mut warnings = Vec::new();

    match command {
        Command::Doctor => doctor::exec_doctor(global, &mut warnings).await,
        Command::Dates(args) => dates::exec_dates(global, args, &mut warnings).await,
        Command::Catalog(args) => catalog::exec_catalog(global, args, &mut warnings).await,
        Command::Plan(args) => plan::exec_plan(global, args, &mut warnings).await,
        Command::Download(args) => {
            download::exec_download(global, args, cancel, &mut warnings).await
        }
        Command::Batch(args) => batch::exec_batch(global, args, cancel, &mut warnings).await,
        Command::Dump(args) => dump::exec_dump(global, args, cancel, &mut warnings).await,
        Command::Cache(args) => cache::exec_cache(global, args, &mut warnings).await,
        Command::Serve(_) => unreachable!("Command::Serve is handled directly in main()"),
    }
}

pub fn error_exit_code(err: &GehiError) -> i32 {
    err.code.exit_code()
}

pub fn cancelled_error() -> GehiError {
    GehiError::new(
        ErrorCode::Cancelled,
        "Operation interrupted by signal (Ctrl+C)",
        false,
        "Default --cache meta preserves metadata in meta.sqlite; pass --cache full to also preserve downloaded imagery tiles, or use `gehi batch --job-dir <DIR>` and `--resume <DIR>` to resume completed batch tasks.",
    )
}
