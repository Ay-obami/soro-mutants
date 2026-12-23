use std::{fs, path::Path, process::Command};

fn run(root: &Path, flags: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("list")
        .arg(root)
        .arg("--json")
        .args(flags)
        .output()
        .unwrap()
}

#[test]
fn profiles_select_and_suppress_expected_candidates() {
    let root = std::env::temp_dir().join(format!("soro-profile-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='profile-fixture'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), r#"pub struct Address;
impl Address { pub fn require_auth(&self) {} }
pub fn live(a: Address) { a.require_auth(); }
#[cfg(test)] mod tests { fn checked(a: super::Address) { a.require_auth(); } } pub fn adjacent(a: Address) { a.require_auth(); }
pub fn suppressed(a: Address) {
    // soro-mutants: allow(AUTH-001) reason: deliberately covered elsewhere
    a
        .require_auth();
}
"#).unwrap();
    let output = run(
        &root,
        &[
            "--production-only",
            "--operator",
            "TOKEN-001",
            "--operator",
            "AUTH-001",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mutants = report["mutants"].as_array().unwrap();
    assert_eq!(mutants.len(), 2, "{report}");
    assert!(mutants
        .iter()
        .all(|m| m["function"] != "checked" && m["function"] != "suppressed"));
    assert_eq!(report["suppression"]["count"], 1);
    assert_eq!(
        report["metadata"]["operator_filters"],
        serde_json::json!(["AUTH-001", "TOKEN-001"])
    );
    let output = run(
        &root,
        &["--operator", "AUTH-001", "--exclude-operator", "AUTH-001"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("both selected"));
    let _ = fs::remove_dir_all(root);
}
