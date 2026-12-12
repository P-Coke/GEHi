use clap::ValueEnum;
use gehi_core::{ProgressCallback, ProgressEvent, ProgressPhase};
use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    None,
    Jsonl,
    Bar,
}

/// Resolves the effective progress mode (never emits ANSI `\r` spam when stderr is not a TTY).
pub fn resolve_progress_mode(explicit: Option<ProgressMode>) -> ProgressMode {
    let stderr_is_tty = io::stderr().is_terminal();
    match explicit {
        Some(ProgressMode::None) => ProgressMode::None,
        Some(ProgressMode::Jsonl) => ProgressMode::Jsonl,
        Some(ProgressMode::Bar) => {
            if stderr_is_tty {
                ProgressMode::Bar
            } else {
                ProgressMode::Jsonl
            }
        }
        None => {
            if stderr_is_tty {
                ProgressMode::Bar
            } else {
                ProgressMode::None
            }
        }
    }
}

struct ProgressState {
    last_emit: Option<Instant>,
    last_phase: Option<ProgressPhase>,
}

/// Builds a stderr-only `ProgressCallback` for long-running engine operations.
pub fn build_progress_callback(mode: ProgressMode) -> Option<ProgressCallback> {
    if mode == ProgressMode::None {
        return None;
    }

    let state = Arc::new(Mutex::new(ProgressState {
        last_emit: None,
        last_phase: None,
    }));
    let min_interval = match mode {
        ProgressMode::Jsonl => Duration::from_millis(500),
        ProgressMode::Bar => Duration::from_millis(120),
        ProgressMode::None => return None,
    };

    Some(Arc::new(move |ev: ProgressEvent| {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let phase_changed = guard.last_phase != Some(ev.phase);
        let finished =
            ev.phase == ProgressPhase::Completed || (ev.total > 0 && ev.completed >= ev.total);
        let throttle_ok = guard
            .last_emit
            .is_none_or(|prev| now.duration_since(prev) >= min_interval);

        if !phase_changed && !finished && !throttle_ok {
            return;
        }
        guard.last_emit = Some(now);
        guard.last_phase = Some(ev.phase);
        drop(guard);

        let mut stderr = io::stderr().lock();
        match mode {
            ProgressMode::Jsonl => {
                let line = serde_json::json!({
                    "type": "progress",
                    "phase": ev.phase,
                    "completed": ev.completed,
                    "total": ev.total,
                    "failed": ev.failed,
                    "cached": ev.cached,
                    "bytes_downloaded": ev.bytes_downloaded,
                    "message": ev.message,
                });
                let _ = writeln!(stderr, "{line}");
                let _ = stderr.flush();
            }
            ProgressMode::Bar => {
                let pct = if ev.total > 0 {
                    ((ev.completed.min(ev.total) as f64 / ev.total as f64) * 100.0).round() as u32
                } else {
                    0
                };
                let filled = ((pct as usize) * 20) / 100;
                let bar = format!("{}{}", "#".repeat(filled), "-".repeat(20 - filled));
                let _ = write!(
                    stderr,
                    "\r[{bar}] {pct:>3}% ({}/{}) cached={} failed={} {:.2} MB | {}   ",
                    ev.completed,
                    ev.total,
                    ev.cached,
                    ev.failed,
                    ev.bytes_downloaded as f64 / (1024.0 * 1024.0),
                    ev.message
                );
                if ev.phase == ProgressPhase::Completed {
                    let _ = writeln!(stderr);
                }
                let _ = stderr.flush();
            }
            ProgressMode::None => {}
        }
    }))
}
