//! #360: bindings introduced by `let` operands of a let chain are visible only
//! to later operands and the then-branch, never to earlier operands, the
//! else-branch, or code after the `if`.

use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn unique_project() -> std::path::PathBuf {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-let-chain-scope-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"let-chain-scope-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    root
}

fn auth002(root: &std::path::Path) -> Vec<serde_json::Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args([
            "list",
            root.to_str().unwrap(),
            "--json",
            "--operator",
            "AUTH-002",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report["mutants"].as_array().unwrap().clone()
}

/// Replacement receivers proposed for the `original` call on `line`.
fn replacements_on(mutants: &[serde_json::Value], line: u64, original: &str) -> Vec<String> {
    let mut found: Vec<String> = mutants
        .iter()
        .filter(|m| m["span"]["line"] == line && m["original"] == original)
        .map(|m| m["replacement"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    found
}

const SOURCE: &str = r#"pub struct Address;
impl Address { pub fn require_auth(&self) {} }

pub fn chain(first: Option<Address>, second: Option<Address>, count: Option<u32>, admin: Address, user: Address) {
    if let Some(a) = first
        && a.require_auth() == ()
        && let Some(b) = second
        && let Some(user) = count
    {
        admin.require_auth();
    } else {
        admin.require_auth();
    }
    admin.require_auth();
}
"#;

#[test]
fn let_chain_bindings_are_visible_only_after_their_operand_and_in_the_then_branch() {
    let root = unique_project();
    fs::write(root.join("src/lib.rs"), SOURCE).unwrap();
    let mutants = auth002(&root);

    // Guard operand (line 6): `a` is bound, `b` is not yet, `user` is still
    // the outer Address parameter.
    assert_eq!(
        replacements_on(&mutants, 6, "a.require_auth()"),
        ["admin.require_auth()", "user.require_auth()"],
        "{mutants:#?}"
    );

    // Then-branch (line 10): `a` and `b` are Address candidates; `user` is
    // shadowed by the `u32` binding from `count` and must not be proposed.
    assert_eq!(
        replacements_on(&mutants, 10, "admin.require_auth()"),
        ["a.require_auth()", "b.require_auth()"],
        "{mutants:#?}"
    );

    // Else-branch (line 12) and after the `if` (line 14): no chain binding
    // leaks, and the outer `user` is visible again.
    for line in [12, 14] {
        assert_eq!(
            replacements_on(&mutants, line, "admin.require_auth()"),
            ["user.require_auth()"],
            "line {line}: {mutants:#?}"
        );
    }

    let _ = fs::remove_dir_all(root);
}

#[test]
fn let_chain_over_non_address_options_adds_no_candidates() {
    let root = unique_project();
    fs::write(
        root.join("src/lib.rs"),
        r#"pub struct Address;
impl Address { pub fn require_auth(&self) {} }

pub fn chain(count: Option<u32>, limit: Option<u32>, admin: Address) {
    if let Some(n) = count && let Some(m) = limit && n < m {
        admin.require_auth();
    }
}
"#,
    )
    .unwrap();
    assert!(auth002(&root).is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn while_let_chain_bindings_do_not_leak_after_the_loop() {
    let root = unique_project();
    fs::write(
        root.join("src/lib.rs"),
        r#"pub struct Address;
impl Address { pub fn require_auth(&self) {} }

pub fn drain(maybe: Option<Address>, ready: bool, admin: Address) {
    while ready && let Some(next) = maybe {
        admin.require_auth();
    }
    admin.require_auth();
}
"#,
    )
    .unwrap();
    let mutants = auth002(&root);
    assert_eq!(
        replacements_on(&mutants, 6, "admin.require_auth()"),
        ["next.require_auth()"],
        "{mutants:#?}"
    );
    assert!(replacements_on(&mutants, 8, "admin.require_auth()").is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn let_chain_discovery_is_deterministic_and_does_not_modify_the_source() {
    let root = unique_project();
    let path = root.join("src/lib.rs");
    fs::write(&path, SOURCE).unwrap();
    let first = auth002(&root);
    let second = auth002(&root);
    assert_eq!(first, second);
    assert_eq!(fs::read_to_string(&path).unwrap(), SOURCE);
    let _ = fs::remove_dir_all(root);
}
