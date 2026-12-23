use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Project(PathBuf);

impl Project {
    /// Creates a project with twelve AUTH-001 mutation sites.
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "soro-sampling-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        let functions: Vec<String> = (0..12)
            .map(|index| format!("fn f{index}(a: Address) {{ a.require_auth(); }}\n"))
            .collect();
        fs::write(root.join("src/lib.rs"), functions.concat()).unwrap();
        Self(root)
    }

    fn run(&self, command: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg(command)
            .arg(&self.0)
            .args(args)
            .output()
            .unwrap()
    }

    fn stdout(&self, command: &str, args: &[&str]) -> String {
        let output = self.run(command, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn list(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        serde_json::from_str(&self.stdout("list", &args)).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mutants(report: &Value) -> Vec<Value> {
    report["mutants"].as_array().unwrap().clone()
}

#[test]
fn samples_are_repeatable_ordered_and_described() {
    let project = Project::new();
    let all = mutants(&project.list(&[]));
    assert_eq!(all.len(), 12);

    let args = ["--sample", "5", "--sample-seed", "42"];
    let report = project.list(&args);
    assert_eq!(report, project.list(&args));
    let sampled = mutants(&report);
    assert_eq!(sampled.len(), 5);

    // Unchanged mutants, including IDs, in the unsampled order.
    let kept: Vec<Value> = all.into_iter().filter(|m| sampled.contains(m)).collect();
    assert_eq!(kept, sampled);

    assert_eq!(
        report["metadata"]["sampling"],
        serde_json::json!({
            "seed": "42", "requested": 5, "population": 12, "selected": 5, "complete": false
        })
    );
    assert!((0..20).any(|seed| {
        let seed = seed.to_string();
        mutants(&project.list(&["--sample", "5", "--sample-seed", &seed])) != sampled
    }));
}

#[test]
fn unsampled_reports_have_no_sampling_metadata() {
    let project = Project::new();
    assert!(project.list(&[]).get("metadata").is_none());
    let sharded = project.list(&["--shard", "1/2"]);
    assert!(sharded["metadata"].get("sampling").is_none());
    assert!(!project.stdout("list", &[]).contains("Sample"));
}

#[test]
fn oversized_samples_keep_everything() {
    let project = Project::new();
    let report = project.list(&["--sample", "100", "--sample-seed", "1"]);
    assert_eq!(mutants(&report), mutants(&project.list(&[])));
    assert_eq!(report["metadata"]["sampling"]["complete"], true);
}

#[test]
fn shards_partition_one_sample() {
    let project = Project::new();
    let args = ["--sample", "5", "--sample-seed", "7"];
    let sampled = mutants(&project.list(&args));
    let mut union = Vec::new();
    for shard in ["1/2", "2/2"] {
        let mut args = args.to_vec();
        args.extend(["--shard", shard]);
        union.extend(mutants(&project.list(&args)));
    }
    union.sort_by_key(|mutant| mutant["id"].as_str().unwrap().to_owned());
    assert_eq!(union, sampled);
}

#[test]
fn incomplete_or_invalid_options_are_rejected() {
    let project = Project::new();
    for command in ["list", "test"] {
        for args in [
            &["--sample", "5"][..],
            &["--sample-seed", "5"],
            &["--sample", "0", "--sample-seed", "5"],
            &["--sample", "x", "--sample-seed", "5"],
            &["--sample", "5", "--sample-seed=-1"],
        ] {
            let output = project.run(command, args);
            assert_eq!(output.status.code(), Some(2), "{command} {args:?}");
        }
    }
}

#[test]
fn listing_leaves_the_project_untouched() {
    let project = Project::new();
    let before = fs::read(project.0.join("src/lib.rs")).unwrap();
    let output = project.run(
        "list",
        &["--sample", "5", "--sample-seed", "42", "--count-only"],
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "5");
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("not full coverage"));
    assert_eq!(fs::read(project.0.join("src/lib.rs")).unwrap(), before);
    assert_eq!(fs::read_dir(&project.0).unwrap().count(), 1);
}

#[test]
fn every_test_report_format_qualifies_a_sampled_score() {
    let project = Project::new();
    let caveat = "sampled 2 of 12 filtered mutants (seed 42); results and any score describe this sample only, not full coverage";
    let args = [
        "--sample",
        "2",
        "--sample-seed",
        "42",
        "--test-command",
        "true",
    ];
    for format in [None, Some("--markdown"), Some("--html")] {
        let mut args = args.to_vec();
        args.extend(format);
        assert!(
            project.stdout("test", &args).contains(caveat),
            "{format:?} should qualify the score"
        );
    }
    for (format, pointer) in [
        ("--json", "/metadata/sampling"),
        ("--sarif", "/runs/0/properties/sampling"),
    ] {
        let mut args = args.to_vec();
        args.push(format);
        let report: Value = serde_json::from_str(&project.stdout("test", &args)).unwrap();
        let sampling = report.pointer(pointer).expect(format);
        assert_eq!(sampling["complete"], false);
        assert_eq!(sampling["population"], 12);
    }
}
