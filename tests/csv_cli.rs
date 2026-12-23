use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(args)
        .output()
        .expect("CLI should run")
}

#[test]
fn csv_report_is_deterministic_with_expected_columns_and_crlf() {
    let args = [
        "test",
        "fixtures/weak-auth",
        "--operator",
        "AUTH-001",
        "--test-command",
        "true",
        "--csv",
    ];
    let first = run(&args);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(first.stdout, run(&args).stdout);
    let csv = String::from_utf8(first.stdout).unwrap();
    assert!(csv.starts_with(
        "fingerprint,id,operator,file,line,column,end_line,end_column,location,function,outcome,description,original,replacement\r\n"
    ));
    let lines: Vec<&str> = csv.split("\r\n").collect();
    assert_eq!(lines.len(), 3, "header + 1 row + trailing CRLF: {csv:?}");
    let row = lines[1];
    assert!(row.contains(",M0001,AUTH-001,src/lib.rs,11,"));
    assert!(row.contains(",src/lib.rs:11,"));
    assert!(row.contains(",SURVIVED,"));
    assert!(row.contains("require_auth()"));
}

#[test]
fn csv_empty_run_and_format_conflicts() {
    let output = run(&[
        "test",
        "fixtures/weak-auth",
        "--operator",
        "TOKEN-001",
        "--csv",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "fingerprint,id,operator,file,line,column,end_line,end_column,location,function,outcome,description,original,replacement\r\n"
    );

    for conflict in ["--json", "--markdown", "--html", "--sarif", "--junit"] {
        assert_eq!(
            run(&["test", "--csv", conflict]).status.code(),
            Some(2),
            "--csv must conflict with {conflict}"
        );
    }
}
