//! #371: `list --explain-skipped` explains sink-like calls that produced no
//! mutant, with deterministic reason counters and no source text.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const SOURCE: &str = r#"use soroban_sdk::{token, Address, Env};

pub struct Contract { admin: Address }
pub struct Wallet;
impl Wallet {
    pub fn transfer(&self, _a: u32, _b: u32, _c: u32) {}
    pub fn require_auth(&self) {}
}

pub fn supported(env: Env, user: Address, to: Address, amount: i128, token_id: Address) {
    user.require_auth();
    let client = token::Client::new(&env, &token_id);
    client.transfer(&user, &to, &amount);
}

pub fn lookalikes(env: Env, c: Contract, wallet: Wallet, to: Address) {
    c.admin.require_auth();
    wallet.require_auth();
    wallet.transfer(1, 2, 3);
    to.require_auth_for_args();
    wallet.to_string();
}
"#;

fn project(source: &str) -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-explain-skipped-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"explain-skipped-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
    root
}

fn run(root: &Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["list", root.to_str().unwrap()];
    args.extend_from_slice(extra);
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(&args)
        .output()
        .unwrap()
}

fn json(root: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["--json"];
    args.extend_from_slice(extra);
    let output = run(root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn lookalike_calls_are_counted_by_reason_and_never_mutated() {
    let root = project(SOURCE);
    let report = json(&root, &["--explain-skipped"]);

    // Lookalikes produce no mutants: every mutant is in `supported`.
    let mutants = report["mutants"].as_array().unwrap();
    assert!(!mutants.is_empty());
    assert!(mutants.iter().all(|m| m["function"] == "supported"));

    let skipped = &report["skipped"];
    assert_eq!(skipped["total"], 4);
    assert_eq!(
        skipped["counts"],
        serde_json::json!({
            "unsupported_receiver": 1,
            "missing_type_evidence": 2,
            "unsupported_shape": 1
        })
    );
    let reasons: Vec<(u64, &str, &str)> = skipped["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["line"].as_u64().unwrap(),
                c["method"].as_str().unwrap(),
                c["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        [
            (17, "require_auth", "unsupported_receiver"),
            (18, "require_auth", "missing_type_evidence"),
            (19, "transfer", "missing_type_evidence"),
            (20, "require_auth_for_args", "unsupported_shape"),
        ]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn supported_calls_and_unrelated_methods_are_never_reported() {
    let root = project(SOURCE);
    let report = json(&root, &["--explain-skipped", "--function", "supported"]);
    assert!(!report["mutants"].as_array().unwrap().is_empty());
    assert_eq!(report["skipped"]["total"], 0);
    assert!(report["skipped"]["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explanation_is_opt_in() {
    let root = project(SOURCE);
    let report = json(&root, &[]);
    assert!(report.get("skipped").is_none());
    let text = run(&root, &[]);
    assert!(!String::from_utf8_lossy(&text.stdout).contains("Skipped candidates"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explanation_never_includes_source_text() {
    let root = project(SOURCE);
    let report = json(&root, &["--explain-skipped"]);
    for candidate in report["skipped"]["candidates"].as_array().unwrap() {
        let keys: Vec<&str> = candidate
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["column", "file", "function", "line", "method", "reason"]
        );
    }
    let text = run(&root, &["--explain-skipped"]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains(
        "Skipped candidates: 4 (unsupported receiver: 1, missing type evidence: 2, unsupported shape: 1)"
    ));
    assert!(stdout.contains("src/lib.rs:17:5 require_auth in lookalikes: unsupported receiver"));
    assert!(!stdout.contains("c.admin"), "source text leaked: {stdout}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explanation_is_deterministic_and_does_not_modify_sources() {
    let root = project(SOURCE);
    let first = json(&root, &["--explain-skipped"]);
    let second = json(&root, &["--explain-skipped"]);
    assert_eq!(first, second);
    // Mutant IDs are unchanged by the flag.
    assert_eq!(first["mutants"], json(&root, &[])["mutants"]);
    assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), SOURCE);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explanation_honors_file_and_function_selectors() {
    let root = project(SOURCE);
    let report = json(&root, &["--explain-skipped", "--file", "other.rs"]);
    assert_eq!(report["skipped"]["total"], 0);
    let report = json(&root, &["--explain-skipped", "--function", "lookalikes"]);
    assert_eq!(report["skipped"]["total"], 4);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explanation_conflicts_with_count_only() {
    let root = project(SOURCE);
    let output = run(&root, &["--explain-skipped", "--count-only"]);
    assert!(!output.status.success());
    let _ = fs::remove_dir_all(root);
}
