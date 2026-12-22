//! #372: `diff --id` previews one mutant as a unified diff without running
//! tests and without touching the project.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn project(source: &[u8]) -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-diff-preview-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"diff-preview-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
    root
}

fn diff(root: &Path, args: &[&str]) -> std::process::Output {
    let mut all = vec!["diff", root.to_str().unwrap()];
    all.extend_from_slice(args);
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(&all)
        .output()
        .unwrap()
}

fn diff_ok(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = diff(root, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn list(root: &Path, args: &[&str]) -> Vec<serde_json::Value> {
    let mut all = vec!["list", root.to_str().unwrap(), "--json"];
    all.extend_from_slice(args);
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(&all)
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["mutants"].as_array().unwrap().clone()
}

const SOURCE: &str = "pub struct Address;\nimpl Address { pub fn require_auth(&self) {} }\n\npub fn set_admin(admin: Address, user: Address) {\n    admin.require_auth();\n}\n";

#[test]
fn diff_shows_only_the_edit_with_the_relative_path() {
    let root = project(SOURCE.as_bytes());
    let mutants = list(&root, &[]);
    assert_eq!(mutants[0]["id"], "M0001");
    assert_eq!(mutants[0]["replacement"], "()");

    let out = diff_ok(&root, &["--id", "M0001"]);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -5,1 +5,1 @@\n-    admin.require_auth();\n+    ();\n"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_never_modifies_the_source_or_runs_tests() {
    let root = project(SOURCE.as_bytes());
    let before = fs::read(root.join("src/lib.rs")).unwrap();
    for id in ["M0001", "M0002"] {
        diff_ok(&root, &["--id", id]);
    }
    assert_eq!(fs::read(root.join("src/lib.rs")).unwrap(), before);
    // No test run: no Cargo target or scratch directory is created.
    assert!(!root.join("target").exists());
    assert!(!root.join(".soro-mutants-target").exists());
    assert!(!root.join(".soro-mutants-worktree").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_preserves_utf8_text_exactly() {
    let source = "pub struct Address;\nimpl Address { pub fn require_auth(&self) {} }\n\npub fn ünïcode(admin: Address, user: Address) {\n    /* café ☕ */ admin.require_auth(); // ✓ naïve\n}\n";
    let root = project(source.as_bytes());
    let out = String::from_utf8(diff_ok(&root, &["--id", "M0001"])).unwrap();
    assert!(out.contains("\n-    /* café ☕ */ admin.require_auth(); // ✓ naïve\n"));
    assert!(out.contains("\n+    /* café ☕ */ (); // ✓ naïve\n"));
    assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), source);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_keeps_crlf_line_endings() {
    let source = SOURCE.replace('\n', "\r\n");
    let root = project(source.as_bytes());
    let out = diff_ok(&root, &["--id", "M0001"]);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.ends_with("-    admin.require_auth();\r\n+    ();\r\n"),
        "{text:?}"
    );
    assert!(!text.contains("No newline"));
    assert_eq!(
        fs::read(root.join("src/lib.rs")).unwrap(),
        source.as_bytes()
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_marks_a_missing_final_newline() {
    let source = SOURCE
        .trim_end()
        .replace("\n}", "\n    admin.require_auth(); }");
    let root = project(source.as_bytes());
    let mutants = list(&root, &["--operator", "AUTH-001"]);
    let last = mutants.last().unwrap()["id"].as_str().unwrap().to_owned();
    let text =
        String::from_utf8(diff_ok(&root, &["--operator", "AUTH-001", "--id", &last])).unwrap();
    assert!(
        text.ends_with(
            "-    admin.require_auth(); }\n\\ No newline at end of file\n+    (); }\n\\ No newline at end of file\n"
        ),
        "{text:?}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_of_a_multi_line_edit_covers_every_touched_line() {
    let source = "pub struct Address;\nimpl Address { pub fn require_auth(&self) {} }\n\npub fn set_admin(admin: Address, user: Address) {\n    admin\n        .require_auth();\n}\n";
    let root = project(source.as_bytes());
    let text = String::from_utf8(diff_ok(&root, &["--id", "M0001"])).unwrap();
    assert_eq!(
        text,
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -5,2 +5,1 @@\n-    admin\n-        .require_auth();\n+    ();\n"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_applies_cleanly_with_git_apply() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let root = project(SOURCE.as_bytes());
    let patch = root.join("preview.diff");
    let out = diff(
        &root,
        &["--id", "M0002", "--output", patch.to_str().unwrap()],
    );
    assert!(out.status.success());
    assert!(
        out.stdout.is_empty(),
        "--output must not also print the diff"
    );
    let applied = Command::new("git")
        .args(["apply", "--unidiff-zero", "preview.diff"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let mutated = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert_eq!(
        mutated,
        SOURCE.replace("admin.require_auth()", "user.require_auth()")
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ids_follow_the_same_selection_as_list() {
    let root = project(SOURCE.as_bytes());
    // Under --operator AUTH-002 the only mutant is M0001: the substitution.
    let text =
        String::from_utf8(diff_ok(&root, &["--operator", "AUTH-002", "--id", "M0001"])).unwrap();
    assert!(text.ends_with("+    user.require_auth();\n"), "{text}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn unknown_ids_fail_without_output() {
    let root = project(SOURCE.as_bytes());
    for id in ["M9999", "M0003", "m0001", ""] {
        let output = diff(&root, &["--id", id]);
        assert_eq!(output.status.code(), Some(1), "{id}");
        assert!(output.stdout.is_empty(), "{id}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("is not in the current selection (2 mutant(s))"),
            "{id}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = diff(&root, &[]);
    assert!(!output.status.success(), "--id is required");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_is_deterministic() {
    let root = project(SOURCE.as_bytes());
    assert_eq!(
        diff_ok(&root, &["--id", "M0002"]),
        diff_ok(&root, &["--id", "M0002"])
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_uses_the_same_sample_and_include_path_as_list() {
    let root = project(SOURCE.as_bytes());
    let selection = [
        "--include-path",
        "src/**",
        "--sample",
        "1",
        "--sample-seed",
        "42",
    ];
    let mutants = list(&root, &selection);
    assert_eq!(mutants.len(), 1);
    let id = mutants[0]["id"].as_str().unwrap();
    let mut args = vec!["--id", id];
    args.extend_from_slice(&selection);
    let output = String::from_utf8(diff_ok(&root, &args)).unwrap();
    assert!(output.contains(mutants[0]["replacement"].as_str().unwrap()));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_uses_the_same_project_config_as_list() {
    let root = project(SOURCE.as_bytes());
    fs::write(
        root.join("soro-mutants.json"),
        r#"{"version":1,"operator":"AUTH-002"}"#,
    )
    .unwrap();
    let mutants = list(&root, &[]);
    assert!(!mutants.is_empty());
    let id = mutants[0]["id"].as_str().unwrap();
    let output = String::from_utf8(diff_ok(&root, &["--id", id])).unwrap();
    assert!(output.contains(mutants[0]["replacement"].as_str().unwrap()));
    let _ = fs::remove_dir_all(root);
}
