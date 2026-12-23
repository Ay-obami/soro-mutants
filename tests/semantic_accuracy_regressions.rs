#[path = "support/conformance.rs"]
mod conformance;
#[path = "support/discovery.rs"]
mod discovery;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn project(source: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "soro-semantic-accuracy-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        concat!(
            "[package]\n",
            "name = \"semantic_accuracy_fixture\"\n",
            "version = \"0.1.0\"\n",
            "edition = \"2021\"\n\n",
            "[workspace]\n",
        ),
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
    root
}

fn run(root: &Path, command: &str, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg(command)
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn list(root: &Path) -> Vec<serde_json::Value> {
    let json: serde_json::Value = serde_json::from_str(&run(root, "list", &["--json"])).unwrap();
    json["mutants"].as_array().unwrap().clone()
}

fn count(mutants: &[serde_json::Value], operator: &str) -> usize {
    mutants.iter().filter(|m| m["operator"] == operator).count()
}

#[test]
fn generic_wrappers_and_nested_modules_do_not_create_soroban_false_positives() {
    let root = project(
        r#"
#[derive(Clone)]
pub struct Address;
impl Address { pub fn require_auth(&self) {} }
pub struct Env;
impl Env {
    pub fn events(&self) -> Events { Events }
    pub fn storage(&self) -> Storage { Storage }
}
pub struct Events;
impl Events { pub fn publish(&self, _: (&str,), _: &Address) {} }
pub struct Storage;
impl Storage { pub fn instance(&self) -> Instance { Instance } }
pub struct Instance;
impl Instance { pub fn extend_ttl(&self, _: u32, _: u32) {} }
pub mod token {
    use super::{Address, Env};
    pub struct Client;
    impl Client {
        pub fn new(_: &Env, _: &Address) -> Self { Self }
        pub fn transfer(&self, _: &Address, _: &Address, _: &i128) {}
    }
}
pub struct Wrapper<T>(pub T);
impl<T> Wrapper<T> {
    pub fn require_auth(&self) {}
    pub fn transfer(&self, _: &Address, _: &Address, _: &i128) {}
    pub fn publish(&self, _: (&str,), _: &Address) {}
    pub fn extend_ttl(&self, _: u32, _: u32) {}
    pub fn storage(&self) -> Storage { Storage }
}
pub fn mixed(env: Env, from: Address, to: Address, amount: i128, wrapper: Wrapper<u32>) {
    wrapper.require_auth();
    wrapper.transfer(&from, &to, &amount);
    wrapper.publish(("fake",), &from);
    wrapper.extend_ttl(2, 8);
    wrapper.storage().instance().extend_ttl(2, 8);
    from.require_auth();
    env.events().publish(("real",), &from);
    token::Client::new(&env, &from).transfer(&from, &to, &amount);
    env.storage().instance().extend_ttl(2, 8);
}
mod nested {
    pub struct Wrapper<T>(pub T);
    impl<T> Wrapper<T> { pub fn require_auth(&self) {} }
    pub fn exercise(env: super::Env, from: super::Address, wrapper: Wrapper<u32>) {
        wrapper.require_auth();
        from.require_auth();
        let _ = env;
    }
}
"#,
    );
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 2, "{mutants:#?}");
    assert_eq!(count(&mutants, "EVENT-001"), 1, "{mutants:#?}");
    assert_eq!(count(&mutants, "TOKEN-001"), 1, "{mutants:#?}");
    assert_eq!(count(&mutants, "TTL-001"), 1, "{mutants:#?}");
    assert_eq!(count(&mutants, "STORAGE-001"), 2, "{mutants:#?}");
    assert!(!mutants
        .iter()
        .any(|m| { m["original"].as_str().unwrap_or("").contains("wrapper.") }));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn address_substitutions_obey_nested_block_match_loop_and_closure_shadowing() {
    let source = r#"
#[derive(Clone)]
pub struct Address;
impl Address { pub fn require_auth(&self) {} }
pub fn scopes(owner: Address, alternate: Address, amounts: [u32; 2], option: Option<u32>) {
    owner.require_auth();
    {
        let owner: u32 = 3;
        alternate.require_auth();
        let _ = owner;
    }
    for owner in amounts {
        alternate.require_auth();
        let _ = owner;
    }
    match option {
        Some(owner) => { let _ = owner; alternate.require_auth(); }
        None => { owner.require_auth(); }
    }
    let _closure = |owner: u32| {
        let _ = owner;
        alternate.require_auth();
    };
    alternate.require_auth();
}
"#;
    let root = project(source);
    let mutants = list(&root);
    let substitutions: Vec<_> = mutants
        .iter()
        .filter(|m| m["operator"] == "AUTH-002")
        .collect();
    assert_eq!(substitutions.len(), 3, "{mutants:#?}");
    assert_eq!(
        substitutions
            .iter()
            .filter(|m| m["replacement"] == "alternate.require_auth()")
            .count(),
        2
    );
    assert_eq!(
        substitutions
            .iter()
            .filter(|m| m["replacement"] == "owner.require_auth()")
            .count(),
        1
    );

    // Apply each selected mutation at its original byte span, then compile.
    for mutant in substitutions {
        let span = &mutant["span"];
        let (start, end) = (
            byte_offset(
                source,
                span["line"].as_u64().unwrap() as usize,
                span["column"].as_u64().unwrap() as usize,
            ),
            byte_offset(
                source,
                span["end_line"].as_u64().unwrap() as usize,
                span["end_column"].as_u64().unwrap() as usize,
            ),
        );
        assert_eq!(&source[start..end], mutant["original"].as_str().unwrap());
        let mutated = format!(
            "{}{}{}",
            &source[..start],
            mutant["replacement"].as_str().unwrap(),
            &source[end..]
        );
        fs::write(root.join("src/lib.rs"), mutated).unwrap();
        let check = Command::new("cargo")
            .args(["check", "--offline", "--quiet", "--manifest-path"])
            .arg(root.join("Cargo.toml"))
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "substitution did not compile: {}",
            String::from_utf8_lossy(&check.stderr)
        );
        // Restore the original source for the next mutation and avoid
        // carrying an earlier edit into a later compile check.
        fs::write(root.join("src/lib.rs"), source).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

fn byte_offset(source: &str, line: usize, column: usize) -> usize {
    let line_start = source
        .split_inclusive('\n')
        .take(line - 1)
        .map(str::len)
        .sum::<usize>();
    line_start + column - 1
}

#[test]
fn direct_sdk_aliases_work_but_unrelated_aliases_are_rejected() {
    let root = project(
        r#"
extern crate self as soroban_sdk;
#[derive(Clone)]
pub struct Address;
impl Address { pub fn require_auth(&self) {} }
pub struct Env;
impl Env {
    pub fn events(&self) -> Events { Events }
    pub fn storage(&self) -> Storage { Storage }
}
pub struct Events;
impl Events { pub fn publish(&self, _: (&str,), _: &Address) {} }
pub struct Storage;
impl Storage { pub fn instance(&self) -> storage::Instance { storage::Instance } }
pub mod storage {
    pub struct Instance;
    impl Instance { pub fn extend_ttl(&self, _: u32, _: u32) {} }
}
pub mod token {
    use super::{Address, Env};
    pub struct Client;
    impl Client {
        pub fn new(_: &Env, _: &Address) -> Self { Self }
        pub fn transfer(&self, _: &Address, _: &Address, _: &i128) {}
    }
}
pub mod positive {
    use soroban_sdk::{Address as Account, Env as Runtime};
    use soroban_sdk::token::Client as AssetClient;
    use soroban_sdk::storage::Instance as Store;
    pub fn execute(env: Runtime, from: Account, to: Account, asset: AssetClient, store: Store) {
        from.require_auth();
        env.events().publish(("ok",), &from);
        asset.transfer(&from, &to, &1);
        store.extend_ttl(2, 8);
        let other = AssetClient::new(&env, &to);
        other.transfer(&from, &to, &1);
    }
}
pub mod unrelated {
    pub mod types {
        pub struct Address;
        impl Address { pub fn require_auth(&self) {} }
        pub struct Env;
        impl Env { pub fn events(&self) -> super::super::Events { super::super::Events } }
    }
    use self::types::{Address as Account, Env as Runtime};
    pub fn execute(from: Account, env: Runtime) {
        from.require_auth();
        let _ = env.events();
    }
}
"#,
    );
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 1, "{mutants:#?}");
    assert_eq!(count(&mutants, "AUTH-002"), 1, "{mutants:#?}");
    assert_eq!(count(&mutants, "EVENT-001"), 1, "{mutants:#?}");
    assert_eq!(count(&mutants, "TOKEN-001"), 2, "{mutants:#?}");
    assert_eq!(count(&mutants, "TTL-001"), 1, "{mutants:#?}");
    assert!(mutants
        .iter()
        .all(|m| { !m["function"].as_str().unwrap_or("").contains("unrelated") }));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn multiline_locations_agree_across_all_report_formats() {
    let source = concat!(
        "pub fn multiline(admin: Address, env: Env) {\n",
        "    admin.require_auth(\n",
        "    ); // auth tail\n",
        "    env.events().publish(\n",
        "        (\"topic\",), &admin\n",
        "    ); // event tail\n",
        "}\n"
    );
    let root = project(source);
    let mutants = list(&root);
    let auth = mutants
        .iter()
        .find(|m| m["operator"] == "AUTH-001")
        .unwrap();
    assert_eq!(
        auth["span"],
        serde_json::json!({
            "line": 2, "column": 5, "end_line": 3, "end_column": 6
        })
    );
    assert_eq!(auth["original"], "admin.require_auth(\n    )");
    let text = run(&root, "list", &["--operator", "AUTH-001"]);
    assert!(text.contains("src/lib.rs:2:5-3:6"), "{text}");
    let markdown = run(
        &root,
        "test",
        &[
            "--operator",
            "AUTH-001",
            "--test-command",
            "true",
            "--markdown",
        ],
    );
    assert!(
        markdown.contains("[src/lib.rs:2:5-3:6](src/lib.rs#L2-L3)"),
        "{markdown}"
    );
    let html = run(
        &root,
        "test",
        &["--operator", "AUTH-001", "--test-command", "true", "--html"],
    );
    assert!(html.contains("src/lib.rs:2:5-3:6"), "{html}");
    let sarif: serde_json::Value = serde_json::from_str(&run(
        &root,
        "test",
        &[
            "--operator",
            "AUTH-001",
            "--test-command",
            "true",
            "--sarif",
        ],
    ))
    .unwrap();
    let region = &sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"];
    assert_eq!(
        region,
        &serde_json::json!({
            "startLine": 2, "startColumn": 5, "endLine": 3, "endColumn": 6
        })
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn multiline_event_token_and_ttl_mutations_retain_original_byte_ranges() {
    let source = concat!(
        "pub fn mutate(env: Env, from: Address, to: Address, amount: i128) {\n",
        "    let client = token::Client::new(&env, &from);\n",
        "    client.transfer(\n",
        "        &from,\n",
        "        &to,\n",
        "        &amount,\n",
        "    ); // transfer tail\n",
        "    env.events().publish(\n",
        "        (\"transfer\",),\n",
        "        (&from, &to),\n",
        "    ); // event tail\n",
        "    env.storage().instance().extend_ttl(\n",
        "        3,\n",
        "        9,\n",
        "    ); // ttl tail\n",
        "}\n"
    );
    let negative_cases = [
        (
            "unrelated receiver methods",
            "pub struct Logger; pub fn log(logger: Logger) { logger.transfer(&1, &2, &3); logger.publish((1,), 2); logger.extend_ttl(3, 9); }",
        ),
        (
            "same names inside strings and comments",
            "pub fn note() { let _ = \"client.transfer(&from, &to, &amount); env.events().publish((1,), 2); env.storage().instance().extend_ttl(3, 9)\"; /* env.events().publish((1,), 2); */ }",
        ),
    ];
    for (operator, original, replacement) in [
        (
            "TOKEN-001",
            "client.transfer(\n        &from,\n        &to,\n        &amount,\n    )",
            "client.transfer(&to, &from, &amount)",
        ),
        (
            "EVENT-001",
            "env.events().publish(\n        (\"transfer\",),\n        (&from, &to),\n    )",
            "()",
        ),
        (
            "TTL-001",
            "env.storage().instance().extend_ttl(\n        3,\n        9,\n    )",
            "()",
        ),
    ] {
        let mutant = conformance::assert_operator_conformance(
            operator,
            source,
            original,
            replacement,
            &negative_cases,
        );
        let span = &mutant["span"];
        assert!(
            span["end_line"].as_u64().unwrap() > span["line"].as_u64().unwrap(),
            "{operator} needs a multiline span"
        );
        let (start, end) = discovery::byte_range(source, &mutant);
        let mutated = format!("{}{}{}", &source[..start], replacement, &source[end..]);
        assert!(mutated.contains("// transfer tail"));
        assert!(mutated.contains("// event tail"));
        assert!(mutated.contains("// ttl tail"));
    }
}

#[test]
fn explicit_sdk_type_alias_chains_are_discovered_conservatively() {
    let root = project(
        r#"
        type Owner = soroban_sdk::Address;
        type Account = Owner;
        type Generic<T> = soroban_sdk::Address;
        type Cyclic = OtherCycle;
        type OtherCycle = Cyclic;
        type Foreign = external::Address;
        fn live(owner: Account) { owner.require_auth(); }
        fn generic(owner: Generic<u8>) { owner.require_auth(); }
        fn cycle(owner: Cyclic) { owner.require_auth(); }
        fn unrelated(owner: Foreign) { owner.require_auth(); }
    "#,
    );
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 1, "{mutants:#?}");
    assert!(mutants.iter().any(|m| m["function"] == "live"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn local_address_type_does_not_become_sdk_address() {
    let root = project(
        r#"
        mod fake {
            struct Address;
            impl Address { fn require_auth(&self) {} }
            fn local(a: Address) { a.require_auth(); }
            fn qualified(a: soroban_sdk::Address) { a.require_auth(); }
        }
    "#,
    );
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 1, "{mutants:#?}");
    assert!(mutants
        .iter()
        .any(|m| m["function"].as_str().unwrap_or("").ends_with("qualified")));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_reexport_in_declared_module_is_recognized() {
    let root = project(
        r#"
        mod sdk_types;
        fn live(owner: crate::sdk_types::Account) { owner.require_auth(); }
    "#,
    );
    fs::write(
        root.join("src/sdk_types.rs"),
        "pub use soroban_sdk::Address as Account;\n",
    )
    .unwrap();
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 1, "{mutants:#?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cross_file_reexports_reject_ambiguous_and_unproven_names() {
    for (module_source, ambiguous_file) in [
        ("pub use soroban_sdk::*;", false),
        (
            "pub use soroban_sdk::Address as Account; pub struct Account;",
            false,
        ),
        ("pub use crate::other::Account;", false),
        ("pub use soroban_sdk::Address as Account;", true),
    ] {
        let root = project(
            "mod sdk_types; fn live(owner: crate::sdk_types::Account) { owner.require_auth(); }",
        );
        fs::write(root.join("src/sdk_types.rs"), module_source).unwrap();
        if ambiguous_file {
            fs::create_dir_all(root.join("src/sdk_types")).unwrap();
            fs::write(root.join("src/sdk_types/mod.rs"), module_source).unwrap();
        }
        let mutants = list(&root);
        assert_eq!(
            count(&mutants, "AUTH-001"),
            0,
            "{module_source}: {mutants:#?}"
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn cross_file_reexport_cycle_is_not_inferred_as_sdk_type() {
    let root = project("mod a; mod b; fn live(owner: crate::a::Account) { owner.require_auth(); }");
    fs::write(root.join("src/a.rs"), "pub use crate::b::Account;\n").unwrap();
    fs::write(root.join("src/b.rs"), "pub use crate::a::Account;\n").unwrap();
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 0, "{mutants:#?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cross_file_reexport_respects_exclusions_and_conflicting_imports() {
    let root = project(
        "mod sdk_types; fn live(owner: crate::sdk_types::Account) { owner.require_auth(); }",
    );
    fs::write(
        root.join("src/sdk_types.rs"),
        "pub use soroban_sdk::Address as Account;",
    )
    .unwrap();
    let report: serde_json::Value = serde_json::from_str(&run(
        &root,
        "list",
        &["--json", "--exclude-path", "src/sdk_types.rs"],
    ))
    .unwrap();
    assert_eq!(count(report["mutants"].as_array().unwrap(), "AUTH-001"), 0);
    fs::write(
        root.join("src/sdk_types.rs"),
        "pub use soroban_sdk::{Address as Account, Env as Account};",
    )
    .unwrap();
    assert_eq!(count(&list(&root), "AUTH-001"), 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reexport_modules_resolve_relative_to_the_declaring_file() {
    let root = project("mod outer;");
    fs::create_dir_all(root.join("src/outer")).unwrap();
    fs::write(
        root.join("src/outer.rs"),
        "mod sdk; fn live(owner: self::sdk::Account) { owner.require_auth(); }",
    )
    .unwrap();
    fs::write(
        root.join("src/outer/sdk.rs"),
        "pub use soroban_sdk::Address as Account;",
    )
    .unwrap();
    fs::write(root.join("src/sdk.rs"), "pub struct Account;").unwrap();
    let mutants = list(&root);
    assert_eq!(count(&mutants, "AUTH-001"), 1, "{mutants:#?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn nested_local_env_does_not_mask_qualified_sdk_env() {
    let root = project(
        r#"
        mod fake {
            struct Env;
            fn local(env: Env) { env.events().publish(("topic",), 1); }
            fn qualified(env: soroban_sdk::Env) { env.events().publish(("topic",), 1); }
        }
    "#,
    );
    let mutants = list(&root);
    assert_eq!(count(&mutants, "EVENT-001"), 1, "{mutants:#?}");
    assert!(mutants
        .iter()
        .any(|m| m["function"].as_str().unwrap_or("").ends_with("qualified")));
    fs::remove_dir_all(root).unwrap();
}
