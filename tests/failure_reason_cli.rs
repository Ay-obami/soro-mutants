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
        "soro-failure-reason-{name}-{}-{nonce}",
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
fn compile_gate_failure_records_a_machine_readable_reason() {
    let root = fixture("compile");
    // The `# --no-run` marker forces a compile gate; the baseline (outside the
    // worktree) passes while the mutant gate fails with a compile diagnostic.
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) echo \"error: could not compile mutant\" >&2; exit 1 ;; *) true ;; esac # --no-run";
    let output = run(&root, &["--test-command", command, "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "UNVIABLE", "{report}");
    assert_eq!(result["failure_reason"], "compile_failure", "{report}");
    // The taxonomy is a fixed label; raw command output never enters a result.
    assert!(
        !report["results"].to_string().contains("could not compile"),
        "results must not embed raw command output: {report}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn signal_death_records_signal_reason_and_is_not_recorded_as_killed() {
    let root = fixture("signal");
    let command =
        "case \"$PWD\" in *.soro-mutants-worktree*) kill -9 $$ ;; *) true ;; esac # --no-run";
    let output = run(&root, &["--test-command", command, "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "UNVIABLE", "{report}");
    assert_eq!(result["failure_reason"], "signal", "{report}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("KILLED"));
    let _ = fs::remove_dir_all(&root);
}
