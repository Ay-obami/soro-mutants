use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(args)
        .output()
        .expect("CLI should run")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn project(name: &str, source: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-diag-{name}-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"diag-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
    root
}

fn parse_diagnostics(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!(
            "stderr should be diagnostic JSON ({error}): {}",
            stderr(output)
        )
    })
}

#[test]
fn default_list_keeps_human_readable_diagnostics() {
    let output = cli(&[
        "list",
        "fixtures/weak-auth",
        "--operator",
        "TTL-001",
        "--count-only",
    ]);
    assert_eq!(output.status.code(), Some(0));
    let err = stderr(&output);
    assert!(err.contains("note: "), "{err}");
    assert!(err.contains("none matched the discovery filters"), "{err}");
    assert!(serde_json::from_str::<serde_json::Value>(&err).is_err());
}

#[test]
fn json_diagnostics_are_opt_in_and_include_schema_fields() {
    let output = cli(&[
        "list",
        "fixtures/weak-auth",
        "--operator",
        "TTL-001",
        "--count-only",
        "--diagnostics",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0");
    let report = parse_diagnostics(&output);
    assert_eq!(report["schema_version"], 1);
    let diagnostics = report["diagnostics"].as_array().expect("diagnostics array");
    assert!(!diagnostics.is_empty());
    for item in diagnostics {
        assert!(item["code"].as_str().is_some());
        assert!(item["message"].as_str().is_some());
        assert!(item.get("path").is_some());
    }
    assert!(diagnostics
        .iter()
        .any(|item| item["code"] == "empty_selection"));
    assert!(!stderr(&output).contains("note: "));
    assert!(!stderr(&output).contains("warning: "));
}

#[test]
fn malformed_source_emits_structured_diagnostic() {
    let root = project("broken", "pub fn broken( {\n");
    let output = cli(&["list", root.to_str().unwrap(), "--diagnostics", "json"]);
    let _ = fs::remove_dir_all(&root);
    assert_eq!(output.status.code(), Some(0));
    let report = parse_diagnostics(&output);
    let diagnostics = report["diagnostics"].as_array().unwrap();
    let malformed = diagnostics
        .iter()
        .find(|item| item["code"] == "malformed_source")
        .expect("malformed_source diagnostic");
    assert_eq!(malformed["path"], "src/lib.rs");
    assert!(malformed["message"]
        .as_str()
        .unwrap()
        .contains("could not be parsed"));
}

#[test]
fn empty_selection_is_represented_without_stderr_prose() {
    let root = project("empty", "pub fn add(a: u32, b: u32) -> u32 { a + b }\n");
    let output = cli(&[
        "list",
        root.to_str().unwrap(),
        "--count-only",
        "--diagnostics",
        "json",
    ]);
    let _ = fs::remove_dir_all(&root);
    assert_eq!(output.status.code(), Some(0));
    let report = parse_diagnostics(&output);
    assert!(report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "empty_selection"));
}

#[test]
fn invalid_discovery_input_keeps_nonzero_status() {
    let output = cli(&[
        "list",
        "/this-directory-does-not-exist-soro-mutants",
        "--diagnostics",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let report = parse_diagnostics(&output);
    let diagnostic = &report["diagnostics"][0];
    assert_eq!(diagnostic["code"], "invalid_discovery_input");
    assert!(diagnostic["message"]
        .as_str()
        .unwrap()
        .contains("cannot resolve"));
    assert_eq!(
        diagnostic["path"],
        "/this-directory-does-not-exist-soro-mutants"
    );
    assert!(!stderr(&output).starts_with("error: "));
}

#[test]
fn json_diagnostic_order_is_deterministic() {
    let first = cli(&[
        "list",
        "fixtures/weak-auth",
        "--operator",
        "TTL-001",
        "--diagnostics",
        "json",
    ]);
    let second = cli(&[
        "list",
        "fixtures/weak-auth",
        "--operator",
        "TTL-001",
        "--diagnostics",
        "json",
    ]);
    assert_eq!(first.status.code(), Some(0));
    assert_eq!(first.stderr, second.stderr);
    let report = parse_diagnostics(&first);
    let codes: Vec<_> = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["code"].as_str().unwrap().to_owned())
        .collect();
    let mut sorted = codes.clone();
    sorted.sort();
    assert_eq!(codes, sorted);
}

#[test]
fn unsupported_diagnostics_format_is_rejected() {
    let output = cli(&["list", "fixtures/weak-auth", "--diagnostics", "xml"]);
    assert_eq!(output.status.code(), Some(2));
}
