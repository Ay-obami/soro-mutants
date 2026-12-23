//! What a scratch copy of the project contains, whether it still matches the
//! source that was discovered, and how a reused copy returns to that state.

use crate::{ignored_entry, DeterministicHasher};
use anyhow::{bail, Context, Result};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

/// A file or directory that belongs in a scratch copy.
pub(crate) struct ProjectEntry {
    pub(crate) relative: PathBuf,
    pub(crate) is_dir: bool,
}

/// Everything a scratch copy of `root` contains, parents before children.
/// Symbolic links are not copied.
pub(crate) fn project_entries(root: &Path, ignored: &[PathBuf]) -> Result<Vec<ProjectEntry>> {
    let mut entries = Vec::new();
    for entry in WalkDir::new(root).into_iter().filter_entry(|entry| {
        !ignored_entry(entry, root) && !ignored.iter().any(|path| entry.path() == path)
    }) {
        let entry = entry.with_context(|| format!("cannot traverse project {}", root.display()))?;
        let relative = entry.path().strip_prefix(root)?.to_path_buf();
        let is_dir = entry.file_type().is_dir();
        if !relative.as_os_str().is_empty() && (is_dir || entry.file_type().is_file()) {
            entries.push(ProjectEntry { relative, is_dir });
        }
    }

    // Prebuilt WASM fixtures may live under `target/`, so that directory is
    // walked here, but Soro Mutants' own scratch worktrees and caches are not:
    // another worker may be writing to them concurrently.
    for entry in WalkDir::new(root).into_iter().filter_entry(|entry| {
        entry.path() == root
            || (!matches!(
                entry.file_name().to_str(),
                Some(".git" | ".soro-mutants-target" | ".soro-mutants-worktree" | "node_modules")
            ) && !ignored.iter().any(|path| entry.path() == path))
    }) {
        let entry = entry?;
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|ext| ext.to_str()) != Some("wasm")
        {
            continue;
        }
        let relative = entry.path().strip_prefix(root)?.to_path_buf();
        let normalized = format!("/{}", relative.to_string_lossy().replace('\\', "/"));
        if [
            "/target/wasm32-unknown-unknown/release/",
            "/target/wasm32v1-none/release/",
            "/target/wasm32-unknown-unknown/optimized/",
            "/target/wasm32v1-none/optimized/",
        ]
        .iter()
        .any(|directory| normalized.contains(directory))
        {
            entries.push(ProjectEntry {
                relative,
                is_dir: false,
            });
        }
    }
    Ok(entries)
}

/// Digests of every Rust source and Cargo manifest in a project tree.
///
/// Mutant spans are only valid for the source they were discovered in, so the
/// runner compares snapshots before it trusts a baseline or edits a copy.
#[derive(Debug)]
pub(crate) struct SourceSnapshot(BTreeMap<PathBuf, String>);

impl SourceSnapshot {
    pub(crate) fn capture(root: &Path, ignored: &[PathBuf]) -> Result<Self> {
        let mut files = BTreeMap::new();
        for entry in WalkDir::new(root).into_iter().filter_entry(|entry| {
            !ignored_entry(entry, root) && !ignored.iter().any(|path| entry.path() == path)
        }) {
            let entry =
                entry.with_context(|| format!("cannot traverse project {}", root.display()))?;
            let path = entry.path();
            let is_source = path.extension().is_some_and(|extension| extension == "rs")
                || matches!(
                    entry.file_name().to_str(),
                    Some("Cargo.toml" | "Cargo.lock")
                );
            if entry.file_type().is_file() && is_source {
                let bytes =
                    fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
                let mut hasher = DeterministicHasher::new();
                hasher.write(&bytes);
                files.insert(
                    path.strip_prefix(root)?.to_path_buf(),
                    format!("{}:{}", bytes.len(), hasher.hex()),
                );
            }
        }
        Ok(Self(files))
    }

    /// Fails when `current` differs in any file.
    pub(crate) fn ensure_unchanged(&self, current: &Self) -> Result<()> {
        self.reject_drift(current, |_| true)
    }

    /// Like [`ensure_unchanged`](Self::ensure_unchanged), but accepts what the
    /// baseline itself may write: Cargo.lock, and files that did not exist.
    pub(crate) fn ensure_unchanged_by_baseline(&self, current: &Self) -> Result<()> {
        self.reject_drift(current, |path| {
            self.0.contains_key(path) && path.file_name().is_some_and(|name| name != "Cargo.lock")
        })
    }

