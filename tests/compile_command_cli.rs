//! CLI regressions for issue #320: an explicit `--compile-command` override
//! for shell/wrapper `--test-command` values whose compile step cannot be
//! inferred from a recognizable Cargo invocation.
//!
//! The fixture's single AUTH-001 mutant removes the only
//! `user.require_auth()` call, so a compile gate of
//! `grep -q 'user.require_auth' src/lib.rs` passes on the clean baseline and
//! fails on the mutant. That stands in for a real wrapper build step while
//! keeping every run fast and deterministic. Invocation order is recorded in
//! a log file outside the project (so the mutant scratch copy cannot hide
//! it) through an inherited environment variable.

use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

const SOURCE: &str = "\
pub struct Address;
impl Address { pub fn require_auth(&self) {} }
pub fn guarded(user: &Address) { user.require_auth(); }
#[cfg(test)]
mod tests { #[test] fn t() { super::guarded(&super::Address); } }
";

const TWO_GUARDS_SOURCE: &str = "\
pub struct Address;
impl Address { pub fn require_auth(&self) {} }
pub fn guarded_a(user: &Address) { user.require_auth(); }
pub fn guarded_b(user: &Address) { user.require_auth(); }
#[cfg(test)]
mod tests { #[test] fn t() { super::guarded_a(&super::Address); } }
";

/// Compile gate that passes only while the guarded call is still present.
const GREP_COMPILE: &str =
    r#"printf 'compile\n' >> "$SORO_COMPILE_LOG"; grep -q 'user.require_auth' src/lib.rs"#;
const LOG_TEST: &str = r#"printf 'test\n' >> "$SORO_COMPILE_LOG"; true"#;

struct Fixture {
    root: PathBuf,
    project: PathBuf,
    log: PathBuf,
    source: String,
}

impl Fixture {
    fn new(name: &str, source: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "soro-compile-command-{name}-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        let project = root.join("project");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"compile-command-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(project.join("src/lib.rs"), source).unwrap();
        Self {
            log: root.join("invocations.log"),
            root,
            project,
            source: source.to_owned(),
        }
    }

    fn run(&self, test_command: &str, compile_command: Option<&str>, extra: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"));
        command.arg("test").arg(&self.project).args([
            "--operator",
            "AUTH-001",
            "--timeout",
            "10",
            "--test-command",
            test_command,
        ]);
        if let Some(compile_command) = compile_command {
            command.args(["--compile-command", compile_command]);
        }
        command
            .args(extra)
            .env("SORO_COMPILE_LOG", &self.log)
            .output()
            .expect("CLI should launch")
    }

