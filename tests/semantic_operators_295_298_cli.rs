use std::process::Command;

fn list(path: &str, operator: &str) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["list", path, "--operator", operator, "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{path} {operator}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn event_006_lists_one_symbol_topic_substitution_per_fixture() {
    for fixture in ["weak-event-topic-symbol", "strong-event-topic-symbol"] {
        let report = list(&format!("fixtures/{fixture}"), "EVENT-006");
        let mutants = report["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 1, "{fixture}");
        assert_eq!(mutants[0]["operator"], "EVENT-006");
        assert_eq!(mutants[0]["original"], "\"transfer\"");
        assert_eq!(mutants[0]["replacement"], "\"mutated\"");
    }
}

#[test]
fn event_007_lists_one_boolean_inversion_per_fixture() {
    for fixture in ["weak-event-boolean", "strong-event-boolean"] {
        let report = list(&format!("fixtures/{fixture}"), "EVENT-007");
        let mutants = report["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 1, "{fixture}");
        assert_eq!(mutants[0]["operator"], "EVENT-007");
        assert_eq!(mutants[0]["original"], "active");
        assert_eq!(mutants[0]["replacement"], "active: !active");
    }
}

#[test]
fn token_005_removes_the_standalone_approve_statement_in_allowance_fixtures() {
    for fixture in ["weak-token-allowance", "strong-token-allowance"] {
        let report = list(&format!("fixtures/{fixture}"), "TOKEN-005");
        let mutants = report["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 1, "{fixture}");
        assert_eq!(mutants[0]["operator"], "TOKEN-005");
        assert_eq!(mutants[0]["replacement"], "");
        assert!(mutants[0]["original"]
            .as_str()
            .unwrap()
            .ends_with("client.approve(&owner, &spender, &amount, &expiration_ledger);"));
    }
}

#[test]
fn token_006_changes_only_the_expiration_ledger_in_allowance_fixtures() {
    for fixture in ["weak-token-allowance", "strong-token-allowance"] {
        let report = list(&format!("fixtures/{fixture}"), "TOKEN-006");
        let mutants = report["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 1, "{fixture}");
        assert_eq!(mutants[0]["operator"], "TOKEN-006");
        assert_eq!(mutants[0]["original"], "&expiration_ledger");
        assert_eq!(mutants[0]["replacement"], "&0");
    }
}
