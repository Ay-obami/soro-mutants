use std::process::Command;

fn listed(fixture: &str) -> Vec<serde_json::Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["list", &format!("fixtures/{fixture}"), "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{fixture}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["mutants"].as_array().unwrap().clone()
}

/// Every mutant of `operator` as `(function, original, replacement)`.
fn edits(mutants: &[serde_json::Value], operator: &str) -> Vec<(String, String, String)> {
    mutants
        .iter()
        .filter(|m| m["operator"] == operator)
        .map(|m| {
            (
                m["function"].as_str().unwrap_or_default().to_owned(),
                m["original"].as_str().unwrap().to_owned(),
                m["replacement"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn one(function: &str, original: &str, replacement: &str) -> Vec<(String, String, String)> {
    vec![(function.into(), original.into(), replacement.into())]
}

#[test]
fn storage_fallback_fixtures_mutate_only_the_typed_default() {
    for strength in ["weak", "strong"] {
        let mutants = listed(&format!("{strength}-storage-fallback"));
        assert_eq!(edits(&mutants, "STORAGE-002"), one("balance", "7", "0"));
    }
}

#[test]
fn ttl_key_fixtures_swap_only_compatible_keys() {
    for strength in ["weak", "strong"] {
        let mutants = listed(&format!("{strength}-ttl-key"));
        assert_eq!(edits(&mutants, "TTL-004"), one("save", "primary", "backup"));
    }
}

#[test]
fn instance_restore_fixtures_expose_existing_ttl_operators_only() {
    for strength in ["weak", "strong"] {
        let mutants = listed(&format!("{strength}-instance-restore"));
        assert_eq!(
            edits(&mutants, "TTL-001"),
            one(
                "bump",
                "env.storage().instance().extend_ttl(100, 1000)",
                "()"
            )
        );
        assert_eq!(edits(&mutants, "TTL-002"), one("bump", "100", "0"));
        assert_eq!(edits(&mutants, "TTL-003"), one("bump", "1000", "100"));
        assert!(edits(&mutants, "TTL-004").is_empty());
        assert!(edits(&mutants, "STORAGE-002").is_empty());
    }
}

#[test]
fn event_tuple_fixtures_reorder_only_homogeneous_data() {
    for strength in ["weak", "strong"] {
        let mutants = listed(&format!("{strength}-event-tuple"));
        assert_eq!(
            edits(&mutants, "EVENT-006"),
            one("transfer", "(from, to)", "(to, from)")
        );
    }
}
