use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture {
    root: PathBuf,
    logs: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "soro-failure-log-{name}-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        let root = base.join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"failure_log_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub struct Address;\nimpl Address { pub fn require_auth(&self) {} }\npub fn check(user: Address) { user.require_auth(); }\n",
        )
        .unwrap();
        Self {
            root,
            logs: base.join("logs"),
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg("test")
            .arg(&self.root)
            .args(["--operator", "AUTH-001", "--timeout", "60", "--no-progress"])
            .args(args)
            .env("SORO_MUTANTS_TEST_SECRET", "hunter2-secret-value")
            .output()
            .expect("cargo-soro-mutants should run")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(base) = self.root.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

#[test]
fn failure_logs_are_off_by_default() {
    let fixture = Fixture::new("default-off");
    let output = fixture.run(&["--test-command", "echo baseline-ok"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.logs.exists());
}

#[test]
fn failed_test_phase_writes_redacted_mutant_log() {
    let fixture = Fixture::new("test-phase");
    // Baseline runs in the original checkout and passes; the mutant runs
    // in a scratch worktree, where the same command fails.
    let output = fixture.run(&[
        "--test-command",
        "case \"$PWD\" in *.soro-mutants-worktree*) echo \"leaked $SORO_MUTANTS_TEST_SECRET\"; echo mutant-failure >&2; exit 1;; *) echo ok;; esac",
        "--failure-log-dir",
        fixture.logs.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Killed    : 1"), "{stdout}");

    let log = fs::read_to_string(fixture.logs.join("M0001-test.log")).unwrap();
    assert!(log.contains("mutant: M0001"), "{log}");
    assert!(log.contains("phase: test"), "{log}");
    assert!(log.contains("mutant-failure"), "{log}");
    assert!(log.contains("[REDACTED]"), "{log}");
    assert!(!log.contains("hunter2-secret-value"), "{log}");
    assert!(fixture.logs.join(".soro-mutants-failure-logs").exists());
    // Original checkout source is untouched.
    assert!(fs::read_to_string(fixture.root.join("src/lib.rs"))
        .unwrap()
        .contains("user.require_auth();"));
}

#[test]
fn failed_baseline_writes_baseline_log() {
    let fixture = Fixture::new("baseline");
    let output = fixture.run(&[
        "--test-command",
        "echo baseline-stdout; echo baseline-stderr >&2; exit 1",
        "--failure-log-dir",
        fixture.logs.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(3));
    let log = fs::read_to_string(fixture.logs.join("baseline-test.log")).unwrap();
    assert!(log.contains("mutant: baseline"), "{log}");
    assert!(log.contains("baseline-stdout"), "{log}");
    assert!(log.contains("baseline-stderr"), "{log}");
}

#[test]
fn failure_log_dir_must_not_be_project_root() {
    let fixture = Fixture::new("root-rejected");
    let output = fixture.run(&[
        "--test-command",
        "true",
        "--failure-log-dir",
        fixture.root.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("must not be the project root"), "{stderr}");
}

#[test]
fn failed_baseline_compile_writes_compile_log() {
    let fixture = Fixture::new("baseline-compile");
    let output = fixture.run(&[
        "--test-command",
        "true",
        "--compile-command",
        "echo compile-failed >&2; exit 1",
        "--failure-log-dir",
        fixture.logs.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(3));
    let log = fs::read_to_string(fixture.logs.join("baseline-compile.log")).unwrap();
    assert!(log.contains("compile-failed"), "{log}");
}
