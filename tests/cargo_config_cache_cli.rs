/// Regression tests for issue #308 – `.cargo/config.toml` must be included in
/// the result-cache identity so that changing rustflags or target settings
/// causes a cache miss, while an unchanged config retains hits.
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
            "soro-cargo-cfg-{prefix}-{}-{nonce}-{seq}",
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

fn setup_project(base: &TempDir) -> (PathBuf, PathBuf) {
    let root = base.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    let src = fs::read_to_string("fixtures/weak-auth/src/lib.rs").unwrap();
    fs::write(root.join("src/lib.rs"), src).unwrap();
    let manifest = fs::read_to_string("fixtures/weak-auth/Cargo.toml").unwrap();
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

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Changing `.cargo/config.toml` rustflags must invalidate the result cache.
#[test]
fn cargo_config_change_invalidates_cache() {
    let base = TempDir::new("cfg-change");
    let (project, target) = setup_project(&base);

    // Create an initial .cargo/config.toml with no extra flags.
    let cargo_dir = project.join(".cargo");
    fs::create_dir_all(&cargo_dir).unwrap();
    fs::write(cargo_dir.join("config.toml"), "[build]\n# baseline\n").unwrap();

    let first = run(&project, &target);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(target.join("result-cache.json").exists());

    // Now add a rustflags entry — this changes the config.
    fs::write(
        cargo_dir.join("config.toml"),
        "[build]\nrustflags = [\"-C\", \"opt-level=2\"]\n",
    )
    .unwrap();

    let second = run(&project, &target);
    assert!(second.status.success(), "{}", stderr(&second));
    let combined = format!("{}{}", stdout(&second), stderr(&second));
    assert!(
        combined.contains("cache miss") || combined.contains("cache identity"),
        "expected a cache miss after modifying .cargo/config.toml; got:\n{combined}"
    );
}

/// When `.cargo/config.toml` is unchanged, the cache should hit on a second
/// run, confirming the config is tracked but does not over-invalidate.
#[test]
fn cargo_config_unchanged_retains_cache_hit() {
    let base = TempDir::new("cfg-hit");
    let (project, target) = setup_project(&base);

    let cargo_dir = project.join(".cargo");
    fs::create_dir_all(&cargo_dir).unwrap();
    fs::write(
        cargo_dir.join("config.toml"),
        "[build]\n# stable config\n",
    )
    .unwrap();

    let first = run(&project, &target);
    assert!(first.status.success(), "{}", stderr(&first));

    let second = run(&project, &target);
    assert!(second.status.success(), "{}", stderr(&second));
    assert!(
        stdout(&second).contains("(cache hit)"),
        "expected cache hit when .cargo/config.toml is unchanged; got:\n{}",
        stdout(&second)
    );
}