    fn reject_drift(&self, current: &Self, relevant: impl Fn(&Path) -> bool) -> Result<()> {
        let mut changed: Vec<&PathBuf> = self
            .0
            .keys()
            .chain(current.0.keys())
            .filter(|path| self.0.get(*path) != current.0.get(*path) && relevant(path))
            .collect();
        changed.sort();
        changed.dedup();
        if changed.is_empty() {
            return Ok(());
        }
        let shown: Vec<_> = changed
            .iter()
            .take(5)
            .map(|path| path.display().to_string())
            .collect();
        let more = match changed.len() - shown.len() {
            0 => String::new(),
            count => format!(" and {count} more"),
        };
        bail!(
            "project source changed during the run: {}{more}; mutant locations are stale, so run again once the files are stable",
            shown.join(", ")
        );
    }
}

/// Returns a used scratch copy to exactly what a fresh copy of `root` contains.
///
/// Every file is compared byte for byte with the project and rewritten if it
/// differs. Anything the project does not contain is removed.
pub(crate) fn reset_worktree(root: &Path, scratch: &Path, ignored: &[PathBuf]) -> Result<()> {
    let entries = project_entries(root, ignored)?;
    let expected: HashSet<&Path> = entries
        .iter()
        .flat_map(|entry| entry.relative.ancestors())
        .collect();

    let mut walk = WalkDir::new(scratch).min_depth(1).into_iter();
    while let Some(entry) = walk.next() {
        let entry =
            entry.with_context(|| format!("cannot traverse worktree {}", scratch.display()))?;
        if !expected.contains(entry.path().strip_prefix(scratch)?) {
            if entry.file_type().is_dir() {
                walk.skip_current_dir();
            }
            remove_any(entry.path())?;
        }
    }

    for entry in &entries {
        let source = root.join(&entry.relative);
        let target = scratch.join(&entry.relative);
        if entry.is_dir {
            if !fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
                remove_any(&target)?;
                fs::create_dir_all(&target)
                    .with_context(|| format!("cannot restore {}", target.display()))?;
            }
        } else if !same_file(&source, &target)
            .with_context(|| format!("cannot verify {}", target.display()))?
        {
            restore_file(&source, &target)?;
        }
    }
    // Children first, so a read-only directory does not block its contents.
    for entry in entries.iter().rev().filter(|entry| entry.is_dir) {
        let permissions = fs::metadata(root.join(&entry.relative))?.permissions();
        let target = scratch.join(&entry.relative);
        if fs::metadata(&target)?.permissions() != permissions {
            fs::set_permissions(&target, permissions)?;
        }
    }
    Ok(())
}

/// Replaces `target` with a new file holding the bytes and mode of `source`.
///
/// The bytes are written, not copied with `fs::copy`, which can preserve the old
/// modification time. Cargo would then keep a build of the mutated source.
pub(crate) fn restore_file(source: &Path, target: &Path) -> Result<()> {
    remove_any(target)?;
    let restore = || -> io::Result<()> {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, fs::read(source)?)?;
        fs::set_permissions(target, fs::metadata(source)?.permissions())
    };
    restore().with_context(|| format!("cannot restore {}", target.display()))
}

fn same_file(source: &Path, target: &Path) -> io::Result<bool> {
    let expected = fs::metadata(source)?;
    match fs::symlink_metadata(target) {
        Ok(actual)
            if actual.is_file()
                && actual.len() == expected.len()
                && actual.permissions() == expected.permissions() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let (mut source, mut target) = (File::open(source)?, File::open(target)?);
    let (mut left, mut right) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let count = source.read(&mut left)?;
        if count == 0 {
            return Ok(target.read(&mut right)? == 0);
        }
        match target.read_exact(&mut right[..count]) {
            Ok(()) if left[..count] == right[..count] => {}
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

/// Removes a file, directory, or link without following links.
fn remove_any(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        // Windows removes a link to a directory with `remove_dir`.
        Ok(_) => fs::remove_file(path).or_else(|error| fs::remove_dir(path).map_err(|_| error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    removed.with_context(|| format!("cannot remove {}", path.display()))
}
