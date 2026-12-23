//! `--test-program` / `--test-arg` (#323): direct execution without Bash.
//! Runs on Unix and Windows; the test program is compiled with `rustc`.

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const SOURCE: &str = "fn guarded(a: Address) { a.require_auth(); }\n";

/// Records its arguments, then fails when the authorization call is gone.
const PROGRAM: &str = r#"
use std::io::Write;
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let log = std::env::var_os("SORO_ARGV_LOG").unwrap();
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
    writeln!(log, "{args:?}").unwrap();
    let source = std::fs::read_to_string("src/lib.rs").unwrap();
    std::process::exit(if source.contains("require_auth") { 0 } else { 1 });
}
"#;

struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("soro test program {name} {}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("project/src")).unwrap();
        fs::create_dir_all(root.join("project/my tools")).unwrap();
        fs::write(root.join("project/src/lib.rs"), SOURCE).unwrap();
        fs::write(root.join("check.rs"), PROGRAM).unwrap();
        let project = Self(root);
        let status = Command::new("rustc")
            .arg(project.0.join("check.rs"))
            .arg("-o")
            .arg(project.program())
            .status()
            .unwrap();
        assert!(status.success());
        project
    }
    fn root(&self) -> PathBuf {
        self.0.join("project")
    }
    /// A path with a space, inside the project.
    fn program(&self) -> PathBuf {
        self.root()
            .join("my tools")
            .join(format!("check{}", std::env::consts::EXE_SUFFIX))
    }
    fn log(&self) -> PathBuf {
        self.0.join("argv.log")
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
            .arg("test")
            .arg(self.root())
            .args(args)
            .env("SORO_ARGV_LOG", self.log())
            .env("SORO_TEST_SECRET_TOKEN", "hunter2hunter2")
            .output()
            .unwrap()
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
fn arguments_reach_the_program_unchanged_for_baseline_and_mutant() {
    let project = Project::new("literal");
    let literal = [
        "two words",
        "",
        "$HOME",
        "%PATH%",
        "*",
        "a;b && c | d",
        "\"double\" 'single'",
        r"back\slash\",
        "--nocapture",
    ];
    let program = project.program();
    let mut args = vec!["--json", "--test-program", program.to_str().unwrap()];
    for value in literal {
        args.extend(["--test-arg", value]);
    }
    let output = project.run(&args);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 1);
    assert_eq!(json["results"][0]["outcome"], "KILLED");
    let shown = json["metadata"]["test_command"].as_str().unwrap();
    assert!(shown.starts_with("argv ["), "{shown}");

    let expected = format!("{literal:?}");
    let log = fs::read_to_string(project.log()).unwrap();
    assert_eq!(log.lines().collect::<Vec<_>>(), [&expected, &expected]);
    assert_eq!(
        fs::read_to_string(project.root().join("src/lib.rs")).unwrap(),
        SOURCE
    );
}

#[test]
fn relative_program_paths_resolve_in_the_project_copy_and_secrets_are_redacted() {
    let project = Project::new("relative");
    let relative = Path::new("my tools").join(project.program().file_name().unwrap());
    let output = project.run(&[
        "--test-program",
        relative.to_str().unwrap(),
        "--test-arg=hunter2hunter2",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Baseline: argv ["), "{stdout}");
    assert!(stdout.contains("KILLED"), "{stdout}");
    assert!(!stdout.contains("hunter2"), "{stdout}");
}

#[test]
fn a_program_that_cannot_start_fails_the_baseline() {
    let project = Project::new("missing");
    let output = project.run(&["--test-program", "soro-no-such-program", "--json"]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert!(
        stderr(&output).contains("spawn_failure"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn direct_mode_is_exclusive_with_the_shell_and_runner_options() {
    let project = Project::new("conflicts");
    for args in [
        &["--test-program", "x", "--test-command", "true"][..],
        &["--test-program", "x", "--runner", "nextest"],
        &["--test-arg", "x"],
    ] {
        let output = project.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    let output = project.run(&["--test-program", ""]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("empty --test-program"));
}
