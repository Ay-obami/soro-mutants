use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const ONE_GUARD: &str = "pub struct Address; impl Address { pub fn require_auth(&self) {} }\npub fn check(user: Address) { user.require_auth(); }\n";

fn fixture(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "soro-timeout-phase-{name}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), ONE_GUARD).unwrap();
    root
}

fn run(root: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .args(["--operator", "AUTH-001"])
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn compile_phase_timeout_is_reported_while_the_outcome_stays_timeout() {
    let root = fixture("compile");
    // The `# --no-run` marker makes this a compile gate; the baseline (run
    // outside the worktree) passes while the mutant gate exceeds 1s.
    let output = run(
        &root,
        &[
            "--test-command",
            "sleep 2 # --no-run",
            "--compile-timeout",
            "1",
            "--test-timeout",
            "10",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "TIMEOUT", "{report}");
    assert_eq!(result["timeout_phase"], "compile", "{report}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn test_phase_timeout_is_reported_while_the_outcome_stays_timeout() {
    let root = fixture("test");
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) sleep 2 ;; *) true ;; esac";
    let output = run(
        &root,
        &[
            "--test-command",
            command,
            "--compile-timeout",
            "10",
            "--test-timeout",
            "1",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "TIMEOUT", "{report}");
    assert_eq!(result["timeout_phase"], "test", "{report}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn timeout_results_are_counted_but_excluded_from_the_semantic_score() {
    let root = fixture("score");
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) sleep 2 ;; *) true ;; esac";
    let output = run(
        &root,
        &[
            "--test-command",
            command,
            "--compile-timeout",
            "10",
            "--test-timeout",
            "1",
            "--markdown",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("| Timeout | 1 |"), "{stdout}");
    assert!(
        stdout.contains("(0/0 viable mutants killed)"),
        "TIMEOUT must not enter the score denominator: {stdout}"
    );
    let _ = fs::remove_dir_all(&root);
}
