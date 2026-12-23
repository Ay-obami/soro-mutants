use std::process::Command;
#[test]
fn storage_002_lists_one_set_omission_per_fixture() {
    for fixture in ["weak-storage-set", "strong-storage-set"] {
        let path = format!("fixtures/{fixture}");
        let out = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args([
                "list",
                &path,
                "--operator",
                "STORAGE-002",
                "--function",
                "write",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let m = r["mutants"].as_array().unwrap();
        assert_eq!(m.len(), 1, "{fixture}");
        assert_eq!(m[0]["replacement"], "()");
    }
}
