use crate::engine::types::ProvenanceReport;
use crate::error::{ErrorCode, GehiError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Lifecycle state of a task in [`JobLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLedgerStatus {
    Pending,
    Done,
    Failed,
    Skipped,
}

/// Persistent ledger record for one batch task in `job_state.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLedgerEntry {
    pub task_id: String,
    pub status: TaskLedgerStatus,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceReport>,
    pub updated_at_utc: String,
}

/// Persistent job ledger stored in `job_dir/job_state.jsonl`, with failure exports
/// `failed_tasks.jsonl` and `failed_tasks.csv`.
#[derive(Debug, Clone)]
pub struct JobLedger {
    job_dir: PathBuf,
    entries: BTreeMap<String, JobLedgerEntry>,
}

impl JobLedger {
    /// Opens or initializes a [`JobLedger`] in `job_dir`, replaying any existing `job_state.jsonl`.
    pub fn open(job_dir: impl AsRef<Path>) -> Result<Self> {
        let job_dir = job_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&job_dir)?;

        let mut entries = BTreeMap::new();
        let state_path = job_dir.join("job_state.jsonl");
        if state_path.is_file() {
            let file = std::fs::File::open(&state_path)?;
            let reader = std::io::BufReader::new(file);
            for line in reader.lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<JobLedgerEntry>(trimmed) {
                    entries.insert(entry.task_id.clone(), entry);
                }
            }
        }

        Ok(Self { job_dir, entries })
    }

    pub fn job_dir(&self) -> &Path {
        &self.job_dir
    }

    pub fn get(&self, task_id: &str) -> Option<&JobLedgerEntry> {
        self.entries.get(task_id)
    }

    pub fn entries(&self) -> &BTreeMap<String, JobLedgerEntry> {
        &self.entries
    }

    /// Appends `entry` to `job_state.jsonl` and updates the in-memory ledger state.
    pub fn record(&mut self, entry: JobLedgerEntry) -> Result<()> {
        let state_path = self.job_dir.join("job_state.jsonl");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state_path)?;
        let line = serde_json::to_string(&entry)
            .map_err(|e| GehiError::io(format!("Failed to serialize ledger entry: {e}")))?;
        writeln!(file, "{line}")?;
        file.flush()?;
        self.entries.insert(entry.task_id.clone(), entry);
        Ok(())
    }

    /// Persists `failed_tasks.jsonl` and `failed_tasks.csv` summarizing all currently failed tasks.
    pub fn write_failure_reports(&self) -> Result<(PathBuf, PathBuf)> {
        let failed: Vec<&JobLedgerEntry> = self
            .entries
            .values()
            .filter(|e| e.status == TaskLedgerStatus::Failed)
            .collect();

        // 1. failed_tasks.jsonl
        let jsonl_path = self.job_dir.join("failed_tasks.jsonl");
        {
            let mut tmp = NamedTempFile::new_in(&self.job_dir)?;
            for entry in &failed {
                let line = serde_json::to_string(entry).map_err(|e| {
                    GehiError::io(format!("Failed to serialize failed_tasks.jsonl entry: {e}"))
                })?;
                writeln!(tmp, "{line}")?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(&jsonl_path).map_err(|e| {
                GehiError::io(format!(
                    "Failed to persist '{}': {}",
                    jsonl_path.display(),
                    e.error
                ))
            })?;
        }

        // 2. failed_tasks.csv
        let csv_path = self.job_dir.join("failed_tasks.csv");
        {
            let tmp = NamedTempFile::new_in(&self.job_dir)?;
            {
                let mut wtr = csv::Writer::from_writer(tmp.as_file());
                wtr.write_record([
                    "task_id",
                    "out_path",
                    "error_code",
                    "retryable",
                    "error_message",
                    "updated_at_utc",
                ])
                .map_err(|e| {
                    GehiError::io(format!("Failed to write failed_tasks.csv header: {e}"))
                })?;
                for entry in &failed {
                    let code_str = entry
                        .error_code
                        .map(|c| format!("{c:?}"))
                        .unwrap_or_default();
                    wtr.write_record([
                        entry.task_id.as_str(),
                        &entry.out_path.to_string_lossy(),
                        code_str.as_str(),
                        if entry.retryable { "true" } else { "false" },
                        entry.error_message.as_deref().unwrap_or(""),
                        entry.updated_at_utc.as_str(),
                    ])
                    .map_err(|e| {
                        GehiError::io(format!("Failed to write failed_tasks.csv row: {e}"))
                    })?;
                }
                wtr.flush()
                    .map_err(|e| GehiError::io(format!("Failed to flush failed_tasks.csv: {e}")))?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(&csv_path).map_err(|e| {
                GehiError::io(format!(
                    "Failed to persist '{}': {}",
                    csv_path.display(),
                    e.error
                ))
            })?;
        }

        Ok((jsonl_path, csv_path))
    }
}
