//! Git worktrees and nested roots (#324), renames and binary diffs (#325).

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const TWO: &str = "fn first(a: Address) {\n    a.require_auth();\n}\n\nfn second(a: Address) {\n    a.require_auth();\n}\n";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("soro git {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(root: &Path, relative: &str, content: impl AsRef<[u8]>) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn repo(root: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(root).unwrap();
    git(root, &["init", "-q"]);
    for (path, content) in files {
        write(root, path, content);
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
}

/// `file:function` for every selected mutant.
fn selected(root: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Vec<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("list")
        .arg(root)
        .args(["--operator", "AUTH-001", "--json", "--diff-base", "HEAD"])
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    json["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mutant| {
            format!(
                "{}:{}",
                mutant["file"].as_str().unwrap(),
                mutant["function"].as_str().unwrap()
            )
        })
        .collect()
}

fn edit_second(source: &str) -> String {
    source.replace(
        "fn second(a: Address) {",
        "fn second(a: Address) { // edited",
    )
}

#[test]
fn nested_package_in_a_linked_worktree_uses_that_worktree() {
    let temp = Temp::new("worktree");
    let main = temp.0.join("main");
    repo(
        &main,
        &[
            ("contracts/pool/src/lib.rs", TWO),
            ("contracts/other/src/lib.rs", TWO),
        ],
    );
    let linked = temp.0.join("linked tree");
    git(
        &main,
        &["worktree", "add", "-q", linked.to_str().unwrap(), "-b", "w"],
    );
    write(&linked, "contracts/pool/src/lib.rs", edit_second(TWO));
    write(&linked, "contracts/other/src/lib.rs", edit_second(TWO));

    let git_dir = Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(&linked)
        .output()
        .unwrap();
    let git_dir = PathBuf::from(String::from_utf8(git_dir.stdout).unwrap().trim());
    let index = git_dir.join("index");
    let index_before = fs::read(&index).unwrap();
    let pool = linked.join("contracts/pool");
    let expected = ["src/lib.rs:second"];
    assert_eq!(selected(&pool, &["--changed-functions"], &[]), expected);

    // Git hooks export these for the repository they run in.
    assert_eq!(
        selected(&pool, &["--changed-functions"], &[("GIT_DIR", &git_dir)]),
        expected
    );
    let other_git_dir = main.join(".git");
    assert_eq!(
        selected(
            &pool,
            &["--changed-functions"],
            &[("GIT_DIR", &other_git_dir), ("GIT_WORK_TREE", &main)]
        ),
        expected
    );

    // The main checkout is unchanged, and reading diffs wrote no metadata.
    assert!(selected(&main, &[], &[]).is_empty());
    assert_eq!(fs::read(&index).unwrap(), index_before);
}

#[test]
fn repository_nested_in_another_repository_uses_its_own_history() {
    let temp = Temp::new("nested");
    let outer = temp.0.join("outer");
    repo(&outer, &[("src/lib.rs", TWO)]);
    let inner = outer.join("vendor/inner");
    repo(&inner, &[("crates/token/src/lib.rs", TWO)]);
    write(&outer, "src/lib.rs", edit_second(TWO));
    write(&inner, "crates/token/src/lib.rs", edit_second(TWO));

    assert_eq!(
        selected(&inner.join("crates/token"), &["--changed-functions"], &[]),
        ["src/lib.rs:second"]
    );
    assert_eq!(
        selected(&outer, &["--changed-functions"], &[]),
        ["src/lib.rs:second"]
    );
}

#[test]
fn renamed_files_are_selected_under_the_new_path() {
    let temp = Temp::new("rename");
    repo(
        &temp.0,
        &[
            ("src/edited.rs", TWO),
            (
                "src/pure.rs",
                &TWO.replace("Address", "soroban_sdk::Address"),
            ),
            ("src/untouched.rs", TWO),
        ],
    );
    git(&temp.0, &["mv", "src/edited.rs", "src/edited new.rs"]);
    git(&temp.0, &["mv", "src/pure.rs", "src/pure_new.rs"]);
    write(&temp.0, "src/edited new.rs", edit_second(TWO));

    assert_eq!(
        selected(&temp.0, &[], &[]),
        [
            "src/edited new.rs:first",
            "src/edited new.rs:second",
            "src/pure_new.rs:first",
            "src/pure_new.rs:second",
        ]
    );
    // An edited rename narrows to the edited function. A pure rename has no
    // changed lines, so it keeps the whole file.
    let functions = [
        "src/edited new.rs:second",
        "src/pure_new.rs:first",
        "src/pure_new.rs:second",
    ];
    assert_eq!(selected(&temp.0, &["--changed-functions"], &[]), functions);
    // User diff settings must not change how the patch is read.
    git(&temp.0, &["config", "diff.noprefix", "true"]);
    git(&temp.0, &["config", "diff.renames", "false"]);
    git(&temp.0, &["config", "diff.interHunkContext", "50"]);
    assert_eq!(selected(&temp.0, &["--changed-functions"], &[]), functions);
}

#[test]
fn binary_diffs_keep_file_level_selection_and_leave_other_files_alone() {
    let temp = Temp::new("binary");
    repo(
        &temp.0,
        &[
            (".gitattributes", "src/b_opaque.rs binary\n"),
            ("src/a_text.rs", TWO),
            ("src/b_opaque.rs", TWO),
            ("src/c_text.rs", TWO),
            ("src/logo.png", "old"),
        ],
    );
    for file in ["src/a_text.rs", "src/b_opaque.rs"] {
        write(&temp.0, file, edit_second(TWO));
    }
    write(&temp.0, "src/logo.png", b"\x89PNG\0\xff\xfe new");
    // Added text that looks like a patch header for an unrelated file.
    write(
        &temp.0,
        "src/a_text.rs",
        "/*\n++ b/src/c_text.rs\n*/\n".to_owned() + &edit_second(TWO),
    );

    assert_eq!(
        selected(&temp.0, &["--changed-functions"], &[]),
        [
            "src/a_text.rs:second",
            "src/b_opaque.rs:first",
            "src/b_opaque.rs:second",
        ]
    );
}
