//! Disk planning (#327), duration-aware scheduling (#328), worktree reuse
//! (#329), and source drift (#330).
#![cfg(unix)]

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const FUNCTIONS: [&str; 6] = ["f1", "f2", "f3", "f4", "f5", "f6"];

struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("soro-worker-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("project/src")).unwrap();
        let project = Self(root);
        project.write("src/lib.rs", &source());
        project.write("src/other.rs", "// original\n");
        project.write("src/gone.rs", "// original\n");
        project.write("src/linked.rs", "// original\n");
        project
    }
    fn root(&self) -> PathBuf {
        self.0.join("project")
    }
    fn write(&self, relative: &str, content: &str) {
        fs::write(self.root().join(relative), content).unwrap();
    }
    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.root().join(relative)).unwrap()
    }
    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.0.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    /// Runs `script` as the test command. `$MUTANT` is the function whose
    /// guard is missing, and empty for the baseline. `$OUT` is outside the project.
    fn test(&self, script: &str, args: &[&str]) -> Output {
        let script_path = self.0.join("check.sh");
        let find = "MUTANT=\nfor f in f1 f2 f3 f4 f5 f6; do\n  grep -q \"fn $f(a: Address) { a.require_auth\" src/lib.rs || MUTANT=$f\ndone\n";
        fs::write(&script_path, format!("{find}{script}\n")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg("test")
            .arg(self.root())
            .args(["--operator", "AUTH-001", "--test-command"])
            .arg(format!("bash '{}'", script_path.display()))
            .args(args)
            .env("OUT", &self.0)
            .output()
            .unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source() -> String {
    FUNCTIONS
        .iter()
        .map(|name| format!("fn {name}(a: Address) {{ a.require_auth(); }}\n"))
        .collect()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(0), "{}", stderr(output));
    serde_json::from_slice(&output.stdout).unwrap()
}

/// `(id, function, outcome)` for every result, in report order.
fn results(output: &Output) -> Vec<(String, String, String)> {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    json(output)["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| {
            (
                text(&result["mutant"]["id"]),
                text(&result["mutant"]["function"]),
                text(&result["outcome"]),
            )
        })
        .collect()
}