    fn invocations(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn assert_original_checkout_untouched(&self) {
        assert_eq!(
            fs::read_to_string(self.project.join("src/lib.rs")).unwrap(),
            self.source,
            "the original checkout must never be mutated"
        );
        assert!(
            !self.project.join(".soro-mutants-worktree").exists(),
            "scratch worktree must be removed"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn wrapper_test_command_uses_explicit_compile_gate_with_baseline_parity() {
    let fixture = Fixture::new("wrapper", SOURCE);
    // `./scripts/test.sh`-style wrapper: no Cargo invocation to infer a
    // compile gate from, so without the override this mutant would be
    // classified by the (passing) test command alone.
    let output = fixture.run(LOG_TEST, Some(GREP_COMPILE), &[]);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("Baseline compile:"), "{out}");
    assert!(out.contains("UNVIABLE"), "{out}");
    assert!(!out.contains("SURVIVED"), "{out}");
    // Baseline compile, baseline test, mutant compile. The mutant test
    // command must not run once its compile gate has failed.
    assert_eq!(fixture.invocations(), ["compile", "test", "compile"]);
    fixture.assert_original_checkout_untouched();
}

#[test]
fn explicit_compile_command_takes_precedence_over_inferred_gate() {
    let fixture = Fixture::new("precedence", SOURCE);
    // `cargo test -q` would infer a `cargo test --no-run -q` gate, which
    // this mutant passes (removing the call still compiles) before
    // surviving the test suite. The explicit gate must win instead.
    let output = fixture.run("cargo test -q", Some(GREP_COMPILE), &["--json"]);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"][0]["outcome"], "UNVIABLE", "{report}");
    assert_eq!(
        report["metadata"]["compile_command"], GREP_COMPILE,
        "{report}"
    );
    assert_eq!(report["metadata"]["test_command"], "cargo test -q");
    // The explicit gate ran on the baseline before the baseline test
    // command, and again for the mutant; no mutant test execution followed.
    assert_eq!(fixture.invocations(), ["compile", "compile"]);
    fixture.assert_original_checkout_untouched();
}

#[test]
fn wrapper_without_compile_command_keeps_existing_no_gate_behavior() {
    let fixture = Fixture::new("default", SOURCE);
    let output = fixture.run(LOG_TEST, None, &["--json"]);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"][0]["outcome"], "SURVIVED", "{report}");
    assert!(
        report["metadata"].get("compile_command").is_none(),
        "metadata must not gain a compile_command when none was given: {report}"
    );
    assert_eq!(fixture.invocations(), ["test", "test"]);
    fixture.assert_original_checkout_untouched();
}

#[test]
fn baseline_compile_failure_aborts_before_baseline_test_and_mutants() {
    let fixture = Fixture::new("baseline-failure", SOURCE);
    let compile = r#"printf 'compile\n' >> "$SORO_COMPILE_LOG"; echo compile-marker >&2; exit 7"#;
    let output = fixture.run(LOG_TEST, Some(compile), &["--json"]);
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    assert!(
        output.stdout.is_empty(),
        "baseline failure must not emit a JSON result: {}",
        stdout(&output)
    );
    let err = stderr(&output);
    assert!(err.contains("baseline compile failed"), "{err}");
    assert!(err.contains(compile), "{err}");
    assert!(err.contains("compile-marker"), "{err}");
    assert!(err.contains("exit code: 7"), "{err}");
    assert!(err.contains("mutation results were not created"), "{err}");
    // Neither the baseline test command nor any mutant phase ran.
    assert_eq!(fixture.invocations(), ["compile"]);
    fixture.assert_original_checkout_untouched();
}

#[test]
fn baseline_compile_timeout_uses_the_compile_timeout() {
    let fixture = Fixture::new("baseline-timeout", SOURCE);
    let output = fixture.run(
        LOG_TEST,
        Some("sleep 2"),
        &["--compile-timeout", "1", "--test-timeout", "10"],
    );
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.contains(
            "baseline compile timed out after 1s (effective timeout from --compile-timeout)"
        ),
        "{err}"
    );
    assert_eq!(fixture.invocations(), Vec::<String>::new());
    fixture.assert_original_checkout_untouched();
}

#[test]
fn mutant_compile_timeout_is_reported_as_timeout_not_killed() {
    let fixture = Fixture::new("mutant-timeout", SOURCE);
    // Passes instantly on the clean baseline, hangs on the mutant.
    let compile = "if grep -q 'user.require_auth' src/lib.rs; then exit 0; fi; sleep 2";
    let output = fixture.run(
        LOG_TEST,
        Some(compile),
        &["--compile-timeout", "1", "--test-timeout", "10"],
    );
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    assert!(out.contains("TIMEOUT"), "{out}");
    assert!(!out.contains("KILLED"), "{out}");
    // Only the baseline test ran; the mutant never reached its test phase.
    assert_eq!(fixture.invocations(), ["test"]);
    fixture.assert_original_checkout_untouched();
}

#[test]
fn invalid_compile_commands_are_rejected_before_any_command_runs() {
    for (name, invalid) in [
        ("empty", ""),
        ("whitespace", "   "),
        ("control", "cargo\r test"),
    ] {
        let fixture = Fixture::new(name, SOURCE);
        let output = fixture.run(LOG_TEST, Some(invalid), &[]);
        assert!(
            !output.status.success(),
            "{name} compile command must be rejected"
        );
        let err = stderr(&output);
        assert!(err.contains("--compile-command"), "{name}: {err}");
        assert!(!err.contains("panicked at"), "{name}: {err}");
        assert_eq!(
            fixture.invocations(),
            Vec::<String>::new(),
            "{name}: no baseline or mutant command may run"
        );
        fixture.assert_original_checkout_untouched();
    }
}

#[test]
fn compile_command_is_part_of_the_result_cache_identity() {
    let fixture = Fixture::new("cache", SOURCE);
    let first = fixture.run(LOG_TEST, Some(GREP_COMPILE), &["--cache"]);
    assert!(
        first.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&first),
        stderr(&first)
    );
    assert!(stdout(&first).contains("UNVIABLE"), "{}", stdout(&first));

    // Same test command, different compile gate: the cached UNVIABLE outcome
    // must not be reused, because the new gate passes and the mutant now
    // reaches (and survives) the test command.
    let second = fixture.run(LOG_TEST, Some("true"), &["--cache"]);
    assert!(
        second.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&second),
        stderr(&second)
    );
    let out = stdout(&second);
    assert!(out.contains("SURVIVED"), "{out}");
    assert!(!out.contains("cache hit"), "{out}");
    fixture.assert_original_checkout_untouched();
}

#[test]
fn resume_rejects_a_changed_compile_command() {
    let fixture = Fixture::new("resume", SOURCE);
    let first = fixture.run(LOG_TEST, Some(GREP_COMPILE), &[]);
    assert!(
        first.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&first),
        stderr(&first)
    );

    let resumed = fixture.run(LOG_TEST, Some("true"), &["--resume"]);
    assert!(!resumed.status.success(), "stdout: {}", stdout(&resumed));
    let err = stderr(&resumed);
    assert!(
        err.contains("cannot resume: compile command changed"),
        "{err}"
    );
    fixture.assert_original_checkout_untouched();
}

#[test]
fn explicit_compile_gate_applies_to_parallel_workers() {
    let fixture = Fixture::new("parallel", TWO_GUARDS_SOURCE);
    // Two guarded call sites plus the definition on the baseline; each
    // mutant removes one call site, so the gate fails for both workers.
    let compile = r#"test "$(grep -c 'user.require_auth' src/lib.rs)" -ge 2"#;
    let output = fixture.run("true", Some(compile), &["--jobs", "2"]);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    assert_eq!(out.matches("UNVIABLE").count(), 2, "{out}");
    assert!(!out.contains("SURVIVED"), "{out}");
    fixture.assert_original_checkout_untouched();
}

#[test]
fn test_help_documents_compile_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .args(["test", "--help"])
        .output()
        .expect("CLI should launch");
    assert!(output.status.success());
    let help = stdout(&output);
    assert!(help.contains("--compile-command <COMMAND>"), "{help}");
    assert!(
        help.contains("Overrides the compile command inferred"),
        "{help}"
    );
}
