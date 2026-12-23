//! Regression coverage for issue #321: Cargo feature selections in the
//! configured test command must also reach the compile-viability gate.
//!
//! The fixture below only fails to compile after the AUTH-001 mutation when
//! a non-default feature selection is active:
//!
//! - `--features extra` and `--all-features` enable `extra`, which denies
//!   the unused-variable warning left by removing `admin.require_auth()`.
//! - `--no-default-features` disables `default-on`, which denies the same
//!   warning through the second `cfg_attr`.
//! - The default selection denies nothing, so the mutant compiles and its
//!   test passes (SURVIVED) as a control.
//!
//! If the compile gate dropped the feature flags, the first three mutants
//! would compile in the gate and then fail compilation in the test phase,
//! so they would be reported KILLED instead of UNVIABLE. Asserting UNVIABLE
//! therefore proves the gate received the same feature selection as the
//! baseline and test commands, while the control proves default behavior
//! is unchanged.

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_PROJECT: AtomicU64 = AtomicU64::new(0);

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_PROJECT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "soro-compile-gate-features-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            concat!(
                "[package]\n",
                "name = \"compile_gate_features_fixture\"\n",
                "version = \"0.1.0\"\n",
                "edition = \"2021\"\n\n",
                "[features]\n",
                "default = [\"default-on\"]\n",
                "default-on = []\n",
                "extra = []\n\n",
                "[workspace]\n",
            ),
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), SOURCE).unwrap();
        Self(root)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SOURCE: &str = r#"#![cfg_attr(feature = "extra", deny(unused_variables))]
#![cfg_attr(not(feature = "default-on"), deny(unused_variables))]

pub struct Address;

impl Address {
    pub fn require_auth(&self) {}
}

pub fn check(admin: Address) {
    admin.require_auth();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_is_valid() {
        check(Address);
    }
}
"#;

fn run_case(test_command: &str, expected_outcome: &str) {
    // A fresh project per case keeps Cargo feature caches from one
    // selection masking the compile gate of the next.
    let project = Project::new();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(&project.0)
        .args([
            "--operator",
            "AUTH-001",
            "--test-command",
            test_command,
            "--compile-timeout",
            "60",
            "--test-timeout",
            "60",
            "--json",
        ])
        .output()
        .expect("test CLI should launch");

    assert!(
        output.status.success(),
        "{test_command}: baseline must pass and the run must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON report");
    assert_eq!(
        report["metadata"]["test_command"], test_command,
        "{test_command}: report must record the configured command"
    );
    let results = report["results"].as_array().expect("results array");
    assert_eq!(results.len(), 1, "{test_command}: {report}");
    assert_eq!(
        results[0]["outcome"], expected_outcome,
        "{test_command}: compile gate must use the configured feature selection: {report}"
    );

    // Original checkout integrity: the mutation only ever touched scratch.
    assert_eq!(
        fs::read_to_string(project.0.join("src/lib.rs")).unwrap(),
        SOURCE,
        "{test_command}: original source must be unchanged"
    );
    assert!(
        !project.0.join(".soro-mutants-worktree").exists(),
        "{test_command}: scratch worktree must be removed"
    );
}

#[test]
fn compile_gate_preserves_cargo_feature_selections() {
    run_case("cargo test -q --features extra", "UNVIABLE");
    run_case("cargo test -q --no-default-features", "UNVIABLE");
    run_case("cargo test -q --all-features", "UNVIABLE");
    // Control: with the default selection the same mutant compiles and
    // survives, so the UNVIABLE results above are feature-driven.
    run_case("cargo test -q", "SURVIVED");
}
