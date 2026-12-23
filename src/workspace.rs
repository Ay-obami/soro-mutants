//! Cargo workspace discovery and `--package` resolution.
//!
//! `cargo metadata` is authoritative. When it is unavailable or fails, a small
//! manifest reader covers single crates and literal `[workspace] members`
//! entries; member globs are resolved only by `cargo metadata`.

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

/// A package and the directory that contains its manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspacePackage {
    pub name: String,
    pub package_dir: PathBuf,
}

/// Why workspace discovery or package selection failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum WorkspaceError {
    /// `cargo metadata` could not be started.
    MetadataLaunch(io::Error),
    /// `cargo metadata` exited unsuccessfully.
    MetadataFailed { stderr: String },
    /// `cargo metadata` printed something other than its documented JSON.
    MetadataInvalid { details: String },
    /// A `--package` name matches no workspace package.
    PackageNotFound { name: String },
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MetadataLaunch(error) => write!(formatter, "cannot run cargo metadata: {error}"),
            Self::MetadataFailed { stderr } => {
                write!(formatter, "cargo metadata failed: {}", stderr.trim())
            }
            Self::MetadataInvalid { details } => {
                write!(
                    formatter,
                    "cargo metadata returned invalid output: {details}"
                )
            }
            Self::PackageNotFound { name } => {
                write!(formatter, "package `{name}` not found in workspace")
            }
        }
    }
}

impl std::error::Error for WorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MetadataLaunch(error) => Some(error),
            _ => None,
        }
    }
}

/// A project root together with the requested `--package` names.
#[derive(Clone, Copy, Debug)]
pub struct PackageSelection<'a> {
    root: &'a Path,
    names: &'a [String],
}

impl<'a> PackageSelection<'a> {
    pub fn new(root: &'a Path, names: &'a [String]) -> Self {
        Self { root, names }
    }

    /// Resolves the names to package directories, in request order.
    ///
    /// Returns `None` when no package was requested, meaning the whole project.
    pub fn resolve(&self) -> Result<Option<Vec<PathBuf>>, WorkspaceError> {
        if self.names.is_empty() {
            return Ok(None);
        }
        select_packages(&discover_packages(self.root), self.names).map(Some)
    }
}

fn select_packages(
    packages: &[WorkspacePackage],
    names: &[String],
) -> Result<Vec<PathBuf>, WorkspaceError> {
    names
        .iter()
        .map(|name| {
            let package = packages
                .iter()
                .find(|package| &package.name == name)
                .ok_or_else(|| WorkspaceError::PackageNotFound { name: name.clone() })?;
            Ok(package
                .package_dir
                .canonicalize()
                .unwrap_or_else(|_| package.package_dir.clone()))
        })
        .collect()
}

/// Lists the packages of the project at `root`, or none without a manifest.
///
/// Cargo metadata is authoritative: it resolves workspace wildcards, excludes,
/// and inherited package fields without relying on handwritten TOML parsing.
pub fn discover_packages(root: &Path) -> Vec<WorkspacePackage> {
    if !root.join("Cargo.toml").exists() {
        return Vec::new();
    }
    packages_from_cargo_metadata(root).unwrap_or_default()
}

