use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "soro-result-cache-{prefix}-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn project(temp: &TempDir) -> PathBuf {
    let root = temp.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='result-cache-fixture'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
    )
    .unwrap();
    let source = fs::read_to_string("fixtures/weak-auth/src/lib.rs").unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
    root
}

fn run_test_with_command(
    root: &Path,
    target: &Path,
    command: &str,
    extra: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .arg("--target-dir")
        .arg(target)
        .arg("--test-command")
        .arg(command)
        .arg("--operator")
        .arg("AUTH-001")
        .args(extra)
        .output()
        .expect("soro-mutants should run")
}

fn run_test(root: &Path, target: &Path, extra: &[&str]) -> std::process::Output {
    run_test_with_command(root, target, "true", extra)
}

/// Runs every discovered mutant (no `--operator` filter) so retention tests
/// see the full four-mutant set of the copied weak-auth source.
fn run_full(root: &Path, target: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .arg("--target-dir")
        .arg(target)
        .arg("--test-command")
        .arg("true")
        .args(extra)
        .output()
        .expect("soro-mutants should run")
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn cached_outcomes_are_reused_when_identity_matches() {
    let temp = TempDir::new("hit");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(!stdout(&first).contains("(cache hit)"));
    assert!(target.join("result-cache.json").exists());

    let second = run_test(&root, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(stdout(&second).contains("(cache hit)"));
    assert!(stderr(&second).contains("1 hit(s), 0 miss(es)"));
}

#[test]
fn changing_test_command_invalidates_cached_outcomes() {
    let temp = TempDir::new("test-command");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));

    let second = run_test_with_command(&root, &target, "echo other", &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(stdout(&second).contains("cache miss"));
    assert!(stderr(&second).contains("cache identity does not match"));
}

#[test]
fn changing_source_invalidates_cached_outcomes() {
    let temp = TempDir::new("source");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));

    let source_path = root.join("src/lib.rs");
    let mut source = fs::read_to_string(&source_path).unwrap();
    source.push_str("\n// cache invalidation regression fixture\n");
    fs::write(&source_path, source).unwrap();

    let second = run_test(&root, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(stdout(&second).contains("cache miss"));
    assert!(stderr(&second).contains("cache identity does not match"));
}

#[test]
fn no_cache_prevents_reading_and_writing_results() {
    let temp = TempDir::new("disabled");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--no-cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(stderr(&first).contains("persistent result cache disabled"));
    assert!(!target.join("result-cache.json").exists());

    let second = run_test(&root, &target, &["--no-cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(!stdout(&second).contains("(cache hit)"));
}

#[test]
fn clear_cache_removes_stored_outcomes() {
    let temp = TempDir::new("clear");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(target.join("result-cache.json").exists());

    let second = run_test(&root, &target, &["--cache", "--clear-cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(stderr(&second).contains("cleared persistent result cache"));
    assert!(!stdout(&second).contains("(cache hit)"));
}

#[test]
fn tampered_cache_entries_are_not_reused() {
    let temp = TempDir::new("tamper");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));

    let cache_path = target.join("result-cache.json");
    let cache = fs::read_to_string(&cache_path).unwrap();
    let tampered = cache.replacen("\"outcome\": \"SURVIVED\"", "\"outcome\": \"KILLED\"", 1);
    assert_ne!(cache, tampered, "expected a stored SURVIVED outcome");
    fs::write(&cache_path, tampered).unwrap();

    let second = run_test(&root, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(!stdout(&second).contains("(cache hit)"));
    assert!(stderr(&second).contains("integrity check"));
}

#[test]
fn truncated_cache_is_reported_and_reexecuted() {
    let temp = TempDir::new("truncated");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));

    let cache_path = target.join("result-cache.json");
    let full = fs::read_to_string(&cache_path).unwrap();
    let mut cut = full.len() / 2;
    while cut > 0 && !full.is_char_boundary(cut) {
        cut -= 1;
    }
    assert!(cut > 0, "cache file should have content to truncate");
    fs::write(&cache_path, &full[..cut]).unwrap();

    let second = run_test(&root, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stderr(&second).contains("result cache miss: ignoring truncated cache file at"),
        "{}",
        stderr(&second)
    );
    assert!(
        !stdout(&second).contains("(cache hit)"),
        "truncated outcomes must never be counted as hits"
    );
    assert!(stdout(&second).contains("cache miss"));
}

#[test]
fn invalid_outcome_values_are_reported_and_reexecuted() {
    let temp = TempDir::new("bad-outcome");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_test(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));

    let cache_path = target.join("result-cache.json");
    let cache = fs::read_to_string(&cache_path).unwrap();
    let corrupt = cache.replacen("\"outcome\": \"SURVIVED\"", "\"outcome\": \"MAYBE\"", 1);
    assert_ne!(cache, corrupt, "expected a stored SURVIVED outcome");
    fs::write(&cache_path, corrupt).unwrap();

    let second = run_test(&root, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stderr(&second)
            .contains("result cache miss: ignoring cache entry with an invalid outcome value at"),
        "{}",
        stderr(&second)
    );
    assert!(
        !stdout(&second).contains("(cache hit)"),
        "corrupt outcomes must never be counted as hits"
    );

    let third = run_test(&root, &target, &["--cache"]);
    assert!(third.status.success(), "{}", stderr(&third));
    assert!(
        stdout(&third).contains("(cache hit)"),
        "the corrupt cache file should be repaired by the previous run"
    );
}

