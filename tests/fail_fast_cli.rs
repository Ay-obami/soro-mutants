use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const TWO_GUARDS: &str = "pub struct Address; impl Address { pub fn require_auth(&self) {} }\npub fn a(user: Address) { user.require_auth(); }\npub fn b(user: Address) { user.require_auth(); }\n";

fn fixture(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "soro-fail-fast-{name}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), TWO_GUARDS).unwrap();
    root
}

fn run(root: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .args(["--operator", "AUTH-001", "--test-command", "true"])
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn fail_fast_stops_after_first_survivor_and_reports_a_partial_run() {
    let root = fixture("stop");
    let original = fs::read_to_string(root.join("src/lib.rs")).unwrap();

    let json = run(&root, &["--fail-fast", "--json"]);
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(report["partial"], true);
    let results = report["results"].as_array().unwrap();
    assert_eq!(
        results.len(),
        1,
        "scheduling must stop after the first survivor: {report}"
    );
    assert_eq!(results[0]["outcome"], "SURVIVED");

    let text = run(&root, &["--fail-fast"]);
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("Partial run:"), "{stdout}");
    assert!(stdout.contains("executed 1 of 2 mutants"), "{stdout}");
    assert!(stdout.contains("Generated : 1"), "{stdout}");

    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        original,
        "the original checkout must never be mutated"
    );
    assert!(!root.join(".soro-mutants-worktree").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn default_run_executes_every_mutant_without_a_partial_flag() {
    let root = fixture("default");
    let output = run(&root, &["--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.get("partial").is_none(), "default runs are complete");
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "both guards must execute: {report}");
    for result in results {
        assert_eq!(result["outcome"], "SURVIVED");
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn saved_reports_identify_a_partial_run() {
    let root = fixture("formats");
    for (flag, marker) in [
        ("--markdown", "Partial run"),
        ("--html", "Partial run"),
        ("--sarif", "partialRun"),
        ("--csv", "partial_run"),
        ("--junit", "partial_run"),
    ] {
        let output = run(&root, &["--fail-fast", flag]);
        assert!(
            output.status.success(),
            "{flag}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(report.contains(marker), "{flag}: {report}");
    }
    let _ = fs::remove_dir_all(root);
}
