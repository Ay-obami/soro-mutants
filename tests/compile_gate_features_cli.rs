use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str, features: &str, gated_source: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "soro-compile-features-{name}-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\n{features}\n\n[workspace]\n"
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            format!(
                "pub struct Address;\nimpl Address {{ pub fn require_auth(&self) {{}} }}\npub fn check(user: Address) {{ user.require_auth(); }}\n{gated_source}\n"
            ),
        )
        .unwrap();
        Self(root)
    }

    fn run(&self, test_command: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg("test")
            .arg(&self.0)
            .args([
                "--operator",
                "AUTH-001",
                "--test-command",
                test_command,
                "--timeout",
                "60",
                "--no-progress",
            ])
            .output()
            .expect("cargo-soro-mutants should run")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_gate_keeps_feature_selection(fixture: &Fixture, test_command: &str) {
    let output = fixture.run(test_command);
    assert!(
        output.status.success(),
        "{test_command}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // If the compile gate dropped the feature selection, the gated
    // compile_error! would fire and the mutant would be UNVIABLE instead.
    assert!(stdout.contains("Survived  : 1"), "{test_command}: {stdout}");
    assert!(!stdout.contains("Unviable  : 1"), "{test_command}: {stdout}");
}

#[test]
fn compile_gate_preserves_no_default_features() {
    let fixture = Fixture::new(
        "no_default_features_fixture",
        "default = [\"broken\"]\nbroken = []",
        "#[cfg(feature = \"broken\")]\ncompile_error!(\"default feature must stay off\");",
    );
    assert_gate_keeps_feature_selection(&fixture, "cargo test -q --no-default-features");
}

#[test]
fn compile_gate_preserves_features() {
    let fixture = Fixture::new(
        "features_fixture",
        "extra = []",
        "#[cfg(not(feature = \"extra\"))]\ncompile_error!(\"extra feature must stay on\");",
    );
    assert_gate_keeps_feature_selection(&fixture, "cargo test -q --features extra");
}

#[test]
fn compile_gate_preserves_all_features() {
    let fixture = Fixture::new(
        "all_features_fixture",
        "extra = []",
        "#[cfg(not(feature = \"extra\"))]\ncompile_error!(\"extra feature must stay on\");",
    );
    assert_gate_keeps_feature_selection(&fixture, "cargo test -q --all-features");
}
