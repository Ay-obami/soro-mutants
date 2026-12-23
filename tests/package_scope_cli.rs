use std::{path::Path, process::Command};

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(Path::new("fixtures/workspace-multi-package"))
        .args(args)
        .output()
        .expect("cargo-soro-mutants should run")
}

#[test]
fn conflicting_package_in_test_command_is_rejected_before_baseline() {
    for command in [
        "cargo test -q -p package-b",
        "cargo test -q --workspace",
        "cargo test -q --manifest-path Cargo.toml",
        "cargo test -p package-a --manifest-path ../other/Cargo.toml",
        "cargo test -p package-a -- -p ignored; cargo test -p package-b",
    ] {
        let output = run(&[
            "-p",
            "package-a",
            "--operator",
            "AUTH-001",
            "--test-command",
            command,
            "--timeout",
            "10",
        ]);
        assert_eq!(output.status.code(), Some(1), "{command}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("package selection conflict"),
            "{command}: {stderr}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("Baseline"),
            "conflict must be reported before running: {command}: {stdout}"
        );
    }
}

#[test]
fn matching_package_in_test_command_runs_without_double_scoping() {
    let output = run(&[
        "-p",
        "package-a",
        "--operator",
        "AUTH-001",
        "--test-command",
        "cargo test -q -p package-a",
        "--timeout",
        "60",
        "--no-progress",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Survived  : 1"), "{stdout}");
}

#[test]
fn conflicting_explicit_compile_package_is_rejected_before_baseline() {
    let output = run(&[
        "-p",
        "package-a",
        "--operator",
        "AUTH-001",
        "--test-command",
        "true",
        "--compile-command",
        "cargo test --no-run -p package-b",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("package selection conflict"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Baseline"));
}
