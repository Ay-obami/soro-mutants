//! `--follow-includes` and `--entrypoints-only` (see docs/discovery-scope.md).

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn function(name: &str) -> String {
    format!(
        "#[contractimpl]\nimpl Gen {{\n    pub fn {name}(env: Env, who: Address) {{\n        who.require_auth();\n    }}\n}}\n"
    )
}

/// Returns `(project root, parent directory holding a file outside the root)`.
fn project() -> (PathBuf, PathBuf) {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let outer = std::env::temp_dir().join(format!(
        "soro-scope-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    let root = outer.join("project");
    let write = |path: PathBuf, text: String| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        root.join("Cargo.toml"),
        "[package]\nname = \"scope-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_owned(),
    );
    write(
        root.join("src/lib.rs"),
        format!(
            "include!(\"gen/included.inc\");\ninclude!(\"gen/a.inc\");\ninclude!(\"sibling.rs\");\ninclude!(\"../../outside.inc\");\ninclude!(concat!(env!(\"OUT_DIR\"), \"/x.rs\"));\ninclude!(\"gen/missing.inc\");\n\nfn helper(who: Address) {{ who.require_auth(); }}\n\n{}",
            function("entry")
        ),
    );
    write(root.join("src/sibling.rs"), function("sibling"));
    write(root.join("src/gen/included.inc"), function("included"));
    write(
        root.join("src/gen/a.inc"),
        format!("include!(\"b.inc\");\n{}", function("from_a")),
    );
    write(
        root.join("src/gen/b.inc"),
        format!("include!(\"a.inc\");\n{}", function("from_b")),
    );
    write(outer.join("outside.inc"), function("outside"));
    (root, outer)
}

fn list(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("list")
        .arg(root)
        .args(["--operator", "AUTH-001", "--json"])
        .args(args)
        .output()
        .expect("CLI should run")
}

fn found(root: &Path, args: &[&str]) -> Vec<(String, String)> {
    let output = list(root, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mutant| {
            (
                mutant["file"].as_str().unwrap().to_owned(),
                mutant["function"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

fn pair(file: &str, function: &str) -> (String, String) {
    (file.to_owned(), function.to_owned())
}

#[test]
fn includes_are_not_followed_unless_requested() {
    let (root, outer) = project();

    let files: Vec<_> = found(&root, &[])
        .into_iter()
        .map(|(file, _)| file)
        .collect();

    assert!(files.iter().all(|file| file.ends_with(".rs")));
    assert!(!files.iter().any(|file| file.ends_with(".inc")));
    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn follow_includes_discovers_each_included_file_once() {
    let (root, outer) = project();

    let mutants = found(&root, &["--follow-includes"]);

    for (file, name) in [
        ("src/gen/included.inc", "included"),
        ("src/gen/a.inc", "from_a"),
        ("src/gen/b.inc", "from_b"),
        // Already found by the directory walk, so the include adds no duplicate.
        ("src/sibling.rs", "sibling"),
    ] {
        assert_eq!(
            mutants.iter().filter(|m| **m == pair(file, name)).count(),
            1,
            "{file}::{name}"
        );
    }
    // The included files are the only new discoveries.
    assert_eq!(mutants.len(), found(&root, &[]).len() + 3);
    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn follow_includes_rejects_external_expression_missing_and_cyclic_includes() {
    let (root, outer) = project();

    let output = list(&root, &["--follow-includes"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mutants = found(&root, &["--follow-includes"]);

    assert!(stderr.contains("outside the project root"), "{stderr}");
    assert!(stderr.contains("only string literal paths"), "{stderr}");
    assert!(stderr.contains("file not found"), "{stderr}");
    assert!(stderr.contains("include cycle"), "{stderr}");
    assert!(!mutants.iter().any(|(_, name)| name == "outside"));
    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn follow_includes_respects_exclusions_and_is_deterministic() {
    let (root, outer) = project();
    let before = fs::read_to_string(root.join("src/lib.rs")).unwrap();

    let all = found(&root, &["--follow-includes"]);
    let again = found(&root, &["--follow-includes"]);
    let excluded = found(
        &root,
        &["--follow-includes", "--exclude-path", "src/gen/**"],
    );

    assert_eq!(all, again);
    assert!(!excluded
        .iter()
        .any(|(file, _)| file.starts_with("src/gen/")));
    assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), before);
    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn entrypoints_only_skips_helper_functions() {
    let (root, outer) = project();

    let everything = found(&root, &[]);
    let entrypoints = found(&root, &["--entrypoints-only"]);

    assert!(everything.iter().any(|(_, name)| name == "helper"));
    assert!(!entrypoints.iter().any(|(_, name)| name == "helper"));
    assert!(entrypoints.iter().any(|(_, name)| name == "entry"));
    assert!(entrypoints.len() < everything.len());
    // Deterministic across runs.
    assert_eq!(entrypoints, found(&root, &["--entrypoints-only"]));
    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn entrypoints_only_is_named_in_empty_selection_diagnostics() {
    let (root, outer) = project();
    fs::write(
        root.join("src/lib.rs"),
        "fn only_helper(who: Address) { who.require_auth(); }\n",
    )
    .unwrap();
    fs::remove_file(root.join("src/sibling.rs")).unwrap();
    fs::remove_dir_all(root.join("src/gen")).unwrap();

    let output = list(&root, &["--entrypoints-only"]);

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--entrypoints-only"));
    let _ = fs::remove_dir_all(&outer);
}
