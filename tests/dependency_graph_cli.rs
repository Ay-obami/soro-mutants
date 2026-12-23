//! Dependency graph hygiene regressions for issue #182.
//!
//! Complements `.github/scripts/check-dependency-graph.sh` with stable Rust
//! assertions over the committed `Cargo.lock`, `Cargo.toml` and policy file.
//! No new TOML parsing dependency is introduced.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Map crate name -> distinct versions from a Cargo.lock text.
fn lockfile_crate_versions(lock_text: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut current_name: Option<String> = None;
    let mut versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in lock_text.lines() {
        if line.starts_with("[[package]]") {
            current_name = None;
            continue;
        }
        if let Some(value) = line.strip_prefix("name = ") {
            current_name = Some(value.trim().trim_matches('"').to_owned());
        } else if let (Some(name), Some(value)) =
            (current_name.as_ref(), line.strip_prefix("version = "))
        {
            versions
                .entry(name.clone())
                .or_default()
                .insert(value.trim().trim_matches('"').to_owned());
            current_name = None;
        }
    }
    versions
}

/// Map crate name -> distinct versions, keeping only duplicated crate names.
fn lockfile_duplicate_names(lock_text: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut versions = lockfile_crate_versions(lock_text);
    versions.retain(|_, found| found.len() > 1);
    versions
}

fn direct_dependencies(manifest: &str) -> Vec<String> {
    let mut in_section = false;
    let mut names = Vec::new();
    for line in manifest.lines() {
        if line.starts_with("[dependencies]") {
            in_section = true;
            continue;
        }
        if line.starts_with('[') {
            in_section = false;
        }
        if in_section {
            if let Some(name) = line.split('=').next() {
                let name = name.trim();
                if !name.is_empty() && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                {
                    names.push(name.to_owned());
                }
            }
        }
    }
    names
}

fn source_text() -> String {
    let mut combined = String::new();
    let src = workspace_root().join("src");
    let mut visit = |dir: &Path| {
        for entry in fs::read_dir(dir).expect("src directory") {
            let path = entry.expect("directory entry").path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                combined.push_str(&fs::read_to_string(&path).expect("Rust source"));
            }
        }
    };
    visit(&src);
    combined
}

#[test]
fn only_the_reviewed_syn_major_is_duplicated() {
    let duplicates = lockfile_duplicate_names(&repo_file("Cargo.lock"));
    assert_eq!(
        duplicates.keys().collect::<Vec<_>>(),
        vec!["syn"],
        "unreviewed duplicate crate names: {duplicates:?}"
    );
    let versions = duplicates.get("syn").expect("syn duplicate");
    assert!(versions.contains("2.0.119"), "{versions:?}");
    assert!(versions.contains("3.0.6"), "{versions:?}");
}

#[test]
fn duplicate_exception_has_an_owner_and_review_date() {
    let policy = repo_file(".cargo/dependency-hygiene.toml");
    assert!(policy.contains("allow = [\"syn\"]"), "{policy}");
    assert!(policy.contains("owner: maintainers"), "{policy}");
    assert!(policy.contains("review by 20"), "{policy}");
    // The advisory policy must remain exception-free and independent.
    assert!(repo_file(".cargo/audit.toml").contains("ignore = []"));
}

#[test]
fn dependency_graph_script_self_test_detects_injected_duplicate() {
    let output = Command::new(workspace_root().join(".github/scripts/check-dependency-graph.sh"))
        .arg("--self-test")
        .output()
        .expect("script should launch");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(combined.contains("all self-tests passed"), "{combined}");
}

#[test]
fn direct_dependencies_are_unique_and_referenced() {
    let manifest = repo_file("Cargo.toml");
    let names = direct_dependencies(&manifest);
    let unique: BTreeSet<&String> = names.iter().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "duplicate direct dependencies: {names:?}"
    );

    let source = source_text();
    for name in &names {
        assert!(
            source.contains(&name.replace('-', "_")),
            "direct dependency '{name}' is not referenced under src/"
        );
    }
}

/// Parse a dotted numeric version into comparable components.
fn version_parts(version: &str) -> Vec<u64> {
    version
        .split(['.', '-', '+'])
        .take(3)
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

#[test]
fn serde_family_is_patched_and_not_yanked() {
    // Issue #411: RUSTSEC-2026-0649/0650 need serde_json >= 1.0.157,
    // RUSTSEC-2026-0659 needs >= 1.0.156; serde* 1.0.229 were yanked.
    let lock = repo_file("Cargo.lock");
    let versions = lockfile_crate_versions(&lock);
    let serde_json = versions
        .get("serde_json")
        .expect("serde_json must be locked");
    for version in serde_json {
        assert!(
            version_parts(version) >= vec![1, 0, 157],
            "serde_json {version} is affected by RUSTSEC-2026-0649/0650/0659"
        );
    }
    for name in ["serde", "serde_core", "serde_derive"] {
        let locked = versions
            .get(name)
            .unwrap_or_else(|| panic!("{name} must be locked"));
        assert!(
            !locked.contains("1.0.229"),
            "{name} 1.0.229 is yanked; lock a non-yanked release"
        );
        assert!(
            locked
                .iter()
                .any(|version| version_parts(version) >= vec![1, 0, 230]),
            "{name} must resolve to a non-yanked release at least 1.0.230, got {locked:?}"
        );
    }

    let manifest = repo_file("Cargo.toml");
    assert!(
        manifest.contains("serde_json = \"1.0.157\""),
        "Cargo.toml must keep the patched serde_json floor"
    );
    assert!(
        manifest.contains("rust-version = \"1.85\""),
        "the dependency fix must not change the 1.85 MSRV"
    );
}

#[test]
fn serde_advisories_are_not_suppressed_and_audit_gate_remains() {
    let audit = repo_file(".cargo/audit.toml");
    for id in [
        "RUSTSEC-2026-0649",
        "RUSTSEC-2026-0650",
        "RUSTSEC-2026-0659",
    ] {
        assert!(!audit.contains(id), "{id} must be fixed, not ignored");
    }
    assert!(audit.contains("ignore = []"), "{audit}");

    let ci = repo_file(".github/workflows/ci.yml");
    assert!(ci.contains("dependency-audit"), "{ci}");
    assert!(ci.contains("cargo audit --file Cargo.lock"), "{ci}");
}

#[test]
fn hygiene_policy_is_documented_and_gated_in_ci() {
    let doc = repo_file("docs/dependency-auditing.md");
    assert!(doc.contains("Duplicate and unnecessary crates"), "{doc}");
    assert!(
        doc.contains("check-dependency-graph.sh --self-test"),
        "{doc}"
    );
    assert!(
        doc.contains("cargo test --test dependency_graph_cli"),
        "{doc}"
    );

    let ci = repo_file(".github/workflows/ci.yml");
    assert!(ci.contains("dependency-hygiene"), "{ci}");
    assert!(ci.contains("check-dependency-graph.sh"), "{ci}");
}
