mod commands;
mod output;

use clap::Parser;
use clap::error::ErrorKind;
use commands::{Cli, Command, cancelled_error, error_exit_code, execute, serve};
use gehi_core::{ErrorCode, GehiError};
use output::{CommandTelemetry, OutputFormat, emit_error, emit_success};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tracing_subscriber::EnvFilter;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() {
    init_tracing_stderr();
    let started = Instant::now();

    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                err.exit();
            }
            let format = detect_raw_format();
            let gehi_err = GehiError::invalid_input(err.to_string().trim().to_owned()).with_hint(
                "Run `gehi --help` or `gehi <subcommand> --help` to inspect valid flags.",
            );
            emit_error(
                format,
                "cli",
                &gehi_err,
                Vec::new(),
                CommandTelemetry {
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    engine: None,
                },
            );
            std::process::exit(ErrorCode::InvalidInput.exit_code());
        }
    };

    let format = cli.global.effective_format();
    let cmd_name = cli.command.name();

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let cancel_signal = Arc::clone(&cancel);
    let cancel_notify_signal = Arc::clone(&cancel_notify);
    let signal_handle = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_signal.store(true, Ordering::SeqCst);
            cancel_notify_signal.notify_waiters();
        }
    });

    if let Command::Serve(ref serve_args) = cli.command {
        let res = serve::run_serve(
            &cli.global,
            serve_args,
            Arc::clone(&cancel),
            Arc::clone(&cancel_notify),
        )
        .await;
        signal_handle.abort();
        if let Err(err) = res {
            let code = error_exit_code(&err);
            let telemetry = CommandTelemetry {
                elapsed_ms: started.elapsed().as_millis() as u64,
                engine: None,
            };
            emit_error(format, cmd_name, &err, Vec::new(), telemetry);
            std::process::exit(code);
        }
        return;
    }

    let exec = execute(&cli.global, &cli.command, Arc::clone(&cancel)).await;
    signal_handle.abort();

    let telemetry = CommandTelemetry {
        elapsed_ms: started.elapsed().as_millis() as u64,
        engine: exec.metrics,
    };

    match exec.result {
        Ok(out) => {
            if cancel.load(Ordering::Relaxed) {
                let err = cancelled_error();
                emit_error(format, cmd_name, &err, exec.warnings, telemetry);
                std::process::exit(ErrorCode::Cancelled.exit_code());
            }
            emit_success(format, cmd_name, &out, exec.warnings, telemetry);
        }
        Err(err) => {
            let code = error_exit_code(&err);
            emit_error(format, cmd_name, &err, exec.warnings, telemetry);
            std::process::exit(code);
        }
    }
}

fn init_tracing_stderr() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

/// Best-effort check of raw argv for `--format text` when `clap::try_parse()` fails.
fn detect_raw_format() -> OutputFormat {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--json") {
        return OutputFormat::Json;
    }
    for (idx, arg) in args.iter().enumerate() {
        if arg == "--format"
            && let Some(val) = args.get(idx + 1)
            && val.eq_ignore_ascii_case("text")
        {
            return OutputFormat::Text;
        }
        if let Some(val) = arg.strip_prefix("--format=")
            && val.eq_ignore_ascii_case("text")
        {
            return OutputFormat::Text;
        }
    }
    OutputFormat::Json
}