fn entries(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn plan_reports_scratch_use_per_worker_and_writes_nothing() {
    let project = Project::new("plan");
    let scratch = project.0.join("not-created");
    let args = [
        "--plan",
        "--json",
        "--scratch-dir",
        scratch.to_str().unwrap(),
    ];
    let plan = |jobs: &str| {
        let output = project.test(
            "touch \"$OUT/ran\"",
            &[&args[..], &["--jobs", jobs]].concat(),
        );
        json(&output)["plan"].clone()
    };

    let two = plan("2");
    assert_eq!(two["mutants"], 6);
    assert_eq!(two["files_per_copy"], 4);
    assert_eq!(two["bytes_per_copy"], 4 * 4096);
    assert_eq!(two["scratch_bytes_required"], 2 * 4 * 4096);
    assert_eq!(two["capacity"], "fits");
    let workers = two["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 2);
    assert_ne!(workers[0]["worktree"], workers[1]["worktree"]);
    // There are never more workers than mutants.
    assert_eq!(plan("50")["workers"].as_array().unwrap().len(), 6);

    assert_eq!(entries(&project.0), ["check.sh", "project"]);
    assert_eq!(entries(&project.root()), ["src"]);
}

#[test]
fn plan_fails_when_the_copies_cannot_fit() {
    let project = Project::new("constrained");
    // A sparse 8 TiB file: it uses no space here, but a copy needs its length.
    fs::File::create(project.root().join("huge.bin"))
        .unwrap()
        .set_len(8 << 40)
        .unwrap();
    let output = project.test("touch \"$OUT/ran\"", &["--plan", "--jobs", "4"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Scratch required:  32.0 TiB"));
    assert!(
        stderr(&output).contains("insufficient scratch space"),
        "{}",
        stderr(&output)
    );
    assert!(!project.0.join("ran").exists());
}

#[test]
fn recorded_durations_start_the_slowest_mutant_first() {
    let project = Project::new("schedule");
    let script = "[ -z \"$MUTANT\" ] && exit 0
echo \"$MUTANT\" >> \"$OUT/log\"
if [ \"$MUTANT\" = f6 ]; then sleep 1.2; else sleep 0.3; fi
[ \"$MUTANT\" != f2 ]";
    // Two workers start mutants in pairs, so only the pair is certain.
    let first = project.test(script, &["--jobs", "2", "--json", "--timing"]);
    let expected = results(&first);
    assert_eq!(expected.len(), 6);
    assert_eq!(expected[1].2, "KILLED");
    assert!(project.log()[4..].contains(&"f6".to_owned()));
    let report = project.0.join("report.json");
    fs::write(&report, &first.stdout).unwrap();
    let scheduled = [
        "--jobs",
        "2",
        "--json",
        "--schedule-from",
        report.to_str().unwrap(),
    ];

    fs::remove_file(project.0.join("log")).unwrap();
    // An unrelated line does not lose the history.
    project.write("src/lib.rs", &format!("// moved\n{}", source()));
    let second = project.test(script, &scheduled);
    assert_eq!(results(&second), expected);
    assert!(stderr(&second).contains("6 of 6 mutant(s) have a recorded duration"));
    assert!(project.log()[..2].contains(&"f6".to_owned()));

    // Without a usable timing, mutants start in their usual order.
    let mut untimed: Value = serde_json::from_slice(&first.stdout).unwrap();
    for result in untimed["results"].as_array_mut().unwrap() {
        result.as_object_mut().unwrap().remove("timing");
    }
    fs::write(&report, untimed.to_string()).unwrap();
    fs::remove_file(project.0.join("log")).unwrap();
    let third = project.test(script, &scheduled);
    assert_eq!(results(&third), expected);
    assert!(stderr(&third).contains("0 of 6 mutant(s)"));
    assert!(project.log()[4..].contains(&"f6".to_owned()));
}

#[test]
fn an_unreadable_history_fails_before_the_baseline() {
    let project = Project::new("history");
    let report = project.0.join("report.json");
    fs::write(&report, "{}").unwrap();
    let output = project.test(
        "touch \"$OUT/ran\"",
        &["--schedule-from", report.to_str().unwrap()],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("is not a `test --json` report"));
    assert!(!project.0.join("ran").exists());
}

#[test]
fn a_reused_worktree_gives_the_same_results_as_fresh_copies() {
    let project = Project::new("reuse");
    fs::write(project.0.join("outside.rs"), "// original\n").unwrap();
    // Every mutant checks for leftovers, then damages its copy.
    let script = "[ -z \"$MUTANT\" ] && exit 0
mark=\"$OUT/mark-$(basename \"$PWD\")\"
if [ -e \"$mark\" ] && [ ! src/lib.rs -nt \"$mark\" ]; then echo stale >> \"$OUT/log\"; fi
if [ -e \"$mark\" ] && [ ! Cargo.toml -nt \"$mark\" ]; then echo reused >> \"$OUT/log\"; fi
for f in other gone linked; do
  [ ! -L src/$f.rs ] && grep -qx '// original' src/$f.rs || echo \"dirty $f\" >> \"$OUT/log\"
done
[ ! -e junk ] && [ ! -e src/generated ] || echo leftovers >> \"$OUT/log\"
[ -x tool.sh ] || echo mode >> \"$OUT/log\"
[ \"$(grep -c require_auth src/lib.rs)\" = 5 ] || echo 'two mutants' >> \"$OUT/log\"
echo '// modified' > src/other.rs
rm src/gone.rs
ln -sf \"$OUT/outside.rs\" src/linked.rs
mkdir -p src/generated junk/deep && touch src/generated/a.rs junk/deep/b
chmod -x tool.sh
touch \"$mark\"
[ \"$MUTANT\" != f3 ]";
    project.write(
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    );
    project.write("tool.sh", "true\n");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(project.root().join("tool.sh"), mode).unwrap();

    for jobs in ["1", "3"] {
        let fresh = project.test(script, &["--jobs", jobs, "--json"]);
        let expected = results(&fresh);
        assert_eq!(expected[2].2, "KILLED");
        assert_eq!(project.log(), [""; 0], "fresh, jobs={jobs}");
        for mark in entries(&project.0) {
            if mark.starts_with("mark-") {
                fs::remove_file(project.0.join(mark)).unwrap();
            }
        }

        let reused = project.test(script, &["--jobs", jobs, "--json", "--reuse-worktree"]);
        assert_eq!(results(&reused), expected);
        let log = project.log();
        assert!(!log.is_empty(), "jobs={jobs}: no copy was reused");
        assert!(
            log.iter().all(|line| line == "reused"),
            "jobs={jobs}: {log:?}"
        );
        for name in entries(&project.0) {
            if name.starts_with("mark-") || name == "log" {
                fs::remove_file(project.0.join(name)).unwrap();
            }
        }
        assert!(!project.root().join(".soro-mutants-worktree").exists());
    }
    assert_eq!(project.read("src/lib.rs"), source());
    assert_eq!(project.read("src/other.rs"), "// original\n");
    assert_eq!(
        fs::read_to_string(project.0.join("outside.rs")).unwrap(),
        "// original\n"
    );
}

#[test]
fn an_edit_during_the_baseline_stops_before_any_mutant() {
    let project = Project::new("drift-baseline");
    let script = "if [ -n \"$MUTANT\" ]; then echo mutant >> \"$OUT/log\"; exit 0; fi
{ echo '// inserted'; cat src/lib.rs; } > \"$OUT/new\" && cp \"$OUT/new\" src/lib.rs";
    let output = project.test(script, &["--json"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("project source changed during the run: src/lib.rs"),
        "{}",
        stderr(&output)
    );
    assert_eq!(project.log(), [""; 0]);
    assert_eq!(
        project.read("src/lib.rs"),
        format!("// inserted\n{}", source())
    );

    // The checkpoint describes the old source and is refused.
    let resumed = project.test("true", &["--resume"]);
    assert_eq!(resumed.status.code(), Some(1));
    assert!(stderr(&resumed).contains("source files have changed"));
}

#[test]
fn an_edit_while_mutants_run_keeps_only_verified_results() {
    for reuse in [false, true] {
        let project = Project::new(&format!("drift-mutant-{reuse}"));
        let script = "[ -z \"$MUTANT\" ] && exit 0
echo \"$MUTANT\" >> \"$OUT/log\"
[ \"$MUTANT\" = f2 ] && [ ! -e \"$OUT/edited\" ] && touch \"$OUT/edited\" && echo '// edit' >> \"$OUT/project/src/other.rs\"
exit 0";
        let mut args = vec!["--json"];
        if reuse {
            args.push("--reuse-worktree");
        }
        let output = project.test(script, &args);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(
            stderr(&output).contains("changed during the run: src/other.rs"),
            "{}",
            stderr(&output)
        );
        assert_eq!(project.log(), ["f1", "f2"]);
        assert!(!project.root().join(".soro-mutants-worktree").exists());

        // Undoing the edit makes the two finished results valid again.
        project.write("src/other.rs", "// original\n");
        args.push("--resume");
        assert_eq!(results(&project.test(script, &args)).len(), 6);
        assert_eq!(project.log(), ["f1", "f2", "f3", "f4", "f5", "f6"]);
    }
}

#[test]
fn files_the_baseline_generates_are_not_drift() {
    let project = Project::new("generated");
    let script =
        "[ -n \"$MUTANT\" ] || { echo lock > Cargo.lock; echo '// new' > src/generated.rs; }
grep -q lock Cargo.lock";
    assert_eq!(results(&project.test(script, &["--json"])).len(), 6);
}
