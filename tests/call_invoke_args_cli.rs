use std::process::Command;

#[test]
fn call_005_lists_invoke_contract_argument_vector_substitutions() {
    for fixture in ["weak-call-invoke-args", "strong-call-invoke-args"] {
        let path = format!("fixtures/{fixture}");
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args(["list", &path, "--operator", "CALL-005", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{fixture}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let mutants = report["mutants"].as_array().unwrap();
        assert_eq!(mutants.len(), 2, "{fixture}: {report}");
        assert!(mutants.iter().all(|m| m["original"] == "actor"));
        assert!(mutants.iter().any(|m| m["replacement"] == "dependency"));
        assert!(mutants.iter().any(|m| m["replacement"] == "alternate"));
        assert!(mutants.iter().all(|m| m["description"]
            .as_str()
            .unwrap()
            .contains("instead of actor in invoke_contract argument vector")));
    }
}
