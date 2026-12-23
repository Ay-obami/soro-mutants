//! Storage for the opt-in persistent result cache.
//!
//! This module owns the file format, integrity checks, and atomic writes. The
//! runner owns policy: when to use the cache, which outcomes may be reused, and
//! what to tell the user. `docs/result-cache.md` documents the format.

use crate::{DeterministicHasher, Mutant, Outcome};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs,
    path::{Path, PathBuf},
};

const RESULT_CACHE_VERSION: u32 = 2;

/// Every input that may change a mutation outcome is part of this identity.
/// `docs/result-cache.md` documents each field and the reason it is included.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultCacheIdentity {
    pub(crate) workspace_root: String,
    pub(crate) source_hash: String,
    pub(crate) workspace_source_hash: String,
    pub(crate) lockfile_hash: String,
    pub(crate) toolchain_file_hash: String,
    #[serde(default)]
    pub(crate) cargo_config_hash: String,
    pub(crate) test_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compile_command: Option<String>,
    pub(crate) rustc_version: Option<String>,
    pub(crate) cargo_version: Option<String>,
    pub(crate) packages: Vec<String>,
    pub(crate) operator: Option<String>,
    pub(crate) file: Vec<String>,
    pub(crate) function: Vec<String>,
    pub(crate) test_dir: Option<String>,
    pub(crate) exclude_globs: Vec<String>,
    #[serde(default)]
    pub(crate) follow_includes: bool,
    #[serde(default)]
    pub(crate) entrypoints_only: bool,
    #[serde(default)]
    pub(crate) include_globs: Vec<String>,
    pub(crate) shard: Option<String>,
    #[serde(default)]
    pub(crate) sample: Option<String>,
    pub(crate) changed_file: Vec<String>,
    pub(crate) diff_base: Option<String>,
    pub(crate) changed_functions: bool,
    pub(crate) jobs: usize,
    #[serde(default)]
    pub(crate) scratch_dir: Option<String>,
    pub(crate) execution_env_hash: String,
    pub(crate) compile_timeout_seconds: u64,
    pub(crate) test_timeout_seconds: u64,
    #[serde(default)]
    pub(crate) test_retries: u16,
}

/// A finished mutant as stored in the result cache and the progress file.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct CompletedMutant {
    id: String,
    operator: String,
    file: PathBuf,
    line: usize,
    original: String,
    replacement: String,
    pub(crate) outcome: Outcome,
}

impl CompletedMutant {
    pub(crate) fn new(mutant: &Mutant, outcome: Outcome) -> Self {
        Self {
            id: mutant.id.clone(),
            operator: mutant.operator.clone(),
            file: mutant.file.clone(),
            line: mutant.span.line,
            original: mutant.original.clone(),
            replacement: mutant.replacement.clone(),
            outcome,
        }
    }

    /// Whether this record describes `mutant`. IDs are not compared because
    /// they depend on the active selection.
    pub(crate) fn matches(&self, mutant: &Mutant) -> bool {
        self.operator == mutant.operator
            && self.file == mutant.file
            && self.line == mutant.span.line
            && self.original == mutant.original
            && self.replacement == mutant.replacement
    }
}

/// Why an existing cache file was not used.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CacheRejection {
    Malformed { path: PathBuf },
    Corrupt { path: PathBuf, reason: String },
    UnsupportedVersion { version: u32, path: PathBuf },
    IdentityMismatch,
    IntegrityFailure,
}

impl fmt::Display for CacheRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { path } => {
                write!(formatter, "ignoring malformed cache at {}", path.display())
            }
            Self::Corrupt { path, reason } => {
                write!(formatter, "ignoring {reason} at {}", path.display())
            }
            Self::UnsupportedVersion { version, path } => write!(
                formatter,
                "unsupported cache version {version} at {}",
                path.display()
            ),
            Self::IdentityMismatch => {
                formatter.write_str("cache identity does not match the current run")
            }
            Self::IntegrityFailure => {
                formatter.write_str("stored outcomes failed their integrity check")
            }
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct CacheFile {
    version: u32,
    identity: ResultCacheIdentity,
    /// Digest of `entries`; any out-of-band edit invalidates the whole cache.
    entries_hash: String,
    entries: Vec<CompletedMutant>,
}

