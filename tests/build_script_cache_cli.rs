/// Regression tests for issue #309 – when a workspace contains a build script
/// (`build.rs`), the tool should emit a diagnostic explaining that external
/// inputs read by `build.rs` are not tracked by the result cache.
///
/// Caching is not disabled; users are simply warned so they know to clear the
/// cache manually if any external file read by `build.rs` changes.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "soro-build-script-{prefix}-{}-{nonce}-{seq}",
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

fn setup_project_with_build_script(base: &TempDir) -> (PathBuf, PathBuf) {
    let root = base.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();

    let src = fs::read_to_string("fixtures/weak-auth/src/lib.rs").unwrap();
    fs::write(root.join("src/lib.rs"), src).unwrap();

    // A trivial build.rs that does nothing but exist.
    fs::write(root.join("build.rs"), "fn main() {}\n").unwrap();

    // Cargo.toml that declares the build script.
    let manifest = "[package]\nname = \"build-script-fixture\"\nversion = \"0.1.0\"\n\
                    edition = \"2021\"\npublish = false\nbuild = \"build.rs\"\n\
                    [lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n\
                    [dependencies]\nsoroban-sdk = \"=25.3.0\"\n\
                    [dev-dependencies]\nsoroban-sdk = { version = \"=25.3.0\", features = [\"testutils\"] }\n\
                    [workspace]\n";
    fs::write(root.join("Cargo.toml"), manifest).unwrap();

    let target = base.path().join("target");
    (root, target)
}

fn run(root: &Path, target: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .arg("--target-dir")
        .arg(target)
        .arg("--test-command")
        .arg("true")
        .arg("--operator")
        .arg("AUTH-001")
        .arg("--cache")
        .output()
        .expect("soro-mutants should run")
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A project with a build script must produce the unsupported-inputs diagnostic.
#[test]
fn build_script_emits_unsupported_inputs_diagnostic() {
    let base = TempDir::new("build-script-warn");
    let (project, target) = setup_project_with_build_script(&base);

    let out = run(&project, &target);
    assert!(out.status.success(), "{}", stderr(&out));

    let err = stderr(&out);
    assert!(
        err.contains("build script detected") || err.contains("external inputs"),
        "expected a build-script diagnostic in stderr; got:\n{err}"
    );
}

/// A project without a build script must not produce the diagnostic.
#[test]
fn no_build_script_no_diagnostic() {
    let base = TempDir::new("no-build-script");
    let root = base.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    let src = fs::read_to_string("fixtures/weak-auth/src/lib.rs").unwrap();
    fs::write(root.join("src/lib.rs"), src).unwrap();
    let manifest = fs::read_to_string("fixtures/weak-auth/Cargo.toml").unwrap();
    fs::write(root.join("Cargo.toml"), manifest).unwrap();
    let target = base.path().join("target");

    let out = Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(&root)
        .arg("--target-dir")
        .arg(&target)
        .arg("--test-command")
        .arg("true")
        .arg("--operator")
        .arg("AUTH-001")
        .arg("--cache")
        .output()
        .expect("soro-mutants should run");

    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        !err.contains("build script detected"),
        "unexpected build-script diagnostic for a project without build.rs; got:\n{err}"
    );
}

#[test]
fn build_script_with_external_input_disables_result_reuse() {
    let temp = TempDir::new("external-input");
    let root = temp.path().join("project");
    let target = temp.path().join("target");
    fs::create_dir_all(root.join("src")).unwrap();
    let input = temp.path().join("external.txt");
    fs::write(&input, "first").unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='cache-build-input'\nversion='0.1.0'\nedition='2021'\n[workspace]\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub struct Address; impl Address { pub fn require_auth(&self) {} } pub fn run(a: Address) { a.require_auth(); }").unwrap();
    fs::write(
        root.join("build.rs"),
        format!(
            "fn main() {{ let _ = std::fs::read({:?}).unwrap(); }}",
            input
        ),
    )
    .unwrap();
    let first = run(&root, &target);
    assert!(first.status.success(), "{}", stderr(&first));
    fs::write(input, "second").unwrap();
    let second = run(&root, &target);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stderr(&second).contains("cache disabled"),
        "{}",
        stderr(&second)
    );
    assert!(
        !stderr(&second).contains("cache hit"),
        "{}",
        stderr(&second)
    );
}
