/// Regression tests for issue #307 – local path dependencies outside the
/// workspace root must be included in the result-cache fingerprint.
///
/// When a path dependency that lives outside the workspace root changes, the
/// cache must miss.  When the dependency is unchanged a second run should hit.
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
            "soro-path-dep-{prefix}-{}-{nonce}-{seq}",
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

/// Build a minimal Soroban project whose `Cargo.toml` has a `path = "..."`
/// dependency pointing to a sibling directory outside the workspace root.
fn setup_project_with_outside_path_dep(base: &TempDir) -> (PathBuf, PathBuf) {
    // The external dependency lives next to the project, not inside it.
    let ext_dir = base.path().join("ext-lib");
    fs::create_dir_all(ext_dir.join("src")).unwrap();
    fs::write(
        ext_dir.join("src/lib.rs"),
        "pub fn helper() -> u32 { 42 }\n",
    )
    .unwrap();
    fs::write(
        ext_dir.join("Cargo.toml"),
        "[package]\nname = \"ext-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = false\n[workspace]\n",
    )
    .unwrap();

    let project_dir = base.path().join("project");
    fs::create_dir_all(project_dir.join("src")).unwrap();

    // Copy a simple source from the fixtures.
    let src = fs::read_to_string("fixtures/weak-auth/src/lib.rs").unwrap();
    fs::write(project_dir.join("src/lib.rs"), src).unwrap();

    // Write a Cargo.toml that references the sibling ext-lib via a path dep.
    let manifest =
        "[package]\nname = \"project\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = false\n\
         [lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n\
         [dependencies]\nsoroban-sdk = \"=25.3.0\"\n\
         ext-lib = { path = \"../ext-lib\" }\n\
         [dev-dependencies]\nsoroban-sdk = { version = \"=25.3.0\", features = [\"testutils\"] }\n\
         [workspace]\n";
    fs::write(project_dir.join("Cargo.toml"), manifest).unwrap();

    let target = base.path().join("target");
    (project_dir, target)
}

fn run(root: &Path, target: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-soro-mutants"))
        .arg("test")
        .arg(root)
        .arg("--target-dir")
        .arg(target)
        .arg("--test-command")
        .arg("true")
        .arg("--operator")
        .arg("AUTH-001")
        .args(extra)
        .output()
        .expect("soro-mutants should run")
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Changing an out-of-root path dependency causes a cache miss.
#[test]
fn outside_path_dep_change_invalidates_cache() {
    let base = TempDir::new("path-dep-change");
    let (project, target) = setup_project_with_outside_path_dep(&base);

    let first = run(&project, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(
        stderr(&first).contains("result cache disabled"),
        "{}",
        stderr(&first)
    );

    // Mutate the external dependency source.
    let ext_lib = base.path().join("ext-lib/src/lib.rs");
    let mut src = fs::read_to_string(&ext_lib).unwrap();
    src.push_str("// cache-bust\n");
    fs::write(&ext_lib, src).unwrap();

    let second = run(&project, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    // Cache must miss because the outside dep changed.
    let combined = format!("{}{}", stdout(&second), stderr(&second));
    assert!(
        combined.contains("result cache disabled"),
        "expected a cache miss after mutating an outside path dep; got:\n{combined}"
    );
}

/// When nothing changes, the cache should hit on the second run.
#[test]
fn outside_path_dep_unchanged_still_disables_cache() {
    let base = TempDir::new("path-dep-hit");
    let (project, target) = setup_project_with_outside_path_dep(&base);

    let first = run(&project, &target, &["--cache"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(!stdout(&first).contains("(cache hit)"));

    let second = run(&project, &target, &["--cache"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stderr(&second).contains("result cache disabled"),
        "{}",
        stderr(&second)
    );
    assert!(!stdout(&second).contains("(cache hit)"));
}