/// The exclusive-create lock prevents concurrent read/merge/write sequences.
struct CacheWriteLock(PathBuf);
impl Drop for CacheWriteLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Outcomes stored for one complete run identity.
#[derive(Debug)]
pub(crate) struct ResultCache {
    path: PathBuf,
    identity: ResultCacheIdentity,
    pub(crate) entries: Vec<CompletedMutant>,
    retention_age: Option<u64>,
    retention_max: Option<u64>,
}

impl ResultCache {
    /// Location of the cache file under a target directory.
    pub(crate) fn path_in(cache_base: &Path) -> PathBuf {
        cache_base.join("result-cache.json")
    }

    /// Opens the cache at `path` for `identity`.
    ///
    /// A file that cannot be trusted yields an empty cache and the reason. It
    /// is replaced by the next [`save`](Self::save).
    pub(crate) fn open(
        path: &Path,
        identity: ResultCacheIdentity,
    ) -> Result<(Self, Option<CacheRejection>)> {
        let mut cache = Self {
            path: path.to_path_buf(),
            identity,
            entries: Vec::new(),
            retention_age: None,
            retention_max: None,
        };
        if !path.exists() {
            return Ok((cache, None));
        }
        let content = fs::read_to_string(path)
            .with_context(|| format!("cannot read result cache at {}", path.display()))?;
        match cache.accept(&content) {
            Ok(entries) => {
                cache.entries = entries;
                Ok((cache, None))
            }
            Err(rejection) => Ok((cache, Some(rejection))),
        }
    }

    fn accept(&self, content: &str) -> Result<Vec<CompletedMutant>, CacheRejection> {
        let file: CacheFile = serde_json::from_str(content).map_err(|error| {
            let reason = if error.classify() == serde_json::error::Category::Eof {
                Some("truncated cache file")
            } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(content) {
                let invalid =
                    value
                        .get("entries")
                        .and_then(|v| v.as_array())
                        .is_some_and(|entries| {
                            entries.iter().any(|entry| {
                                !matches!(
                                    entry.get("outcome").and_then(|v| v.as_str()),
                                    Some("KILLED" | "SURVIVED" | "UNVIABLE" | "TIMEOUT")
                                )
                            })
                        });
                if invalid {
                    Some("cache entry with an invalid outcome value")
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(reason) = reason {
                CacheRejection::Corrupt {
                    path: self.path.clone(),
                    reason: reason.to_owned(),
                }
            } else {
                CacheRejection::Malformed {
                    path: self.path.clone(),
                }
            }
        })?;
        if file.version != RESULT_CACHE_VERSION {
            return Err(CacheRejection::UnsupportedVersion {
                version: file.version,
                path: self.path.clone(),
            });
        }
        if file.identity != self.identity {
            return Err(CacheRejection::IdentityMismatch);
        }
        if file.entries_hash != hash_entries(&file.entries) {
            return Err(CacheRejection::IntegrityFailure);
        }
        Ok(file.entries)
    }

    pub(crate) fn set_retention(&mut self, age: Option<u64>, max: Option<u64>) {
        self.retention_age = age;
        self.retention_max = max;
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn find(&self, mutant: &Mutant) -> Option<&CompletedMutant> {
        self.entries.iter().find(|entry| entry.matches(mutant))
    }

    /// Adds or updates an outcome in memory; call [`save`](Self::save) to persist it.
    pub(crate) fn record(&mut self, mutant: &Mutant, outcome: Outcome) {
        let completed = CompletedMutant::new(mutant, outcome);
        match self.entries.iter_mut().find(|entry| entry.matches(mutant)) {
            Some(entry) => *entry = completed,
            None => self.entries.push(completed),
        }
    }

    /// Writes the cache atomically: a temporary file, then a rename.
    pub(crate) fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = self.path.with_extension("lock");
        let _lock = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => CacheWriteLock(lock_path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                crate::diagnostics::warning(
                    "result cache write contention: lock exists; skipping cache write",
                );
                return Ok(());
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot lock result cache at {}", lock_path.display())
                })
            }
        };
        let expired = self.retention_age.is_some_and(|limit| {
            fs::metadata(&self.path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > limit)
        });
        let mut entries = match if expired {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        } else {
            fs::read_to_string(&self.path)
        } {
            Ok(content) => match self.accept(&content) {
                Ok(entries) => entries,
                Err(CacheRejection::IdentityMismatch) => {
                    crate::diagnostics::warning("result cache write contention or identity changed: replacing outcomes for a different run");
                    Vec::new()
                }
                Err(_) => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        for entry in &self.entries {
            let matching = entries.iter_mut().find(|old| {
                old.operator == entry.operator
                    && old.file == entry.file
                    && old.line == entry.line
                    && old.original == entry.original
                    && old.replacement == entry.replacement
            });
            if let Some(existing) = matching {
                *existing = entry.clone();
            } else {
                entries.push(entry.clone());
            }
        }
        if let Some(max) = self.retention_max {
            let excess = entries
                .len()
                .saturating_sub(usize::try_from(max).unwrap_or(usize::MAX));
            entries.drain(..excess);
        }
        let json = serde_json::to_string_pretty(&CacheFile {
            version: RESULT_CACHE_VERSION,
            identity: self.identity.clone(),
            entries_hash: hash_entries(&entries),
            entries,
        })?;
        let temporary = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&temporary, json)?;
        fs::rename(&temporary, &self.path)?;
        Ok(())
    }
}

