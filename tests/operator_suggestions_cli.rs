use cargo_soro_mutants::filters::{nearest_operator_ids, parse_operator, KNOWN_OPERATOR_IDS};
use std::process::Command;

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(args)
        .output()
        .expect("CLI should run")
}

#[test]
fn close_typo_suggests_nearest_registry_ids() {
    let output = cli(&["list", "--operator", "AUTH-009"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown operator ID \"AUTH-009\" is not recognized"),
        "{stderr}"
    );
    assert!(stderr.contains("did you mean"), "{stderr}");
    for id in nearest_operator_ids("AUTH-009") {
        assert!(stderr.contains(id), "missing suggestion {id} in {stderr}");
        assert!(KNOWN_OPERATOR_IDS.contains(&id));
    }
    assert!(!stderr.contains("CALL-001"), "{stderr}");
}

#[test]
fn unknown_id_without_close_match_lists_valid_ids() {
    let output = cli(&["list", "fixtures/weak-auth", "--operator", "NOT-A-REAL-OP"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown operator ID \"NOT-A-REAL-OP\" is not recognized"),
        "{stderr}"
    );
    assert!(stderr.contains("valid IDs:"), "{stderr}");
    assert!(!stderr.contains("did you mean"), "{stderr}");
    for id in KNOWN_OPERATOR_IDS {
        assert!(stderr.contains(id), "missing valid id {id} in {stderr}");
    }
}

#[test]
fn suggestion_order_is_stable_and_does_not_select_an_operator() {
    let first = cli(&["test", "--operator", "AUTH-009"]);
    let second = cli(&["test", "--operator", "AUTH-009"]);
    assert_eq!(first.status.code(), Some(2));
    assert_eq!(second.status.code(), Some(2));
    assert_eq!(first.stderr, second.stderr);
    assert!(parse_operator("AUTH-009").is_err());
    assert!(parse_operator("AUTH-001").is_ok());
}

#[test]
fn valid_operator_ids_are_still_accepted() {
    let output = cli(&[
        "list",
        "fixtures/weak-auth",
        "--operator",
        "AUTH-001",
        "--count-only",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");
}
