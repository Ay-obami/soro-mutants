use cargo_soro_mutants::{
    filters::{parse_operator, KNOWN_OPERATOR_IDS},
    operators::{BUILTIN_OPERATORS, BUILTIN_OPERATOR_IDS},
};
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(args)
        .output()
        .expect("CLI should launch")
}

fn stdout(args: &[&str]) -> String {
    let output = run(args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("output should be UTF-8")
}

/// Extracts the IDs from clap's `[possible values: A, B]` help text.
fn possible_operator_values(text: &str) -> Vec<String> {
    text.split("[possible values: ")
        .skip(1)
        .filter_map(|rest| rest.split(']').next())
        .map(|list| {
            list.split(',')
                .map(|id| id.trim().to_owned())
                .collect::<Vec<_>>()
        })
        .find(|ids| ids.iter().any(|id| id == "AUTH-001"))
        .expect("operator values should be listed")
}

#[test]
fn every_consumer_exposes_identical_ids() {
    assert_eq!(KNOWN_OPERATOR_IDS, BUILTIN_OPERATOR_IDS);

    let report: serde_json::Value =
        serde_json::from_str(&stdout(&["operators", "--json"])).expect("valid JSON");
    let described: Vec<(&str, &str)> = report["operators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap(),
                entry["description"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(described, BUILTIN_OPERATORS);

    for command in ["list", "test", "preview-stdin", "diff"] {
        assert_eq!(
            possible_operator_values(&stdout(&[command, "--help"])),
            BUILTIN_OPERATOR_IDS,
            "{command} --help"
        );
    }

    let joined = BUILTIN_OPERATOR_IDS.join(" ");
    for shell in ["bash", "zsh", "fish"] {
        let script = stdout(&["completions", shell]);
        for id in BUILTIN_OPERATOR_IDS {
            assert!(script.contains(id), "{shell} completion is missing {id}");
        }
        if shell == "bash" {
            assert_eq!(
                script.matches(&joined).count(),
                7,
                "positive and negative operator selectors"
            );
        }
    }
}

#[test]
fn registered_ids_are_accepted_and_others_rejected() {
    for id in BUILTIN_OPERATOR_IDS {
        assert_eq!(parse_operator(id).as_deref(), Ok(*id));
    }
    for id in ["AUTH-999", "auth-001", ""] {
        assert!(parse_operator(id).is_err());
        for command in ["list", "test", "preview-stdin", "diff"] {
            let output = run(&[command, &format!("--operator={id}")]);
            assert_eq!(output.status.code(), Some(2), "{command} {id:?}");
        }
    }
}
