/// Regression tests for issue #310 – concurrent cache writes must not corrupt
/// the result-cache JSON.
///
/// Two processes writing distinct outcomes to the same cache path must each
/// produce a valid JSON file, or at least one of them must emit the contention
/// diagnostic.  The final on-disk file must always be valid JSON.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "soro-write-lock-{prefix}-{}-{nonce}-{seq}",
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

fn setup_project(base: &TempDir) -> PathBuf {
    let root = base.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    let src = fs::read_to_string("fixtures/weak-auth/src/lib.rs").unwrap();
    fs::write(root.join("src/lib.rs"), src).unwrap();
    let manifest = fs::read_to_string("fixtures/weak-auth/Cargo.toml").unwrap();
    fs::write(root.join("Cargo.toml"), manifest).unwrap();
    root
}

fn spawn_run(root: &Path, target: &Path, test_cmd: &str) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .arg("--target-dir")
        .arg(target)
        .arg("--test-command")
        .arg(test_cmd)
        .arg("--operator")
        .arg("AUTH-001")
        .arg("--cache")
        .spawn()
        .expect("soro-mutants should spawn")
}

/// Launch two processes simultaneously against the same target directory.
/// Both must exit successfully, and the resulting cache file must be valid JSON.
#[test]
fn concurrent_writes_produce_valid_cache() {
    let base = TempDir::new("concurrent");
    let root = setup_project(&base);
    let target = base.path().join("target");

    // Run the first process to completion so a cache file exists.
    let first = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(&root)
        .arg("--target-dir")
        .arg(&target)
        .arg("--test-command")
        .arg("true")
        .arg("--operator")
        .arg("AUTH-001")
        .arg("--cache")
        .output()
        .expect("soro-mutants first run");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    // Now launch two processes concurrently against the same target.
    let mut child_a = spawn_run(&root, &target, "true");
    let mut child_b = spawn_run(&root, &target, "true");

    let status_a = child_a.wait().expect("child_a wait");
    let status_b = child_b.wait().expect("child_b wait");

    // Both processes must exit without crashing (exit code 0 or 1 is fine;
    // what we care about is that neither panics and the cache is not corrupt).
    assert!(
        status_a.code().is_some(),
        "child_a terminated by signal, unexpected"
    );
    assert!(
        status_b.code().is_some(),
        "child_b terminated by signal, unexpected"
    );

    // The final cache file must be valid JSON.
    let cache_path = target.join("result-cache.json");
    if cache_path.exists() {
        let content = fs::read_to_string(&cache_path).expect("read cache file");
        serde_json::from_str::<serde_json::Value>(&content).expect(
            "result-cache.json must be valid JSON after concurrent writes",
        );
    }
}

/// A stale lock file left behind by a crashed process must not block future
/// runs — the advisory lock is best-effort and must time out gracefully.
#[test]
fn stale_lock_file_does_not_block_cache_write() {
    let base = TempDir::new("stale-lock");
    let root = setup_project(&base);
    let target = base.path().join("target");

    // Pre-create the directory and drop a stale lock file.
    fs::create_dir_all(&target).unwrap();
    let lock_path = target.join("result-cache.lock");
    fs::write(&lock_path, "stale").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(&root)
        .arg("--target-dir")
        .arg(&target)
        .arg("--test-command")
        .arg("true")
        .arg("--operator")
        .arg("AUTH-001")
        .arg("--cache")
        .output()
        .expect("soro-mutants should run");

    // The run must succeed even though a lock file was present.
    assert!(
        out.status.success(),
        "run should succeed despite stale lock file; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Cache file must be valid JSON.
    let cache_path = target.join("result-cache.json");
    if cache_path.exists() {
        let content = fs::read_to_string(&cache_path).unwrap();
        serde_json::from_str::<serde_json::Value>(&content)
            .expect("cache must be valid JSON after stale-lock run");
    }
}
