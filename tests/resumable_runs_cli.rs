use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Serializes runs that share the `fixtures/weak-auth` scratch directory.
static COMMAND_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn command_lock() -> &'static Mutex<()> {
    COMMAND_LOCK.get_or_init(|| Mutex::new(()))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "soro-resume-{prefix}-{}-{nonce}-{sequence}",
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

fn run_test(root: &Path, args: &[&str]) -> Output {
    let _guard = command_lock().lock().expect("resumable-run command lock");

    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .args(args)
        .output()
        .expect("soro-mutants test should run")
}

#[test]
fn test_creates_progress_file_and_updates_completed_mutants() {
    let temp = TempDir::new("progress");
    let target = temp.path().join("target");
    let progress_file = target.join("progress.json");
    let fixture = Path::new("fixtures/weak-auth");

    let out = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-001",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(progress_file.exists(), "progress file should be created");

    let content = fs::read_to_string(&progress_file).unwrap();
    let val: serde_json::Value = serde_json::from_str(&content).unwrap();
    assert_eq!(val["version"], 1);
    assert!(!val["completed"].as_array().unwrap().is_empty());
}

#[test]
fn resume_skips_already_completed_mutants() {
    let temp = TempDir::new("resume");
    let target = temp.path().join("target");
    let fixture = Path::new("fixtures/weak-auth");

    // First run creates progress
    let out1 = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-001",
        ],
    );
    assert!(out1.status.success());

    // Second run with --resume
    let out2 = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-001",
            "--resume",
        ],
    );
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout = String::from_utf8(out2.stdout).unwrap();
    assert!(
        stdout.contains("(resumed)"),
        "completed mutants should be reported as resumed"
    );
}

#[test]
fn resume_refuses_when_configuration_changes() {
    let temp = TempDir::new("incompatible");
    let target = temp.path().join("target");
    let fixture = Path::new("fixtures/weak-auth");

    let out1 = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-001",
        ],
    );
    assert!(out1.status.success());

    // Try to resume with a different test-command
    let out2 = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "echo changed",
            "--operator",
            "AUTH-001",
            "--resume",
        ],
    );
    assert_eq!(out2.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr.contains("test command changed"),
        "incompatible test command should refuse resume"
    );
}

#[test]
fn resume_refuses_when_operator_changes() {
    let temp = TempDir::new("incompat-op");
    let target = temp.path().join("target");
    let fixture = Path::new("fixtures/weak-auth");

    let out1 = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-001",
        ],
    );
    assert!(out1.status.success());

    let out2 = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-002",
            "--resume",
        ],
    );
    assert_eq!(out2.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr.contains("operator configuration changed"),
        "incompatible operator should refuse resume"
    );
}

#[test]
fn resume_handles_malformed_progress_file() {
    let temp = TempDir::new("malformed");
    let target = temp.path().join("target");
    let progress_file = target.join("progress.json");
    fs::create_dir_all(&target).unwrap();
    fs::write(&progress_file, "this is not valid json").unwrap();
    let fixture = Path::new("fixtures/weak-auth");

    let out = run_test(
        fixture,
        &[
            "--target-dir",
            target.to_str().unwrap(),
            "--test-command",
            "true",
            "--operator",
            "AUTH-001",
            "--resume",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("malformed progress file"),
        "malformed progress file should be rejected cleanly"
    );
}

#[test]
fn concurrent_runs_sharing_a_progress_file_fail_loudly() {
    let _guard = command_lock().lock().expect("resumable-run command lock");

    let temp = TempDir::new("overlap");
    let target = temp.path().join("target");
    let fixture = Path::new("fixtures/weak-auth");
    let lock_path = target.join("progress.json.lock");
    let args = [
        "--target-dir",
        target.to_str().unwrap(),
        "--test-command",
        "sleep 30",
        "--operator",
        "AUTH-001",
    ];

    let mut first = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(fixture)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("first run should start");

    let deadline = Instant::now() + Duration::from_secs(30);
    while !lock_path.exists() {
        assert!(
            Instant::now() < deadline,
            "first run never created the progress lock at {}",
            lock_path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let second = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(fixture)
        .args(args)
        .output()
        .expect("second run should start");
    assert!(
        !second.status.success(),
        "second run must not proceed while the first holds the lock"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("another run is already using progress file"),
        "{stderr}"
    );
    assert!(
        first.try_wait().expect("first run status").is_none(),
        "first run should still hold the progress lock"
    );

    let clean = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("clean")
        .arg(fixture)
        .arg("--target-dir")
        .arg(&target)
        .output()
        .expect("clean should start");
    assert!(!clean.status.success(), "clean must refuse an active run");
    assert!(lock_path.exists(), "clean must preserve the active lock");

    let _ = first.kill();
    let _ = first.wait();
}
