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
        "soro-test-retries-{name}-{}-{nonce}",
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
fn alternating_test_result_is_recorded_as_flaky_after_a_retry() {
    let root = fixture("flaky");
    // Fails on the first mutant invocation, passes on the second: the counter
    // file lives inside the mutant scratch worktree so attempts share it.
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) n=$(cat soro-retry-counter 2>/dev/null || echo 0); n=$((n+1)); printf '%s' \"$n\" > soro-retry-counter; [ \"$n\" -ge 2 ] ;; *) true ;; esac";
    let output = run(
        &root,
        &["--test-command", command, "--test-retries", "1", "--json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "SURVIVED", "{report}");
    assert_eq!(result["retry"]["attempts"], 2, "{report}");
    assert_eq!(result["retry"]["flaky"], true, "{report}");
    assert_eq!(result["retry"]["inconsistent"], false, "{report}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn consistent_failures_confirm_a_kill_with_consistent_metadata() {
    let root = fixture("consistent");
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) false ;; *) true ;; esac";
    let output = run(
        &root,
        &["--test-command", command, "--test-retries", "1", "--json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "KILLED", "{report}");
    assert_eq!(result["retry"]["attempts"], 2, "{report}");
    assert_eq!(result["retry"]["flaky"], false, "{report}");
    assert_eq!(result["retry"]["inconsistent"], false, "{report}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn signal_during_a_retry_is_inconsistent_and_never_promoted_to_killed() {
    let root = fixture("signal");
    // Attempt one fails as a test failure; attempt two dies by signal.
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) n=$(cat soro-signal-counter 2>/dev/null || echo 0); n=$((n+1)); printf '%s' \"$n\" > soro-signal-counter; if [ \"$n\" -le 1 ]; then exit 1; else kill -9 $$; fi ;; *) true ;; esac";
    let output = run(
        &root,
        &["--test-command", command, "--test-retries", "1", "--json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let result = &report["results"][0];
    assert_eq!(result["outcome"], "UNVIABLE", "{report}");
    assert_eq!(result["failure_reason"], "signal", "{report}");
    assert_eq!(result["retry"]["attempts"], 2, "{report}");
    assert_eq!(result["retry"]["flaky"], false, "{report}");
    assert_eq!(result["retry"]["inconsistent"], true, "{report}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("KILLED"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn launch_failures_still_abort_and_are_never_recorded_as_killed() {
    let root = fixture("launch");
    let command = "case \"$PWD\" in *.soro-mutants-worktree* ) soro-mutants-missing-child-command ;; * ) true ;; esac";
    let output = run(&root, &["--test-command", command, "--test-retries", "1"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("test process launch failed (command_not_found)"),
        "{stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("KILLED"));
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        ONE_GUARD
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resume_reexecutes_outcomes_whose_retry_details_are_not_stored() {
    let root = fixture("resume-retry");
    let command = "case \"$PWD\" in *.soro-mutants-worktree*) n=$(cat soro-retry-counter 2>/dev/null || echo 0); n=$((n+1)); printf '%s' \"$n\" > soro-retry-counter; [ \"$n\" -ge 2 ] ;; *) true ;; esac";
    for extra in [&[][..], &["--resume"][..]] {
        let mut args = vec!["--test-command", command, "--test-retries", "1", "--json"];
        args.extend_from_slice(extra);
        let output = run(&root, &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["results"][0]["retry"]["attempts"], 2, "{report}");
        assert_eq!(report["results"][0]["retry"]["flaky"], true, "{report}");
    }
    let _ = fs::remove_dir_all(root);
}
