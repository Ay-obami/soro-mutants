//! Project config file (`soro-mutants.json`): reusable selection defaults with
//! explicit CLI precedence, an opt-out flag, strict validation, and no way to
//! carry a command to execute.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const SOURCE: &str = "use soroban_sdk::{contract, contractimpl, Address, Env};\n\n#[contract]\npub struct C;\n\n#[contractimpl]\nimpl C {\n    pub fn f(_env: Env, who: Address) {\n        who.require_auth();\n    }\n}\n";

fn project() -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-config-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    for file in [
        "src/lib.rs",
        "src/vault/mod.rs",
        "src/vault/limits.rs",
        "tools/helper.rs",
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, SOURCE).unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"config-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    root
}

fn write_config(root: &Path, text: &str) {
    fs::write(root.join("soro-mutants.json"), text).unwrap();
}

fn list(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("list")
        .arg(root)
        .args(args)
        .arg("--count-only")
        .output()
        .expect("CLI should run")
}

fn count(root: &Path, args: &[&str]) -> usize {
    let output = list(root, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn config_in_the_project_root_supplies_selection_defaults() {
    let root = project();
    assert_eq!(count(&root, &[]), 4);

    write_config(
        &root,
        r#"{"version": 1, "operator": "AUTH-001", "include_path": ["src/vault/**"]}"#,
    );

    assert_eq!(count(&root, &[]), 2);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn command_line_flags_take_precedence_over_the_config() {
    let root = project();
    write_config(
        &root,
        r#"{"version": 1, "operator": "AUTH-001", "include_path": ["src/vault/**"]}"#,
    );

    // The explicit include replaces the configured one instead of adding to it.
    assert_eq!(count(&root, &["--include-path", "tools/**"]), 1);
    assert_eq!(count(&root, &["--include-path=src/lib.rs"]), 1);
    // The unset operator still comes from the config; a different one wins when given.
    assert_eq!(count(&root, &["--operator", "TTL-001"]), 0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn no_config_ignores_the_project_file_and_explicit_config_can_be_elsewhere() {
    let root = project();
    write_config(&root, r#"{"version": 1, "include_path": ["src/vault/**"]}"#);

    assert_eq!(count(&root, &["--no-config"]), 4);

    let elsewhere = root.join("ci.json");
    fs::write(
        &elsewhere,
        r#"{"version": 1, "include_path": ["tools/**"]}"#,
    )
    .unwrap();
    assert_eq!(count(&root, &["--config", elsewhere.to_str().unwrap()]), 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn invalid_configs_are_rejected_with_clear_errors() {
    let root = project();
    let cases = [
        (r#"{"version": 1, "bogus": true}"#, "unknown field"),
        (r#"{"include_path": []}"#, "missing field"),
        (r#"{"version": 2}"#, "unsupported project config version 2"),
        (
            r#"{"version": 1, "test_command": "make all"}"#,
            "test_command is not allowed",
        ),
        (
            r#"{"version": 1, "operator": "NOPE-9"}"#,
            "unknown operator",
        ),
        (r#"{"version": 1, "runner": "make"}"#, "runner must be"),
        ("{ not json", "invalid project config"),
    ];
    for (text, expected) in cases {
        write_config(&root, text);
        let output = list(&root, &[]);
        assert!(!output.status.success(), "{text} should fail");
        assert!(
            stderr(&output).contains(expected),
            "{text}: expected {expected:?} in {}",
            stderr(&output)
        );
        // The escape hatch still works for a broken config.
        assert_eq!(count(&root, &["--no-config"]), 4);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn explicit_config_must_exist_and_conflicts_with_no_config() {
    let root = project();

    let missing = list(
        &root,
        &["--config", root.join("nope.json").to_str().unwrap()],
    );
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("cannot read project config"));

    let both = list(&root, &["--config", "x.json", "--no-config"]);
    assert!(!both.status.success());
    assert!(stderr(&both).contains("cannot be used with"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn config_never_changes_ordering_or_mutates_sources() {
    let root = project();
    write_config(&root, r#"{"version": 1, "include_path": ["src/**"]}"#);
    let before = fs::read_to_string(root.join("src/lib.rs")).unwrap();

    let json = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg("list")
            .arg(&root)
            .args(extra)
            .arg("--json")
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    let configured = json(&[]);
    let explicit = json(&["--no-config", "--include-path", "src/**"]);
    assert_eq!(configured["mutants"], explicit["mutants"]);
    assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), before);
    let _ = fs::remove_dir_all(&root);
}
