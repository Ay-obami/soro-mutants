use std::process::Command;

#[test]
fn call_symbol_operator_lists_the_declared_substituted_function() {
    for fixture in ["weak-call-symbol", "strong-call-symbol"] {
        let path = format!("fixtures/{fixture}");
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args(["list", &path, "--operator", "CALL-004", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let mutants = result["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 1, "{fixture}");
        assert_eq!(mutants[0]["original"], "&Symbol::new(&env, \"ping\")");
        assert_eq!(mutants[0]["replacement"], "&Symbol::new(&env, \"pong\")");
        assert!(mutants[0]["description"]
            .as_str()
            .unwrap()
            .contains("pong instead of ping"));
    }
}

#[test]
#[ignore = "requires Rust 1.91.0 and the locked Soroban SDK dependencies"]
fn call_symbol_survives_weak_checks_but_fails_exact_function_checks() {
    for (fixture, expected) in [
        ("weak-call-symbol", "SURVIVED"),
        ("strong-call-symbol", "KILLED"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args([
                "test",
                &format!("fixtures/{fixture}"),
                "--operator",
                "CALL-004",
                "--json",
                "--timeout",
                "600",
                "--test-command",
                "cargo +1.91.0 test -q --locked",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{fixture}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let results = report["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{fixture}");
        assert_eq!(results[0]["outcome"], expected, "{fixture}: {report}");
    }
}
