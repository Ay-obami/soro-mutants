use std::{process::Command, sync::Mutex};

static RUN_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn baseline_failures_are_structured_for_test_and_compile_phases() {
    let _guard = RUN_LOCK.lock().unwrap();
    for (args, phase) in [
        (vec!["--test-command", "exit 1"], "baseline"),
        (
            vec!["--test-command", "true", "--compile-command", "exit 1"],
            "baseline_compile",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args([
                "test",
                "fixtures/weak-auth",
                "--operator",
                "AUTH-001",
                "--json",
                "--json-baseline-failure",
            ])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["phase"], phase);
        assert_eq!(value["status"], "failed");
        assert!(value.get("results").is_none());
    }
}

#[test]
fn build_identity_and_file_qualified_results_are_present() {
    let _guard = RUN_LOCK.lock().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args([
            "test",
            "fixtures/weak-auth",
            "--operator",
            "AUTH-001",
            "--test-command",
            "true",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value["metadata"]["tool_version"].is_string());
    assert!(value["metadata"]["target_triple"].is_string());
    assert!(value["by_file_and_function"].is_object());
}

#[test]
fn list_and_test_record_effective_package_and_exclusions() {
    let _guard = RUN_LOCK.lock().unwrap();
    for subcommand in ["list", "test"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
        cmd.args([
            subcommand,
            "fixtures/workspace-multi-package",
            "--package",
            "package-a",
            "--exclude-path",
            "**/excluded/**",
            "--json",
        ]);
        if subcommand == "test" {
            cmd.args(["--test-command", "true"]);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["metadata"]["packages"],
            serde_json::json!(["package-a"])
        );
        assert_eq!(
            value["metadata"]["excluded_paths"],
            serde_json::json!(["**/excluded/**"])
        );
    }
}

#[test]
fn baseline_timeout_is_machine_readable() {
    let _guard = RUN_LOCK.lock().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args([
            "test",
            "fixtures/weak-auth",
            "--operator",
            "AUTH-001",
            "--json",
            "--json-baseline-failure",
            "--test-command",
            "sleep 3",
            "--test-timeout",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["classification"], "timeout");
    assert_eq!(value["timeout_seconds"], 1);
    assert!(value.get("results").is_none());
}

#[test]
fn same_function_names_in_different_files_have_separate_counts() {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };
    let root = std::env::temp_dir().join(format!(
        "soro-qualified-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("Cargo.toml"), "[package]\nname='qualified-report-fixture'\nversion='0.1.0'\nedition='2021'\n[workspace]\n").unwrap();
    fs::write(root.join("src/lib.rs"), "mod one; mod two;\n").unwrap();
    for file in ["one.rs", "two.rs"] {
        fs::write(root.join("src").join(file), "pub struct Address; impl Address { pub fn require_auth(&self) {} } pub fn check(user: Address) { user.require_auth(); }\n").unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(&root)
        .args(["--operator", "AUTH-001", "--test-command", "true", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let breakdown = value["by_file_and_function"].as_object().unwrap();
    assert_eq!(breakdown["src/one.rs"]["check"]["survived"], 1);
    assert_eq!(breakdown["src/two.rs"]["check"]["survived"], 1);
    fs::remove_dir_all(root).unwrap();
}
