//! `--include-path` selects source files by project-relative glob, separately
//! from the suffix-matching `--file` filter. Exclusions are applied first, so
//! they always win over an include.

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
        "soro-include-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    for file in [
        "src/lib.rs",
        "src/vault/mod.rs",
        "src/vault/deep/limits.rs",
        "tools/helper.rs",
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, SOURCE).unwrap();
    }
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"include-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    root
}

fn list(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("list")
        .arg(root)
        .args(["--operator", "AUTH-001"])
        .args(args)
        .output()
        .expect("CLI should run")
}

fn count(root: &Path, args: &[&str]) -> usize {
    let mut full = args.to_vec();
    full.push("--count-only");
    let output = list(root, &full);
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

fn files(root: &Path, args: &[&str]) -> Vec<String> {
    let mut full = args.to_vec();
    full.push("--json");
    let output = list(root, &full);
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mutant| mutant["file"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn include_path_selects_nested_directories_with_forward_slashes() {
    let root = project();

    assert_eq!(count(&root, &[]), 4);
    assert_eq!(count(&root, &["--include-path", "src/vault/**"]), 2);
    assert_eq!(count(&root, &["--include-path", "src/**/*.rs"]), 3);
    assert_eq!(count(&root, &["--include-path", "tools/*.rs"]), 1);
    assert_eq!(
        files(&root, &["--include-path", "src/vault/deep/**"]),
        ["src/vault/deep/limits.rs"]
    );
    // Repeated globs select the union.
    assert_eq!(
        count(
            &root,
            &["--include-path", "src/lib.rs", "--include-path", "tools/**"]
        ),
        2
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn include_path_does_not_change_suffix_matching_of_file() {
    let root = project();

    assert_eq!(count(&root, &["--file", "limits.rs"]), 1);
    assert_eq!(count(&root, &["--file", "mod.rs"]), 1);
    // `*` does not cross directories, so a bare filename glob selects nothing nested.
    assert_eq!(count(&root, &["--include-path", "limits.rs"]), 0);
    // --file and --include-path combine as an intersection.
    assert_eq!(
        count(
            &root,
            &["--include-path", "src/vault/**", "--file", "limits.rs"]
        ),
        1
    );
    assert_eq!(
        count(
            &root,
            &["--include-path", "tools/**", "--file", "limits.rs"]
        ),
        0
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn exclusions_take_precedence_over_includes() {
    let root = project();

    assert_eq!(
        count(
            &root,
            &[
                "--include-path",
                "src/**",
                "--exclude-path",
                "src/vault/deep/**"
            ]
        ),
        2
    );
    assert_eq!(
        count(
            &root,
            &[
                "--include-path",
                "src/vault/**",
                "--exclude-path",
                "src/vault/**"
            ]
        ),
        0
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn include_path_order_is_deterministic_and_discovery_does_not_mutate() {
    let root = project();
    let before = fs::read_to_string(root.join("src/lib.rs")).unwrap();

    let first = files(&root, &["--include-path", "src/**"]);
    let second = files(&root, &["--include-path", "src/**"]);

    assert_eq!(first, second);
    let mut sorted = first.clone();
    sorted.sort();
    assert_eq!(first, sorted);
    assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), before);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn invalid_and_empty_include_globs_are_rejected() {
    let root = project();
    for bad in ["[", ""] {
        let output = list(&root, &["--include-path", bad]);
        assert!(!output.status.success(), "{bad:?} should be rejected");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("include"), "{bad:?}: {stderr}");
        assert!(!stderr.contains("exclude"), "{bad:?}: {stderr}");
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn empty_selection_diagnostic_names_include_path() {
    let root = project();

    let output = list(&root, &["--include-path", "nowhere/**"]);

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--include-path nowhere/**"));
    let _ = fs::remove_dir_all(&root);
}