#[test]
fn cache_max_entries_prunes_the_oldest_stored_outcomes() {
    let temp = TempDir::new("prune-size");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_full(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert_eq!(stdout(&first).matches("(cache hit)").count(), 0);

    let second = run_full(&root, &target, &["--cache", "--cache-max-entries", "2"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stderr(&second).contains("result cache pruned: removed 2 of 4 stored outcome(s)"),
        "{}",
        stderr(&second)
    );
    assert_eq!(stdout(&second).matches("(cache hit)").count(), 2);
    assert_eq!(stdout(&second).matches("cache miss").count(), 2);

    // Pruning rewrites only the entries: identity and Cargo caches survive.
    assert!(target.join("cache-identity.json").exists());
    assert!(target.join("baseline").exists());
    assert!(target.join("mutants-shared").exists());
    let cache: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(target.join("result-cache.json")).unwrap())
            .unwrap();
    assert!(cache["identity"]["source_hash"].is_string());
    assert_eq!(cache["entries"].as_array().unwrap().len(), 2);
}

#[test]
fn cache_prune_dry_run_reports_without_modifying_the_cache() {
    let temp = TempDir::new("prune-dry");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_full(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    let cache_path = target.join("result-cache.json");
    let before = fs::read_to_string(&cache_path).unwrap();

    let second = run_full(
        &root,
        &target,
        &[
            "--cache",
            "--cache-max-entries",
            "2",
            "--cache-prune-dry-run",
        ],
    );
    assert!(second.status.success(), "{}", stderr(&second));
    let out = stdout(&second);
    assert!(out.contains("Would prune 2 stored outcome(s)"), "{out}");
    assert!(
        !out.contains("Baseline:"),
        "dry run must not execute mutants"
    );
    assert!(
        fs::read_to_string(&cache_path).unwrap() == before,
        "dry run must not modify the cache file"
    );

    let third = run_full(&root, &target, &["--cache"]);
    assert!(third.status.success(), "{}", stderr(&third));
    assert_eq!(
        stdout(&third).matches("(cache hit)").count(),
        4,
        "the cache must be untouched by the dry run"
    );
}

#[test]
fn cache_max_age_discards_stale_stored_outcomes() {
    let temp = TempDir::new("prune-age");
    let root = project(&temp);
    let target = temp.path().join("target");

    let first = run_full(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));

    std::thread::sleep(Duration::from_secs(2));

    let second = run_full(&root, &target, &["--cache", "--cache-max-age", "1s"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stderr(&second)
            .contains("result cache expired: discarded 4 stored outcome(s) older than 1s"),
        "{}",
        stderr(&second)
    );
    assert_eq!(stdout(&second).matches("(cache hit)").count(), 0);
    assert!(target.join("cache-identity.json").exists());

    let third = run_full(&root, &target, &["--cache"]);
    assert!(third.status.success(), "{}", stderr(&third));
    assert_eq!(
        stdout(&third).matches("(cache hit)").count(),
        4,
        "an expired cache should be rebuilt by the run that discarded it"
    );
}

#[test]
fn prune_preview_never_creates_or_clears_cache_state() {
    let temp = TempDir::new("prune-read-only");
    let root = project(&temp);
    let target = temp.path().join("target");
    let preview = run_full(
        &root,
        &target,
        &[
            "--cache",
            "--cache-max-entries",
            "2",
            "--cache-prune-dry-run",
        ],
    );
    assert!(preview.status.success(), "{}", stderr(&preview));
    assert!(!target.exists(), "preview created the cache directory");

    let first = run_full(&root, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    let cache_path = target.join("result-cache.json");
    let original = fs::read(&cache_path).unwrap();
    let refused = run_full(
        &root,
        &target,
        &[
            "--cache",
            "--clear-cache",
            "--cache-max-entries",
            "2",
            "--cache-prune-dry-run",
        ],
    );
    assert!(
        !refused.status.success(),
        "preview and clear must be incompatible"
    );
    assert_eq!(fs::read(cache_path).unwrap(), original);
}
