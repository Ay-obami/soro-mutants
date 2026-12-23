//! Replaying one mutant by its line-independent fingerprint (#326).

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

const SOURCE: &str = "fn pay(from: Address) {\n    from.require_auth();\n}\n\nfn close(admin: Address) {\n    admin.require_auth();\n}\n";

struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("soro-fingerprint-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        let project = Self(root);
        project.write(SOURCE);
        project
    }
    fn write(&self, source: &str) {
        fs::write(self.0.join("src/lib.rs"), source).unwrap();
    }
    fn run(&self, command: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg(command)
            .arg(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
    fn fingerprint_of(&self, function: &str) -> String {
        let output = self.run("list", &["--operator", "AUTH-001", "--json"]);
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        json["mutants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|mutant| mutant["function"] == function)
            .unwrap()["replay_fingerprint"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn replays_the_same_edit_after_unrelated_changes() {
    let project = Project::new("replay");
    let fingerprint = project.fingerprint_of("close");
    assert_ne!(fingerprint, project.fingerprint_of("pay"));

    // New lines and a new mutant above, and different indentation.
    let moved = format!(
        "// moved\nfn added(x: Address) {{ x.require_auth(); }}\n\n{}",
        SOURCE.replace("    admin", "\t\tadmin")
    );
    project.write(&moved);
    let output = project.run(
        "test",
        &[
            "--fingerprint",
            &fingerprint,
            "--test-command",
            "grep -q admin.require_auth src/lib.rs",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["outcome"], "KILLED");
    assert_eq!(results[0]["mutant"]["function"], "close");
    assert_eq!(results[0]["mutant"]["span"]["line"], 9);
    assert_eq!(results[0]["mutant"]["replay_fingerprint"], *fingerprint);
    assert_eq!(
        fs::read_to_string(project.0.join("src/lib.rs")).unwrap(),
        moved
    );
}

#[test]
fn no_match_fails_before_the_baseline() {
    let project = Project::new("missing");
    let fingerprint = project.fingerprint_of("close");
    project.write(&SOURCE.replace("admin", "owner"));
    let marker = project.0.join("baseline-ran");
    let output = project.run(
        "test",
        &[
            "--fingerprint",
            &fingerprint,
            "--test-command",
            "touch baseline-ran",
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("no mutant matches --fingerprint"));
    assert!(!marker.exists());
}

#[test]
fn identical_edits_are_reported_as_ambiguous() {
    let project = Project::new("ambiguous");
    let fingerprint = project.fingerprint_of("close");
    project.write(&SOURCE.replace(
        "    admin.require_auth();\n",
        "    admin.require_auth();\n    admin.require_auth();\n",
    ));
    let output = project.run("list", &["--fingerprint", &fingerprint]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(message.contains("ambiguous --fingerprint"), "{message}");
    assert!(message.contains("src/lib.rs:6"), "{message}");
    assert!(message.contains("src/lib.rs:7"), "{message}");
}

#[test]
fn malformed_values_and_sampling_are_usage_errors() {
    let project = Project::new("usage");
    for args in [
        &["--fingerprint", "xyz"][..],
        &["--fingerprint", "0123456789abcdef", "--shard", "1/2"],
    ] {
        let output = project.run("list", args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}
