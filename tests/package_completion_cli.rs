//! Shell completion for `-p`/`--package` uses real discovered workspace
//! packages. Discovery is read-only and never runs build scripts.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn temp_dir(label: &str) -> PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The directory name deliberately contains spaces.
    let dir = std::env::temp_dir().join(format!(
        "soro complete {label} {}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_member(root: &Path, name: &str) {
    let dir = root.join("crates").join(name);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
    // A build script that would leave a marker if it ever ran.
    fs::write(
        dir.join("build.rs"),
        "fn main() { std::fs::write(\"build-script-ran\", \"x\").unwrap(); }\n",
    )
    .unwrap();
}

fn complete_packages(path: &Path) -> (bool, Vec<String>) {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("complete-packages")
        .arg(path)
        .output()
        .expect("CLI should run");
    let names = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    (output.status.success(), names)
}

#[test]
fn lists_sorted_workspace_packages_for_a_root_with_spaces() {
    let root = temp_dir("workspace");
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/zeta\", \"crates/alpha\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    write_member(&root, "zeta");
    write_member(&root, "alpha");

    let (ok, names) = complete_packages(&root);

    assert!(ok);
    assert_eq!(names, ["alpha", "zeta"]);
    // Build scripts are never executed and nothing is written to members.
    assert!(!root.join("crates/alpha/build-script-ran").exists());
    assert!(!root.join("crates/zeta/build-script-ran").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn falls_back_to_manifest_parsing_and_never_fails_without_cargo_data() {
    // No Cargo.toml at all: nothing to complete, but completion must stay quiet and succeed.
    let empty = temp_dir("empty");
    assert_eq!(complete_packages(&empty), (true, Vec::new()));
    let _ = fs::remove_dir_all(&empty);

    // A path that does not exist behaves the same way.
    let missing = temp_dir("missing").join("does-not-exist");
    assert_eq!(complete_packages(&missing), (true, Vec::new()));

    // A single-package manifest is still discovered.
    let single = temp_dir("single");
    fs::create_dir_all(single.join("src")).unwrap();
    fs::write(
        single.join("Cargo.toml"),
        "[package]\nname = \"solo-contract\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(single.join("src/lib.rs"), "").unwrap();
    assert_eq!(
        complete_packages(&single),
        (true, vec!["solo-contract".to_owned()])
    );
    let _ = fs::remove_dir_all(&single);
}

#[test]
fn generated_scripts_call_the_package_helper_for_package_flags() {
    let bash = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["completions", "bash"])
        .output()
        .unwrap();
    let bash = String::from_utf8(bash.stdout).unwrap();
    assert!(bash.contains("_cargo_soro_mutants_dynamic"));
    assert!(bash.contains("-p|--package)"));
    assert!(bash.contains("complete-packages"));
    // The generated completion is still used for every other word.
    assert!(bash.contains("_cargo-soro-mutants \"$@\""));

    let fish = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["completions", "fish"])
        .output()
        .unwrap();
    let fish = String::from_utf8(fish.stdout).unwrap();
    assert!(fish.contains("complete-packages"));

    // zsh keeps the static completion (documented limitation).
    let zsh = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["completions", "zsh"])
        .output()
        .unwrap();
    assert!(!String::from_utf8(zsh.stdout)
        .unwrap()
        .contains("$(cargo-soro-mutants complete-packages"));
}

#[test]
fn package_helper_is_hidden_from_help() {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stdout).contains("complete-packages"));
}
