use std::process::Command;
#[test]
fn token_003_lists_zero_and_one_mutants_in_weak_and_strong_fixtures() {
    for fixture in ["weak-token-amount", "strong-token-amount"] {
        let path = format!("fixtures/{fixture}");
        let out = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .args(["list", &path, "--operator", "TOKEN-003", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let m = report["mutants"].as_array().unwrap();
        assert_eq!(m.len(), 2, "{fixture}");
        assert!(m.iter().any(|v| v["replacement"] == "&0"));
        assert!(m.iter().any(|v| v["replacement"] == "&1"));
    }
}

#[test]
fn token_003_lists_burn_and_burn_from_amount_mutants() {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("soro-token-burn-{}-{nonce}", std::process::id()));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
pub fn burn_tokens(
    env: Env,
    token: TokenClient,
    token_address: Address,
    owner: Address,
    spender: Address,
    amount: i128,
    registry: Registry,
) {
    token.burn(&owner, &amount);
    token::Client::new(&env, &token_address).burn_from(&spender, &owner, &amount);
    registry.burn(&owner, &amount);
    registry.burn_from(&spender, &owner, &amount);
}
"#,
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args([
            "list",
            root.to_str().unwrap(),
            "--operator",
            "TOKEN-003",
            "--json",
        ])
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&root);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let m = report["mutants"].as_array().unwrap();
    let observed: Vec<_> = m
        .iter()
        .map(|v| {
            (
                v["original"].as_str().unwrap(),
                v["replacement"].as_str().unwrap(),
                v["description"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        observed,
        vec![
            ("&amount", "&0", "burn zero instead of amount"),
            ("&amount", "&1", "burn one instead of amount"),
            ("&amount", "&0", "burn_from zero instead of amount"),
            ("&amount", "&1", "burn_from one instead of amount"),
        ]
    );
}