fn hash_entries(entries: &[CompletedMutant]) -> String {
    let Ok(json) = serde_json::to_string(entries) else {
        return "unserializable".to_owned();
    };
    let mut hasher = DeterministicHasher::new();
    hasher.write_str(&json);
    hasher.hex()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cargo_soro_mutants::span::SourceSpan;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TempCache(PathBuf);

    impl TempCache {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "soro-cache-store-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            )))
        }

        fn path(&self) -> PathBuf {
            ResultCache::path_in(&self.0)
        }
    }

    impl Drop for TempCache {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn identity(source_hash: &str) -> ResultCacheIdentity {
        serde_json::from_value(serde_json::json!({
            "workspace_root": "/project", "source_hash": source_hash,
            "workspace_source_hash": "w", "lockfile_hash": "absent",
            "toolchain_file_hash": "absent", "test_command": "cargo test -q",
            "rustc_version": null, "cargo_version": null, "packages": [],
            "operator": null, "file": [], "function": [], "test_dir": null,
            "exclude_globs": [], "shard": null, "changed_file": [],
            "diff_base": null, "changed_functions": false, "jobs": 1,
            "execution_env_hash": "e", "compile_timeout_seconds": 120,
            "test_timeout_seconds": 120
        }))
        .unwrap()
    }

    fn mutant(line: usize) -> Mutant {
        Mutant {
            id: format!("M{line:04}"),
            operator: "AUTH-001".into(),
            file: "src/lib.rs".into(),
            function: None,
            span: SourceSpan {
                line,
                column: 1,
                end_line: line,
                end_column: 20,
            },
            original: "a.require_auth()".into(),
            replacement: "()".into(),
            description: "remove".into(),
            start_byte: 0,
            end_byte: 16,
        }
    }

    #[test]
    fn cache_writer_child() {
        let Some(path) = std::env::var_os("SORO_CACHE_TEST_CHILD_PATH") else {
            return;
        };
        let line: usize = std::env::var("SORO_CACHE_TEST_CHILD_LINE")
            .unwrap()
            .parse()
            .unwrap();
        let (mut cache, _) = ResultCache::open(Path::new(&path), identity("child")).unwrap();
        cache.record(
            &mutant(line),
            if line == 3 {
                Outcome::Killed
            } else {
                Outcome::Survived
            },
        );
        cache.save().unwrap();
    }

    #[test]
    fn separate_processes_preserve_entries_or_report_contention() {
        let temp = TempCache::new();
        fs::create_dir_all(&temp.0).unwrap();
        let launch = |line: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "result_cache::tests::cache_writer_child",
                    "--nocapture",
                ])
                .env("SORO_CACHE_TEST_CHILD_PATH", temp.path())
                .env("SORO_CACHE_TEST_CHILD_LINE", line)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let a = launch("3");
        let b = launch("5");
        let a = a.wait_with_output().unwrap();
        let b = b.wait_with_output().unwrap();
        assert!(a.status.success() && b.status.success());
        let warnings = format!(
            "{}{}",
            String::from_utf8_lossy(&a.stderr),
            String::from_utf8_lossy(&b.stderr)
        );
        let (stored, rejected) = ResultCache::open(&temp.path(), identity("child")).unwrap();
        assert_eq!(rejected, None);
        assert!(
            (stored.find(&mutant(3)).is_some() && stored.find(&mutant(5)).is_some())
                || warnings.contains("contention"),
            "{warnings}"
        );
    }

    #[test]
    fn independently_opened_writers_preserve_distinct_outcomes() {
        let temp = TempCache::new();
        let (mut first, _) = ResultCache::open(&temp.path(), identity("s")).unwrap();
        let (mut second, _) = ResultCache::open(&temp.path(), identity("s")).unwrap();
        first.record(&mutant(3), Outcome::Killed);
        second.record(&mutant(5), Outcome::Survived);
        first.save().unwrap();
        second.save().unwrap();
        let (saved, rejected) = ResultCache::open(&temp.path(), identity("s")).unwrap();
        assert_eq!(rejected, None);
        assert!(matches!(
            saved.find(&mutant(3)).unwrap().outcome,
            Outcome::Killed
        ));
        assert!(matches!(
            saved.find(&mutant(5)).unwrap().outcome,
            Outcome::Survived
        ));
    }

    fn saved(temp: &TempCache) -> ResultCache {
        let (mut cache, rejected) = ResultCache::open(&temp.path(), identity("s")).unwrap();
        assert_eq!(rejected, None);
        cache.record(&mutant(3), Outcome::Killed);
        cache.save().unwrap();
        cache
    }

    #[test]
    fn saved_outcomes_are_found_again_and_updated_in_place() {
        let temp = TempCache::new();
        saved(&temp);
        let (mut cache, rejected) = ResultCache::open(&temp.path(), identity("s")).unwrap();
        assert_eq!(rejected, None);
        assert_eq!(cache.find(&mutant(3)).unwrap().outcome, Outcome::Killed);
        assert!(cache.find(&mutant(4)).is_none());

        cache.record(&mutant(3), Outcome::Survived);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.find(&mutant(3)).unwrap().outcome, Outcome::Survived);
    }

    #[test]
    fn file_format_is_stable() {
        let temp = TempCache::new();
        saved(&temp);
        let content = fs::read_to_string(temp.path()).unwrap();
        let file: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(file.as_object().unwrap().len(), 4);
        assert_eq!(file["version"], 2);
        assert_eq!(file["identity"]["source_hash"], "s");
        assert!(file["entries_hash"].is_string());
        assert_eq!(
            file["entries"],
            serde_json::json!([{
                "id": "M0003", "operator": "AUTH-001", "file": "src/lib.rs", "line": 3,
                "original": "a.require_auth()", "replacement": "()", "outcome": "KILLED"
            }])
        );
    }

    #[test]
    fn untrusted_files_yield_an_empty_cache_and_a_reason() {
        let temp = TempCache::new();
        let path = temp.path();
        saved(&temp);
        let valid = fs::read_to_string(&path).unwrap();

        let (cache, rejected) = ResultCache::open(&path, identity("changed")).unwrap();
        assert_eq!(cache.len(), 0);
        assert_eq!(rejected, Some(CacheRejection::IdentityMismatch));

        for (content, expected) in [
            (
                "{".to_owned(),
                CacheRejection::Corrupt {
                    path: path.clone(),
                    reason: "truncated cache file".to_owned(),
                },
            ),
            (
                valid.replace("\"version\": 2", "\"version\": 9"),
                CacheRejection::UnsupportedVersion {
                    version: 9,
                    path: path.clone(),
                },
            ),
            (
                valid.replace("KILLED", "SURVIVED"),
                CacheRejection::IntegrityFailure,
            ),
        ] {
            fs::write(&path, content).unwrap();
            let (cache, rejected) = ResultCache::open(&path, identity("s")).unwrap();
            assert_eq!(cache.len(), 0);
            assert_eq!(rejected, Some(expected));
        }
    }
}
