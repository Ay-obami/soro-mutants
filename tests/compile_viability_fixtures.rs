use std::{path::PathBuf, process::Command};

fn shared_target_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/compile-only-fixtures")
}

fn run_fixture(path: &str, operator: &str, function: Option<&str>) -> serde_json::Value {
    let target = shared_target_dir();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
    command.args(["test", path, "--json", "--operator", operator]);
    if let Some(function) = function {
        command.args(["--function", function]);
    }
    let output = command
        .arg("--target-dir")
        .arg(&target)
        .args([
            "--test-command",
            "cargo +1.91.0 test -q --locked",
            "--compile-timeout",
            "300",
            "--test-timeout",
            "120",
        ])
        .output()
        .expect("test CLI should launch");

    assert!(
        output.status.success(),
        "mutation run for {path} ({operator}) failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid JSON report")
}

fn assert_fixture_reaches_compile_gate(path: &str, operator: &str, function: Option<&str>) {
    let report = run_fixture(path, operator, function);
    let results = report["results"].as_array().expect("results array");
    assert!(
        !results.is_empty(),
        "expected {operator} mutants for {path}"
    );

    let incomplete: Vec<_> = results
        .iter()
        .filter(|result| result["outcome"] == "UNVIABLE" || result["outcome"] == "TIMEOUT")
        .collect();
    assert!(
        incomplete.is_empty(),
        "{path} emitted {operator} mutants that failed or timed out before test completion: {incomplete:#?}"
    );
}

#[test]
#[ignore = "requires Soroban SDK Rust 1.91; CI runs this target explicitly"]
fn compile_only_auth_fixture_mutants_reach_compile_gate() {
    assert_fixture_reaches_compile_gate("fixtures/compile-only/auth", "AUTH-001", None);
}

#[test]
#[ignore = "requires Soroban SDK Rust 1.91; CI runs this target explicitly"]
fn compile_only_token_fixture_mutants_reach_compile_gate() {
    assert_fixture_reaches_compile_gate("fixtures/compile-only/token", "TOKEN-001", None);
}

#[test]
#[ignore = "requires Soroban SDK Rust 1.91; CI runs this target explicitly"]
fn compile_only_event_fixture_mutants_reach_compile_gate() {
    assert_fixture_reaches_compile_gate("fixtures/compile-only/event", "EVENT-001", None);
}

#[test]
#[ignore = "requires Soroban SDK Rust 1.91; CI runs this target explicitly"]
fn compile_only_storage_fixture_mutants_reach_compile_gate() {
    assert_fixture_reaches_compile_gate(
        "fixtures/compile-only/storage",
        "STORAGE-001",
        Some("update_storage"),
    );
}

#[test]
#[ignore = "requires Soroban SDK Rust 1.91; CI runs this target explicitly"]
fn compile_only_event_symbol_topic_and_boolean_mutants_reach_compile_gate() {
    assert_fixture_reaches_compile_gate(
        "fixtures/compile-only/event",
        "EVENT-006",
        Some("emit_status"),
    );
    assert_fixture_reaches_compile_gate(
        "fixtures/compile-only/event",
        "EVENT-007",
        Some("emit_status"),
    );
}

#[test]
#[ignore = "requires Soroban SDK Rust 1.91; CI runs this target explicitly"]
fn compile_only_token_approve_and_expiration_mutants_reach_compile_gate() {
    assert_fixture_reaches_compile_gate(
        "fixtures/compile-only/token",
        "TOKEN-005",
        Some("do_approve"),
    );
    assert_fixture_reaches_compile_gate(
        "fixtures/compile-only/token",
        "TOKEN-006",
        Some("do_approve"),
    );
}

#[test]
fn compile_viability_regression_detects_malformed_rust() {
    assert!(syn::parse_file("fn broken() { let value = ; }").is_err());
}
