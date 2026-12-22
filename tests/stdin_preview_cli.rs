use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

const FIXTURE: &str = "fixtures/weak-auth";

fn preview_in(dir: &Path, source: &[u8], args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("preview-stdin")
        .args(args)
        .current_dir(dir)
        // Without PATH, any attempt to start Cargo or another tool would fail.
        .env("PATH", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI should launch");
    // The CLI may reject the arguments or input before reading everything.
    let _ = child.stdin.take().unwrap().write_all(source);
    child.wait_with_output().unwrap()
}

fn preview(source: &[u8], args: &[&str]) -> Output {
    preview_in(Path::new(env!("CARGO_MANIFEST_DIR")), source, args)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn preview_matches_list_for_the_same_source() {
    let source = fs::read(format!("{FIXTURE}/src/lib.rs")).unwrap();
    for filters in [&[][..], &["--operator", "AUTH-001"]] {
        let listed = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args(["list", FIXTURE, "--file", "src/lib.rs", "--json"])
            .args(filters)
            .output()
            .unwrap();
        let mut args = vec!["--filename", "src/lib.rs", "--json"];
        args.extend(filters);
        let previewed = preview(&source, &args);
        assert!(previewed.status.success(), "{}", stderr(&previewed));

        let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
        let previewed: Value = serde_json::from_slice(&previewed.stdout).unwrap();
        assert!(!listed["mutants"].as_array().unwrap().is_empty());
        assert_eq!(previewed["mutants"], listed["mutants"]);
        assert_eq!(previewed["schema_version"], listed["schema_version"]);
    }
}

#[test]
fn preview_creates_no_files() {
    let dir = std::env::temp_dir().join(format!("soro-preview-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let output = preview_in(
        &dir,
        b"fn f(a: Address) { a.require_auth(); }",
        &["--count-only"],
    );
    let entries = fs::read_dir(&dir).unwrap().count();
    let _ = fs::remove_dir_all(&dir);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");
    assert_eq!(entries, 0);
}

#[test]
fn source_without_mutants_is_a_valid_empty_result() {
    let output = preview(b"fn f() {}", &["--count-only"]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0");
    assert!(stderr(&output).contains("valid empty result"));
}

#[test]
fn invalid_source_fails_with_a_location() {
    let output = preview(b"fn ok() {}\nfn broken( {}\n", &["--filename", "src/x.rs"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("cannot parse src/x.rs:"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn size_nesting_and_encoding_limits_are_enforced() {
    let nested = format!("fn f() {{ {}{} }}", "(".repeat(400), ")".repeat(400));
    let oversized = vec![b' '; 16 * 1024 * 1024 + 1];
    for (source, message) in [
        (nested.as_bytes(), "exceeds supported depth 256"),
        (&oversized, "maximum supported size"),
        (b"\xff\xfe", "not valid UTF-8"),
    ] {
        let output = preview(source, &[]);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert!(stderr(&output).contains(message), "{}", stderr(&output));
    }
}

#[test]
fn invalid_arguments_are_rejected() {
    for args in [
        &["--filename", "../lib.rs"][..],
        &["--filename", "/abs/lib.rs"],
        &["--filename", "lib.txt"],
        &["--operator", "AUTH-999"],
        &["--json", "--count-only"],
        &["some/path"],
    ] {
        assert_eq!(preview(b"", args).status.code(), Some(2), "{args:?}");
    }
}
