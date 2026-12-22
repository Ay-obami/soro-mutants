use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "soro-compile-command-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"compile_command_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub struct Address;\nimpl Address { pub fn require_auth(&self) {} }\npub fn check(user: Address) { user.require_auth(); }\n",
        )
        .unwrap();
        Self(root)
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg("test")
            .arg(&self.0)
            .args(["--operator", "AUTH-001", "--timeout", "60"])
            .args(args)
            .output()
            .expect("cargo-soro-mutants should run")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn explicit_compile_command_gates_wrapper_test_commands() {
    let fixture = Fixture::new();
    // Baseline runs the wrapper test command only and passes; the explicit
    // compile gate then classifies the mutant.
    let failing_gate = fixture.run(&[
        "--test-command",
        "true",
        "--compile-command",
        "false",
        "--no-progress",
    ]);
    assert!(
        failing_gate.status.success(),
        "{}",
        String::from_utf8_lossy(&failing_gate.stderr)
    );
    let stdout = String::from_utf8_lossy(&failing_gate.stdout);
    assert!(stdout.contains("Unviable  : 1"), "{stdout}");

    let passing_gate = fixture.run(&[
        "--test-command",
        "true",
        "--compile-command",
        "true",
        "--json",
    ]);
    assert!(
        passing_gate.status.success(),
        "{}",
        String::from_utf8_lossy(&passing_gate.stderr)
    );
    let stdout = String::from_utf8_lossy(&passing_gate.stdout);
    assert!(stdout.contains("\"compile_command\": \"true\""), "{stdout}");
    assert!(stdout.contains("\"SURVIVED\""), "{stdout}");
}

#[test]
fn explicit_compile_command_overrides_inferred_cargo_gate() {
    let fixture = Fixture::new();
    let output = fixture.run(&[
        "--test-command",
        "cargo test -q",
        "--compile-command",
        "false",
        "--no-progress",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Unviable  : 1"), "{stdout}");
}

#[test]
fn empty_compile_command_is_rejected_before_baseline() {
    let fixture = Fixture::new();
    let output = fixture.run(&["--test-command", "true", "--compile-command", "   "]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("empty --compile-command"), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Baseline"));
}
