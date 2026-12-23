//! #369: repeatable `--file` and `--function` selectors are a union within
//! each group and an intersection across groups.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const CONTRACT: &str = r#"pub struct Address;
impl Address { pub fn require_auth(&self) {} }

pub fn deposit(user: Address) { user.require_auth(); }
pub fn withdraw(user: Address) { user.require_auth(); }
"#;

const ADMIN: &str = r#"pub struct Address;
impl Address { pub fn require_auth(&self) {} }

pub fn deposit(admin: Address) { admin.require_auth(); }
pub fn set_admin(admin: Address) { admin.require_auth(); }
"#;

/// Two files that both define `deposit`, so function selectors collide
/// across files.
fn project() -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-multi-selector-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"multi-selector-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(root.join("src/contract.rs"), CONTRACT).unwrap();
    fs::write(root.join("src/admin.rs"), ADMIN).unwrap();
    root
}

fn list(root: &Path, selectors: &[&str]) -> (serde_json::Value, String) {
    let mut args = vec![
        "list",
        root.to_str().unwrap(),
        "--json",
        "--operator",
        "AUTH-001",
    ];
    args.extend_from_slice(selectors);
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(&args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        serde_json::from_slice(&output.stdout).unwrap(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// `(file, function)` pairs of the selected mutants, in report order.
fn selected(report: &serde_json::Value) -> Vec<(String, String)> {
    report["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["file"].as_str().unwrap().to_owned(),
                m["function"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn pair(file: &str, function: &str) -> (String, String) {
    (file.to_owned(), function.to_owned())
}

#[test]
fn repeated_file_selectors_are_a_union() {
    let root = project();
    let (report, _) = list(&root, &["--file", "contract.rs", "--file", "admin.rs"]);
    assert_eq!(report["mutants"].as_array().unwrap().len(), 4);

    let (one, _) = list(&root, &["--file", "contract.rs"]);
    assert_eq!(
        selected(&one),
        [
            pair("src/contract.rs", "deposit"),
            pair("src/contract.rs", "withdraw")
        ]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn repeated_function_selectors_are_a_union_and_intersect_with_files() {
    let root = project();
    // Union of functions, across both files.
    let (report, _) = list(
        &root,
        &["--function", "withdraw", "--function", "set_admin"],
    );
    assert_eq!(
        selected(&report),
        [
            pair("src/admin.rs", "set_admin"),
            pair("src/contract.rs", "withdraw")
        ]
    );

    // Collision: `deposit` exists in both files; the file group narrows it.
    let (report, _) = list(
        &root,
        &[
            "--function",
            "deposit",
            "--function",
            "withdraw",
            "--file",
            "contract.rs",
        ],
    );
    assert_eq!(
        selected(&report),
        [
            pair("src/contract.rs", "deposit"),
            pair("src/contract.rs", "withdraw")
        ]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn overlapping_and_duplicate_selectors_select_each_mutant_once() {
    let root = project();
    let (report, _) = list(
        &root,
        &[
            "--file",
            "contract.rs",
            "--file",
            "src/contract.rs",
            "--file",
            "contract.rs",
            "--function",
            "deposit",
            "--function",
            "deposit",
        ],
    );
    assert_eq!(selected(&report), [pair("src/contract.rs", "deposit")]);
    // Duplicates collapse to the single-selector metadata shape for functions;
    // the two distinct file selectors are listed.
    let metadata = &report["metadata"];
    assert_eq!(metadata["function_filter"], "deposit");
    assert!(metadata.get("function_filters").is_none());
    assert!(metadata["file_filter"].is_null());
    assert_eq!(
        metadata["file_filters"],
        serde_json::json!(["contract.rs", "src/contract.rs"])
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn selector_order_does_not_change_ids_order_or_metadata() {
    let root = project();
    let (a, _) = list(
        &root,
        &[
            "--file",
            "contract.rs",
            "--file",
            "admin.rs",
            "--function",
            "deposit",
            "--function",
            "set_admin",
        ],
    );
    let (b, _) = list(
        &root,
        &[
            "--function",
            "set_admin",
            "--file",
            "admin.rs",
            "--function",
            "deposit",
            "--file",
            "contract.rs",
        ],
    );
    assert_eq!(a, b);
    let ids: Vec<&str> = a["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["M0001", "M0002", "M0003"]);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn single_selectors_keep_their_existing_report_shape() {
    let root = project();
    let (report, _) = list(&root, &["--file", "admin.rs", "--function", "deposit"]);
    assert_eq!(selected(&report), [pair("src/admin.rs", "deposit")]);
    let metadata = report["metadata"].as_object().unwrap();
    assert_eq!(metadata["file_filter"], "admin.rs");
    assert_eq!(metadata["function_filter"], "deposit");
    assert!(!metadata.contains_key("file_filters"));
    assert!(!metadata.contains_key("function_filters"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn selectors_that_match_nothing_report_every_repeated_filter() {
    let root = project();
    let (report, stderr) = list(
        &root,
        &[
            "--file",
            "admin.rs",
            "--function",
            "withdraw",
            "--function",
            "missing",
        ],
    );
    assert!(report["mutants"].as_array().unwrap().is_empty());
    for expected in [
        "--file admin.rs",
        "--function missing",
        "--function withdraw",
    ] {
        assert!(
            stderr.contains(expected),
            "missing {expected:?} in {stderr}"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn multi_selector_listing_does_not_modify_sources() {
    let root = project();
    list(&root, &["--file", "contract.rs", "--file", "admin.rs"]);
    assert_eq!(
        fs::read_to_string(root.join("src/contract.rs")).unwrap(),
        CONTRACT
    );
    assert_eq!(
        fs::read_to_string(root.join("src/admin.rs")).unwrap(),
        ADMIN
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn every_repeated_selector_is_still_validated() {
    let root = project();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args([
            "list",
            root.to_str().unwrap(),
            "--file",
            "contract.rs",
            "--file",
            "",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("file filter cannot be empty"));
    let _ = fs::remove_dir_all(root);
}
