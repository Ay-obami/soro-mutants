use std::process::Command;
use std::sync::Mutex;

static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(args)
        .output()
        .expect("CLI should run")
}

#[test]
fn junit_report_maps_survivor_to_failure_and_is_deterministic() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let args = [
        "test",
        "fixtures/weak-auth",
        "--operator",
        "AUTH-001",
        "--test-command",
        "true",
        "--junit",
    ];
    let first = run(&args);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(first.stdout, run(&args).stdout);
    let xml = String::from_utf8(first.stdout).unwrap();
    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
    assert!(xml.contains("tests=\"1\" failures=\"1\" errors=\"0\" skipped=\"0\""));
    assert!(xml.contains("<property name=\"killed\" value=\"0\"/>"));
    assert!(xml.contains("<property name=\"survived\" value=\"1\"/>"));
    assert!(xml.contains("<property name=\"unviable\" value=\"0\"/>"));
    assert!(xml.contains("<property name=\"timeout\" value=\"0\"/>"));
    assert!(xml.contains("<property name=\"semantic_score\" value=\"0.0\"/>"));
    assert!(xml.contains("classname=\"AUTH-001\""));
    assert!(xml.contains("<failure type=\"SURVIVED\""));
    assert!(xml.contains("fingerprint="));
    assert!(xml.contains("Test-quality signal"));
}

#[test]
fn junit_empty_run_and_format_conflicts() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let output = run(&[
        "test",
        "fixtures/weak-auth",
        "--operator",
        "TOKEN-001",
        "--junit",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let xml = String::from_utf8(output.stdout).unwrap();
    assert!(xml.contains("tests=\"0\" failures=\"0\" errors=\"0\" skipped=\"0\""));
    assert!(xml.contains("<property name=\"semantic_score\" value=\"0.0\"/>"));
    assert!(!xml.contains("<testcase"));

    for conflict in ["--json", "--markdown", "--html", "--sarif", "--csv"] {
        assert_eq!(
            run(&["test", "--junit", conflict]).status.code(),
            Some(2),
            "--junit must conflict with {conflict}"
        );
    }
}

#[test]
fn sampled_junit_qualifies_the_score() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let output = run(&[
        "test",
        "fixtures/weak-auth",
        "--test-command",
        "true",
        "--sample",
        "1",
        "--sample-seed",
        "42",
        "--junit",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let xml = String::from_utf8(output.stdout).unwrap();
    assert!(xml.contains("<property name=\"sampling\""));
    assert!(xml.contains("sample"));
}
