#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Project(PathBuf);

impl Project {
    fn new(functions: usize) -> Self {
        let root = std::env::temp_dir().join(format!(
            "soro-broken-pipe-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        let functions: Vec<String> = (0..functions)
            .map(|index| format!("fn f{index}(a: Address) {{ a.require_auth(); }}\n"))
            .collect();
        fs::write(root.join("src/lib.rs"), functions.concat()).unwrap();
        Self(root)
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
        command.arg(name).arg(&self.0);
        command
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Reads one line, then closes the pipe, as `head -n 1` does.
fn read_one_line(command: &mut Command) -> (String, Output) {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    (first, child.wait_with_output().unwrap())
}

#[test]
fn listing_into_a_closed_pipe_exits_cleanly() {
    // Far more output than a pipe buffer holds, so the CLI must hit the closed pipe.
    let project = Project::new(3000);
    for format in [None, Some("--json")] {
        let (first, output) = read_one_line(project.command("list").args(format));
        assert!(!first.is_empty());
        assert_eq!(output.status.code(), Some(0), "{format:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{format:?}");
    }
}

#[test]
fn a_closed_pipe_does_not_hide_a_failed_score_gate() {
    let project = Project::new(1);
    let mut child = project
        .command("test")
        .args(["--test-command", "sleep 0.2", "--min-score", "50"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(4), "{stderr}");
    assert!(stderr.contains("below minimum"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn real_write_failures_still_fail() {
    let project = Project::new(1);
    let full = || {
        fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap()
    };
    let mut operators = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
    operators.args(["operators", "--json"]);
    let mut completions = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
    completions.args(["completions", "bash"]);
    for mut command in [project.command("list"), operators, completions] {
        let output = command.stdout(full()).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{command:?}: {stderr}");
        assert!(stderr.starts_with("error: "), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
}
