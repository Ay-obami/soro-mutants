use std::process::Command;
use std::sync::Mutex;
static LOCK: Mutex<()> = Mutex::new(());
fn run(extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "test",
        "fixtures/weak-auth",
        "--operator",
        "AUTH-001",
        "--test-command",
        "true",
    ];
    args.extend_from_slice(extra);
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(args)
        .output()
        .unwrap()
}
#[test]
fn markdown_limit_preserves_totals_and_omitted_count() {
    let _guard = LOCK.lock().unwrap();
    let output = run(&["--markdown", "--markdown-survivor-limit", "0"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("| Survived | 1 |"));
    assert!(text.contains("1 surviving mutant(s) omitted"));
    assert!(!text.contains("- `M0001`"));
}
#[test]
fn annotations_support_severity_and_cap_without_corrupting_json() {
    let _guard = LOCK.lock().unwrap();
    let output = run(&[
        "--json",
        "--github-annotations",
        "--annotation-level",
        "error",
        "--annotation-limit",
        "0",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(serde_json::from_slice::<serde_json::Value>(&output.stdout).is_ok());
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("1 GitHub annotation(s) omitted"));
    assert!(!err.contains("::error "));
    let output = run(&[
        "--json",
        "--github-annotations",
        "--annotation-level",
        "notice",
    ]);
    assert!(output.status.success());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("::notice "));
}
#[test]
fn immutable_source_links_validate_and_render() {
    let _guard = LOCK.lock().unwrap();
    let base = "https://github.com/acme/repo/blob/0123456789abcdef0123456789abcdef01234567";
    let output = run(&["--markdown", "--source-link-base", base]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains(&format!("{base}/src/lib.rs#L11")));
    for bad in [
        "http://github.com/a/b/blob/main",
        "https://github.com/a/b/blob/main",
        "https://github.com/a/b/blob/0123456789abcdef0123456789abcdef01234567?x=y",
    ] {
        assert_eq!(
            run(&["--markdown", "--source-link-base", bad])
                .status
                .code(),
            Some(2)
        );
    }
}
