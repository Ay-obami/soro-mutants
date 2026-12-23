use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Serializes runs that share the `fixtures/weak-auth` scratch directory.
static COMMAND_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "soro-run-budget-{prefix}-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mutant_count() -> usize {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["list", "fixtures/weak-auth", "--count-only"])
        .output()
        .expect("list should run");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("count-only should print a number")
}

/// Runs `sleep 2` per mutant under a one-second overall budget, so scheduling
/// must stop while the first mutant(s) are still in flight.
fn execute_with_budget(target: &Path, jobs: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
    command
        .arg("test")
        .arg("fixtures/weak-auth")
        .arg("--target-dir")
        .arg(target)
        .arg("--test-command")
        .arg("sleep 2")
        .arg("--run-budget")
        .arg("1s");
    if let Some(jobs) = jobs {
        command.arg("--jobs").arg(jobs);
    }
    command.output().expect("test should run")
}

fn parse_executed(stdout: &str) -> usize {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("  Generated : "))
        .expect("summary should report a Generated count")
        .trim()
        .parse()
        .expect("Generated count should be a number")
}

fn parse_unfinished(stderr: &str) -> usize {
    let (_, rest) = stderr
        .split_once("run budget reached: ")
        .expect("stderr should report the run budget outcome");
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().expect("unfinished count should be a number")
}

fn assert_budget_outcome(
    target: &Path,
    output: &std::process::Output,
    expected_executed: usize,
) -> usize {
    assert!(
        output.status.success(),
        "budget stop is not an error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let total = mutant_count();
    let executed = parse_executed(&stdout);
    assert_eq!(executed, expected_executed, "stdout:\n{stdout}");
    let unfinished = parse_unfinished(&stderr);
    assert_eq!(
        executed + unfinished,
        total,
        "executed and unfinished must cover every mutant\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(&format!("  Unfinished: {unfinished} (run budget reached)")),
        "text summary should report the unfinished count separately\n{stdout}"
    );

    // Completed outcomes are checkpointed so a later --resume can continue.
    let progress: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(target.join("progress.json")).unwrap()).unwrap();
    assert_eq!(
        progress["completed"].as_array().unwrap().len(),
        executed,
        "the progress checkpoint should hold exactly the executed mutants"
    );
    unfinished
}

#[test]
fn run_budget_stops_serial_scheduling_and_reports_unfinished() {
    let _guard = COMMAND_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("run-budget command lock");

    let temp = TempDir::new("serial");
    let target = temp.path().join("target");
    let total = mutant_count();
    assert!(total >= 2, "fixture needs mutants to leave unfinished");

    let output = execute_with_budget(&target, None);
    let unfinished = assert_budget_outcome(&target, &output, 1);
    assert!(
        unfinished >= 1 && unfinished < total,
        "serial execution should leave the remaining mutants unfinished"
    );
}

#[test]
fn run_budget_stops_parallel_scheduling_and_reports_unfinished() {
    let _guard = COMMAND_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("run-budget command lock");

    let temp = TempDir::new("parallel");
    let target = temp.path().join("target");
    let total = mutant_count();
    assert!(total >= 3, "fixture needs mutants to leave unfinished");

    let output = execute_with_budget(&target, Some("2"));
    assert!(
        output.status.success(),
        "budget stop is not an error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let executed = parse_executed(&stdout);
    let unfinished = parse_unfinished(&stderr);
    assert_eq!(executed + unfinished, total);
    assert!(
        (1..=2).contains(&executed),
        "each of the two workers schedules at most one mutant past the budget, got {executed}"
    );
    assert!(
        unfinished >= 1,
        "the budget should leave at least one mutant unscheduled"
    );
    assert!(stdout.contains(&format!("  Unfinished: {unfinished} (run budget reached)")));

    let progress: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(target.join("progress.json")).unwrap()).unwrap();
    assert_eq!(
        progress["completed"].as_array().unwrap().len(),
        executed,
        "the progress checkpoint should hold exactly the executed mutants"
    );
}
