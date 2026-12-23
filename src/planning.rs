//! Work that happens before mutants run: the `--plan` disk estimate and the
//! `--schedule-from` execution order. Nothing here changes an outcome.

use crate::{worktree::project_entries, Mutant};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt, fs,
    io::Write,
    path::{Path, PathBuf},
};

/// Files occupy whole blocks, so each one is rounded up to this size.
const BLOCK: u64 = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Capacity {
    Fits,
    Insufficient,
    Unknown,
}

#[derive(Debug, Serialize)]
pub(crate) struct WorkerPlan {
    pub(crate) worktree: PathBuf,
    pub(crate) target_dir: PathBuf,
}

/// Scratch space a run needs for its copies of the project.
#[derive(Debug, Serialize)]
pub(crate) struct DiskPlan {
    mutants: usize,
    workers: Vec<WorkerPlan>,
    files_per_copy: usize,
    bytes_per_copy: u64,
    scratch_root: PathBuf,
    scratch_bytes_required: u64,
    scratch_bytes_available: Option<u64>,
    capacity: Capacity,
}

impl DiskPlan {
    /// Measures the project without writing anything. Each worker holds at
    /// most one copy at a time, so the peak is one copy per worker.
    pub(crate) fn measure(
        root: &Path,
        ignored: &[PathBuf],
        scratch_root: &Path,
        mutants: usize,
        workers: Vec<WorkerPlan>,
    ) -> Result<Self> {
        let mut files_per_copy = 0;
        let mut bytes_per_copy = 0u64;
        for entry in project_entries(root, ignored)? {
            if !entry.is_dir {
                let path = root.join(&entry.relative);
                let length = fs::metadata(&path)
                    .with_context(|| format!("cannot inspect {}", path.display()))?
                    .len();
                files_per_copy += 1;
                bytes_per_copy =
                    bytes_per_copy.saturating_add(length.div_ceil(BLOCK).saturating_mul(BLOCK));
            }
        }
        let scratch_bytes_required = bytes_per_copy.saturating_mul(workers.len() as u64);
        let scratch_bytes_available = available_bytes(scratch_root);
        let capacity = match scratch_bytes_available {
            None => Capacity::Unknown,
            Some(available) if available < scratch_bytes_required => Capacity::Insufficient,
            Some(_) => Capacity::Fits,
        };
        Ok(Self {
            mutants,
            workers,
            files_per_copy,
            bytes_per_copy,
            scratch_root: scratch_root.to_path_buf(),
            scratch_bytes_required,
            scratch_bytes_available,
            capacity,
        })
    }

    pub(crate) fn print(&self, output: &mut dyn Write, json: bool) -> Result<()> {
        if json {
            let report = serde_json::json!({ "schema_version": 1, "plan": self });
            writeln!(output, "{}", serde_json::to_string_pretty(&report)?)?;
            return Ok(());
        }
        writeln!(output, "Plan (nothing was executed)")?;
        writeln!(output, "Mutants:           {}", self.mutants)?;
        writeln!(output, "Workers:           {}", self.workers.len())?;
        writeln!(
            output,
            "Project copy:      {} in {} file(s)",
            Bytes(self.bytes_per_copy),
            self.files_per_copy
        )?;
        writeln!(output, "Scratch root:      {}", self.scratch_root.display())?;
        writeln!(
            output,
            "Scratch required:  {}",
            Bytes(self.scratch_bytes_required)
        )?;
        match self.scratch_bytes_available {
            Some(available) => writeln!(output, "Scratch available: {}", Bytes(available))?,
            None => writeln!(output, "Scratch available: unknown on this platform")?,
        }
        writeln!(output, "Cargo build caches are not included.")?;
        Ok(())
    }

    /// An error when the copies cannot fit, so scripts can gate on the plan.
    pub(crate) fn ensure_fits(&self) -> Result<()> {
        if self.capacity == Capacity::Insufficient {
            bail!(
                "insufficient scratch space at {}: {} required, {} available; lower --jobs or choose another --scratch-dir",
                self.scratch_root.display(),
                Bytes(self.scratch_bytes_required),
                Bytes(self.scratch_bytes_available.unwrap_or(0))
            );
        }
        Ok(())
    }
}

struct Bytes(u64);

impl fmt::Display for Bytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut value = self.0 as f64;
        for unit in ["B", "KiB", "MiB", "GiB"] {
            if value < 1024.0 {
                return if unit == "B" {
                    write!(formatter, "{value} {unit}")
                } else {
                    write!(formatter, "{value:.1} {unit}")
                };
            }
            value /= 1024.0;
        }
        write!(formatter, "{value:.1} TiB")
    }
}

/// Space available to this user where `path` is, or would be created.
#[cfg(unix)]
fn available_bytes(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|path| path.exists())?;
    let stats = rustix::fs::statvfs(existing).ok()?;
    Some(stats.f_bavail.saturating_mul(stats.f_frsize))
}

#[cfg(not(unix))]
fn available_bytes(_path: &Path) -> Option<u64> {
    None
}

#[derive(Deserialize)]
struct HistoryReport {
    results: Vec<HistoryResult>,
}

#[derive(Deserialize)]
struct HistoryResult {
    mutant: HistoryMutant,
    timing: Option<HistoryTiming>,
}

#[derive(Deserialize)]
struct HistoryTiming {
    total_ms: u64,
}

/// What identifies a mutant across runs. Its ID and line are left out because
/// unrelated edits change them.
#[derive(Deserialize, Eq, Hash, PartialEq)]
struct HistoryMutant {
    operator: String,
    file: PathBuf,
    function: Option<String>,
    original: String,
    replacement: String,
}

/// Mutant durations from an earlier `test --timing --json` report.
pub(crate) struct DurationHistory(HashMap<HistoryMutant, u64>);

impl DurationHistory {
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("cannot read --schedule-from {}", path.display()))?;
        let report: HistoryReport = serde_json::from_str(&content).with_context(|| {
            format!(
                "--schedule-from {} is not a `test --json` report",
                path.display()
            )
        })?;
        let mut durations = HashMap::new();
        for result in report.results {
            if let Some(timing) = result.timing {
                // Identical edits in one function share a key; keep the longest.
                let longest = durations.entry(result.mutant).or_insert(0);
                *longest = timing.total_ms.max(*longest);
            }
        }
        Ok(Self(durations))
    }

    fn duration(&self, mutant: &Mutant) -> Option<u64> {
        self.0
            .get(&HistoryMutant {
                operator: mutant.operator.clone(),
                file: mutant.file.clone(),
                function: mutant.function.clone(),
                original: mutant.original.clone(),
                replacement: mutant.replacement.clone(),
            })
            .copied()
    }

    /// Execution order as indices into `mutants`, and how many have a duration.
    ///
    /// Mutants without a duration start first, since any of them may be long.
    /// The rest follow from longest to shortest. Ties keep their input order,
    /// so a history without a match leaves the order unchanged.
    pub(crate) fn order(&self, mutants: &[Mutant]) -> (Vec<usize>, usize) {
        let durations: Vec<_> = mutants.iter().map(|mutant| self.duration(mutant)).collect();
        let mut order: Vec<usize> = (0..mutants.len()).collect();
        order.sort_by_key(|&index| std::cmp::Reverse(durations[index].unwrap_or(u64::MAX)));
        (order, durations.iter().flatten().count())
    }
}