/// Lists packages by running `cargo metadata --no-deps` in `root`.
pub fn packages_from_cargo_metadata(root: &Path) -> Result<Vec<WorkspacePackage>, WorkspaceError> {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(root.join("Cargo.toml"))
        .current_dir(root)
        .output()
        .map_err(WorkspaceError::MetadataLaunch)?;
    if !output.status.success() {
        return Err(WorkspaceError::MetadataFailed {
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    parse_cargo_metadata(root, &output.stdout)
}

fn parse_cargo_metadata(root: &Path, json: &[u8]) -> Result<Vec<WorkspacePackage>, WorkspaceError> {
    let invalid = |details: String| WorkspaceError::MetadataInvalid { details };
    let value: serde_json::Value =
        serde_json::from_slice(json).map_err(|error| invalid(error.to_string()))?;
    let packages = value
        .get("packages")
        .and_then(|packages| packages.as_array())
        .ok_or_else(|| invalid("missing packages array".to_owned()))?;
    let workspace_members = value
        .get("workspace_members")
        .and_then(|members| members.as_array())
        .map(|members| {
            members
                .iter()
                .filter_map(|member| member.as_str())
                .collect::<std::collections::HashSet<_>>()
        });
    Ok(packages
        .iter()
        .filter(|package| {
            workspace_members.as_ref().is_none_or(|members| {
                package
                    .get("id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| members.contains(id))
            })
        })
        .filter_map(|package| {
            let name = package.get("name")?.as_str()?;
            let manifest = Path::new(package.get("manifest_path")?.as_str()?);
            Some(WorkspacePackage {
                name: name.to_owned(),
                package_dir: manifest.parent().unwrap_or(root).to_path_buf(),
            })
        })
        .collect())
}

/// Lists packages by reading manifests directly, without running Cargo.
pub fn packages_from_manifests(root: &Path) -> Vec<WorkspacePackage> {
    let content = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let mut packages = Vec::new();
    if let Some(name) = parse_package_name(&content) {
        packages.push(WorkspacePackage {
            name,
            package_dir: root.to_path_buf(),
        });
    }
    for member in parse_workspace_members(&content) {
        let package_dir = root.join(member);
        let name = fs::read_to_string(package_dir.join("Cargo.toml"))
            .ok()
            .and_then(|manifest| parse_package_name(&manifest));
        if let Some(name) = name {
            packages.push(WorkspacePackage { name, package_dir });
        }
    }
    packages
}

fn parse_package_name(content: &str) -> Option<String> {
    let mut in_package = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package && trimmed.starts_with("name") {
            if let Some((_, value)) = trimmed.split_once('=') {
                return Some(value.trim().trim_matches('"').trim_matches('\'').to_owned());
            }
        }
    }
    None
}

fn parse_workspace_members(content: &str) -> Vec<String> {
    let mut in_workspace = false;
    let mut in_members = false;
    let mut members = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_workspace = trimmed == "[workspace]";
            in_members = false;
            continue;
        }
        let mut entries = trimmed;
        if in_workspace && trimmed.starts_with("members") {
            if let Some((_, value)) = trimmed.split_once('=') {
                if value.trim().starts_with('[') {
                    in_members = true;
                    entries = value.trim();
                }
            }
        }
        if in_members {
            members.extend(
                entries
                    .split(',')
                    .map(|part| {
                        part.trim()
                            .trim_matches('[')
                            .trim_matches(']')
                            .trim()
                            .trim_matches('"')
                            .trim_matches('\'')
                    })
                    .filter(|member| !member.is_empty())
                    .map(str::to_owned),
            );
            if trimmed.ends_with(']') {
                in_members = false;
            }
        }
    }
    members
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct Project(PathBuf);

    impl Project {
        fn new(manifests: &[(&str, &str)]) -> Self {
            let root = std::env::temp_dir().join(format!(
                "soro-workspace-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            for (dir, manifest) in manifests {
                let dir = root.join(dir);
                fs::create_dir_all(dir.join("src")).unwrap();
                fs::write(dir.join("Cargo.toml"), manifest).unwrap();
                fs::write(dir.join("src/lib.rs"), "").unwrap();
            }
            Self(root)
        }

        fn virtual_workspace() -> Self {
            Self::new(&[
                (
                    "",
                    "[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"b\"]\n",
                ),
                ("a", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n"),
                ("b", "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n"),
            ])
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(packages: &[WorkspacePackage]) -> Vec<&str> {
        let mut names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn single_crate_resolves_to_its_root() {
        let project = Project::new(&[("", "[package]\nname = \"solo\"\nversion = \"0.1.0\"\n")]);
        assert_eq!(names(&discover_packages(&project.0)), ["solo"]);
        assert_eq!(names(&packages_from_manifests(&project.0)), ["solo"]);

        let selected = PackageSelection::new(&project.0, &["solo".to_owned()])
            .resolve()
            .unwrap();
        assert_eq!(selected, Some(vec![project.0.canonicalize().unwrap()]));
    }

    #[test]
    fn virtual_workspace_lists_members_but_not_the_root() {
        let project = Project::virtual_workspace();
        assert_eq!(names(&discover_packages(&project.0)), ["alpha", "beta"]);
        assert_eq!(
            names(&packages_from_manifests(&project.0)),
            ["alpha", "beta"]
        );

        let requested = ["beta".to_owned(), "alpha".to_owned()];
        let selected = PackageSelection::new(&project.0, &requested)
            .resolve()
            .unwrap();
        let root = project.0.canonicalize().unwrap();
        assert_eq!(selected, Some(vec![root.join("b"), root.join("a")]));
    }

    #[test]
    fn no_request_means_no_filter_and_unknown_names_are_typed_errors() {
        let project = Project::virtual_workspace();
        assert!(PackageSelection::new(&project.0, &[])
            .resolve()
            .unwrap()
            .is_none());

        let error = PackageSelection::new(&project.0, &["missing".to_owned()])
            .resolve()
            .unwrap_err();
        assert!(matches!(&error, WorkspaceError::PackageNotFound { name } if name == "missing"));
        assert_eq!(
            error.to_string(),
            "package `missing` not found in workspace"
        );
    }

    #[test]
    fn missing_manifest_has_no_packages() {
        let project = Project::new(&[("nested", "[package]\nname = \"nested\"\n")]);
        assert!(discover_packages(&project.0).is_empty());
    }

    #[test]
    fn multiline_members_are_read_without_cargo() {
        let members = parse_workspace_members("[workspace]\nmembers = [\n  \"a\",\n  'b',\n]\n");
        assert_eq!(members, ["a", "b"]);
        assert!(parse_workspace_members("[package]\nname = \"solo\"\n").is_empty());
    }

    #[test]
    fn malformed_metadata_is_a_typed_error() {
        for json in ["not json", "{}"] {
            assert!(matches!(
                parse_cargo_metadata(Path::new("."), json.as_bytes()),
                Err(WorkspaceError::MetadataInvalid { .. })
            ));
        }
    }
}
