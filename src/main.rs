mod command;
mod diagnostics;
mod output;
mod pathguard;
mod redaction;
mod result_cache;
mod sdk_reexports;

use anyhow::{bail, Context, Result};
use cargo_soro_mutants::{
    filters::{
        normalize_selectors, parse_exclude_glob, parse_file_filter, parse_function_filter,
        parse_include_glob, parse_operator, Shard,
    },
    operators::{self, BUILTIN_OPERATORS, BUILTIN_OPERATOR_IDS},
    parser::{self, MAX_RUST_SOURCE_BYTES, MAX_RUST_SYNTAX_NESTING},
    report::{
        self, escape_html, summary_by_file, summary_by_function, summary_by_operator,
        OutcomeCounts, ReportOutcome as Outcome, ReportRecord, ReportRunTiming as RunTiming,
        ReportTiming as MutantTiming, REPORT_SCHEMA_VERSION,
    },
    sampling::{self, SampleSpec, SamplingMetadata},
    span::{replace_source_range, source_for_span, span_to_offsets, SourceSpan},
    workspace::PackageSelection,
};
use clap::builder::{PossibleValue, TypedValueParser};
use clap::error::ErrorKind;
use clap::{ColorChoice, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use globset::{GlobSet, GlobSetBuilder};
use proc_macro2::Span;
use redaction::redact_environment_secrets;
use result_cache::{CompletedMutant, ResultCache, ResultCacheIdentity};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use syn::{
    spanned::Spanned,
    visit::{self, Visit},
    Expr, ExprMethodCall, FnArg, ImplItemFn, Item, ItemFn, Local, Pat, Signature, Stmt, Type,
};
use wait_timeout::ChildExt;
use walkdir::{DirEntry, WalkDir};

/// Clap parser that accepts registry operator IDs and reports nearest matches.
#[derive(Clone)]
struct OperatorValueParser;

impl TypedValueParser for OperatorValueParser {
    type Value = String;

    fn parse_ref(
        &self,
        _cmd: &clap::Command,
        _arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let value = value.to_str().ok_or_else(|| {
            clap::Error::raw(ErrorKind::InvalidUtf8, "operator ID must be valid UTF-8")
        })?;
        if value.is_empty() {
            return Err(clap::Error::raw(
                ErrorKind::ValueValidation,
                "a value is required for --operator <OPERATOR>",
            ));
        }
        parse_operator(value).map_err(|message| {
            clap::Error::raw(
                ErrorKind::ValueValidation,
                format!("invalid value {value:?} for --operator <OPERATOR>: {message}"),
            )
        })
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        Some(Box::new(
            BUILTIN_OPERATOR_IDS.iter().copied().map(PossibleValue::new),
        ))
    }
}

#[derive(Parser, Debug)]
#[command(name = "cargo-soro-mutants")]
#[command(version)]
#[command(about = "Soroban-aware semantic mutation testing for Stellar smart contracts")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    /// Read project defaults from this JSON config file (see docs/project-config.md).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Ignore any project config file, including soro-mutants.json in the project root.
    #[arg(long, global = true, conflicts_with = "config")]
    no_config: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Runner {
    CargoTest,
    Nextest,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum AnnotationLevel {
    Notice,
    #[default]
    Warning,
    Error,
}

impl AnnotationLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Notice => "notice",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Default)]
struct MarkdownOptions {
    survivor_limit: Option<usize>,
    source_link_base: Option<String>,
}

/// Restrict source links to immutable GitHub blob URLs and avoid URL injection.
fn parse_source_link_base(input: &str) -> Result<String, String> {
    let input = input.trim_end_matches('/');
    let Some(path) = input.strip_prefix("https://github.com/") else {
        return Err("expected an immutable https://github.com/OWNER/REPO/blob/COMMIT URL".into());
    };
    let parts: Vec<&str> = path.split('/').collect();
    let safe_name = |name: &str| {
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if parts.len() != 4
        || !safe_name(parts[0])
        || !safe_name(parts[1])
        || parts[2] != "blob"
        || parts[3].len() != 40
        || !parts[3].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("source link must end with /OWNER/REPO/blob/ followed by a full 40-character commit SHA".into());
    }
    Ok(input.to_owned())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum DiagnosticsFormat {
    #[default]
    Human,
    Json,
}

// Command arguments are parsed once; boxing individual fields would obscure the CLI model.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
enum Commands {
    /// Discover semantic mutants without executing them.
    List {
        /// Cargo project or workspace to inspect.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Only list mutants in the specified Cargo workspace package (repeatable).
        #[arg(short = 'p', long = "package", value_name = "SPEC")]
        package: Vec<String>,
        /// Only list mutants produced by this operator ID, such as AUTH-001.
        #[arg(long, value_parser = OperatorValueParser)]
        operator: Vec<String>,
        /// Exclude mutants for this operator (repeatable).
        #[arg(long, value_parser = OperatorValueParser)]
        exclude_operator: Vec<String>,
        /// Exclude a project-relative file or directory glob (repeatable).
        #[arg(long, value_name = "GLOB", value_parser = parse_exclude_glob)]
        exclude_path: Vec<globset::Glob>,
        /// Also discover files reached by literal include!("file") items inside the project root.
        #[arg(long)]
        follow_includes: bool,
        /// Only mutate methods exported by #[contractimpl] blocks, skipping helper-only code.
        #[arg(long)]
        entrypoints_only: bool,
        /// Skip test files and test-only modules or functions.
        #[arg(long)]
        production_only: bool,
        /// Only select source files matching a project-relative glob (repeatable); exclusions still win.
        #[arg(long, value_name = "GLOB", value_parser = parse_include_glob)]
        include_path: Vec<globset::Glob>,
        /// Select shard INDEX/TOTAL (one-based), after discovery filters.
        #[arg(long, value_name = "INDEX/TOTAL")]
        shard: Option<Shard>,
        /// Select at most COUNT mutants reproducibly, before sharding (exploratory; not full coverage).
        #[arg(long, value_name = "COUNT", requires = "sample_seed")]
        sample: Option<NonZeroUsize>,
        /// Unsigned integer seed that determines the --sample selection.
        #[arg(long, value_name = "SEED", requires = "sample")]
        sample_seed: Option<u64>,
        /// Only list mutants in source files ending with this path (repeatable: any of them).
        #[arg(long, value_parser = parse_file_filter)]
        file: Vec<String>,
        /// Only list mutants inside this function (repeatable: any of them).
        #[arg(long, value_parser = parse_function_filter)]
        function: Vec<String>,
        /// Restrict selection to these project-relative paths (repeatable).
        #[arg(long, value_name = "PATH", conflicts_with = "diff_base")]
        changed_file: Vec<PathBuf>,
        /// Restrict selection to files changed against this Git revision.
        #[arg(long, value_name = "REV", conflicts_with = "changed_file")]
        diff_base: Option<String>,
        /// With --diff-base, select only functions intersecting changed lines.
        #[arg(long, requires = "diff_base")]
        changed_functions: bool,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Print only the number of matching semantic mutants.
        #[arg(long, conflicts_with = "json")]
        count_only: bool,
        /// Also report calls that look like a supported Soroban sink but were
        /// skipped, with a reason (unsupported receiver, missing type
        /// evidence, unsupported shape). Locations only, never source text.
        #[arg(long, conflicts_with = "count_only")]
        explain_skipped: bool,
        /// Write the selected text, count, or JSON report to a file instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Discovery diagnostic format. `json` writes a machine-readable document to stderr.
        #[arg(long, value_enum, default_value = "human")]
        diagnostics: DiagnosticsFormat,
    },
    /// Discover mutants in Rust source read from stdin, without Cargo or file access.
    PreviewStdin {
        /// Virtual project-relative .rs path used to label results; it is never opened.
        #[arg(long, value_name = "PATH", default_value = "stdin.rs", value_parser = parser::parse_virtual_filename)]
        filename: PathBuf,
        /// Only list mutants produced by this operator ID, such as AUTH-001.
        #[arg(long, value_parser = OperatorValueParser)]
        operator: Option<String>,
        /// Only list mutants inside this function.
        #[arg(long, value_parser = parse_function_filter)]
        function: Option<String>,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Print only the number of matching semantic mutants.
        #[arg(long, conflicts_with = "json")]
        count_only: bool,
    },
    /// Print one discovered mutant as a unified diff without running any tests.
    ///
    /// Mutant IDs depend on the selection, so pass the same selection flags
    /// that were given to `list`. The project is never modified.
    Diff {
        /// Cargo project or workspace to inspect.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Mutant ID from `list` with the same selection flags, such as M0003.
        #[arg(long, value_name = "ID")]
        id: String,
        /// Only consider mutants in the specified Cargo workspace package (repeatable).
        #[arg(short = 'p', long = "package", value_name = "SPEC")]
        package: Vec<String>,
        /// Only consider mutants produced by this operator ID, such as AUTH-001.
        #[arg(long, value_parser = OperatorValueParser)]
        operator: Vec<String>,
        /// Exclude mutants for this operator (repeatable).
        #[arg(long, value_parser = OperatorValueParser)]
        exclude_operator: Vec<String>,
        /// Exclude a project-relative file or directory glob (repeatable).
        #[arg(long, value_name = "GLOB", value_parser = parse_exclude_glob)]
        exclude_path: Vec<globset::Glob>,
        /// Also discover files reached by literal include! items.
        #[arg(long)]
        follow_includes: bool,
        /// Limit discovery to contract entrypoints.
        #[arg(long)]
        entrypoints_only: bool,
        /// Skip test files and test-only modules or functions.
        #[arg(long)]
        production_only: bool,
        /// Select project-relative source paths matching this glob (repeatable).
        #[arg(long, value_name = "GLOB", value_parser = parse_include_glob)]
        include_path: Vec<globset::Glob>,
        /// Select a reproducible sample before sharding.
        #[arg(long, value_name = "COUNT", requires = "sample_seed")]
        sample: Option<NonZeroUsize>,
        /// Seed used for reproducible sampling.
        #[arg(long, value_name = "SEED", requires = "sample")]
        sample_seed: Option<u64>,
        /// Select shard INDEX/TOTAL (one-based), after discovery filters.
        #[arg(long, value_name = "INDEX/TOTAL")]
        shard: Option<Shard>,
        /// Only consider mutants in source files ending with this path (repeatable: any of them).
        #[arg(long, value_parser = parse_file_filter)]
        file: Vec<String>,
        /// Only consider mutants inside this function (repeatable: any of them).
        #[arg(long, value_parser = parse_function_filter)]
        function: Vec<String>,
        /// Restrict selection to these project-relative paths (repeatable).
        #[arg(long, value_name = "PATH", conflicts_with = "diff_base")]
        changed_file: Vec<PathBuf>,
        /// Restrict selection to files changed against this Git revision.
        #[arg(long, value_name = "REV", conflicts_with = "changed_file")]
        diff_base: Option<String>,
        /// With --diff-base, select only functions intersecting changed lines.
        #[arg(long, requires = "diff_base")]
        changed_functions: bool,
        /// Write the diff to a file instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Execute semantic mutants against a Cargo test suite.
    Test {
        /// Cargo project or workspace to mutate.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Only execute mutants in the specified Cargo workspace package (repeatable).
        #[arg(short = 'p', long = "package", value_name = "SPEC")]
        package: Vec<String>,
        /// Only execute mutants produced by this operator ID, such as AUTH-001.
        #[arg(long, value_parser = OperatorValueParser)]
        operator: Vec<String>,
        /// Exclude mutants for this operator (repeatable).
        #[arg(long, value_parser = OperatorValueParser)]
        exclude_operator: Vec<String>,
        /// Exclude a project-relative file or directory glob (repeatable).
        #[arg(long, value_name = "GLOB", value_parser = parse_exclude_glob)]
        exclude_path: Vec<globset::Glob>,
        /// Also discover files reached by literal include!("file") items inside the project root.
        #[arg(long)]
        follow_includes: bool,
        /// Only mutate methods exported by #[contractimpl] blocks, skipping helper-only code.
        #[arg(long)]
        entrypoints_only: bool,
        /// Skip test files and test-only modules or functions.
        #[arg(long)]
        production_only: bool,
        /// Only select source files matching a project-relative glob (repeatable); exclusions still win.
        #[arg(long, value_name = "GLOB", value_parser = parse_include_glob)]
        include_path: Vec<globset::Glob>,
        /// Select shard INDEX/TOTAL (one-based), after discovery filters.
        #[arg(long, value_name = "INDEX/TOTAL")]
        shard: Option<Shard>,
        /// Select at most COUNT mutants reproducibly, before sharding (exploratory; not full coverage).
        #[arg(long, value_name = "COUNT", requires = "sample_seed")]
        sample: Option<NonZeroUsize>,
        /// Unsigned integer seed that determines the --sample selection.
        #[arg(long, value_name = "SEED", requires = "sample")]
        sample_seed: Option<u64>,
        /// Only execute mutants in source files ending with this path (repeatable: any of them).
        #[arg(long, value_parser = parse_file_filter)]
        file: Vec<String>,
        /// Only execute mutants inside this function (repeatable: any of them).
        #[arg(long, value_parser = parse_function_filter)]
        function: Vec<String>,
        /// Restrict selection to these project-relative paths (repeatable).
        #[arg(long, value_name = "PATH", conflicts_with = "diff_base")]
        changed_file: Vec<PathBuf>,
        /// Restrict selection to files changed against this Git revision.
        #[arg(long, value_name = "REV", conflicts_with = "changed_file")]
        diff_base: Option<String>,
        /// With --diff-base, select only functions intersecting changed lines.
        #[arg(long, requires = "diff_base")]
        changed_functions: bool,
        /// Run the configured test command from this directory relative to PATH.
        #[arg(long)]
        test_dir: Option<PathBuf>,
        /// Store Soro Mutants baseline and mutant Cargo caches under this directory.
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// Place mutation worktrees under DIR/.soro-mutants-worktree instead of the project root.
        #[arg(long, value_name = "DIR")]
        scratch_dir: Option<PathBuf>,
        /// Opt in to writing bounded, redacted stdout/stderr logs for failed
        /// or timed-out baseline, compile, and test phases under DIR, one
        /// file per mutant and phase. Off by default; no directory is
        /// created unless this is supplied. Relative paths resolve against
        /// the current directory.
        #[arg(long, value_name = "DIR")]
        failure_log_dir: Option<PathBuf>,
        /// Command used for the clean baseline and each viable mutant.
        #[arg(long, default_value = "cargo test -q")]
        test_command: String,
        /// Explicit compile gate run on the clean baseline and before each
        /// mutant's test command. Overrides the compile command inferred
        /// from --test-command; use it for shell or wrapper test commands
        /// whose compile step cannot be inferred.
        #[arg(long, value_name = "COMMAND")]
        compile_command: Option<String>,
        /// Run tests using cargo test (default) or an installed cargo-nextest.
        #[arg(long, value_enum, default_value_t = Runner::CargoTest)]
        runner: Runner,
        /// Legacy timeout in seconds used for both phases unless overridden.
        #[arg(long, default_value = "120s", value_parser = parse_duration, allow_hyphen_values = true)]
        timeout: u64,
        /// Timeout in seconds for each mutant's separate compile gate.
        #[arg(long, value_parser = parse_duration, allow_hyphen_values = true)]
        compile_timeout: Option<u64>,
        /// Timeout in seconds for baseline and mutant test commands.
        #[arg(long, value_parser = parse_duration, allow_hyphen_values = true)]
        test_timeout: Option<u64>,
        /// Overall wall-clock budget for mutant execution; when it elapses, no new mutants are scheduled and unfinished mutants are reported separately.
        #[arg(long, value_name = "DURATION", value_parser = parse_duration, allow_hyphen_values = true)]
        run_budget: Option<u64>,
        /// Number of mutants to execute concurrently (1 keeps serial execution).
        /// Each worker uses its own scratch worktree and Cargo target directory.
        #[arg(short = 'j', long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..))]
        jobs: u16,
        /// Stop scheduling mutants after the first surviving mutant and report a partial run.
        #[arg(long)]
        fail_fast: bool,
        /// Repeat each failed mutant test command up to N extra times before
        /// recording the outcome; flaky and inconsistent retries are reported
        /// as retry metadata on the result.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..))]
        test_retries: Option<u16>,
        /// Record wall-clock timing for discovery, baseline, and executed mutants.
        #[arg(long)]
        timing: bool,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Emit a structured baseline failure object when used with --json.
        #[arg(long, requires = "json")]
        json_baseline_failure: bool,
        /// Emit a Markdown report suitable for issues and pull requests.
        #[arg(long, conflicts_with_all = ["json", "html"])]
        markdown: bool,
        /// Emit a standalone, self-contained HTML report.
        #[arg(long, conflicts_with = "json")]
        html: bool,
        /// Emit SARIF 2.1.0 code-scanning results for surviving mutants.
        #[arg(long, conflicts_with_all = ["json", "markdown", "html", "csv", "junit"])]
        sarif: bool,
        /// Emit an RFC 4180 CSV result table for offline analysis.
        #[arg(long, conflicts_with_all = ["json", "markdown", "html", "sarif", "junit"])]
        csv: bool,
        /// Emit a JUnit XML report for mutation testing CI dashboards.
        #[arg(long, conflicts_with_all = ["json", "markdown", "html", "sarif", "csv"])]
        junit: bool,
        /// Emit GitHub Actions warning annotations for surviving mutants on stderr.
        #[arg(long)]
        github_annotations: bool,
        /// Append a Markdown report to GITHUB_STEP_SUMMARY when set.
        #[arg(long)]
        github_summary: bool,
        /// Limit survivor rows in Markdown reports and GitHub summaries.
        #[arg(long, value_name = "COUNT")]
        markdown_survivor_limit: Option<usize>,
        /// Use an immutable GitHub blob URL as the base for Markdown source links.
        #[arg(long, value_name = "URL", value_parser = parse_source_link_base)]
        source_link_base: Option<String>,
        /// Severity of GitHub annotations (default: warning).
        #[arg(long, value_enum, requires = "github_annotations")]
        annotation_level: Option<AnnotationLevel>,
        /// Maximum GitHub annotations to emit; omitted survivors remain in reports.
        #[arg(long, value_name = "COUNT", requires = "github_annotations")]
        annotation_limit: Option<usize>,
        /// Fail with exit code 4 when the semantic score is below PERCENT (0–100).
        #[arg(long, value_name = "PERCENT", value_parser = parse_min_score)]
        min_score: Option<f64>,
        /// Write the selected text, JSON, or Markdown report to a file.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Suppress per-mutant progress and baseline lines in text output; the final summary is still printed.
        #[arg(long)]
        no_progress: bool,
        /// Resume an interrupted mutation run from the local progress file.
        #[arg(long)]
        resume: bool,
        /// Path to local progress file for resuming interrupted runs [default: <target-dir>/progress.json].
        #[arg(long, value_name = "PATH")]
        progress_file: Option<PathBuf>,
        /// Reuse persistent mutation outcomes when the complete cache identity matches (off by default).
        #[arg(long)]
        cache: bool,
        /// Do not read or write the persistent mutation-result cache.
        #[arg(long, conflicts_with = "cache")]
        no_cache: bool,
        /// Clear persistent mutation results under --target-dir before starting this run.
        #[arg(long)]
        clear_cache: bool,
        /// Discard stored outcomes older than DURATION when loading the cache (requires --cache).
        #[arg(long, value_name = "DURATION", value_parser = parse_duration, requires = "cache")]
        cache_max_age: Option<u64>,
        /// Keep at most N stored outcomes, evicting the oldest first (requires --cache).
        #[arg(long, value_name = "N", requires = "cache")]
        cache_max_entries: Option<u64>,
        /// Report what retention pruning would remove, then exit without running mutants.
        #[arg(long, requires = "cache")]
        cache_prune_dry_run: bool,
    },
    /// Remove Soro Mutants scratch and build-cache directories.
    Clean {
        /// Cargo project or workspace whose generated state should be removed.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Clean the same custom cache directory previously passed to --target-dir.
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// List managed paths without removing any files.
        #[arg(long)]
        dry_run: bool,
    },
    /// Validate a versioned JSON mutation-corpus manifest.
    ValidateCorpus {
        /// Path to the JSON corpus manifest.
        path: PathBuf,
    },
    /// Run the opt-in benchmark matrix (never part of unit CI; external targets need --allow-external).
    BenchmarkMatrix {
        /// Machine-readable benchmark target manifest.
        #[arg(default_value = "docs/benchmark-matrix.json")]
        manifest: PathBuf,
        /// Fetch and execute pinned external repositories. Required for kind=external targets.
        #[arg(long)]
        allow_external: bool,
        /// Execute only local fixture targets and skip every external repository.
        #[arg(long)]
        local_only: bool,
        /// Directory used to store pinned external checkouts.
        #[arg(long, default_value = ".soro-mutants-benchmarks")]
        checkout_dir: PathBuf,
        /// Timeout in seconds for each target's baseline and mutant commands.
        #[arg(long, default_value = "120s", value_parser = parse_duration, allow_hyphen_values = true)]
        timeout: u64,
        /// Only run the target with this manifest id.
        #[arg(long, value_name = "ID")]
        target: Option<String>,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Write the Markdown or JSON summary to a file instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Verify this environment against the v1.0 supported-platform policy (docs/supported-platforms.md).
    CheckPlatform {
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Print all built-in operator IDs and their descriptions.
    Operators {
        /// Emit a versioned machine-readable document.
        #[arg(long)]
        json: bool,
    },
    /// Print the package names discovered under PATH, one per line (used by shell completion).
    #[command(hide = true)]
    CompletePackages {
        /// Cargo project or workspace to inspect.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Generate shell completion scripts on stdout.
    Completions {
        /// Target shell (bash, zsh, fish, or powershell).
        #[arg(value_enum)]
        shell: CompletionShell,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell")]
    PowerShell,
}

impl From<CompletionShell> for Shell {
    fn from(shell: CompletionShell) -> Self {
        match shell {
            CompletionShell::Bash => Shell::Bash,
            CompletionShell::Zsh => Shell::Zsh,
            CompletionShell::Fish => Shell::Fish,
            CompletionShell::PowerShell => Shell::PowerShell,
        }
    }
}

fn completion_script(shell: CompletionShell) -> Vec<u8> {
    let mut cmd = Cli::command();
    let mut output = Vec::new();
    generate(
        Shell::from(shell),
        &mut cmd,
        "cargo-soro-mutants",
        &mut output,
    );

    if matches!(shell, CompletionShell::Bash) {
        let script = String::from_utf8_lossy(&output);
        let mut script = script
            .replace(
                r#"COMPREPLY=($(compgen -f "${cur}"))"#,
                r#"COMPREPLY=()
                    while IFS= read -r completion; do
                        COMPREPLY+=("$completion")
                    done < <(compgen -f -- "${cur}")"#,
            )
            .into_bytes();
        script.extend_from_slice(BASH_PACKAGE_COMPLETION.as_bytes());
        return script;
    }

    if matches!(shell, CompletionShell::Fish) {
        output.extend_from_slice(FISH_PACKAGE_COMPLETION.as_bytes());
    }

    output
}

/// Bash wrapper completing `-p`/`--package` with packages discovered by
/// `complete-packages`, which reads `cargo metadata --no-deps` (no build
/// scripts run) or falls back to parsing manifests. Other words use the
/// generated completion unchanged.
const BASH_PACKAGE_COMPLETION: &str = r#"
# Dynamic workspace package-name completion for -p/--package.
_cargo_soro_mutants_dynamic() {
    local cur prev root word i completion names
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    case "$prev" in
        -p|--package)
            root="."
            for ((i = 2; i < COMP_CWORD; i++)); do
                word="${COMP_WORDS[i]}"
                case "$word" in
                    -*) continue ;;
                esac
                if [[ -d "$word" ]]; then
                    root="$word"
                    break
                fi
            done
            names=$(cargo-soro-mutants complete-packages "$root" 2>/dev/null)
            COMPREPLY=()
            while IFS= read -r completion; do
                COMPREPLY+=("$completion")
            done < <(compgen -W "$names" -- "$cur")
            return 0
            ;;
    esac
    _cargo-soro-mutants "$@"
}
if [[ "${BASH_VERSINFO[0]}" -eq 4 && "${BASH_VERSINFO[1]}" -ge 4 || "${BASH_VERSINFO[0]}" -gt 4 ]]; then
    complete -F _cargo_soro_mutants_dynamic -o nosort -o bashdefault -o default cargo-soro-mutants
else
    complete -F _cargo_soro_mutants_dynamic -o bashdefault -o default cargo-soro-mutants
fi
"#;

/// Fish completion of discovered packages for `-p`/`--package` of the current directory.
const FISH_PACKAGE_COMPLETION: &str = r#"
# Dynamic workspace package-name completion for -p/--package.
complete -c cargo-soro-mutants -n "__fish_seen_subcommand_from list test" -s p -l package -x -a "(cargo-soro-mutants complete-packages . 2>/dev/null)"
"#;

/// Package names safe to hand to a shell word list: no whitespace, quotes or
/// leading dash.
fn completion_safe_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Sorted, de-duplicated discovered package names for shell completion.
///
/// Never executes build scripts and never writes to the project. A path that
/// does not exist or has no Cargo manifest yields no names.
fn completion_package_names(root: &Path) -> Vec<String> {
    let Ok(root) = root.canonicalize() else {
        return Vec::new();
    };
    let mut names: Vec<String> = cargo_soro_mutants::workspace::discover_packages(&root)
        .into_iter()
        .map(|package| package.name)
        .filter(|name| completion_safe_package_name(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

fn select_shard(mutants: Vec<Mutant>, shard: Option<Shard>) -> Vec<Mutant> {
    let Some(shard) = shard else { return mutants };
    mutants
        .into_iter()
        .enumerate()
        .filter(|(index, _)| index % shard.total == shard.index - 1)
        .map(|(_, mutant)| mutant)
        .collect()
}

/// Applies `--sample` to the filtered selection, before sharding, so that the
/// shards of one sampled run partition a single sample. Mutant IDs and report
/// order are preserved.
fn select_sample(
    mutants: Vec<Mutant>,
    spec: Option<SampleSpec>,
) -> (Vec<Mutant>, Option<SamplingMetadata>) {
    let Some(spec) = spec else {
        return (mutants, None);
    };
    let (selected, metadata) = sampling::select(mutants, spec, |mutant, rank| {
        rank.field(mutant.operator.as_bytes());
        rank.field(normalized_report_path(&mutant.file).as_bytes());
        rank.field(&(mutant.start_byte as u64).to_le_bytes());
        rank.field(&(mutant.end_byte as u64).to_le_bytes());
        rank.field(mutant.replacement.as_bytes());
    });
    diagnostics::note(&metadata.summary());
    (selected, Some(metadata))
}

fn exclusion_set(patterns: Vec<globset::Glob>) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(pattern);
    }
    builder.build().context("cannot build exclude-path matcher")
}

/// Builds the `--include-path` matcher; `None` means no include filter is active.
fn inclusion_set(patterns: &[globset::Glob]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(pattern.clone());
    }
    builder
        .build()
        .map(Some)
        .context("cannot build include-path matcher")
}

/// Keeps only mutants whose project-relative path matches an include glob.
/// Separators are normalized to `/`, and exclusions have already been applied
/// during discovery, so an excluded path stays excluded.
fn retain_included(mutants: Vec<Mutant>, include: Option<&GlobSet>) -> Vec<Mutant> {
    let Some(include) = include else {
        return mutants;
    };
    mutants
        .into_iter()
        .filter(|mutant| include.is_match(normalized_report_path(&mutant.file)))
        .collect()
}

fn normalized_report_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn serialize_portable_path<S>(path: &Path, serializer: S) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&normalized_report_path(path))
}

#[derive(Clone, Debug, Serialize)]
struct Mutant {
    id: String,
    operator: String,
    #[serde(serialize_with = "serialize_portable_path")]
    file: PathBuf,
    function: Option<String>,
    span: SourceSpan,
    original: String,
    replacement: String,
    description: String,
    #[serde(skip)]
    start_byte: usize,
    #[serde(skip)]
    end_byte: usize,
}

/// Which execution phase exceeded its timeout. The outcome stays `TIMEOUT`;
/// the phase makes compile and test timeouts distinguishable in reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum TimeoutPhase {
    Compile,
    Test,
}

/// Outcome of an opt-in `--test-retries` policy for one mutant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct RetryMetadata {
    /// Total test-phase invocations (initial attempt plus retries).
    attempts: u32,
    /// A later attempt passed after an earlier attempt failed.
    flaky: bool,
    /// Failed attempts disagreed on their failure classification.
    inconsistent: bool,
}

#[derive(Clone, Debug, Serialize)]
struct MutantResult {
    mutant: Mutant,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing: Option<MutantTiming>,
    /// Set when `outcome` is `TIMEOUT`: the phase that exceeded its budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_phase: Option<TimeoutPhase>,
    /// Structured, non-secret taxonomy for non-kill outcomes (for example
    /// `compile_failure` or `signal`). Never carries raw command output.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_reason: Option<String>,
    /// Present only when `--test-retries` actually retried this mutant.
    #[serde(skip_serializing_if = "Option::is_none")]
    retry: Option<RetryMetadata>,
}

impl ReportRecord for MutantResult {
    fn operator(&self) -> &str {
        &self.mutant.operator
    }

    fn file(&self) -> String {
        normalized_report_path(&self.mutant.file)
    }

    fn function(&self) -> Option<&str> {
        self.mutant.function.as_deref()
    }

    fn outcome(&self) -> Outcome {
        self.outcome
    }
}

#[derive(Clone, Debug, Serialize)]
struct DiscoveryCounts {
    candidates: usize,
    filtered_out: usize,
    directive_suppressed: usize,
    equivalent_suppressed: usize,
    selected: usize,
}

fn discovery_counts(
    candidates: usize,
    suppressed: &[SuppressedMutant],
    selected: usize,
) -> DiscoveryCounts {
    let directive_suppressed = suppressed
        .iter()
        .filter(|entry| entry.reason == SUPPRESSED_BY_DIRECTIVE)
        .count();
    let equivalent_suppressed = suppressed.len() - directive_suppressed;
    DiscoveryCounts {
        candidates,
        filtered_out: candidates.saturating_sub(suppressed.len() + selected),
        directive_suppressed,
        equivalent_suppressed,
        selected,
    }
}

#[derive(Serialize)]
struct ListReport<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery_counts: Option<DiscoveryCounts>,
    schema_version: u32,
    mutants: &'a [Mutant],
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<SelectionMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suppression: Option<SuppressionSummary<'a>>,
    /// Present only with `--explain-skipped` (#371).
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<SkippedReport<'a>>,
}

type TestReport<'a> = report::JsonTestReport<'a, MutantResult, RunMetadata, SuppressedMutant>;
type SuppressionSummary<'a> = report::JsonSuppression<'a, SuppressedMutant>;

#[derive(Clone, Debug, Serialize)]
struct SelectionMetadata {
    packages: Vec<String>,
    diff_base: Option<String>,
    changed_functions: bool,
    excluded_paths: Vec<String>,
    operator_filter: Option<String>,
    #[serde(skip_serializing_if = "fewer_than_two")]
    operator_filters: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excluded_operators: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    production_only: bool,
    file_filter: Option<String>,
    function_filter: Option<String>,
    #[serde(skip_serializing_if = "fewer_than_two")]
    file_filters: Vec<String>,
    #[serde(skip_serializing_if = "fewer_than_two")]
    function_filters: Vec<String>,
    shard_index: Option<usize>,
    shard_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampling: Option<SamplingMetadata>,
}

/// Single-selector reports keep their original shape: the `*_filters` arrays
/// are only emitted when a selector was repeated.
fn is_false(value: &bool) -> bool {
    !value
}

fn fewer_than_two(values: &[String]) -> bool {
    values.len() < 2
}

/// The legacy single-valued `*_filter` field: the selector when exactly one
/// was given, otherwise `null` (see the `*_filters` array for repeats).
fn single_selector(values: &[String]) -> Option<String> {
    match values {
        [only] => Some(only.clone()),
        _ => None,
    }
}

impl SelectionMetadata {
    #[allow(clippy::too_many_arguments)]
    fn capture(
        operator_filter: Option<&str>,
        file_filters: &[String],
        function_filters: &[String],
        shard: Option<Shard>,
        sampling: Option<SamplingMetadata>,
        packages: &[String],
        diff_base: Option<&str>,
        changed_functions: bool,
        excluded_paths: &[String],
    ) -> Option<Self> {
        if packages.is_empty()
            && diff_base.is_none()
            && !changed_functions
            && excluded_paths.is_empty()
            && operator_filter.is_none()
            && file_filters.is_empty()
            && function_filters.is_empty()
            && shard.is_none()
            && sampling.is_none()
        {
            return None;
        }
        Some(Self {
            packages: packages.to_vec(),
            diff_base: diff_base.map(str::to_owned),
            changed_functions,
            excluded_paths: excluded_paths.to_vec(),
            operator_filter: operator_filter.map(str::to_owned),
            operator_filters: Vec::new(),
            excluded_operators: Vec::new(),
            production_only: false,
            file_filter: single_selector(file_filters),
            function_filter: single_selector(function_filters),
            file_filters: file_filters.to_vec(),
            function_filters: function_filters.to_vec(),
            shard_index: shard.map(|value| value.index),
            shard_total: shard.map(|value| value.total),
            sampling,
        })
    }
}

#[derive(Debug, Serialize)]
struct RunMetadata {
    tool_version: &'static str,
    build_revision: Option<&'static str>,
    target_triple: &'static str,
    packages: Vec<String>,
    diff_base: Option<String>,
    changed_functions: bool,
    excluded_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery_counts: Option<DiscoveryCounts>,
    #[serde(skip_serializing_if = "fewer_than_two")]
    operator_filters: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excluded_operators: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    production_only: bool,
    rustc_version: Option<String>,
    cargo_version: Option<String>,
    test_command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    compile_command: Option<String>,
    compile_timeout_seconds: u64,
    test_timeout_seconds: u64,
    operator_filter: Option<String>,
    file_filter: Option<String>,
    function_filter: Option<String>,
    #[serde(skip_serializing_if = "fewer_than_two")]
    file_filters: Vec<String>,
    #[serde(skip_serializing_if = "fewer_than_two")]
    function_filters: Vec<String>,
    shard_index: Option<usize>,
    shard_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampling: Option<SamplingMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scratch_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing: Option<RunTiming>,
}

impl RunMetadata {
    fn capture(
        test_command: &str,
        compile_command: Option<&str>,
        timeouts: Timeouts,
        operator_filter: Option<&str>,
        file_filters: &[String],
        function_filters: &[String],
        shard: Option<Shard>,
    ) -> Self {
        Self {
            tool_version: env!("CARGO_PKG_VERSION"),
            build_revision: option_env!("SORO_MUTANTS_BUILD_REVISION"),
            target_triple: env!("SORO_MUTANTS_TARGET"),
            packages: Vec::new(),
            diff_base: None,
            changed_functions: false,
            excluded_paths: Vec::new(),
            discovery_counts: None,
            rustc_version: tool_version("rustc"),
            cargo_version: tool_version("cargo"),
            test_command: redact_environment_secrets(test_command),
            compile_command: compile_command.map(redact_environment_secrets),
            compile_timeout_seconds: timeouts.compile,
            test_timeout_seconds: timeouts.test,
            operator_filter: operator_filter.map(str::to_owned),
            operator_filters: Vec::new(),
            excluded_operators: Vec::new(),
            production_only: false,
            file_filter: single_selector(file_filters),
            function_filter: single_selector(function_filters),
            file_filters: file_filters.to_vec(),
            function_filters: function_filters.to_vec(),
            shard_index: shard.map(|value| value.index),
            shard_total: shard.map(|value| value.total),
            sampling: None,
            scratch_dir: None,
            timing: None,
        }
    }
}

fn tool_version(binary: &str) -> Option<String> {
    let output = Command::new(binary).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8(output.stdout).ok()?;
    let version = version.trim();
    (!version.is_empty()).then(|| version.to_owned())
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct CacheIdentity {
    workspace_root: PathBuf,
    source_hash: String,
    test_command: String,
    /// Explicit `--compile-command`, if any. It decides UNVIABLE versus
    /// KILLED, so a resumed run must not mix outcomes across gates.
    /// `default` keeps progress/cache files written before #320 readable;
    /// they only match a current run that also has no explicit gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compile_command: Option<String>,
    rustc_version: Option<String>,
    cargo_version: Option<String>,
    packages: Vec<String>,
    operator: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct RunProgress {
    version: u32,
    run_identity: CacheIdentity,
    completed: Vec<CompletedMutant>,
}

impl RunProgress {
    fn new(run_identity: CacheIdentity) -> Self {
        Self {
            version: 1,
            run_identity,
            completed: Vec::new(),
        }
    }

    fn find_completed(&self, mutant: &Mutant) -> Option<&CompletedMutant> {
        self.completed.iter().find(|entry| entry.matches(mutant))
    }

    fn record_completed(&mut self, mutant: &Mutant, outcome: Outcome) {
        if let Some(entry) = self
            .completed
            .iter_mut()
            .find(|entry| entry.matches(mutant))
        {
            entry.outcome = outcome;
        } else {
            self.completed.push(CompletedMutant::new(mutant, outcome));
        }
    }
}

fn load_and_validate_progress(path: &Path, expected: &CacheIdentity) -> Result<RunProgress> {
    if !path.exists() {
        bail!(
            "cannot resume: progress file not found at {}",
            path.display()
        );
    }

    let content = fs::read_to_string(path)
        .with_context(|| format!("cannot read progress file at {}", path.display()))?;

    let progress: RunProgress = serde_json::from_str(&content).with_context(|| {
        format!(
            "cannot resume: malformed progress file at {}",
            path.display()
        )
    })?;

    if progress.version != 1 {
        bail!(
            "cannot resume: unsupported progress file version {}",
            progress.version
        );
    }

    let prev = &progress.run_identity;
    if prev.workspace_root != expected.workspace_root {
        bail!(
            "cannot resume: workspace changed from '{}' to '{}'",
            prev.workspace_root.display(),
            expected.workspace_root.display()
        );
    }
    if prev.source_hash != expected.source_hash {
        bail!("cannot resume: source files have changed since the previous run");
    }
    if prev.test_command != expected.test_command {
        bail!(
            "cannot resume: test command changed from '{}' to '{}'",
            prev.test_command,
            expected.test_command
        );
    }
    if prev.compile_command != expected.compile_command {
        bail!(
            "cannot resume: compile command changed from '{}' to '{}'",
            prev.compile_command
                .as_deref()
                .map(redact_environment_secrets)
                .unwrap_or_else(|| "<inferred>".to_owned()),
            expected
                .compile_command
                .as_deref()
                .map(redact_environment_secrets)
                .unwrap_or_else(|| "<inferred>".to_owned())
        );
    }
    if prev.rustc_version != expected.rustc_version || prev.cargo_version != expected.cargo_version
    {
        bail!("cannot resume: toolchain changed since the previous run");
    }
    if prev.packages != expected.packages {
        bail!("cannot resume: package selection changed since the previous run");
    }
    if prev.operator != expected.operator {
        bail!("cannot resume: operator configuration changed since the previous run");
    }

    Ok(progress)
}

fn save_progress_atomic(path: &Path, progress: &RunProgress) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    let json = serde_json::to_string_pretty(progress)?;
    fs::write(&tmp_path, json)?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// `<progress-file>.lock`, the sibling lock file guarding `progress_path`.
fn lock_path_for(progress_path: &Path) -> PathBuf {
    let mut name = progress_path
        .file_name()
        .map_or_else(|| OsString::from("progress.json"), OsString::from);
    name.push(".lock");
    progress_path.with_file_name(name)
}

/// Exclusive ownership of a progress file for the lifetime of one run.
///
/// Two runs sharing a progress path must never silently overwrite each other's
/// checkpoint. On Unix the lock is an advisory `flock` held on an open
/// descriptor, so the kernel releases it even when the process crashes and a
/// stale lock can never block a later run. On Windows the lock file's existence
/// is the lock; it is removed when the run finishes.
#[cfg(unix)]
struct ProgressLock {
    _file: fs::File,
}

#[cfg(unix)]
impl ProgressLock {
    fn acquire(progress_path: &Path) -> Result<Self> {
        use rustix::fs::{flock, FlockOperation};

        let lock_path = lock_path_for(progress_path);
        if let Some(parent) = progress_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("cannot open progress lock at {}", lock_path.display()))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Self { _file: file }),
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => bail!(
                "another run is already using progress file at {}",
                progress_path.display()
            ),
            Err(error) => Err(error)
                .with_context(|| format!("cannot lock progress file at {}", lock_path.display())),
        }
    }
}

#[cfg(windows)]
struct ProgressLock {
    path: PathBuf,
}

#[cfg(windows)]
impl ProgressLock {
    fn acquire(progress_path: &Path) -> Result<Self> {
        let lock_path = lock_path_for(progress_path);
        if let Some(parent) = progress_path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => {
                drop(file);
                Ok(Self { path: lock_path })
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => bail!(
                "another run is already using progress file at {} (lock file: {}; delete it when no run is active)",
                progress_path.display(),
                lock_path.display()
            ),
            Err(error) => Err(error).with_context(|| {
                format!("cannot create progress lock at {}", lock_path.display())
            }),
        }
    }
}

#[cfg(windows)]
impl Drop for ProgressLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Default)]
struct DeterministicHasher(u64);

impl DeterministicHasher {
    fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= byte as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    fn write_str(&mut self, s: &str) {
        self.write(s.as_bytes());
        self.write(&[0xff]);
    }

    fn hex(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Build scripts can read inputs outside the source tree. Until those inputs
/// are tracked, persistent result reuse is unsafe.
/// Conservatively reject persistent reuse if Cargo cannot prove that no
/// workspace package has a path dependency. Metadata is read offline.
fn workspace_may_have_path_dependencies(root: &Path) -> bool {
    let output = match Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(root)
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return true,
    };
    let Ok(metadata) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return true;
    };
    let Some(packages) = metadata.get("packages").and_then(|v| v.as_array()) else {
        return true;
    };
    packages.iter().any(
        |package| match package.get("dependencies").and_then(|v| v.as_array()) {
            Some(dependencies) => dependencies.iter().any(|dependency| {
                !dependency
                    .get("path")
                    .unwrap_or(&serde_json::Value::Null)
                    .is_null()
            }),
            None => true,
        },
    )
}

fn workspace_has_build_scripts(root: &Path) -> bool {
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !ignored_entry(e, root))
    {
        let Ok(entry) = entry else { return true };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == "build.rs") {
            return true;
        }
        if path.file_name().is_some_and(|n| n == "Cargo.toml") {
            let Ok(content) = fs::read_to_string(path) else {
                return true;
            };
            if content.lines().any(|line| {
                line.split_once('=')
                    .is_some_and(|(key, _)| key.trim() == "build")
            }) {
                return true;
            }
        }
    }
    false
}

fn compute_source_hash(root: &Path, package_dirs: Option<&[PathBuf]>) -> Result<String> {
    let mut hasher = DeterministicHasher::new();
    let mut files = Vec::new();

    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !ignored_entry(e, root))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.file_type().is_file() {
            let path = entry.path();
            let is_rs = path.extension().and_then(|ext| ext.to_str()) == Some("rs");
            let is_manifest = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "Cargo.toml" || n == "Cargo.lock");
            if is_rs || is_manifest {
                if let Some(dirs) = package_dirs {
                    if !dirs.iter().any(|d| path.starts_with(d)) {
                        continue;
                    }
                }
                if let Ok(rel) = path.strip_prefix(root) {
                    files.push((rel.to_path_buf(), path.to_path_buf()));
                }
            }
        }
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel, abs) in files {
        hasher.write_str(&rel.to_string_lossy());
        if let Ok(meta) = fs::metadata(&abs) {
            hasher.write(&meta.len().to_le_bytes());
        }
        if let Ok(bytes) = fs::read(&abs) {
            hasher.write(&bytes);
        }
    }

    Ok(hasher.hex())
}

fn hash_optional_file(root: &Path, names: &[&str]) -> String {
    let mut hasher = DeterministicHasher::new();
    let mut found = false;
    for name in names {
        let path = root.join(name);
        if path.is_file() {
            hasher.write_str(name);
            if let Ok(bytes) = fs::read(&path) {
                hasher.write(&bytes);
            }
            found = true;
            break;
        }
    }
    if found {
        hasher.hex()
    } else {
        "absent".to_owned()
    }
}

fn lockfile_hash(root: &Path) -> String {
    hash_optional_file(root, &["Cargo.lock"])
}

fn toolchain_file_hash(root: &Path) -> String {
    hash_optional_file(root, &["rust-toolchain.toml", "rust-toolchain"])
}

/// Hash Cargo configuration files discovered in the project ancestors and CARGO_HOME.
fn cargo_config_hash(root: &Path) -> String {
    let mut hasher = DeterministicHasher::new();
    let mut dirs: Vec<PathBuf> = root.ancestors().map(|p| p.join(".cargo")).collect();
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        dirs.push(PathBuf::from(home));
    } else if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".cargo"));
    }
    dirs.sort();
    dirs.dedup();
    for dir in dirs {
        for name in ["config", "config.toml"] {
            let path = dir.join(name);
            hasher.write_str(&path.to_string_lossy());
            match fs::read(&path) {
                Ok(bytes) => {
                    hasher.write_str("present");
                    hasher.write(&bytes);
                }
                Err(error) => {
                    hasher.write_str("unreadable-or-absent");
                    hasher.write_str(&format!("{:?}", error.kind()));
                }
            }
        }
    }
    hasher.hex()
}

/// Opens the persistent cache, explaining on stderr why stored results are unusable.
fn open_result_cache(path: &Path, identity: ResultCacheIdentity) -> Result<ResultCache> {
    let (cache, rejected) = ResultCache::open(path, identity)?;
    if let Some(reason) = rejected {
        diagnostics::warning(&format!("result cache miss: {reason}"));
    }
    Ok(cache)
}

/// Opt-in retention bounds for the persistent result cache.
#[derive(Clone, Copy, Debug, Default)]
struct CacheRetention {
    max_age_seconds: Option<u64>,
    max_entries: Option<u64>,
}

impl CacheRetention {
    fn is_active(self) -> bool {
        self.max_age_seconds.is_some() || self.max_entries.is_some()
    }
}

/// What retention would remove from a cache, computed without modifying it.
struct CachePrunePlan {
    /// The cache file is older than `max_age_seconds`, so every entry goes.
    expired: bool,
    /// Entries beyond `max_entries`, counted from the oldest first.
    evict: usize,
    total: usize,
}

/// Whole-file age in seconds, or `None` when the timestamp is unavailable.
fn cache_file_age_seconds(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = std::time::SystemTime::now().duration_since(modified).ok()?;
    Some(elapsed.as_secs())
}

/// Deterministic eviction: expiry drops every entry; size keeps the newest
/// `max_entries` and evicts the remainder from the oldest first. The stored
/// identity is never part of the plan, so pruning cannot invalidate it.
fn plan_cache_prune(
    cache: &ResultCache,
    cache_path: &Path,
    retention: CacheRetention,
) -> CachePrunePlan {
    let total = cache.entries.len();
    let expired = retention
        .max_age_seconds
        .is_some_and(|max_age| cache_file_age_seconds(cache_path).is_some_and(|age| age > max_age));
    let evict = if expired {
        0
    } else {
        retention.max_entries.map_or(0, |max| {
            total.saturating_sub(usize::try_from(max).unwrap_or(usize::MAX))
        })
    };
    CachePrunePlan {
        expired,
        evict,
        total,
    }
}

/// Apply a prune plan in memory; the end-of-run save persists it. Only
/// `entries` change: identity files and Cargo caches are never touched.
fn apply_cache_prune(cache: &mut ResultCache, plan: &CachePrunePlan) {
    if plan.expired {
        cache.entries.clear();
    } else if plan.evict > 0 {
        cache.entries.drain(..plan.evict);
    } else {
        return;
    }
}

/// Dry-run output for retention pruning, modeled on `clean --dry-run`.
fn report_cache_prune(
    report: &mut dyn Write,
    cache: &ResultCache,
    cache_path: &Path,
    retention: CacheRetention,
) -> Result<()> {
    if !cache_path.exists() {
        writeln!(report, "No result cache found at {}.", cache_path.display())?;
        return Ok(());
    }
    if cache.entries.is_empty() {
        writeln!(
            report,
            "No stored outcomes found at {}.",
            cache_path.display()
        )?;
        return Ok(());
    }
    let plan = plan_cache_prune(cache, cache_path, retention);
    if plan.expired {
        writeln!(
            report,
            "Would discard {} stored outcome(s) from {} (older than {}s)",
            plan.total,
            cache_path.display(),
            retention.max_age_seconds.unwrap_or_default()
        )?;
    } else if plan.evict > 0 {
        writeln!(
            report,
            "Would prune {} stored outcome(s) from {}, keeping the newest {}",
            plan.evict,
            cache_path.display(),
            plan.total - plan.evict
        )?;
    } else {
        writeln!(
            report,
            "Result cache is within the retention limits; nothing to prune"
        )?;
    }
    Ok(())
}

/// Infrastructure outcomes carry phase/reason details that the current
/// cache format does not persist. Re-execute them instead of losing evidence.
fn is_cacheable(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Killed | Outcome::Survived)
}

/// Environment variables that can change how a test command behaves even when
/// the command string itself is identical. Values are hashed, never logged.
fn execution_env_hash() -> String {
    const KEYS: &[&str] = &[
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "RUSTC_WRAPPER",
        "RUST_TEST_THREADS",
        "RUSTUP_TOOLCHAIN",
    ];
    let mut hasher = DeterministicHasher::new();
    for key in KEYS {
        if let Some(value) = env::var_os(key) {
            hasher.write_str(key);
            hasher.write_str(&value.to_string_lossy());
        }
    }
    hasher.hex()
}

fn validate_and_isolate_cache(
    cache_base: &Path,
    baseline: &Path,
    mutants: &Path,
    parallel_mutants: &Path,
    identity: &CacheIdentity,
) -> Result<()> {
    // #184: every path this function may delete must be a managed child of the
    // resolved cache root, never a symlink pointing outside it.
    pathguard::require_owned_cache_path(&cache_base.join("cache-identity.json"), cache_base)?;
    pathguard::require_owned_cache_path(baseline, cache_base)?;
    pathguard::require_owned_cache_path(mutants, cache_base)?;
    pathguard::require_owned_cache_path(parallel_mutants, cache_base)?;
    fs::create_dir_all(cache_base)?;
    let identity_path = cache_base.join("cache-identity.json");

    let is_stale = if identity_path.exists() {
        if let Ok(content) = fs::read_to_string(&identity_path) {
            if let Ok(existing) = serde_json::from_str::<CacheIdentity>(&content) {
                &existing != identity
            } else {
                true
            }
        } else {
            true
        }
    } else {
        false
    };

    if is_stale {
        // Errors are surfaced instead of silently discarded: a failed removal
        // must never leave a stale cache that is mistaken for a valid one.
        if baseline.exists() {
            fs::remove_dir_all(baseline)
                .with_context(|| format!("failed to remove stale cache {}", baseline.display()))?;
        }
        if mutants.exists() {
            fs::remove_dir_all(mutants)
                .with_context(|| format!("failed to remove stale cache {}", mutants.display()))?;
        }
        if parallel_mutants.exists() {
            fs::remove_dir_all(parallel_mutants).with_context(|| {
                format!(
                    "failed to remove stale cache {}",
                    parallel_mutants.display()
                )
            })?;
        }
    }

    let json = serde_json::to_string_pretty(identity)?;
    fs::write(&identity_path, json)?;

    fs::create_dir_all(baseline)?;
    fs::create_dir_all(mutants)?;

    let baseline_marker = baseline.join(".soro-baseline-artifact");
    let mutant_in_baseline = baseline.join(".soro-mutant-artifact");
    let mutant_marker = mutants.join(".soro-mutant-artifact");
    let baseline_in_mutant = mutants.join(".soro-baseline-artifact");

    if mutant_in_baseline.exists() {
        fs::remove_dir_all(baseline)
            .with_context(|| format!("failed to reset cache {}", baseline.display()))?;
        fs::create_dir_all(baseline)?;
    }
    if baseline_in_mutant.exists() {
        fs::remove_dir_all(mutants)
            .with_context(|| format!("failed to reset cache {}", mutants.display()))?;
        fs::create_dir_all(mutants)?;
    }

    fs::write(&baseline_marker, "baseline")?;
    fs::write(&mutant_marker, "mutant")?;

    Ok(())
}

fn list_report(mutants: &[Mutant], metadata: Option<SelectionMetadata>) -> ListReport<'_> {
    ListReport {
        discovery_counts: None,
        schema_version: REPORT_SCHEMA_VERSION,
        mutants,
        metadata,
        suppression: None,
        skipped: None,
    }
}

fn test_report(results: &[MutantResult]) -> TestReport<'_> {
    TestReport {
        schema_version: REPORT_SCHEMA_VERSION,
        results,
        metadata: None,
        suppression: None,
        partial: None,
        by_operator: Some(summary_by_operator(results)),
        by_file: Some(summary_by_file(results)),
        by_function: Some(summary_by_function(results)),
        by_file_and_function: Some(report::summary_by_file_and_function(results)),
    }
}

fn test_report_with_metadata<'a>(
    results: &'a [MutantResult],
    metadata: &'a RunMetadata,
) -> TestReport<'a> {
    TestReport {
        metadata: Some(metadata),
        ..test_report(results)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessResult {
    Passed,
    Failed,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessFailureKind {
    Compile,
    Test,
    CommandNotFound,
    Spawn,
    /// The process itself died from a signal instead of exiting with a code.
    Signal,
}

impl ProcessFailureKind {
    fn label(self) -> &'static str {
        match self {
            Self::Compile => "compile_failure",
            Self::Test => "test_failure",
            Self::CommandNotFound => "command_not_found",
            Self::Spawn => "spawn_failure",
            Self::Signal => "signal",
        }
    }

    /// Launch and signal failures are infrastructure problems, not test verdicts.
    fn is_infrastructure(self) -> bool {
        matches!(self, Self::CommandNotFound | Self::Spawn | Self::Signal)
    }
}

#[derive(Debug)]
struct ProcessExecution {
    result: ProcessResult,
    failure_kind: Option<ProcessFailureKind>,
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
}

#[derive(Clone, Debug)]
struct MutantExecution {
    outcome: Outcome,
    timing: Option<MutantTiming>,
    timeout_phase: Option<TimeoutPhase>,
    failure_reason: Option<String>,
    retry: Option<RetryMetadata>,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Timeouts {
    compile: u64,
    test: u64,
}

impl Timeouts {
    fn resolve(legacy: u64, compile: Option<u64>, test: Option<u64>) -> Self {
        Self {
            compile: compile.unwrap_or(legacy),
            test: test.unwrap_or(legacy),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleKind {
    Initialization,
    Upgrade,
}

struct FunctionState {
    current_function: Option<String>,
    lifecycle: Option<LifecycleKind>,
    address_params: Vec<String>,
    address_vec_params: Vec<String>,
    address_option_params: Vec<String>,
    token_client_vars: Vec<String>,
    contract_client_vars: Vec<String>,
    storage_accessor_vars: Vec<String>,
    numeric_params: Vec<String>,
    env_params: Vec<String>,
    local_bindings: std::collections::HashSet<String>,
}

/// A file-level helper whose whole body is `param.require_auth();` statements
/// over explicitly typed `Address` parameters (AUTH-004).
#[derive(Clone, Debug)]
struct AuthHelper {
    arity: usize,
    /// `(argument index, helper parameter name, parameter is a reference)`.
    sinks: Vec<(usize, String, bool)>,
}

#[derive(Clone)]
struct LexicalScope {
    address_params: Vec<String>,
    address_vec_params: Vec<String>,
    address_option_params: Vec<String>,
    token_client_vars: Vec<String>,
    contract_client_vars: Vec<String>,
    storage_accessor_vars: Vec<String>,
    numeric_params: Vec<String>,
    env_params: Vec<String>,
}

/// Splits an `if`/`while` condition into its top-level `&&` operands, left to
/// right, when at least one operand is a `let` (a let chain). Returns `None`
/// for a plain `if let`/`while let` and for conditions without `let`, which
/// keep their existing handling.
fn let_chain_operands(cond: &Expr) -> Option<Vec<&Expr>> {
    fn flatten<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
        match expr {
            Expr::Binary(binary) if matches!(binary.op, syn::BinOp::And(_)) => {
                flatten(&binary.left, out);
                flatten(&binary.right, out);
            }
            _ => out.push(expr),
        }
    }
    if !matches!(cond, Expr::Binary(binary) if matches!(binary.op, syn::BinOp::And(_))) {
        return None;
    }
    let mut operands = Vec::new();
    flatten(cond, &mut operands);
    operands
        .iter()
        .any(|operand| matches!(operand, Expr::Let(_)))
        .then_some(operands)
}

fn pattern_names(pat: &Pat) -> Vec<String> {
    #[derive(Default)]
    struct Names(Vec<String>);
    impl<'ast> Visit<'ast> for Names {
        fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
            self.0.push(node.ident.to_string());
            visit::visit_pat_ident(self, node);
        }
    }
    let mut names = Names::default();
    names.visit_pat(pat);
    names.0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SorobanAlias {
    Address,
    Env,
    TokenClient,
    StorageInstance,
    StoragePersistent,
    StorageTemporary,
}

/// Resolve only direct `use soroban_sdk::... as ...` aliases from this module.
fn soroban_aliases(items: &[Item]) -> std::collections::HashMap<String, SorobanAlias> {
    fn walk(
        tree: &syn::UseTree,
        prefix: &mut Vec<String>,
        out: &mut std::collections::HashMap<String, SorobanAlias>,
    ) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                walk(&path.tree, prefix, out);
                prefix.pop();
            }
            syn::UseTree::Group(group) => {
                for member in &group.items {
                    walk(member, prefix, out);
                }
            }
            syn::UseTree::Rename(rename) => {
                let mut full = prefix.clone();
                full.push(rename.ident.to_string());
                let kind = match full.join("::").as_str() {
                    "soroban_sdk::Address" => Some(SorobanAlias::Address),
                    "soroban_sdk::Env" => Some(SorobanAlias::Env),
                    "soroban_sdk::token::Client" | "soroban_sdk::token::TokenClient" => {
                        Some(SorobanAlias::TokenClient)
                    }
                    "soroban_sdk::storage::Instance" => Some(SorobanAlias::StorageInstance),
                    "soroban_sdk::storage::Persistent" => Some(SorobanAlias::StoragePersistent),
                    "soroban_sdk::storage::Temporary" => Some(SorobanAlias::StorageTemporary),
                    _ => None,
                };
                if let Some(kind) = kind {
                    out.insert(rename.rename.to_string(), kind);
                }
            }
            syn::UseTree::Name(_) | syn::UseTree::Glob(_) => {}
        }
    }
    let mut out = std::collections::HashMap::new();
    for item in items {
        if let Item::Use(import) = item {
            walk(&import.tree, &mut Vec::new(), &mut out);
        }
    }
    // Resolve only finite, nongeneric type-alias chains rooted in an explicit
    // SDK path. Unknown names and cycles remain unrecognized.
    let mut resolved = std::collections::HashMap::new();
    for _ in 0..items.len() {
        let mut changed = false;
        for item in items {
            let Item::Type(alias) = item else { continue };
            if !alias.generics.params.is_empty() || alias.generics.where_clause.is_some() {
                continue;
            }
            let Type::Path(path) = alias.ty.as_ref() else {
                continue;
            };
            if path.qself.is_some()
                || path.path.leading_colon.is_some()
                || path.path.segments.iter().any(|s| !s.arguments.is_none())
            {
                continue;
            }
            let parts: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let kind = match parts
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["soroban_sdk", "Address"] => Some(SorobanAlias::Address),
                ["soroban_sdk", "Env"] => Some(SorobanAlias::Env),
                ["soroban_sdk", "token", "Client"] => Some(SorobanAlias::TokenClient),
                [name] => resolved.get(*name).copied(),
                _ => None,
            };
            if let Some(kind) = kind {
                let name = alias.ident.to_string();
                if let std::collections::hash_map::Entry::Vacant(entry) = resolved.entry(name) {
                    entry.insert(kind);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    out.extend(resolved);
    out
}

fn normalize_soroban_type(
    ty: &mut Type,
    aliases: &std::collections::HashMap<String, SorobanAlias>,
) {
    match ty {
        Type::Path(type_path) => {
            if type_path.qself.is_none() && type_path.path.segments.len() == 1 {
                let name = type_path.path.segments[0].ident.to_string();
                if let Some(kind) = aliases.get(&name) {
                    type_path.path = match kind {
                        SorobanAlias::Address => syn::parse_quote!(soroban_sdk::Address),
                        SorobanAlias::Env => syn::parse_quote!(soroban_sdk::Env),
                        SorobanAlias::TokenClient => syn::parse_quote!(soroban_sdk::token::Client),
                        SorobanAlias::StorageInstance => {
                            syn::parse_quote!(soroban_sdk::storage::Instance)
                        }
                        SorobanAlias::StoragePersistent => {
                            syn::parse_quote!(soroban_sdk::storage::Persistent)
                        }
                        SorobanAlias::StorageTemporary => {
                            syn::parse_quote!(soroban_sdk::storage::Temporary)
                        }
                    };
                }
            }
            for segment in &mut type_path.path.segments {
                if let syn::PathArguments::AngleBracketed(args) = &mut segment.arguments {
                    for arg in &mut args.args {
                        if let syn::GenericArgument::Type(inner) = arg {
                            normalize_soroban_type(inner, aliases);
                        }
                    }
                }
            }
        }
        Type::Reference(reference) => normalize_soroban_type(&mut reference.elem, aliases),
        Type::Ptr(pointer) => normalize_soroban_type(&mut pointer.elem, aliases),
        Type::Paren(paren) => normalize_soroban_type(&mut paren.elem, aliases),
        Type::Group(group) => normalize_soroban_type(&mut group.elem, aliases),
        Type::Slice(slice) => normalize_soroban_type(&mut slice.elem, aliases),
        Type::Array(array) => normalize_soroban_type(&mut array.elem, aliases),
        Type::Tuple(tuple) => {
            for element in &mut tuple.elems {
                normalize_soroban_type(element, aliases);
            }
        }
        _ => {}
    }
}

fn local_type_names(
    items: &[Item],
    aliases: &std::collections::HashMap<String, SorobanAlias>,
) -> std::collections::HashSet<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(v) => Some(v.ident.to_string()),
            Item::Enum(v) => Some(v.ident.to_string()),
            Item::Union(v) => Some(v.ident.to_string()),
            Item::Type(v) if !aliases.contains_key(&v.ident.to_string()) => {
                Some(v.ident.to_string())
            }
            _ => None,
        })
        .collect()
}

fn mask_shadowed_types(ty: &mut Type, names: &std::collections::HashSet<String>) {
    use syn::visit_mut::{self, VisitMut};
    struct Mask<'a>(&'a std::collections::HashSet<String>);
    impl VisitMut for Mask<'_> {
        fn visit_type_path_mut(&mut self, path: &mut syn::TypePath) {
            if path.qself.is_none()
                && path.path.leading_colon.is_none()
                && path.path.segments.len() == 1
                && self.0.contains(&path.path.segments[0].ident.to_string())
            {
                path.path.segments[0].ident =
                    syn::Ident::new("__soro_shadowed_type", path.path.segments[0].ident.span());
            }
            visit_mut::visit_type_path_mut(self, path);
        }
    }
    Mask(names).visit_type_mut(ty);
}

fn normalized_soroban_signature(
    sig: &Signature,
    aliases: &std::collections::HashMap<String, SorobanAlias>,
) -> Signature {
    let mut result = sig.clone();
    for arg in &mut result.inputs {
        if let FnArg::Typed(typed) = arg {
            normalize_soroban_type(&mut typed.ty, aliases);
        }
    }
    result
}

fn is_aliased_token_constructor(
    expr: &Expr,
    aliases: &std::collections::HashMap<String, SorobanAlias>,
) -> bool {
    match expr {
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(path)
                if path.qself.is_none()
                    && path.path.segments.len() == 2
                    && path.path.segments[1].ident == "new" =>
            {
                aliases.get(&path.path.segments[0].ident.to_string())
                    == Some(&SorobanAlias::TokenClient)
            }
            _ => false,
        },
        Expr::Paren(paren) => is_aliased_token_constructor(&paren.expr, aliases),
        Expr::Reference(reference) => is_aliased_token_constructor(&reference.expr, aliases),
        _ => false,
    }
}

fn type_is_sdk_storage_accessor(ty: &Type) -> bool {
    match ty {
        Type::Path(type_path) => {
            let joined = type_path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            matches!(
                joined.as_str(),
                "soroban_sdk::storage::Instance"
                    | "soroban_sdk::storage::Persistent"
                    | "soroban_sdk::storage::Temporary"
            )
        }
        Type::Reference(reference) => type_is_sdk_storage_accessor(&reference.elem),
        _ => false,
    }
}

fn storage_accessor_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(typed) if type_is_sdk_storage_accessor(&typed.ty) => {
                match typed.pat.as_ref() {
                    Pat::Ident(binding) => Some(binding.ident.to_string()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

struct SemanticVisitor<'a> {
    source: &'a str,
    file: PathBuf,
    sdk_aliases: std::collections::HashMap<String, SorobanAlias>,
    local_type_names: std::collections::HashSet<String>,
    current_function: Option<String>,
    lifecycle: Option<LifecycleKind>,
    address_params: Vec<String>,
    address_vec_params: Vec<String>,
    address_option_params: Vec<String>,
    token_client_vars: Vec<String>,
    contract_client_vars: Vec<String>,
    storage_accessor_vars: Vec<String>,
    numeric_params: Vec<String>,
    env_params: Vec<String>,
    typed_event_structs: std::collections::HashSet<String>,
    typed_event_topic_fields: std::collections::HashMap<String, std::collections::HashSet<String>>,
    auth_helpers: std::collections::HashMap<String, AuthHelper>,
    module_depth: usize,
    module_path: Vec<String>,
    impl_type: Option<String>,
    impl_method_collisions: std::collections::HashSet<String>,
    local_bindings: std::collections::HashSet<String>,
    /// Restrict discovery to `#[contractimpl]` entrypoints (`--entrypoints-only`).
    entrypoints_only: bool,
    in_entrypoint: bool,
    in_contract_impl: bool,
    impl_is_trait: bool,
    /// Client types generated by `#[contractclient]` traits in this file.
    generated_clients: std::collections::HashSet<String>,
    /// `(name, signature key)` for methods declared by `#[contractclient]`
    /// traits in this file, in declaration order (CALL-004 evidence).
    declared_call_symbols: Vec<(String, String)>,
    mutants: Vec<Mutant>,
    /// Calls that look like a supported Soroban sink but produced no mutant
    /// (#371). Always collected; only reported with `list --explain-skipped`.
    skipped: Vec<SkippedCandidate>,
}

impl<'a> SemanticVisitor<'a> {
    fn new(source: &'a str, file: PathBuf) -> Self {
        Self {
            source,
            file,
            sdk_aliases: std::collections::HashMap::new(),
            local_type_names: std::collections::HashSet::new(),
            current_function: None,
            lifecycle: None,
            address_params: Vec::new(),
            address_vec_params: Vec::new(),
            address_option_params: Vec::new(),
            token_client_vars: Vec::new(),
            contract_client_vars: Vec::new(),
            storage_accessor_vars: Vec::new(),
            numeric_params: Vec::new(),
            env_params: Vec::new(),
            typed_event_structs: std::collections::HashSet::new(),
            typed_event_topic_fields: std::collections::HashMap::new(),
            auth_helpers: std::collections::HashMap::new(),
            module_depth: 0,
            module_path: Vec::new(),
            impl_type: None,
            impl_method_collisions: std::collections::HashSet::new(),
            local_bindings: std::collections::HashSet::new(),
            entrypoints_only: false,
            in_entrypoint: false,
            in_contract_impl: false,
            impl_is_trait: false,
            generated_clients: std::collections::HashSet::new(),
            declared_call_symbols: Vec::new(),
            mutants: Vec::new(),
            skipped: Vec::new(),
        }
    }

    /// #371: records why a call whose method name matches a supported
    /// Soroban sink produced no mutant. Only the location, enclosing function
    /// and method name are kept, never source text. A call is treated as
    /// recognized when any mutant (including ones pushed earlier, such as
    /// AUTH-005 or typed EVENT-002) lies inside its span.
    fn record_skipped_candidate(&mut self, node: &ExprMethodCall, method: &str) {
        let Some(expected_args) = supported_sink_arities(method) else {
            return;
        };
        let Some((start, end, span)) = span_to_offsets(self.source, node.span()) else {
            return;
        };
        if self
            .mutants
            .iter()
            .any(|mutant| mutant.start_byte >= start && mutant.end_byte <= end)
        {
            return;
        }
        let reason = if !expected_args.contains(&node.args.len()) {
            SkipReason::UnsupportedShape
        } else if matches!(node.receiver.as_ref(), Expr::Struct(_)) {
            // A struct literal `.publish(..)` without `#[contractevent]`.
            SkipReason::MissingTypeEvidence
        } else if receiver_ident(&node.receiver).is_some() {
            SkipReason::MissingTypeEvidence
        } else {
            SkipReason::UnsupportedReceiver
        };
        self.skipped.push(SkippedCandidate {
            file: self.file.clone(),
            function: self.current_function.clone(),
            line: span.line,
            column: span.column,
            method: method.to_owned(),
            reason,
        });
    }

    fn with_entrypoints_only(mut self, enabled: bool) -> Self {
        self.entrypoints_only = enabled;
        self
    }

    /// True while `--entrypoints-only` is active outside a contract entrypoint.
    fn outside_selected_entrypoint(&self) -> bool {
        self.entrypoints_only && !self.in_entrypoint
    }

    fn snapshot_scope(&self) -> LexicalScope {
        LexicalScope {
            address_params: self.address_params.clone(),
            address_vec_params: self.address_vec_params.clone(),
            address_option_params: self.address_option_params.clone(),
            token_client_vars: self.token_client_vars.clone(),
            contract_client_vars: self.contract_client_vars.clone(),
            storage_accessor_vars: self.storage_accessor_vars.clone(),
            numeric_params: self.numeric_params.clone(),
            env_params: self.env_params.clone(),
        }
    }

    fn restore_scope(&mut self, scope: LexicalScope) {
        self.address_params = scope.address_params;
        self.address_vec_params = scope.address_vec_params;
        self.address_option_params = scope.address_option_params;
        self.token_client_vars = scope.token_client_vars;
        self.contract_client_vars = scope.contract_client_vars;
        self.storage_accessor_vars = scope.storage_accessor_vars;
        self.numeric_params = scope.numeric_params;
        self.env_params = scope.env_params;
    }

    fn shadow_name(&mut self, name: &str) {
        self.address_params.retain(|value| value != name);
        self.address_vec_params.retain(|value| value != name);
        self.address_option_params.retain(|value| value != name);
        self.token_client_vars.retain(|value| value != name);
        self.contract_client_vars.retain(|value| value != name);
        self.storage_accessor_vars.retain(|value| value != name);
        self.numeric_params.retain(|value| value != name);
        self.env_params.retain(|value| value != name);
    }

    /// Visits the operands of a `let` chain left to right. A `let` operand's
    /// scrutinee is visited before its pattern binds, so `let Some(x) = x`
    /// still reads the outer `x`; its bindings then shadow earlier names and,
    /// for a simple `Some(binding)` over an `Option<Address>` parameter,
    /// become Address candidates for the remaining operands and the body.
    /// Boolean operands (guards) are visited in the scope built so far.
    fn visit_let_chain_operands(&mut self, operands: &[&Expr]) {
        for operand in operands {
            let Expr::Let(let_expr) = operand else {
                visit::visit_expr(self, operand);
                continue;
            };
            visit::visit_expr(self, &let_expr.expr);
            let option_address = receiver_ident(&let_expr.expr)
                .is_some_and(|name| contains_ident(&self.address_option_params, &name));
            for name in pattern_names(&let_expr.pat) {
                self.shadow_name(&name);
            }
            if option_address {
                if let Some(binding) = option_address_binding(&let_expr.pat) {
                    self.address_params.push(binding);
                }
            }
            visit::visit_pat(self, &let_expr.pat);
        }
    }

    fn normalized_type(&self, ty: &Type) -> Type {
        let mut normalized = ty.clone();
        normalize_soroban_type(&mut normalized, &self.sdk_aliases);
        mask_shadowed_types(&mut normalized, &self.local_type_names);
        normalized
    }

    fn enter_signature(&mut self, sig: &Signature, body: &syn::Block) -> FunctionState {
        let mut normalized = normalized_soroban_signature(sig, &self.sdk_aliases);
        for arg in &mut normalized.inputs {
            if let FnArg::Typed(typed) = arg {
                mask_shadowed_types(&mut typed.ty, &self.local_type_names);
            }
        }
        let mut bindings = BindingNames::default();
        bindings.visit_block(body);
        FunctionState {
            local_bindings: std::mem::replace(&mut self.local_bindings, bindings.0),
            current_function: self.current_function.replace({
                let name = sig.ident.to_string();
                let mut parts = self.module_path.clone();
                let collision_key = if parts.is_empty() {
                    ident_unraw(&sig.ident)
                } else {
                    format!(
                        "{}::{}",
                        parts
                            .iter()
                            .map(|part| strip_raw_prefix(part))
                            .collect::<Vec<_>>()
                            .join("::"),
                        ident_unraw(&sig.ident)
                    )
                };
                if self.impl_method_collisions.contains(&collision_key) {
                    if let Some(impl_type) = &self.impl_type {
                        parts.push(impl_type.clone());
                    }
                }
                parts.push(name);
                parts.join("::")
            }),
            lifecycle: std::mem::replace(
                &mut self.lifecycle,
                recognized_lifecycle(&normalized, body),
            ),
            address_params: std::mem::replace(
                &mut self.address_params,
                address_params(&normalized),
            ),
            address_vec_params: std::mem::replace(
                &mut self.address_vec_params,
                address_vec_params(&normalized),
            ),
            address_option_params: std::mem::replace(
                &mut self.address_option_params,
                address_option_params(&normalized),
            ),
            token_client_vars: std::mem::replace(
                &mut self.token_client_vars,
                token_client_params(&normalized),
            ),
            contract_client_vars: std::mem::take(&mut self.contract_client_vars),
            storage_accessor_vars: std::mem::replace(
                &mut self.storage_accessor_vars,
                storage_accessor_params(&normalized),
            ),
            numeric_params: std::mem::replace(
                &mut self.numeric_params,
                numeric_params(&normalized),
            ),
            env_params: std::mem::replace(&mut self.env_params, env_params(&normalized)),
        }
    }

    fn leave_signature(&mut self, previous: FunctionState) {
        self.current_function = previous.current_function;
        self.lifecycle = previous.lifecycle;
        self.address_params = previous.address_params;
        self.address_vec_params = previous.address_vec_params;
        self.address_option_params = previous.address_option_params;
        self.token_client_vars = previous.token_client_vars;
        self.contract_client_vars = previous.contract_client_vars;
        self.storage_accessor_vars = previous.storage_accessor_vars;
        self.numeric_params = previous.numeric_params;
        self.env_params = previous.env_params;
        self.local_bindings = previous.local_bindings;
    }

    /// AUTH-004: mutate a direct statement call to a simple local auth helper.
    fn push_auth_helper_mutants(&mut self, call: &syn::ExprCall) {
        if self.module_depth != 0
            || self.current_function.is_none()
            || (self.env_params.is_empty() && self.address_params.is_empty())
        {
            return;
        }
        let Expr::Path(path) = call.func.as_ref() else {
            return;
        };
        if path.qself.is_some()
            || path.path.leading_colon.is_some()
            || path.path.segments.len() != 1
            || !path.path.segments[0].arguments.is_none()
        {
            return;
        }
        let helper_name = path.path.segments[0].ident.to_string();
        let helper_key = strip_raw_prefix(&helper_name);
        if self.local_bindings.contains(helper_key)
            || contains_ident(&self.address_params, &helper_name)
            || contains_ident(&self.env_params, &helper_name)
        {
            return;
        }
        let Some(helper) = self.auth_helpers.get(helper_key).cloned() else {
            return;
        };
        if call.args.len() != helper.arity {
            return;
        }

        let args = call.args.iter().collect::<Vec<_>>();
        let address_params = self.address_params.clone();
        let caller_address = |arg: &Expr| -> Option<String> {
            let name = match arg {
                Expr::Reference(reference) if reference.mutability.is_none() => {
                    receiver_ident(&reference.expr)
                }
                Expr::MethodCall(clone)
                    if ident_eq(&clone.method, "clone") && clone.args.is_empty() =>
                {
                    receiver_ident(&clone.receiver)
                }
                Expr::Path(_) => receiver_ident(arg),
                _ => None,
            }?;
            contains_ident(&address_params, &name).then_some(name)
        };

        let sink_names = helper
            .sinks
            .iter()
            .map(|(_, param, _)| format!("{param}.require_auth()"))
            .collect::<Vec<_>>()
            .join(", ");
        let authorized = helper
            .sinks
            .iter()
            .map(|(index, _, _)| {
                caller_address(args[*index]).unwrap_or_else(|| "an argument".to_owned())
            })
            .collect::<Vec<_>>()
            .join(", ");
        self.push_mutant(
            "AUTH-004",
            call.span(),
            "()".to_owned(),
            format!("skip {helper_name}() authorization of {authorized} (sink: {sink_names})"),
        );

        for (index, param, is_ref) in &helper.sinks {
            let argument = args[*index];
            let Some(original) = caller_address(argument) else {
                continue;
            };
            for alternate in address_params
                .iter()
                .filter(|name| !same_ident(name, &original))
            {
                let replacement = if *is_ref {
                    format!("&{alternate}")
                } else {
                    format!("{alternate}.clone()")
                };
                self.push_mutant(
                    "AUTH-004",
                    argument.span(),
                    replacement,
                    format!(
                        "authenticate {alternate} instead of {original} via {helper_name}() (sink: {param}.require_auth())"
                    ),
                );
            }
        }
    }

    fn push_mutant(
        &mut self,
        operator: &str,
        span: Span,
        replacement: String,
        description: String,
    ) {
        if self.outside_selected_entrypoint() {
            return;
        }
        let Some((start, end, source_span)) = span_to_offsets(self.source, span) else {
            return;
        };
        if start >= end || end > self.source.len() {
            return;
        }

        self.mutants.push(Mutant {
            id: String::new(),
            operator: operator.to_string(),
            file: self.file.clone(),
            function: self.current_function.clone(),
            span: source_span,
            original: self.source[start..end].to_string(),
            replacement,
            description,
            start_byte: start,
            end_byte: end,
        });
    }

    /// TOKEN-002: swap the two leading `Address` role arguments of a supported
    /// allowance-related token-client call (owner/spender or spender/owner).
    ///
    /// Both arguments must be `&ident` references to distinct, explicitly typed
    /// `Address` parameters of the enclosing function. The edit covers the span
    /// from the first role argument to the second, preserving the separator text.
    fn push_allowance_role_swap(&mut self, node: &ExprMethodCall, role_a: &str, role_b: &str) {
        if self.outside_selected_entrypoint() {
            return;
        }
        let mut args = node.args.iter();
        let (Some(first), Some(second)) = (args.next(), args.next()) else {
            return;
        };
        let typed_address_ref = |arg: &Expr| match arg {
            Expr::Reference(reference) if reference.mutability.is_none() => {
                receiver_ident(&reference.expr)
                    .filter(|name| contains_ident(&self.address_params, name))
            }
            _ => None,
        };
        let (Some(first_name), Some(second_name)) =
            (typed_address_ref(first), typed_address_ref(second))
        else {
            return;
        };
        if same_ident(&first_name, &second_name) {
            return;
        }
        let (
            Some((first_start, first_end, first_span)),
            Some((second_start, second_end, second_span)),
        ) = (
            span_to_offsets(self.source, first.span()),
            span_to_offsets(self.source, second.span()),
        )
        else {
            return;
        };
        if !(first_start < first_end && first_end <= second_start && second_start < second_end)
            || second_end > self.source.len()
        {
            return;
        }

        let replacement = format!(
            "{}{}{}",
            &self.source[second_start..second_end],
            &self.source[first_end..second_start],
            &self.source[first_start..first_end],
        );
        let method = ident_unraw(&node.method);
        self.mutants.push(Mutant {
            id: String::new(),
            operator: "TOKEN-002".to_owned(),
            file: self.file.clone(),
            function: self.current_function.clone(),
            span: SourceSpan {
                line: first_span.line,
                column: first_span.column,
                end_line: second_span.end_line,
                end_column: second_span.end_column,
            },
            original: self.source[first_start..second_end].to_string(),
            replacement,
            description: format!(
                "swap token {method}() {role_a}/{role_b} arguments ({first_name} <-> {second_name})"
            ),
            start_byte: first_start,
            end_byte: second_end,
        });
    }

    /// AUTH-005: substitute a recoverable stored admin/owner authority.
    ///
    /// The supported retrieval pattern is a local bound exactly once in the
    /// enclosing function, explicitly typed `Address` (by annotation or by a
    /// `get::<_, Address>` turbofish), and initialized directly from
    /// `<env>.storage().<instance|persistent|temporary>().get(key)` followed by
    /// `.unwrap()` or `.expect(..)`, where `<env>` is an explicit `Env`
    /// parameter. The local is treated as a privileged authority only when it
    /// is the receiver of `require_auth()` / `require_auth_for_args(..)` in the
    /// same function. The loaded value is replaced with `<alternate>.clone()`
    /// for each explicit `Address` parameter, in signature order.
    fn push_stored_authority_mutants(&mut self, body: &syn::Block) {
        if self.env_params.is_empty() || self.address_params.is_empty() {
            return;
        }

        let mut scan = AuthorityScan::default();
        scan.visit_block(body);

        let mut candidates = Vec::new();
        for local in &scan.locals {
            let Some((name, init)) = local_binding_name_and_init(local) else {
                continue;
            };
            let name_key = strip_raw_prefix(&name);
            if local
                .init
                .as_ref()
                .is_some_and(|init| init.diverge.is_some())
                || !scan.auth_receivers.contains(name_key)
                || scan.bound_names.get(name_key).copied() != Some(1)
                || contains_ident(&self.address_params, &name)
                || contains_ident(&self.env_params, &name)
            {
                continue;
            }
            let annotated_address = matches!(
                &local.pat,
                Pat::Type(typed) if type_is_address(&self.normalized_type(&typed.ty))
            );
            let Some(turbofish_address) = stored_authority_lookup(init, &self.env_params) else {
                continue;
            };
            if annotated_address || turbofish_address {
                candidates.push((name, init.span()));
            }
        }

        for (name, span) in candidates {
            for alternate in self.address_params.clone() {
                self.push_mutant(
                    "AUTH-005",
                    span,
                    format!("{alternate}.clone()"),
                    format!("use {alternate} instead of stored authority {name}"),
                );
            }
        }
    }
}

/// Function-body scan used by AUTH-005. Nested items are skipped because they
/// form their own scope and are visited separately.
#[derive(Default)]
struct AuthorityScan<'ast> {
    locals: Vec<&'ast Local>,
    bound_names: std::collections::HashMap<String, usize>,
    auth_receivers: std::collections::HashSet<String>,
}

impl<'ast> Visit<'ast> for AuthorityScan<'ast> {
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_local(&mut self, node: &'ast Local) {
        self.locals.push(node);
        visit::visit_local(self, node);
    }

    fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
        *self
            .bound_names
            .entry(ident_unraw(&node.ident))
            .or_default() += 1;
        visit::visit_pat_ident(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let is_auth_sink = (ident_eq(&node.method, "require_auth") && node.args.is_empty())
            || (ident_eq(&node.method, "require_auth_for_args") && node.args.len() == 1);
        if is_auth_sink {
            if let Some(name) = receiver_ident(&node.receiver) {
                self.auth_receivers
                    .insert(strip_raw_prefix(&name).to_owned());
            }
        }
        visit::visit_expr_method_call(self, node);
    }
}

/// Recognizes `<env>.storage().<class>().get(key).unwrap()` or `.expect(..)`
/// rooted at an explicit `Env` parameter. Returns `Some(true)` when the `get`
/// call carries an explicit `Address` value type in its turbofish, `Some(false)`
/// for a supported lookup without one, and `None` for anything else.
fn stored_authority_lookup(expr: &Expr, env_params: &[String]) -> Option<bool> {
    let Expr::MethodCall(unwrap) = expr else {
        return None;
    };
    let unwraps = (ident_eq(&unwrap.method, "unwrap") && unwrap.args.is_empty())
        || (ident_eq(&unwrap.method, "expect") && unwrap.args.len() == 1);
    if !unwraps {
        return None;
    }
    let Expr::MethodCall(get) = unwrap.receiver.as_ref() else {
        return None;
    };
    if !ident_eq(&get.method, "get") || get.args.len() != 1 {
        return None;
    }
    let Expr::MethodCall(class) = get.receiver.as_ref() else {
        return None;
    };
    if !matches!(
        ident_unraw(&class.method).as_str(),
        "instance" | "persistent" | "temporary"
    ) || !class.args.is_empty()
        || !is_direct_env_storage_receiver(&class.receiver, env_params)
    {
        return None;
    }
    let turbofish_address = get.turbofish.as_ref().is_some_and(|turbofish| {
        matches!(
            turbofish.args.last(),
            Some(syn::GenericArgument::Type(ty)) if type_is_address(ty)
        )
    });
    Some(turbofish_address)
}

impl<'ast> Visit<'ast> for SemanticVisitor<'_> {
    fn visit_file(&mut self, node: &'ast syn::File) {
        self.sdk_aliases = soroban_aliases(&node.items);
        self.impl_method_collisions = impl_method_collisions(node);
        self.generated_clients = generated_client_names(&node.items);
        self.declared_call_symbols =
            declared_contractclient_methods(&node.items, &self.sdk_aliases);
        self.typed_event_structs = node
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Struct(item)
                    if item.attrs.iter().any(|attribute| {
                        attribute
                            .path()
                            .segments
                            .last()
                            .is_some_and(|segment| ident_eq(&segment.ident, "contractevent"))
                    }) =>
                {
                    Some(ident_unraw(&item.ident))
                }
                _ => None,
            })
            .collect();
        self.typed_event_topic_fields =
            node.items
                .iter()
                .filter_map(|item| match item {
                    Item::Struct(item)
                        if self.typed_event_structs.contains(&ident_unraw(&item.ident)) =>
                    {
                        let fields = match &item.fields {
                            syn::Fields::Named(fields) => fields
                                .named
                                .iter()
                                .filter(|field| {
                                    field.attrs.iter().any(|attribute| {
                                        attribute.path().segments.last().is_some_and(|segment| {
                                            ident_eq(&segment.ident, "topic")
                                        })
                                    })
                                })
                                .filter_map(|field| field.ident.as_ref().map(ident_unraw))
                                .collect::<std::collections::HashSet<_>>(),
                            _ => std::collections::HashSet::new(),
                        };
                        Some((ident_unraw(&item.ident), fields))
                    }
                    _ => None,
                })
                .collect();
        self.auth_helpers =
            node.items
                .iter()
                .filter_map(|item| match item {
                    Item::Fn(function) => auth_helper(function)
                        .map(|helper| (ident_unraw(&function.sig.ident), helper)),
                    _ => None,
                })
                .collect();
        visit::visit_file(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        self.module_depth += 1;
        let previous_aliases = self.sdk_aliases.clone();
        let previous_local_types = self.local_type_names.clone();
        if let Some((_, items)) = &node.content {
            self.module_path.push(node.ident.to_string());
            // An inline module has its own direct import scope.
            self.sdk_aliases = soroban_aliases(items);
            self.local_type_names = local_type_names(items, &self.sdk_aliases);
        }
        visit::visit_item_mod(self, node);
        self.sdk_aliases = previous_aliases;
        self.local_type_names = previous_local_types;
        if node.content.is_some() {
            self.module_path.pop();
        }
        self.module_depth -= 1;
    }

    fn visit_stmt(&mut self, node: &'ast Stmt) {
        if let Stmt::Expr(Expr::Call(call), Some(_)) = node {
            self.push_auth_helper_mutants(call);
        }
        if let Stmt::Expr(Expr::MethodCall(call), Some(_)) = node {
            if ident_eq(&call.method, "publish") && call.args.len() == 1 {
                let is_typed_event = match call.receiver.as_ref() {
                    Expr::Struct(event) => event
                        .path
                        .get_ident()
                        .is_some_and(|name| self.typed_event_structs.contains(&ident_unraw(name))),
                    _ => false,
                };
                let targets_env = match call.args.first() {
                    Some(Expr::Reference(reference)) => receiver_ident(&reference.expr)
                        .is_some_and(|name| contains_ident(&self.env_params, &name)),
                    _ => false,
                };
                if is_typed_event && targets_env {
                    self.push_mutant(
                        "EVENT-002",
                        call.span(),
                        "()".to_owned(),
                        "remove direct typed Soroban contract event publication".to_owned(),
                    );

                    if let Expr::Struct(event) = call.receiver.as_ref() {
                        let event_name = event.path.get_ident().map(ident_unraw);
                        let topic_fields = event_name
                            .as_ref()
                            .and_then(|name| self.typed_event_topic_fields.get(name))
                            .cloned()
                            .unwrap_or_default();
                        for field in &event.fields {
                            let field_name = match &field.member {
                                syn::Member::Named(name) => name.to_string(),
                                syn::Member::Unnamed(_) => continue,
                            };
                            let field_key = strip_raw_prefix(&field_name);

                            if let Some(original_actor) = receiver_ident(&field.expr) {
                                if contains_ident(&self.address_params, &original_actor) {
                                    for alternate in self
                                        .address_params
                                        .iter()
                                        .filter(|name| !same_ident(name, &original_actor))
                                        .cloned()
                                        .collect::<Vec<_>>()
                                    {
                                        let replacement = if field.colon_token.is_none() {
                                            format!("{field_name}: {alternate}")
                                        } else {
                                            alternate.clone()
                                        };
                                        self.push_mutant(
                                            "EVENT-003",
                                            field.expr.span(),
                                            replacement,
                                            format!(
                                                "emit {alternate} instead of {original_actor} in event field {field_name}"
                                            ),
                                        );
                                    }
                                }
                            }

                            if let Some(original_value) = receiver_ident(&field.expr) {
                                if contains_ident(&self.numeric_params, &original_value) {
                                    let replacement = if field.colon_token.is_none() {
                                        format!("{field_name}: 0")
                                    } else {
                                        "0".to_owned()
                                    };
                                    self.push_mutant(
                                        "EVENT-004",
                                        field.expr.span(),
                                        replacement,
                                        format!(
                                            "emit zero instead of {original_value} in event field {field_name}"
                                        ),
                                    );
                                }
                            }

                            if topic_fields.contains(field_key) {
                                if let Some(original_topic) = receiver_ident(&field.expr) {
                                    if contains_ident(&self.address_params, &original_topic) {
                                        for alternate in self
                                            .address_params
                                            .iter()
                                            .filter(|name| !same_ident(name, &original_topic))
                                            .cloned()
                                            .collect::<Vec<_>>()
                                        {
                                            let replacement = if field.colon_token.is_none() {
                                                format!("{field_name}: {alternate}")
                                            } else {
                                                alternate.clone()
                                            };
                                            self.push_mutant(
                                                "EVENT-005",
                                                field.expr.span(),
                                                replacement,
                                                format!(
                                                    "emit topic {alternate} instead of {original_topic} in event field {field_name}"
                                                ),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        visit::visit_stmt(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        // A free function is never a contract entrypoint.
        let previous_entrypoint = std::mem::replace(&mut self.in_entrypoint, false);
        let previous = self.enter_signature(&node.sig, &node.block);
        self.push_stored_authority_mutants(&node.block);
        visit::visit_item_fn(self, node);
        self.leave_signature(previous);
        self.in_entrypoint = previous_entrypoint;
    }

    /// `#[contractclient]` traits are SDK-generated client declarations, not
    /// user contract logic.
    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        if node
            .attrs
            .iter()
            .any(|attribute| is_sdk_attribute(attribute, "contractclient"))
        {
            return;
        }
        visit::visit_item_trait(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        // Impls of a type generated by `#[contractclient]` are not user logic.
        if let Type::Path(type_path) = node.self_ty.as_ref() {
            if type_path.path.segments.last().is_some_and(|segment| {
                self.generated_clients
                    .contains(&ident_unraw(&segment.ident))
            }) {
                return;
            }
        }
        let previous = self.impl_type.replace(type_display_name(&node.self_ty));
        let previous_contract_impl = std::mem::replace(
            &mut self.in_contract_impl,
            node.attrs
                .iter()
                .any(|attribute| is_sdk_attribute(attribute, "contractimpl")),
        );
        let previous_is_trait = std::mem::replace(&mut self.impl_is_trait, node.trait_.is_some());
        visit::visit_item_impl(self, node);
        self.impl_is_trait = previous_is_trait;
        self.in_contract_impl = previous_contract_impl;
        self.impl_type = previous;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        // Inside `#[contractimpl]`, `pub` methods (and every method of a trait
        // impl) are exported entrypoints; private methods are helpers.
        let is_entrypoint = self.in_contract_impl
            && (self.impl_is_trait || matches!(node.vis, syn::Visibility::Public(_)));
        let previous_entrypoint = std::mem::replace(&mut self.in_entrypoint, is_entrypoint);
        let previous = self.enter_signature(&node.sig, &node.block);
        self.push_stored_authority_mutants(&node.block);
        visit::visit_impl_item_fn(self, node);
        self.leave_signature(previous);
        self.in_entrypoint = previous_entrypoint;
    }

    fn visit_local(&mut self, node: &'ast Local) {
        // The initializer and let-else divergence run in the old scope.
        visit::visit_local(self, node);
        let client = node.init.as_ref().is_some_and(|init| {
            is_token_client_constructor(&init.expr)
                || is_aliased_token_constructor(&init.expr, &self.sdk_aliases)
        });
        let contract_client = !client
            && node
                .init
                .as_ref()
                .is_some_and(|init| is_generated_contract_client_constructor(&init.expr));
        let accessor = node
            .init
            .as_ref()
            .is_some_and(|init| is_soroban_storage_accessor(&init.expr, &self.env_params));

        for name in pattern_names(&node.pat) {
            self.shadow_name(&name);
        }
        if let Some((name, _)) = local_binding_name_and_init(node) {
            if client {
                self.token_client_vars.push(name.clone());
            }
            if contract_client {
                self.contract_client_vars.push(name.clone());
            }
            if accessor {
                self.storage_accessor_vars.push(name);
            }
        }
        if let Pat::Type(typed) = &node.pat {
            if let Pat::Ident(binding) = typed.pat.as_ref() {
                let name = binding.ident.to_string();
                let ty = self.normalized_type(&typed.ty);
                if type_is_address(&ty) {
                    self.address_params.push(name);
                } else if type_is_option_of_address(&ty) {
                    // Explicit `Option<Address>` evidence lets a later
                    // `match`/`if let` bind its `Some(..)` payload as an Address.
                    self.address_option_params.push(name);
                } else if type_is_env(&ty) {
                    self.env_params.push(name);
                } else if type_is_token_client(&ty) {
                    self.token_client_vars.push(name);
                } else if type_is_sdk_storage_accessor(&ty) {
                    self.storage_accessor_vars.push(name);
                }
            }
        }
        if let Some(init) = &node.init {
            if init.diverge.is_some()
                && receiver_ident(&init.expr)
                    .is_some_and(|name| contains_ident(&self.address_option_params, &name))
            {
                if let Some(binding) = option_address_binding(&node.pat) {
                    if !contains_ident(&self.address_params, &binding) {
                        self.address_params.push(binding);
                    }
                }
            }
        }
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        let previous = self.snapshot_scope();
        for statement in &node.stmts {
            self.visit_stmt(statement);
        }
        self.restore_scope(previous);
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        let previous = self.snapshot_scope();
        for pat in &node.inputs {
            for name in pattern_names(pat) {
                self.shadow_name(&name);
            }
            if let Pat::Type(typed) = pat {
                if let Pat::Ident(binding) = typed.pat.as_ref() {
                    if type_is_address(&self.normalized_type(&typed.ty)) {
                        self.address_params.push(binding.ident.to_string());
                    }
                }
            }
        }
        for input in &node.inputs {
            visit::visit_pat(self, input);
        }
        visit::visit_expr(self, &node.body);
        self.restore_scope(previous);
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        if let Some(operands) = let_chain_operands(&node.cond) {
            let previous = self.snapshot_scope();
            self.visit_let_chain_operands(&operands);
            visit::visit_block(self, &node.body);
            self.restore_scope(previous);
            return;
        }
        if let Expr::Let(let_expr) = node.cond.as_ref() {
            visit::visit_expr(self, &let_expr.expr);
            let yields_address = receiver_ident(&let_expr.expr)
                .is_some_and(|name| contains_ident(&self.address_option_params, &name))
                || match let_expr.expr.as_ref() {
                    Expr::MethodCall(call)
                        if ident_eq(&call.method, "pop") && call.args.is_empty() =>
                    {
                        receiver_ident(&call.receiver)
                            .is_some_and(|name| contains_ident(&self.address_vec_params, &name))
                    }
                    _ => false,
                };
            let previous = self.snapshot_scope();
            for name in pattern_names(&let_expr.pat) {
                self.shadow_name(&name);
            }
            if yields_address {
                if let Some(binding) = option_address_binding(&let_expr.pat) {
                    self.address_params.push(binding);
                }
            }
            visit::visit_pat(self, &let_expr.pat);
            visit::visit_block(self, &node.body);
            self.restore_scope(previous);
            return;
        }
        visit::visit_expr_while(self, node);
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        visit::visit_expr(self, &node.expr);
        let loop_binding = match (node.pat.as_ref(), node.expr.as_ref()) {
            (Pat::Ident(binding), Expr::MethodCall(call))
                if ident_eq(&call.method, "iter") && call.args.is_empty() =>
            {
                receiver_ident(&call.receiver).and_then(|receiver| {
                    contains_ident(&self.address_vec_params, &receiver)
                        .then(|| binding.ident.to_string())
                })
            }
            _ => None,
        };
        let previous = self.snapshot_scope();
        for name in pattern_names(&node.pat) {
            self.shadow_name(&name);
        }
        if let Some(binding) = loop_binding {
            self.address_params.push(binding);
        }
        visit::visit_pat(self, &node.pat);
        visit::visit_block(self, &node.body);
        self.restore_scope(previous);
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        visit::visit_expr(self, &node.expr);
        let option_address = receiver_ident(&node.expr)
            .is_some_and(|name| contains_ident(&self.address_option_params, &name));

        for arm in &node.arms {
            let previous = self.snapshot_scope();
            for name in pattern_names(&arm.pat) {
                self.shadow_name(&name);
            }
            if option_address {
                if let Some(binding) = option_address_binding(&arm.pat) {
                    self.address_params.push(binding);
                }
            }
            visit::visit_pat(self, &arm.pat);
            if let Some((_, guard)) = &arm.guard {
                visit::visit_expr(self, guard);
            }
            visit::visit_expr(self, &arm.body);
            self.restore_scope(previous);
        }
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        if let Some(operands) = let_chain_operands(&node.cond) {
            // #360: each `&&` operand sees only the bindings introduced by the
            // `let` operands before it. The then-branch sees all of them; the
            // else-branch runs in the scope from before the `if`.
            let previous = self.snapshot_scope();
            self.visit_let_chain_operands(&operands);
            visit::visit_block(self, &node.then_branch);
            self.restore_scope(previous);
            if let Some((_, else_expr)) = &node.else_branch {
                visit::visit_expr(self, else_expr);
            }
            return;
        }
        if let Expr::Let(let_expr) = node.cond.as_ref() {
            visit::visit_expr(self, &let_expr.expr);
            let option_address = receiver_ident(&let_expr.expr)
                .is_some_and(|name| contains_ident(&self.address_option_params, &name));
            let previous = self.snapshot_scope();
            for name in pattern_names(&let_expr.pat) {
                self.shadow_name(&name);
            }
            if option_address {
                if let Some(binding) = option_address_binding(&let_expr.pat) {
                    self.address_params.push(binding);
                }
            }
            visit::visit_pat(self, &let_expr.pat);
            visit::visit_block(self, &node.then_branch);
            self.restore_scope(previous);
            if let Some((_, else_expr)) = &node.else_branch {
                visit::visit_expr(self, else_expr);
            }
            return;
        }

        if let Expr::Binary(binary) = node.cond.as_ref() {
            if matches!(binary.op, syn::BinOp::Ne(_))
                && (is_generated_contract_client_method_call(
                    &binary.left,
                    &self.contract_client_vars,
                ) || is_generated_contract_client_method_call(
                    &binary.right,
                    &self.contract_client_vars,
                ))
            {
                self.push_mutant(
                    "CALL-003",
                    binary.span(),
                    "false".to_owned(),
                    "bypass generated contract-client return mismatch check".to_owned(),
                );
            }
        }
        visit::visit_expr_if(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method_name = ident_unraw(&node.method);
        if matches!(
            method_name.as_str(),
            "instance" | "persistent" | "temporary"
        ) && is_direct_env_storage_receiver(&node.receiver, &self.env_params)
        {
            let original = method_name.as_str();
            if let Some(receiver) = source_for_span(self.source, node.receiver.span()) {
                for alternate in ["instance", "persistent", "temporary"]
                    .into_iter()
                    .filter(|candidate| *candidate != original)
                {
                    self.push_mutant(
                        "STORAGE-001",
                        node.span(),
                        format!("{receiver}.{alternate}()"),
                        format!("use {alternate} storage instead of {original}"),
                    );
                }
            }
        }

        // Only mutate a direct env.invoke_contract call with a simple typed
        // Address parameter as its first argument. Avoid arbitrary typed inference.
        if method_name == "invoke_contract"
            && node.args.len() == 3
            && receiver_ident(&node.receiver)
                .is_some_and(|name| contains_ident(&self.env_params, &name))
        {
            if let Some(Expr::Reference(target_ref)) = node.args.first() {
                if let Some(original_target) = receiver_ident(&target_ref.expr) {
                    if contains_ident(&self.address_params, &original_target) {
                        for alternate in self
                            .address_params
                            .iter()
                            .filter(|name| !same_ident(name, &original_target))
                            .cloned()
                            .collect::<Vec<_>>()
                        {
                            self.push_mutant(
                                "CALL-001",
                                target_ref.span(),
                                format!("&{alternate}"),
                                format!(
                                    "invoke contract at {alternate} instead of {original_target}"
                                ),
                            );
                        }
                    }
                }
            }

            // CALL-004: substitute the function symbol only with another
            // method declared by a `#[contractclient]` trait in this file
            // with an identical signature. Names are never invented.
            let typed_target = matches!(node.args.first(), Some(Expr::Reference(target_ref))
                if receiver_ident(&target_ref.expr)
                    .is_some_and(|name| contains_ident(&self.address_params, &name)));
            if typed_target {
                if let Some(symbol_arg) = node.args.iter().nth(1) {
                    if let Some((original, make_replacement)) =
                        invoke_symbol_literal(symbol_arg, &self.env_params)
                    {
                        let return_key = node.turbofish.as_ref().and_then(|turbofish| {
                            turbofish.args.iter().find_map(|arg| match arg {
                                syn::GenericArgument::Type(ty) => {
                                    Some(call_type_key(&self.normalized_type(ty)))
                                }
                                _ => None,
                            })
                        });
                        let original_keys: Vec<String> = self
                            .declared_call_symbols
                            .iter()
                            .filter(|(name, key)| {
                                name == &original
                                    && return_key.as_ref().is_none_or(|expected| {
                                        key.rsplit("->").next() == Some(expected.as_str())
                                    })
                            })
                            .map(|(_, key)| key.clone())
                            .collect();
                        let mut emitted: Vec<String> = Vec::new();
                        for (alternate, key) in self.declared_call_symbols.clone() {
                            if alternate == original
                                || emitted.contains(&alternate)
                                || !original_keys.contains(&key)
                            {
                                continue;
                            }
                            if let Some(replacement) = make_replacement(&alternate) {
                                emitted.push(alternate.clone());
                                self.push_mutant(
                                    "CALL-004",
                                    symbol_arg.span(),
                                    replacement,
                                    format!(
                                        "invoke declared function {alternate} instead of {original}"
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }

        if receiver_ident(&node.receiver)
            .is_some_and(|name| contains_ident(&self.contract_client_vars, &name))
        {
            for argument in &node.args {
                if let Expr::Reference(reference) = argument {
                    if let Some(original) = receiver_ident(&reference.expr) {
                        let candidates = if contains_ident(&self.address_params, &original) {
                            self.address_params
                                .iter()
                                .filter(|name| !same_ident(name, &original))
                                .cloned()
                                .collect::<Vec<_>>()
                        } else if contains_ident(&self.numeric_params, &original) {
                            self.numeric_params
                                .iter()
                                .filter(|name| !same_ident(name, &original))
                                .cloned()
                                .collect::<Vec<_>>()
                        } else {
                            Vec::new()
                        };
                        for alternate in candidates {
                            self.push_mutant(
                                "CALL-002",
                                argument.span(),
                                format!("&{alternate}"),
                                format!(
                                    "pass {alternate} instead of {original} to generated contract client call"
                                ),
                            );
                        }
                    }
                }
            }
        }

        if method_name == "publish" && is_soroban_events_receiver(&node.receiver, &self.env_params)
        {
            self.push_mutant(
                "EVENT-001",
                node.span(),
                "()".to_string(),
                "remove Soroban event publication".to_string(),
            );
        }

        if method_name == "transfer"
            && node.args.len() == 3
            && (is_token_transfer_receiver(&node.receiver, &self.token_client_vars)
                || is_aliased_token_constructor(&node.receiver, &self.sdk_aliases))
        {
            if let Some(replacement) = swapped_transfer_replacement(self.source, node) {
                self.push_mutant(
                    "TOKEN-001",
                    node.span(),
                    replacement,
                    "swap token transfer sender and recipient".to_string(),
                );
            }

            if let Some(original_client) = receiver_ident(&node.receiver) {
                if contains_ident(&self.token_client_vars, &original_client) {
                    for alternate in self
                        .token_client_vars
                        .iter()
                        .filter(|name| !same_ident(name, &original_client))
                        .cloned()
                        .collect::<Vec<_>>()
                    {
                        self.push_mutant(
                            "TOKEN-004",
                            node.receiver.span(),
                            alternate.clone(),
                            format!("use token client {alternate} instead of {original_client}"),
                        );
                    }
                }
            }

            if let Some(amount_arg) = node.args.iter().nth(2) {
                if let Expr::Reference(reference) = amount_arg {
                    if let Some(amount_name) = receiver_ident(&reference.expr) {
                        if contains_ident(&self.numeric_params, &amount_name) {
                            for (replacement, label) in [("&0", "zero"), ("&1", "one")] {
                                self.push_mutant(
                                    "TOKEN-003",
                                    amount_arg.span(),
                                    replacement.to_owned(),
                                    format!("transfer {label} instead of {amount_name}"),
                                );
                            }
                        }
                    }
                }
            }
        }

        if let Some((role_a, role_b)) = allowance_role_labels(&method_name, node.args.len()) {
            if is_token_transfer_receiver(&node.receiver, &self.token_client_vars)
                || is_aliased_token_constructor(&node.receiver, &self.sdk_aliases)
            {
                self.push_allowance_role_swap(node, role_a, role_b);
            }
        }

        if method_name == "extend_ttl"
            && is_ttl_receiver(
                &node.receiver,
                &self.storage_accessor_vars,
                &self.env_params,
            )
        {
            self.push_mutant(
                "TTL-001",
                node.span(),
                "()".to_string(),
                "remove extend_ttl()".to_string(),
            );
            // Instance has two arguments; persistent/temporary keyed storage has three.
            // Change only the lifecycle parameters, not the key or receiver.
            if matches!(node.args.len(), 2 | 3) {
                let args: Vec<_> = node.args.iter().collect();
                let threshold = args[args.len() - 2];
                let target = args[args.len() - 1];
                if source_for_span(self.source, threshold.span())
                    .is_some_and(|value| value.trim() != "0")
                {
                    self.push_mutant(
                        "TTL-002",
                        threshold.span(),
                        "0".to_owned(),
                        "set TTL renewal threshold to zero".to_owned(),
                    );
                }
                if let (Some(threshold_text), Some(target_text)) = (
                    source_for_span(self.source, threshold.span()),
                    source_for_span(self.source, target.span()),
                ) {
                    if threshold_text.trim() != target_text.trim() {
                        self.push_mutant(
                            "TTL-003",
                            target.span(),
                            threshold_text.to_owned(),
                            "shorten TTL extension target to renewal threshold".to_owned(),
                        );
                    }
                }
            }
        }

        if method_name == "require_auth_for_args" && node.args.len() == 1 {
            if let (Some(receiver), Some(env_name)) =
                (receiver_ident(&node.receiver), self.env_params.first())
            {
                if contains_ident(&self.address_params, &receiver) {
                    let replacement = format!("soroban_sdk::Vec::new(&{})", env_name);
                    let Some(arguments) = node.args.first() else {
                        return;
                    };
                    if let Some((start, end, _)) = span_to_offsets(self.source, arguments.span()) {
                        if self.source[start..end] != replacement {
                            self.push_mutant(
                                "AUTH-003",
                                arguments.span(),
                                replacement,
                                format!("authorize an empty argument set for {}", receiver),
                            );
                        }
                    }
                }
            }
        }

        if method_name == "require_auth" && node.args.is_empty() {
            if let Some(kind) = self.lifecycle {
                if let Some(receiver) = receiver_ident(&node.receiver) {
                    if contains_ident(&self.address_params, &receiver) {
                        let operator = match kind {
                            LifecycleKind::Initialization => "AUTH-006",
                            LifecycleKind::Upgrade => "AUTH-007",
                        };
                        let action = match kind {
                            LifecycleKind::Initialization => "initialization",
                            LifecycleKind::Upgrade => "contract upgrade",
                        };
                        self.push_mutant(
                            operator,
                            node.span(),
                            "()".to_owned(),
                            format!(
                                "remove {receiver}.require_auth() authorization in recognized Soroban {action} entrypoint"
                            ),
                        );
                        for alternate in self
                            .address_params
                            .iter()
                            .filter(|name| !same_ident(name, &receiver))
                            .cloned()
                            .collect::<Vec<_>>()
                        {
                            self.push_mutant(
                                operator,
                                node.span(),
                                format!("{alternate}.require_auth()"),
                                format!(
                                    "authenticate {alternate} instead of {receiver} in recognized Soroban {action} entrypoint"
                                ),
                            );
                        }
                    }
                }
            }
        }

        if method_name == "require_auth" && node.args.is_empty() && self.lifecycle.is_none() {
            if let Some(receiver_name) = receiver_ident(&node.receiver) {
                if contains_ident(&self.address_params, &receiver_name) {
                    self.push_mutant(
                        "AUTH-001",
                        node.span(),
                        "()".to_string(),
                        format!("remove {}.require_auth()", receiver_name),
                    );

                    for candidate in self
                        .address_params
                        .iter()
                        .filter(|candidate| !same_ident(candidate, &receiver_name))
                        .cloned()
                        .collect::<Vec<_>>()
                    {
                        self.push_mutant(
                            "AUTH-002",
                            node.span(),
                            format!("{}.require_auth()", candidate),
                            format!("authenticate {} instead of {}", candidate, receiver_name),
                        );
                    }
                }
            }
        }

        self.record_skipped_candidate(node, &method_name);
        visit::visit_expr_method_call(self, node);
    }
}

#[derive(Debug)]
struct BaselineFailure(String);

impl BaselineFailure {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for BaselineFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BaselineFailure {}

#[derive(Debug)]
struct ScoreThresholdFailure {
    actual: f64,
    minimum: f64,
}

impl std::fmt::Display for ScoreThresholdFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "semantic score {:.1}% below minimum {:.1}%",
            self.actual, self.minimum
        )
    }
}

impl std::error::Error for ScoreThresholdFailure {}

fn parse_min_score(value: &str) -> std::result::Result<f64, String> {
    let score = value
        .parse::<f64>()
        .map_err(|_| "score must be a number from 0 to 100".to_owned())?;
    if !score.is_finite() || !(0.0..=100.0).contains(&score) {
        return Err("score must be a finite number from 0 to 100".to_owned());
    }
    Ok(score)
}

fn parse_duration(value: &str) -> std::result::Result<u64, String> {
    if value.starts_with('-') {
        return Err(format!("duration must be positive, got {value}"));
    }

    let (number, multiplier) = match value.chars().last() {
        Some('s') => (&value[..value.len() - 1], 1_u64),
        Some('m') => (&value[..value.len() - 1], 60),
        Some('h') => (&value[..value.len() - 1], 3_600),
        Some('d') => (&value[..value.len() - 1], 86_400),
        _ => (value, 1),
    };

    let amount = number.parse::<u64>().map_err(|_| {
        "duration must be a positive integer with an optional s, m, h, or d suffix".to_owned()
    })?;
    if amount == 0 {
        return Err("duration must be greater than zero".to_owned());
    }
    amount
        .checked_mul(multiplier)
        .ok_or_else(|| "duration is too large".to_owned())
}

fn ensure_min_score(results: &[MutantResult], minimum: Option<f64>) -> Result<()> {
    if let Some(minimum) = minimum {
        let actual = OutcomeCounts::tally(results).score();
        if actual < minimum {
            return Err(ScoreThresholdFailure { actual, minimum }.into());
        }
    }
    Ok(())
}

/// The active selection options, rendered for empty-selection diagnostics.
struct SelectionFilters<'a> {
    package: &'a [String],
    operators: &'a [String],
    excluded_operators: &'a [String],
    production_only: bool,
    exclude_globs: Vec<String>,
    entrypoints_only: bool,
    include_globs: Vec<String>,
    shard: Option<Shard>,
    sample: Option<SampleSpec>,
    file: &'a [String],
    function: &'a [String],
    changed_file: &'a [PathBuf],
    diff_base: Option<&'a str>,
    changed_functions: bool,
}

impl SelectionFilters<'_> {
    fn discovery_filters(&self) -> Vec<String> {
        let mut filters = Vec::new();
        filters.extend(self.package.iter().map(|name| format!("--package {name}")));
        filters.extend(
            self.operators
                .iter()
                .map(|operator| format!("--operator {operator}")),
        );
        filters.extend(
            self.excluded_operators
                .iter()
                .map(|operator| format!("--exclude-operator {operator}")),
        );
        if self.production_only {
            filters.push("--production-only".to_owned());
        }
        filters.extend(self.file.iter().map(|file| format!("--file {file}")));
        filters.extend(
            self.function
                .iter()
                .map(|function| format!("--function {function}")),
        );
        filters.extend(
            self.exclude_globs
                .iter()
                .map(|glob| format!("--exclude-path {glob}")),
        );
        if self.entrypoints_only {
            filters.push("--entrypoints-only".to_owned());
        }
        filters.extend(
            self.include_globs
                .iter()
                .map(|glob| format!("--include-path {glob}")),
        );
        filters
    }

    fn changed_filters(&self) -> Vec<String> {
        let mut filters = Vec::new();
        filters.extend(
            self.changed_file
                .iter()
                .map(|path| format!("--changed-file {}", path.display())),
        );
        if let Some(base) = self.diff_base {
            filters.push(format!("--diff-base {base}"));
        }
        if self.changed_functions {
            filters.push("--changed-functions".to_owned());
        }
        filters
    }

    fn empty_selection(
        &self,
        root: &Path,
        stats: DiscoveryStats,
        after_discovery: usize,
        before_sharding: usize,
    ) -> diagnostics::EmptySelection {
        let discovery_filters = self.discovery_filters();
        let changed_filters = self.changed_filters();
        let shard = self
            .shard
            .map(|value| format!("--shard {}/{}", value.index, value.total));
        let mut filters = discovery_filters.clone();
        filters.extend(changed_filters.iter().cloned());
        filters.extend(
            self.sample
                .map(|value| format!("--sample {} --sample-seed {}", value.count, value.seed)),
        );
        filters.extend(shard.iter().cloned());
        diagnostics::EmptySelection {
            root: root.to_path_buf(),
            filters,
            discovery_filters,
            changed_filters,
            shard,
            files_scanned: stats.files_scanned,
            unparsable_files: stats.unparsable_files,
            candidates: stats.candidates,
            after_discovery,
            // A sample is empty only when its population is, so this count
            // still identifies an empty changed-code selection.
            after_changed: before_sharding,
        }
    }
}

fn main() -> std::process::ExitCode {
    match run_entrypoint() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if error
                .downcast_ref::<diagnostics::JsonDiagnosticsEmitted>()
                .is_none()
            {
                diagnostics::fatal(&error);
            }
            if error.downcast_ref::<BaselineFailure>().is_some() {
                std::process::ExitCode::from(3)
            } else if error.downcast_ref::<ScoreThresholdFailure>().is_some() {
                std::process::ExitCode::from(4)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

// Windows' default main-thread stack is too small for the CLI dispatcher in
// debug builds. Keep errors and panics identical while providing room for it.
#[cfg(windows)]
fn run_entrypoint() -> Result<()> {
    let worker = std::thread::Builder::new()
        .name("soro-mutants-cli".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(run)?;
    worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(not(windows))]
fn run_entrypoint() -> Result<()> {
    run()
}

fn parse_cli(args: Vec<OsString>) -> Cli {
    let mut command = Cli::command();
    if env::var_os("NO_COLOR").is_some() {
        // Apply before parsing so help and argument errors also honor NO_COLOR.
        command = command.color(ColorChoice::Never);
    }
    let matches = command.get_matches_from(args);
    Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
}

fn run() -> Result<()> {
    let args = normalized_args();
    let mut cli = parse_cli(args.clone());
    if let Some(configured) = project_config_args(&args, &cli)? {
        // Config values are injected as ordinary options, so CLI flags that
        // were given explicitly still win.
        cli = parse_cli(configured);
    }

    let mut stdout = output::stdout();
    match cli.command {
        Commands::List {
            path,
            package,
            operator,
            exclude_operator,
            exclude_path,
            follow_includes,
            entrypoints_only,
            production_only,
            include_path,
            shard,
            sample,
            sample_seed,
            file,
            function,
            changed_file,
            diff_base,
            changed_functions,
            json,
            count_only,
            explain_skipped,
            output,
            diagnostics: diagnostic_format,
        } => {
            let operator = normalize_selectors(operator);
            let exclude_operator = normalize_selectors(exclude_operator);
            validate_operator_selection(&operator, &exclude_operator)?;
            let file = normalize_selectors(file);
            let function = normalize_selectors(function);
            let sample = SampleSpec::from_options(sample, sample_seed);
            let json_diagnostics = diagnostic_format == DiagnosticsFormat::Json;
            let requested_path = path.clone();
            let outcome = (|| -> Result<()> {
                let root = path
                    .canonicalize()
                    .with_context(|| format!("cannot resolve {}", path.display()))?;
                let package_dirs = PackageSelection::new(&root, &package).resolve()?;
                let selection_filters = SelectionFilters {
                    entrypoints_only,
                    package: &package,
                    operators: &operator,
                    excluded_operators: &exclude_operator,
                    production_only,
                    exclude_globs: exclude_path
                        .iter()
                        .map(|glob| glob.glob().to_string())
                        .collect(),
                    include_globs: include_path
                        .iter()
                        .map(|glob| glob.glob().to_string())
                        .collect(),
                    shard,
                    sample,
                    file: &file,
                    function: &function,
                    changed_file: &changed_file,
                    diff_base: diff_base.as_deref(),
                    changed_functions,
                };
                let Discovery {
                    mutants,
                    suppressed,
                    mut stats,
                } = discover_mutants_with_options(
                    &root,
                    package_dirs.as_deref(),
                    None,
                    &file,
                    &function,
                    &exclusion_set(exclude_path)?,
                    DiscoveryOptions {
                        follow_includes,
                        entrypoints_only,
                        production_only,
                        operators: &operator,
                        excluded_operators: &exclude_operator,
                    },
                )?;
                let included = inclusion_set(&include_path)?;
                if let Some(included) = &included {
                    stats.skipped.retain(|candidate| {
                        included.is_match(normalized_report_path(&candidate.file))
                    });
                }
                let skipped = std::mem::take(&mut stats.skipped);
                let mutants = retain_included(mutants, included.as_ref());
                let after_discovery = mutants.len();
                let mutants = filter_changed_mutants(
                    &root,
                    mutants,
                    &changed_file,
                    diff_base.as_deref(),
                    changed_functions,
                )?;
                let (mutants, sampling) = select_sample(mutants, sample);
                let after_changed = mutants.len();
                let mutants = select_shard(mutants, shard);
                let counts = discovery_counts(stats.candidates, &suppressed, mutants.len());
                let selection =
                    selection_filters.empty_selection(&root, stats, after_discovery, after_changed);
                if json_diagnostics {
                    diagnostics::emit_json_report(&diagnostics::discovery_diagnostics(
                        &selection,
                        mutants.is_empty(),
                    ))?;
                } else if mutants.is_empty() {
                    diagnostics::report_empty_selection(&selection);
                }
                let mut selection_metadata = SelectionMetadata::capture(
                    single_selector(&operator).as_deref().or_else(|| {
                        (!exclude_operator.is_empty() || production_only || operator.len() > 1)
                            .then_some("profile")
                    }),
                    &file,
                    &function,
                    shard,
                    sampling.clone(),
                    &package,
                    diff_base.as_deref(),
                    changed_functions,
                    &selection_filters.exclude_globs,
                );
                if let Some(metadata) = &mut selection_metadata {
                    metadata.operator_filter = single_selector(&operator);
                    metadata.operator_filters = operator.clone();
                    metadata.excluded_operators = exclude_operator.clone();
                    metadata.production_only = production_only;
                }
                let mut report = report_writer(output.as_deref())?;
                if count_only {
                    writeln!(report, "{}", mutants.len())?;
                } else if json {
                    writeln!(
                        report,
                        "{}",
                        serde_json::to_string_pretty(&ListReport {
                            discovery_counts: Some(counts),
                            suppression: (!suppressed.is_empty()).then_some(SuppressionSummary {
                                count: suppressed.len(),
                                details: &suppressed,
                            }),
                            skipped: explain_skipped.then(|| SkippedReport::new(&skipped)),
                            ..list_report(&mutants, selection_metadata,)
                        })?
                    )?;
                } else {
                    print_mutants(&mut report, &mutants)?;
                    if let Some(sampling) = &sampling {
                        writeln!(report, "Sample: {}", sampling.summary())?;
                    }
                    print_suppression_summary(&mut report, &suppressed)?;
                    if explain_skipped {
                        print_skipped(&mut report, &skipped)?;
                    }
                }
                Ok(())
            })();
            match outcome {
                Ok(()) => {}
                Err(error) if json_diagnostics => {
                    diagnostics::emit_json_report(&diagnostics::fatal_discovery_diagnostics(
                        &error,
                        &requested_path,
                    ))?;
                    return Err(diagnostics::JsonDiagnosticsEmitted.into());
                }
                Err(error) => return Err(error),
            }
        }
        Commands::PreviewStdin {
            filename,
            operator,
            function,
            json,
            count_only,
        } => {
            let Discovery {
                mutants,
                suppressed,
                stats,
            } = discover_stdin_source(
                io::stdin().lock(),
                &filename,
                operator.as_deref(),
                function.as_deref(),
            )?;
            if mutants.is_empty() {
                let filters: Vec<String> = [("--operator", &operator), ("--function", &function)]
                    .into_iter()
                    .filter_map(|(flag, value)| {
                        value.as_ref().map(|value| format!("{flag} {value}"))
                    })
                    .collect();
                diagnostics::report_empty_selection(&diagnostics::EmptySelection {
                    root: filename,
                    discovery_filters: filters.clone(),
                    filters,
                    files_scanned: stats.files_scanned,
                    candidates: stats.candidates,
                    ..diagnostics::EmptySelection::default()
                });
            }
            write_list_report(
                &mut stdout,
                &mutants,
                &suppressed,
                SelectionMetadata::capture(
                    operator.as_deref(),
                    &[],
                    &function.into_iter().collect::<Vec<_>>(),
                    None,
                    None,
                    &[],
                    None,
                    false,
                    &[],
                ),
                json,
                count_only,
            )?;
        }
        Commands::Test {
            path,
            package,
            operator,
            exclude_operator,
            exclude_path,
            follow_includes,
            entrypoints_only,
            production_only,
            include_path,
            shard,
            sample,
            sample_seed,
            file,
            function,
            changed_file,
            diff_base,
            changed_functions,
            test_dir,
            target_dir,
            scratch_dir,
            failure_log_dir,
            test_command,
            compile_command,
            runner,
            timeout,
            compile_timeout,
            test_timeout,
            run_budget,
            jobs,
            fail_fast,
            test_retries,
            timing,
            json,
            json_baseline_failure,
            markdown,
            html,
            sarif,
            csv,
            junit,
            github_annotations,
            github_summary,
            markdown_survivor_limit,
            source_link_base,
            annotation_level,
            annotation_limit,
            min_score,
            output,
            no_progress,
            resume,
            progress_file,
            cache,
            no_cache,
            clear_cache,
            cache_max_age,
            cache_max_entries,
            cache_prune_dry_run,
        } => {
            if cache_max_entries == Some(0) {
                bail!("--cache-max-entries must be greater than zero");
            }
            if cache_prune_dry_run && cache_max_age.is_none() && cache_max_entries.is_none() {
                bail!("--cache-prune-dry-run requires --cache-max-age or --cache-max-entries");
            }
            if cache_prune_dry_run && (!cache || no_cache || clear_cache) {
                bail!("--cache-prune-dry-run requires --cache and cannot be combined with --clear-cache");
            }
            let operator = normalize_selectors(operator);
            let exclude_operator = normalize_selectors(exclude_operator);
            validate_operator_selection(&operator, &exclude_operator)?;
            let operator_identity =
                selection_identity(&operator, &exclude_operator, production_only);
            if (markdown_survivor_limit.is_some() || source_link_base.is_some())
                && !(markdown || github_summary)
            {
                bail!("--markdown-survivor-limit and --source-link-base require --markdown or --github-summary");
            }
            let markdown_options = MarkdownOptions {
                survivor_limit: markdown_survivor_limit,
                source_link_base,
            };
            let annotation_level = annotation_level.unwrap_or_default();
            let file = normalize_selectors(file);
            let function = normalize_selectors(function);
            let sample = SampleSpec::from_options(sample, sample_seed);
            let baseline_timeout_source = if test_timeout.is_some() {
                "--test-timeout"
            } else {
                "--timeout"
            };
            let compile_timeout_source = if compile_timeout.is_some() {
                "--compile-timeout"
            } else {
                "--timeout"
            };
            let timeouts = Timeouts::resolve(timeout, compile_timeout, test_timeout);
            // #320: validate the explicit compile gate up front, with the
            // same shell-command rules as --test-command, so a bad value
            // fails before discovery, cache, or scratch state is touched.
            let compile_command = validate_compile_command(compile_command.as_deref())?;
            let retries = test_retries.unwrap_or(0);
            let mut test_command = resolve_runner_command(runner, &test_command)?;
            let root = path
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            if !package.is_empty() {
                validate_package_scope(&package, &test_command, &root, test_dir.as_deref())?;
                if let Some(gate) = compile_command.as_deref() {
                    validate_package_scope(&package, gate, &root, test_dir.as_deref())?;
                }
                // #183: validate package names before they become shell words.
                let package_words = command::package_words(&package)?;
                if runner == Runner::Nextest && test_command == "cargo nextest run" {
                    test_command = format!("cargo nextest run {package_words}");
                } else if runner == Runner::CargoTest && test_command == "cargo test -q" {
                    test_command = format!("cargo test -q {package_words}");
                }
            }
            let mut metadata = RunMetadata::capture(
                &test_command,
                compile_command.as_deref(),
                timeouts,
                None,
                &file,
                &function,
                shard,
            );
            metadata.operator_filter = single_selector(&operator);
            metadata.operator_filters = operator.clone();
            metadata.excluded_operators = exclude_operator.clone();
            metadata.production_only = production_only;
            let scratch_root = resolve_scratch_root(&root, scratch_dir.as_deref())?;
            let failure_log_dir = resolve_failure_log_dir(&root, failure_log_dir.as_deref())?;
            if scratch_dir.is_some() {
                metadata.scratch_dir = Some(scratch_root.display().to_string());
            }

            let discovery_started = Instant::now();
            let package_dirs = PackageSelection::new(&root, &package).resolve()?;
            let exclude_globs = exclude_path
                .iter()
                .map(|glob| glob.glob().to_string())
                .collect::<Vec<_>>();
            metadata.packages = package.clone();
            metadata.diff_base = diff_base.clone();
            metadata.changed_functions = changed_functions;
            metadata.excluded_paths = exclude_globs.clone();
            let selection_filters = SelectionFilters {
                package: &package,
                operators: &operator,
                excluded_operators: &exclude_operator,
                production_only,
                exclude_globs: exclude_globs.clone(),
                entrypoints_only,
                include_globs: include_path
                    .iter()
                    .map(|glob| glob.glob().to_string())
                    .collect(),
                shard,
                sample,
                file: &file,
                function: &function,
                changed_file: &changed_file,
                diff_base: diff_base.as_deref(),
                changed_functions,
            };
            let Discovery {
                mutants,
                suppressed,
                stats,
            } = discover_mutants_with_options(
                &root,
                package_dirs.as_deref(),
                None,
                &file,
                &function,
                &exclusion_set(exclude_path)?,
                DiscoveryOptions {
                    follow_includes,
                    entrypoints_only,
                    production_only,
                    operators: &operator,
                    excluded_operators: &exclude_operator,
                },
            )?;
            let mutants = retain_included(mutants, inclusion_set(&include_path)?.as_ref());
            let after_discovery = mutants.len();
            let mutants = filter_changed_mutants(
                &root,
                mutants,
                &changed_file,
                diff_base.as_deref(),
                changed_functions,
            )?;
            let (mutants, sampling) = select_sample(mutants, sample);
            let before_sharding = mutants.len();
            let mutants = select_shard(mutants, shard);
            metadata.sampling = sampling;
            metadata.discovery_counts = Some(discovery_counts(
                stats.candidates,
                &suppressed,
                mutants.len(),
            ));
            let discovery_ms = duration_ms(discovery_started.elapsed());
            if timing {
                metadata.timing = Some(RunTiming {
                    discovery_ms,
                    ..RunTiming::default()
                });
            }
            if mutants.is_empty() {
                diagnostics::report_empty_selection(&selection_filters.empty_selection(
                    &root,
                    stats,
                    after_discovery,
                    before_sharding,
                ));
            }
            if !mutants.is_empty() && runner == Runner::Nextest {
                ensure_nextest_available()?;
            }
            let mut report = report_writer(output.as_deref())?;
            if mutants.is_empty() {
                if json {
                    writeln!(
                        report,
                        "{}",
                        serde_json::to_string_pretty(&TestReport {
                            suppression: (!suppressed.is_empty()).then_some(SuppressionSummary {
                                count: suppressed.len(),
                                details: &suppressed,
                            }),
                            ..test_report_with_metadata(&[], &metadata)
                        })?
                    )?;
                } else if markdown {
                    print_markdown_report(
                        &mut report,
                        &[],
                        metadata.sampling.as_ref(),
                        &markdown_options,
                    )?;
                } else if html {
                    print_html_report(&mut report, &[], metadata.sampling.as_ref())?;
                } else if sarif {
                    print_sarif_report(&mut report, &[], metadata.sampling.as_ref())?;
                } else if csv {
                    print_csv_report(&mut report, &[], false)?;
                } else if junit {
                    print_junit_report(&mut report, &[], metadata.sampling.as_ref(), false)?;
                } else {
                    if let Some(run_timing) = metadata.timing {
                        writeln!(
                            report,
                            "Timing: discovery={}ms baseline=0ms mutants=0ms compile=0ms test=0ms",
                            run_timing.discovery_ms
                        )?;
                    }
                    writeln!(report, "No matching Soroban semantic mutants found.")?;
                }
                if !suppressed.is_empty() && !json {
                    print_suppression_summary(&mut std::io::stderr(), &suppressed)?;
                }
                if github_annotations {
                    print_github_annotations(
                        &mut std::io::stderr(),
                        &[],
                        annotation_level,
                        annotation_limit,
                    )?;
                }
                if github_summary {
                    append_github_summary(
                        &[],
                        metadata.sampling.as_ref(),
                        &markdown_options,
                        false,
                    )?;
                }
                ensure_min_score(&[], min_score)?;
                return Ok(());
            }

            validate_scratch_root_writable(&scratch_root)?;

            let cache_base = target_dir_base(&root, target_dir.as_deref());
            let (baseline_target_dir, mutant_target_root) =
                target_dirs(&root, target_dir.as_deref());
            let parallel_mutant_root = parallel_target_root(&root, target_dir.as_deref());

            let source_hash = compute_source_hash(&root, package_dirs.as_deref())?;
            // The result cache is intentionally more conservative than the
            // build cache: path dependencies outside a selected package can
            // still affect outcomes, so hash the full workspace as well.
            let workspace_source_hash = compute_source_hash(&root, None)?;
            let current_identity = CacheIdentity {
                workspace_root: root.clone(),
                source_hash: source_hash.clone(),
                test_command: test_command.clone(),
                compile_command: compile_command.clone(),
                rustc_version: tool_version("rustc"),
                cargo_version: tool_version("cargo"),
                packages: package.clone(),
                operator: operator_identity.clone(),
            };
            let result_identity = ResultCacheIdentity {
                workspace_root: root.display().to_string(),
                source_hash,
                workspace_source_hash,
                lockfile_hash: lockfile_hash(&root),
                toolchain_file_hash: toolchain_file_hash(&root),
                cargo_config_hash: cargo_config_hash(&root),
                test_command: test_command.clone(),
                compile_command: compile_command.clone(),
                rustc_version: current_identity.rustc_version.clone(),
                cargo_version: current_identity.cargo_version.clone(),
                packages: package.clone(),
                operator: operator_identity.clone(),
                file: file.clone(),
                function: function.clone(),
                test_dir: test_dir.as_ref().map(|dir| dir.display().to_string()),
                exclude_globs,
                follow_includes,
                entrypoints_only,
                include_globs: include_path
                    .iter()
                    .map(|glob| glob.glob().to_string())
                    .collect(),
                shard: shard.map(|value| format!("{}/{}", value.index, value.total)),
                sample: sample.map(|value| format!("{}@{}", value.count, value.seed)),
                changed_file: changed_file
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
                diff_base: diff_base.clone(),
                changed_functions,
                jobs: usize::from(jobs),
                scratch_dir: scratch_dir
                    .as_ref()
                    .map(|_| scratch_root.display().to_string()),
                execution_env_hash: execution_env_hash(),
                compile_timeout_seconds: timeouts.compile,
                test_timeout_seconds: timeouts.test,
                test_retries: retries,
            };

            // A preview must not acquire locks, clear caches, or initialize Cargo state.
            if cache_prune_dry_run {
                let cache_file = ResultCache::path_in(&cache_base);
                let result_cache = open_result_cache(&cache_file, result_identity)?;
                return report_cache_prune(
                    &mut report,
                    &result_cache,
                    &cache_file,
                    CacheRetention {
                        max_age_seconds: cache_max_age,
                        max_entries: cache_max_entries,
                    },
                );
            }

            let progress_path = progress_file.unwrap_or_else(|| cache_base.join("progress.json"));
            // Acquired before any progress or cache state is touched so two
            // runs sharing this path fail loudly instead of overwriting it.
            let _progress_lock = ProgressLock::acquire(&progress_path)?;

            validate_and_isolate_cache(
                &cache_base,
                &baseline_target_dir,
                &mutant_target_root,
                &parallel_mutant_root,
                &current_identity,
            )?;

            let cache_file = ResultCache::path_in(&cache_base);
            if clear_cache && cache_file.exists() {
                pathguard::require_owned_cache_path(&cache_file, &cache_base)?;
                fs::remove_file(&cache_file).with_context(|| {
                    format!("cannot clear result cache at {}", cache_file.display())
                })?;
                diagnostics::note(&format!(
                    "cleared persistent result cache at {}",
                    cache_file.display()
                ));
            }
            let build_script = cache && !no_cache && workspace_has_build_scripts(&root);
            if build_script {
                diagnostics::warning(
                    "result cache disabled: build script external inputs are not tracked",
                );
            }
            let path_dependencies =
                cache && !no_cache && workspace_may_have_path_dependencies(&root);
            if path_dependencies {
                diagnostics::warning("result cache disabled: path dependencies or their external inputs cannot be safely tracked");
            }
            let cache_enabled = cache && !no_cache && !build_script && !path_dependencies;
            let mut result_cache = if cache_enabled {
                diagnostics::note(&format!(
                    "persistent result cache enabled at {}",
                    cache_file.display()
                ));
                Some(open_result_cache(&cache_file, result_identity)?)
            } else {
                if no_cache {
                    diagnostics::note("persistent result cache disabled");
                }
                None
            };

            let retention = CacheRetention {
                max_age_seconds: cache_max_age,
                max_entries: cache_max_entries,
            };
            if let Some(result_cache) = &mut result_cache {
                result_cache.set_retention(cache_max_age, cache_max_entries);
            }
            if let Some(result_cache) = result_cache.as_mut().filter(|_| retention.is_active()) {
                let plan = plan_cache_prune(result_cache, &cache_file, retention);
                if plan.expired {
                    apply_cache_prune(result_cache, &plan);
                    diagnostics::warning(&format!(
                        "result cache expired: discarded {} stored outcome(s) older than {}s at {}",
                        plan.total,
                        retention.max_age_seconds.unwrap_or_default(),
                        cache_file.display()
                    ));
                } else if plan.evict > 0 {
                    apply_cache_prune(result_cache, &plan);
                    diagnostics::note(&format!(
                        "result cache pruned: removed {} of {} stored outcome(s), keeping the newest {}",
                        plan.evict,
                        plan.total,
                        plan.total - plan.evict
                    ));
                }
                if plan.expired || plan.evict > 0 {
                    result_cache.save()?;
                }
            }

            let mut progress = if resume {
                load_and_validate_progress(&progress_path, &current_identity)?
            } else {
                let prog = RunProgress::new(current_identity);
                save_progress_atomic(&progress_path, &prog)?;
                prog
            };
            let mut cache_hits = 0usize;
            let mut cache_misses = 0usize;

            let test_cwd = test_dir
                .as_deref()
                .map(|dir| root.join(dir))
                .unwrap_or_else(|| root.clone());
            let text_progress =
                !json && !markdown && !html && !sarif && !csv && !junit && !no_progress;
            // #320 baseline/test parity: an explicit compile gate must pass
            // on the clean checkout, in the same working directory and with
            // the baseline cache, before it can classify any mutant. A gate
            // that is broken for unrelated reasons therefore aborts as a
            // baseline failure instead of marking every mutant UNVIABLE.
            // The inferred gate keeps its historical behavior and is not
            // re-run here; the baseline test command already compiles.
            let baseline_started = Instant::now();
            if let Some(compile_command) = compile_command.as_deref() {
                if text_progress {
                    writeln!(
                        report,
                        "Baseline compile: {}",
                        redact_environment_secrets(compile_command)
                    )?;
                }
                let compile_execution = run_process_detailed(
                    &test_cwd,
                    compile_command,
                    timeouts.compile,
                    &baseline_target_dir,
                )?;
                if compile_execution.result != ProcessResult::Passed {
                    if let Some(dir) = failure_log_dir.as_deref() {
                        write_failure_log(
                            dir,
                            "baseline",
                            "compile",
                            compile_command,
                            &compile_execution,
                        )?;
                    }
                }
                if json_baseline_failure && compile_execution.result != ProcessResult::Passed {
                    let failure = match compile_execution.result {
                        ProcessResult::Failed => {
                            serde_json::json!({"schema_version": REPORT_SCHEMA_VERSION, "phase": "baseline_compile", "status": "failed", "classification": compile_execution.failure_kind.unwrap_or(ProcessFailureKind::Compile).label(), "exit_code": compile_execution.exit_code})
                        }
                        ProcessResult::Timeout => {
                            serde_json::json!({"schema_version": REPORT_SCHEMA_VERSION, "phase": "baseline_compile", "status": "failed", "classification": "timeout", "timeout_seconds": timeouts.compile})
                        }
                        ProcessResult::Passed => unreachable!(),
                    };
                    writeln!(report, "{}", serde_json::to_string_pretty(&failure)?)?;
                }
                match compile_execution.result {
                    ProcessResult::Passed => {}
                    ProcessResult::Failed => {
                        return Err(baseline_execution_failure(
                            "baseline compile",
                            &test_cwd,
                            compile_command,
                            &compile_execution,
                        )
                        .into());
                    }
                    ProcessResult::Timeout => {
                        return Err(BaselineFailure::new(format!(
                            "baseline compile timed out after {}s (effective timeout from {}) in {} using `{}`; mutation results were not created",
                            timeouts.compile,
                            compile_timeout_source,
                            test_cwd.display(),
                            redact_environment_secrets(compile_command)
                        ))
                        .into());
                    }
                }
            }
            if text_progress {
                writeln!(
                    report,
                    "Baseline: {}",
                    redact_environment_secrets(&test_command)
                )?;
            }
            let baseline_execution = run_process_detailed(
                &test_cwd,
                &test_command,
                timeouts.test,
                &baseline_target_dir,
            )?;
            let baseline_ms = duration_ms(baseline_started.elapsed());
            if baseline_execution.result != ProcessResult::Passed {
                if let Some(dir) = failure_log_dir.as_deref() {
                    write_failure_log(dir, "baseline", "test", &test_command, &baseline_execution)?;
                }
            }
            match baseline_execution.result {
                ProcessResult::Passed => {
                    if text_progress {
                        writeln!(report, "Baseline PASS\n")?;
                    }
                }
                ProcessResult::Failed => {
                    let kind = baseline_execution
                        .failure_kind
                        .unwrap_or(ProcessFailureKind::Test);
                    if json_baseline_failure {
                        let failure = serde_json::json!({
                            "schema_version": REPORT_SCHEMA_VERSION,
                            "phase": "baseline",
                            "status": "failed",
                            "classification": kind.label(),
                            "exit_code": baseline_execution.exit_code
                        });
                        writeln!(report, "{}", serde_json::to_string_pretty(&failure)?)?;
                    }
                    return Err(baseline_execution_failure(
                        "baseline tests",
                        &test_cwd,
                        &test_command,
                        &baseline_execution,
                    )
                    .into());
                }
                ProcessResult::Timeout => {
                    if json_baseline_failure {
                        let failure = serde_json::json!({
                            "schema_version": REPORT_SCHEMA_VERSION,
                            "phase": "baseline",
                            "status": "failed",
                            "classification": "timeout",
                            "timeout_seconds": timeouts.test
                        });
                        writeln!(report, "{}", serde_json::to_string_pretty(&failure)?)?;
                    }
                    return Err(BaselineFailure::new(format!(
                        "baseline tests timed out after {}s (effective timeout from {}) in {} using `{}`; mutation results were not created",
                        timeouts.test,
                        baseline_timeout_source,
                        test_cwd.display(),
                        redact_environment_secrets(&test_command)
                    ))
                    .into());
                }
            }
            let mutant_phase_started = Instant::now();
            let mut outcome_slots: Vec<Option<Outcome>> = vec![None; mutants.len()];
            let mut timing_slots: Vec<Option<MutantTiming>> = vec![None; mutants.len()];
            let mut phase_slots: Vec<Option<TimeoutPhase>> = vec![None; mutants.len()];
            let mut reason_slots: Vec<Option<String>> = vec![None; mutants.len()];
            let mut retry_slots: Vec<Option<RetryMetadata>> = vec![None; mutants.len()];
            let mut pending_mutants = Vec::new();
            let mut pending_indices = Vec::new();

            for (index, mutant) in mutants.iter().enumerate() {
                if let Some(completed) = progress
                    .find_completed(mutant)
                    .filter(|entry| retries == 0 && is_cacheable(&entry.outcome))
                {
                    if text_progress {
                        writeln!(
                            report,
                            "{:<10} {:<8} {}:{} {} (resumed)",
                            outcome_label(&completed.outcome),
                            mutant.operator,
                            mutant.file.display(),
                            mutant.span.line,
                            mutant.description
                        )?;
                    }
                    outcome_slots[index] = Some(completed.outcome);
                } else if let Some(result_cache) = &result_cache {
                    if let Some(completed) = result_cache
                        .find(mutant)
                        .filter(|entry| retries == 0 && is_cacheable(&entry.outcome))
                    {
                        cache_hits += 1;
                        if text_progress {
                            writeln!(
                                report,
                                "{:<10} {:<8} {}:{} {} (cache hit)",
                                outcome_label(&completed.outcome),
                                mutant.operator,
                                mutant.file.display(),
                                mutant.span.line,
                                mutant.description
                            )?;
                        }
                        outcome_slots[index] = Some(completed.outcome);
                    } else {
                        cache_misses += 1;
                        if text_progress {
                            writeln!(
                                report,
                                "cache miss  {:<8} {}:{} {}",
                                mutant.operator,
                                mutant.file.display(),
                                mutant.span.line,
                                mutant.description
                            )?;
                        }
                        pending_indices.push(index);
                        pending_mutants.push(mutant.clone());
                    }
                } else {
                    pending_indices.push(index);
                    pending_mutants.push(mutant.clone());
                }
            }

            if fail_fast
                && outcome_slots
                    .iter()
                    .any(|slot| matches!(slot, Some(Outcome::Survived)))
            {
                // A resumed or cached survivor already ends the run: stop
                // scheduling before any pending mutant executes.
                pending_indices.clear();
                pending_mutants.clear();
            }

            let pending_executions = execute_mutants(
                &root,
                &pending_mutants,
                &ExecutionSettings {
                    test_dir: test_dir.as_deref(),
                    test_command: &test_command,
                    failure_log_dir: failure_log_dir.as_deref(),
                    compile_command: compile_command.as_deref(),
                    timeouts,
                    target_dir: target_dir.as_deref(),
                    scratch_root: &scratch_root,
                    jobs: usize::from(jobs),
                    timing,
                    run_budget,
                    fail_fast,
                    retries,
                },
                &mut |mutant, outcome| {
                    if text_progress {
                        writeln!(
                            report,
                            "{:<10} {:<8} {}:{} {}",
                            outcome_label(outcome),
                            mutant.operator,
                            mutant.file.display(),
                            mutant.span.line,
                            mutant.description
                        )?;
                    }
                    if retries == 0 && is_cacheable(outcome) {
                        progress.record_completed(mutant, *outcome);
                        save_progress_atomic(&progress_path, &progress)?;
                    }
                    if let Some(result_cache) = &mut result_cache {
                        if retries == 0 && is_cacheable(outcome) {
                            result_cache.record(mutant, *outcome);
                        }
                        result_cache.save()?;
                    }
                    Ok(())
                },
            )?;

            for (pending_pos, execution) in pending_executions.into_iter().enumerate() {
                let index = pending_indices[pending_pos];
                if let Some(execution) = execution {
                    outcome_slots[index] = Some(execution.outcome);
                    timing_slots[index] = execution.timing;
                    phase_slots[index] = execution.timeout_phase;
                    reason_slots[index] = execution.failure_reason;
                    retry_slots[index] = execution.retry;
                }
            }

            let unfinished = outcome_slots.iter().filter(|x| x.is_none()).count();
            let budget_stopped = unfinished > 0
                && run_budget.is_some()
                && !(fail_fast
                    && outcome_slots
                        .iter()
                        .flatten()
                        .any(|x| matches!(x, Outcome::Survived)));
            if budget_stopped {
                diagnostics::warning(&format!(
                    "run budget reached: {unfinished} mutant(s) were not executed"
                ));
            }
            if !fail_fast && run_budget.is_none() && outcome_slots.iter().any(Option::is_none) {
                bail!("mutation execution ended without an outcome");
            }
            let stop_reason = if budget_stopped {
                "run budget reached"
            } else {
                "stopped after first surviving mutant"
            };
            let total_mutants = outcome_slots.len();
            let partial_run = outcome_slots.iter().any(Option::is_none);
            let results = mutants
                .into_iter()
                .zip(outcome_slots)
                .zip(timing_slots)
                .zip(phase_slots)
                .zip(reason_slots)
                .zip(retry_slots)
                .filter_map(
                    |(
                        ((((mutant, outcome), mutant_timing), timeout_phase), failure_reason),
                        retry,
                    )| {
                        outcome.map(|outcome| MutantResult {
                            mutant,
                            outcome,
                            timing: mutant_timing,
                            timeout_phase,
                            failure_reason,
                            retry,
                        })
                    },
                )
                .collect::<Vec<_>>();
            let executed_mutants = results.len();
            let mutant_wall_ms = duration_ms(mutant_phase_started.elapsed());

            if timing {
                let compile_ms = results.iter().fold(0u64, |total, result| {
                    total.saturating_add(
                        result
                            .timing
                            .and_then(|value| value.compile_ms)
                            .unwrap_or(0),
                    )
                });
                let test_ms = results.iter().fold(0u64, |total, result| {
                    total.saturating_add(result.timing.and_then(|value| value.test_ms).unwrap_or(0))
                });
                metadata.timing = Some(RunTiming {
                    discovery_ms,
                    baseline_ms,
                    mutant_wall_ms,
                    compile_ms,
                    test_ms,
                });
            }

            if let Some(result_cache) = &mut result_cache {
                result_cache.save()?;
                diagnostics::note(&format!(
                    "result cache: {cache_hits} hit(s), {cache_misses} miss(es), {} stored",
                    result_cache.len()
                ));
            }

            if json {
                writeln!(
                    report,
                    "{}",
                    serde_json::to_string_pretty(&TestReport {
                        suppression: (!suppressed.is_empty()).then_some(SuppressionSummary {
                            count: suppressed.len(),
                            details: &suppressed,
                        }),
                        partial: partial_run.then_some(true),
                        ..test_report_with_metadata(&results, &metadata)
                    })?
                )?;
            } else if markdown {
                if partial_run {
                    writeln!(
                        report,
                        "> **Partial run:** score covers executed mutants only.\n"
                    )?;
                }
                print_markdown_report(
                    &mut report,
                    &results,
                    metadata.sampling.as_ref(),
                    &markdown_options,
                )?;
            } else if html {
                if partial_run {
                    let mut buffer = Vec::new();
                    print_html_report(&mut buffer, &results, metadata.sampling.as_ref())?;
                    let html = String::from_utf8(buffer)?;
                    write!(report, "{}", html.replacen("<main class=\"report\">", "<main class=\"report\"><p><strong>Partial run:</strong> score covers executed mutants only.</p>", 1))?;
                } else {
                    print_html_report(&mut report, &results, metadata.sampling.as_ref())?;
                }
            } else if sarif {
                if partial_run {
                    let mut buffer = Vec::new();
                    print_sarif_report(&mut buffer, &results, metadata.sampling.as_ref())?;
                    let mut value: serde_json::Value = serde_json::from_slice(&buffer)?;
                    value["runs"][0]["properties"]["partialRun"] =
                        serde_json::json!({"executed": executed_mutants, "total": total_mutants});
                    writeln!(report, "{}", serde_json::to_string_pretty(&value)?)?;
                } else {
                    print_sarif_report(&mut report, &results, metadata.sampling.as_ref())?;
                }
            } else if csv {
                print_csv_report(&mut report, &results, partial_run)?;
            } else if junit {
                print_junit_report(
                    &mut report,
                    &results,
                    metadata.sampling.as_ref(),
                    partial_run,
                )?;
            } else {
                if let Some(run_timing) = metadata.timing {
                    writeln!(
                        report,
                        "Timing: discovery={}ms baseline={}ms mutants={}ms compile={}ms test={}ms",
                        run_timing.discovery_ms,
                        run_timing.baseline_ms,
                        run_timing.mutant_wall_ms,
                        run_timing.compile_ms,
                        run_timing.test_ms
                    )?;
                }
                if partial_run {
                    writeln!(
                        report,
                        "Partial run: {stop_reason}; executed {executed_mutants} of {total_mutants} mutants; the score covers executed mutants only."
                    )?;
                }
                if budget_stopped {
                    writeln!(report, "  Unfinished: {unfinished} (run budget reached)")?;
                }
                print_summary(&mut report, &results, metadata.sampling.as_ref())?;
                print_suppression_summary(&mut report, &suppressed)?;
            }
            if partial_run && (markdown || html || sarif || csv || junit) {
                diagnostics::note(&format!(
                    "partial run: {stop_reason}; executed {executed_mutants} of {total_mutants} mutants; the score covers executed mutants only"
                ));
            }
            if !suppressed.is_empty() && (markdown || html || sarif || csv || junit) {
                print_suppression_summary(&mut std::io::stderr(), &suppressed)?;
            }
            if github_annotations {
                print_github_annotations(
                    &mut std::io::stderr(),
                    &results,
                    annotation_level,
                    annotation_limit,
                )?;
            }
            if github_summary {
                append_github_summary(
                    &results,
                    metadata.sampling.as_ref(),
                    &markdown_options,
                    partial_run,
                )?;
            }
            ensure_min_score(&results, min_score)?;
        }
        Commands::Clean {
            path,
            target_dir,
            dry_run,
        } => {
            let root = path
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            let paths = clean_generated_state(&root, target_dir.as_deref(), dry_run)?;
            if paths.is_empty() {
                writeln!(stdout, "No Soro Mutants generated state found.")?;
            } else {
                for path in paths {
                    writeln!(
                        stdout,
                        "{} {}",
                        if dry_run { "Would remove" } else { "Removed" },
                        path.display()
                    )?;
                }
            }
        }
        Commands::ValidateCorpus { path } => {
            let count = validate_corpus(&path)?;
            writeln!(
                stdout,
                "Validated {count} corpus entries (schema version 1)."
            )?;
        }
        Commands::BenchmarkMatrix {
            manifest,
            allow_external,
            local_only,
            checkout_dir,
            timeout,
            target,
            json,
            output,
        } => {
            let summary = run_benchmark_matrix(
                &manifest,
                allow_external,
                local_only,
                &checkout_dir,
                timeout,
                target.as_deref(),
            )?;
            let mut report = report_writer(output.as_deref())?;
            if json {
                writeln!(report, "{}", serde_json::to_string_pretty(&summary)?)?;
            } else {
                print_benchmark_markdown(&mut report, &summary)?;
            }
            if summary
                .targets
                .iter()
                .any(|target| target.status == "failed")
            {
                bail!("one or more benchmark targets failed baseline/execution; see the summary above");
            }
        }
        Commands::CheckPlatform { json } => {
            let report = check_platform_policy()?;
            if json {
                writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
            } else {
                print_platform_report(&mut stdout, &report)?;
            }
            if report.status == "unsupported" {
                bail!(
                    "unsupported platform; run `check-platform --json` for per-check remediation"
                );
            }
        }
        Commands::Diff {
            path,
            id,
            package,
            operator,
            exclude_operator,
            exclude_path,
            follow_includes,
            entrypoints_only,
            production_only,
            include_path,
            sample,
            sample_seed,
            shard,
            file,
            function,
            changed_file,
            diff_base,
            changed_functions,
            output,
        } => {
            let operator = normalize_selectors(operator);
            let exclude_operator = normalize_selectors(exclude_operator);
            validate_operator_selection(&operator, &exclude_operator)?;
            let sample = SampleSpec::from_options(sample, sample_seed);
            let file = normalize_selectors(file);
            let function = normalize_selectors(function);
            let root = path
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            let package_dirs = PackageSelection::new(&root, &package).resolve()?;
            let Discovery { mutants, .. } = discover_mutants_with_options(
                &root,
                package_dirs.as_deref(),
                None,
                &file,
                &function,
                &exclusion_set(exclude_path)?,
                DiscoveryOptions {
                    follow_includes,
                    entrypoints_only,
                    production_only,
                    operators: &operator,
                    excluded_operators: &exclude_operator,
                },
            )?;
            let mutants = retain_included(mutants, inclusion_set(&include_path)?.as_ref());
            let mutants = filter_changed_mutants(
                &root,
                mutants,
                &changed_file,
                diff_base.as_deref(),
                changed_functions,
            )?;
            let (mutants, _) = select_sample(mutants, sample);
            let mutants = select_shard(mutants, shard);
            let Some(mutant) = mutants.iter().find(|mutant| mutant.id == id) else {
                bail!(
                    "mutant {id:?} is not in the current selection ({} mutant(s)); IDs depend on the selection flags, so pass the same flags that were given to `list`",
                    mutants.len()
                );
            };
            // Read-only: the diff is built in memory and the source is never written.
            let source = read_rust_source(&root.join(&mutant.file))?;
            let diff = mutant_unified_diff(&source, mutant)?;
            let mut report = report_writer(output.as_deref())?;
            report.write_all(diff.as_bytes())?;
        }
        Commands::Operators { json } => {
            if json {
                writeln!(
                    stdout,
                    "{}",
                    serde_json::to_string_pretty(&OperatorsReport::current())?
                )?;
            } else {
                print_operators(&mut stdout)?;
            }
        }
        Commands::CompletePackages { path } => {
            for name in completion_package_names(&path) {
                writeln!(stdout, "{name}")?;
            }
        }
        Commands::Completions { shell } => {
            stdout.write_all(&completion_script(shell))?;
        }
    }

    // Surface failures that only appear when buffered output is written out.
    stdout.flush().context("cannot write to stdout")?;
    Ok(())
}

const CORPUS_SCHEMA_VERSION: u32 = 1;

#[derive(Deserialize)]
struct CorpusManifest {
    schema_version: u32,
    entries: Vec<CorpusEntry>,
}

#[derive(Deserialize)]
struct CorpusEntry {
    id: String,
    operator: String,
    source_pattern: CorpusSourcePattern,
    mutation: CorpusMutation,
    expectations: CorpusExpectations,
    provenance: CorpusProvenance,
}

#[derive(Deserialize)]
struct CorpusSourcePattern {
    language: String,
    code: String,
}

#[derive(Deserialize)]
struct CorpusMutation {
    original: String,
    replacement: String,
}

#[derive(Deserialize)]
struct CorpusExpectations {
    weak: String,
    strong: String,
}

#[derive(Deserialize)]
struct CorpusProvenance {
    kind: String,
    reference: String,
    #[serde(default)]
    generalized: bool,
    license: Option<String>,
}

fn validate_corpus(path: &Path) -> Result<usize> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("cannot read corpus manifest {}", path.display()))?;
    let manifest: CorpusManifest = serde_json::from_str(&content)
        .with_context(|| format!("invalid corpus manifest JSON at {}", path.display()))?;
    if manifest.schema_version != CORPUS_SCHEMA_VERSION {
        bail!(
            "unsupported corpus schema_version {}; expected {}",
            manifest.schema_version,
            CORPUS_SCHEMA_VERSION
        );
    }
    if manifest.entries.is_empty() {
        bail!("corpus manifest entries must not be empty");
    }
    let mut seen = std::collections::HashSet::new();
    for (index, entry) in manifest.entries.iter().enumerate() {
        let location = format!("entries[{index}]");
        if entry.id.trim().is_empty() {
            bail!("{location}.id must not be empty");
        }
        if !seen.insert(entry.id.as_str()) {
            bail!("{location}.id is duplicate: {}", entry.id);
        }
        let valid_operator = entry
            .operator
            .split_once('-')
            .is_some_and(|(name, number)| {
                !name.is_empty()
                    && name.bytes().all(|byte| byte.is_ascii_uppercase())
                    && number.len() == 3
                    && number.bytes().all(|byte| byte.is_ascii_digit())
            });
        if !valid_operator {
            bail!("{location}.operator must match NAME-000 (uppercase family, three digits)");
        }
        if entry.source_pattern.language != "rust" {
            bail!("{location}.source_pattern.language must be rust");
        }
        for (field, value) in [
            ("source_pattern.code", entry.source_pattern.code.as_str()),
            ("mutation.original", entry.mutation.original.as_str()),
            ("mutation.replacement", entry.mutation.replacement.as_str()),
            ("provenance.kind", entry.provenance.kind.as_str()),
            ("provenance.reference", entry.provenance.reference.as_str()),
        ] {
            if value.trim().is_empty() {
                bail!("{location}.{field} must not be empty");
            }
        }
        let p = &entry.provenance;
        let r = p.reference.as_str();
        match p.kind.as_str() {
            "fixture" | "repository-fixture" | "operator-specification" => {
                if r.starts_with('/')
                    || r.contains(['\\', ':'])
                    || r.split('/').any(|s| s.is_empty() || s == "." || s == "..")
                    || r.chars().any(char::is_control)
                {
                    bail!("{location}.provenance.reference must be a repository-relative path");
                }
            }
            "stellar-documentation"
            | "stellar-ecosystem-issue"
            | "stellar-standards"
            | "generalized-synthetic" => {
                let header = r.strip_prefix("https://").and_then(|s| s.split('/').next());
                if !header.is_some_and(|s| s.contains('.') && !s.contains('@'))
                    || r.chars().any(|s| s.is_whitespace() || s.is_control())
                {
                    bail!("{location}.provenance.reference must be a public HTTPS URL");
                }
                if !p.generalized {
                    bail!("{location}.provenance.generalized must be true for original illustrative snippets");
                }
            }
            _ => bail!("{location}.provenance.kind is unsupported"),
        }
        if p.license
            .as_deref()
            .is_some_and(|license| license != "Apache-2.0")
        {
            bail!("{location}.provenance.license must be Apache-2.0");
        }
        if entry.mutation.original == entry.mutation.replacement {
            bail!("{location}.mutation replacement must differ from original");
        }
        for (field, value) in [
            ("expectations.weak", entry.expectations.weak.as_str()),
            ("expectations.strong", entry.expectations.strong.as_str()),
        ] {
            if !matches!(value, "KILLED" | "SURVIVED" | "UNVIABLE" | "TIMEOUT") {
                bail!("{location}.{field} must be a known mutation outcome");
            }
        }
    }
    Ok(manifest.entries.len())
}

// ---------------------------------------------------------------------------
// Opt-in benchmark matrix. This code path is never used by ordinary `test`
// runs and is deliberately absent from unit CI.
// ---------------------------------------------------------------------------

const BENCHMARK_MANIFEST_VERSION: u32 = 1;

#[derive(Deserialize)]
struct BenchmarkManifest {
    schema_version: u32,
    #[serde(default)]
    description: Option<String>,
    targets: Vec<BenchmarkTarget>,
}

#[derive(Deserialize, Clone)]
struct BenchmarkTarget {
    id: String,
    kind: BenchmarkTargetKind,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    operator: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    function: Option<String>,
    test_command: String,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum BenchmarkTargetKind {
    Local,
    External,
}

#[derive(Serialize)]
struct BenchmarkSummary {
    schema_version: u32,
    generated_by: String,
    notice: String,
    description: Option<String>,
    allow_external: bool,
    local_only: bool,
    checkout_dir: String,
    timeout_seconds: u64,
    rustc_version: Option<String>,
    cargo_version: Option<String>,
    targets: Vec<BenchmarkTargetSummary>,
}

#[derive(Serialize)]
struct BenchmarkTargetSummary {
    id: String,
    kind: BenchmarkTargetKind,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_revision: Option<String>,
    test_command: String,
    baseline: Option<BenchmarkCommandRecord>,
    counts: Option<BenchmarkCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    score_percent: Option<f64>,
    mutants: Vec<BenchmarkMutantRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Serialize)]
struct BenchmarkCounts {
    generated: usize,
    compile_viability_denominator: usize,
    compile_viability_percent: Option<f64>,
    killed: usize,
    survived: usize,
    unviable: usize,
    timeout: usize,
}

#[derive(Serialize)]
struct BenchmarkCommandRecord {
    phase: String,
    command: String,
    exit_code: Option<i32>,
    outcome: String,
    duration_ms: u128,
    cwd: String,
    target_dir: String,
}

#[derive(Serialize)]
struct BenchmarkMutantRecord {
    id: String,
    operator: String,
    file: String,
    line: usize,
    description: String,
    original: String,
    replacement: String,
    outcome: String,
}

#[derive(Deserialize)]
struct BenchmarkTestReport {
    schema_version: u32,
    results: Vec<BenchmarkReportedResult>,
}

#[derive(Deserialize)]
struct BenchmarkReportedResult {
    mutant: BenchmarkReportedMutant,
    outcome: Outcome,
}

#[derive(Deserialize)]
struct BenchmarkReportedMutant {
    id: String,
    operator: String,
    file: PathBuf,
    span: BenchmarkReportedSpan,
    original: String,
    replacement: String,
    description: String,
}

#[derive(Deserialize)]
struct BenchmarkReportedSpan {
    line: usize,
}

fn benchmark_id_is_safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn pinned_revision_is_valid(revision: &str) -> bool {
    (7..=40).contains(&revision.len()) && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn load_benchmark_manifest(path: &Path) -> Result<BenchmarkManifest> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("cannot read benchmark manifest {}", path.display()))?;
    let manifest: BenchmarkManifest = serde_json::from_str(&content)
        .with_context(|| format!("invalid benchmark manifest JSON at {}", path.display()))?;
    if manifest.schema_version != BENCHMARK_MANIFEST_VERSION {
        bail!(
            "unsupported benchmark schema_version {}; expected {}",
            manifest.schema_version,
            BENCHMARK_MANIFEST_VERSION
        );
    }
    if manifest.targets.is_empty() {
        bail!("benchmark manifest targets must not be empty");
    }

    let repo_root = env::current_dir()?.canonicalize()?;
    let mut seen = std::collections::HashSet::new();
    for (index, target) in manifest.targets.iter().enumerate() {
        let location = format!("targets[{index}]");
        if !benchmark_id_is_safe(&target.id) {
            bail!("{location}.id must be 1-64 characters of A-Z, a-z, 0-9, '-' or '_'");
        }
        if !seen.insert(target.id.as_str()) {
            bail!("{location}.id is duplicate: {}", target.id);
        }
        if target.test_command.trim().is_empty() {
            bail!("{location}.test_command must not be empty");
        }
        if let Some(operator) = target.operator.as_deref() {
            if !operators::is_builtin(operator) {
                bail!("{location}.operator is not a built-in operator: {operator}");
            }
        }
        match target.kind {
            BenchmarkTargetKind::Local => {
                let Some(declared) = target.path.as_deref() else {
                    bail!("{location}.path is required for kind=local");
                };
                if target.repository.is_some() || target.revision.is_some() {
                    bail!("{location} must not declare repository/revision for kind=local");
                }
                let resolved = declared.canonicalize().with_context(|| {
                    format!("{location}.path does not exist: {}", declared.display())
                })?;
                if !resolved.starts_with(&repo_root) {
                    bail!(
                        "{location}.path must be inside the repository root {}",
                        repo_root.display()
                    );
                }
                if !resolved.is_dir() {
                    bail!("{location}.path is not a directory: {}", declared.display());
                }
            }
            BenchmarkTargetKind::External => {
                let Some(repository) = target.repository.as_deref() else {
                    bail!("{location}.repository is required for kind=external");
                };
                if !repository.starts_with("https://") {
                    bail!("{location}.repository must be a public https:// URL");
                }
                let Some(revision) = target.revision.as_deref() else {
                    bail!("{location}.revision is required for kind=external");
                };
                if !pinned_revision_is_valid(revision) {
                    bail!("{location}.revision must be 7-40 hexadecimal characters");
                }
                if target.path.is_some() {
                    bail!("{location} must not declare path for kind=external");
                }
            }
        }
    }
    Ok(manifest)
}

fn git_output(args: Vec<std::ffi::OsString>, label: &str) -> Result<String> {
    let output = Command::new("git")
        .args(&args)
        .output()
        .with_context(|| format!("cannot run git {label}; is git installed?"))?;
    if !output.status.success() {
        bail!(
            "git {label} failed with exit code {}: {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn revision_matches(revision: &str, resolved: &str) -> bool {
    let (requested, resolved) = (revision.to_ascii_lowercase(), resolved.to_ascii_lowercase());
    if requested.len() == 40 {
        requested == resolved
    } else {
        resolved.starts_with(&requested)
    }
}

fn prepare_external_checkout(
    target: &BenchmarkTarget,
    checkout_dir: &Path,
) -> Result<(PathBuf, String)> {
    let repository = target.repository.as_deref().unwrap_or_default();
    let revision = target.revision.as_deref().unwrap_or_default();
    let checkout = checkout_dir.join(&target.id);

    if checkout.exists() {
        reject_cleanup_symlink(&checkout)?;
        if !checkout.join(".git").exists() {
            bail!(
                "benchmark checkout {} exists but is not a git checkout; move it aside or use another --checkout-dir",
                checkout.display()
            );
        }
        let label = format!("rev-parse HEAD in {}", target.id);
        let resolved = git_output(
            vec![
                std::ffi::OsString::from("-C"),
                checkout.as_os_str().to_os_string(),
                std::ffi::OsString::from("rev-parse"),
                std::ffi::OsString::from("HEAD"),
            ],
            &label,
        )?;
        if !revision_matches(revision, &resolved) {
            bail!(
                "benchmark checkout {} is at {} but manifest pins {}; move it aside or use another --checkout-dir",
                checkout.display(),
                resolved,
                revision
            );
        }
        let remote = git_output(
            vec![
                std::ffi::OsString::from("-C"),
                checkout.as_os_str().to_os_string(),
                std::ffi::OsString::from("remote"),
                std::ffi::OsString::from("get-url"),
                std::ffi::OsString::from("origin"),
            ],
            &format!("remote get-url in {}", target.id),
        )?;
        if remote.trim_end_matches(".git").trim_end_matches('/')
            != repository.trim_end_matches(".git").trim_end_matches('/')
        {
            bail!(
                "benchmark checkout {} points at {} but manifest declares {}; move it aside or use another --checkout-dir",
                checkout.display(),
                remote,
                repository
            );
        }
        return Ok((checkout, resolved));
    }

    fs::create_dir_all(checkout_dir)?;
    git_output(
        vec![
            std::ffi::OsString::from("clone"),
            std::ffi::OsString::from("--quiet"),
            std::ffi::OsString::from(repository),
            checkout.as_os_str().to_os_string(),
        ],
        &format!("clone {repository}"),
    )?;
    git_output(
        vec![
            std::ffi::OsString::from("-C"),
            checkout.as_os_str().to_os_string(),
            std::ffi::OsString::from("checkout"),
            std::ffi::OsString::from("--quiet"),
            std::ffi::OsString::from("--detach"),
            std::ffi::OsString::from(revision),
        ],
        &format!("checkout {revision} in {}", target.id),
    )?;
    let resolved = git_output(
        vec![
            std::ffi::OsString::from("-C"),
            checkout.as_os_str().to_os_string(),
            std::ffi::OsString::from("rev-parse"),
            std::ffi::OsString::from("HEAD"),
        ],
        &format!("rev-parse HEAD in {}", target.id),
    )?;
    if !revision_matches(revision, &resolved) {
        bail!(
            "benchmark checkout {} resolved to {} which does not match pinned revision {}",
            checkout.display(),
            resolved,
            revision
        );
    }
    Ok((checkout, resolved))
}

fn format_command_line(program: &std::ffi::OsStr, args: &[std::ffi::OsString]) -> String {
    fn quote(value: &std::ffi::OsStr) -> String {
        let text = value.to_string_lossy();
        if !text.is_empty()
            && text
                .chars()
                .all(|ch| !ch.is_whitespace() && ch != '\'' && ch != '"')
        {
            text.into_owned()
        } else {
            format!("'{}'", text.replace('\'', "'\\''"))
        }
    }
    std::iter::once(program.to_os_string())
        .chain(args.iter().cloned())
        .map(|arg| quote(arg.as_os_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs one benchmark command with a wall-clock timeout, writing both streams
/// to files so a verbose test run cannot fill a pipe and deadlock the runner.
#[allow(clippy::too_many_arguments)]
fn run_timed_command(
    mut command: Command,
    label: String,
    phase: &str,
    timeout_seconds: u64,
    cwd: &Path,
    target_dir: &Path,
    log_dir: &Path,
) -> Result<(BenchmarkCommandRecord, String)> {
    fs::create_dir_all(target_dir)?;
    fs::create_dir_all(log_dir)?;
    let stdout_path = log_dir.join(format!("{phase}.stdout.log"));
    let stderr_path = log_dir.join(format!("{phase}.stderr.log"));
    let mut child = command
        .current_dir(cwd)
        .env("CARGO_TARGET_DIR", target_dir)
        // Baseline, mutant compile and mutant test commands all inherit the
        // same parent environment. Only the per-phase target directory and
        // toolchain override are intentional differences.
        .env_remove("RUSTUP_TOOLCHAIN")
        .stdout(Stdio::from(fs::File::create(&stdout_path)?))
        .stderr(Stdio::from(fs::File::create(&stderr_path)?))
        .spawn()
        .with_context(|| format!("failed to execute benchmark command: {label}"))?;

    let started = std::time::Instant::now();
    let (outcome, exit_code) = match child.wait_timeout(Duration::from_secs(timeout_seconds))? {
        Some(status) if status.success() => ("passed".to_owned(), status.code()),
        Some(status) => ("failed".to_owned(), status.code()),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            ("timeout".to_owned(), None)
        }
    };
    let duration_ms = started.elapsed().as_millis();

    let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
    let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
    if !stderr.trim().is_empty() {
        eprintln!("{}", stderr.trim_end());
    }

    Ok((
        BenchmarkCommandRecord {
            phase: phase.to_owned(),
            command: label,
            exit_code,
            outcome,
            duration_ms,
            cwd: cwd.display().to_string(),
            target_dir: target_dir.display().to_string(),
        },
        stdout,
    ))
}

fn benchmark_empty_summary(id: &str, reason: &str) -> String {
    format!("benchmark target {id}: {reason}")
}

fn run_benchmark_matrix(
    manifest_path: &Path,
    allow_external: bool,
    local_only: bool,
    checkout_dir: &Path,
    timeout: u64,
    only_target: Option<&str>,
) -> Result<BenchmarkSummary> {
    if local_only && allow_external {
        bail!("--local-only and --allow-external are mutually exclusive");
    }
    let manifest = load_benchmark_manifest(manifest_path)?;
    let selected = manifest
        .targets
        .iter()
        .filter(|target| only_target.is_none_or(|id| id == target.id))
        .collect::<Vec<_>>();
    if selected.is_empty() {
        match only_target {
            Some(id) => bail!(
                "no benchmark target with id {id} in {}",
                manifest_path.display()
            ),
            None => bail!("benchmark manifest contains no targets"),
        }
    }

    let external = selected
        .iter()
        .filter(|target| target.kind == BenchmarkTargetKind::External && !local_only)
        .map(|target| target.id.as_str())
        .collect::<Vec<_>>();
    if !external.is_empty() && !allow_external {
        bail!(
            "external benchmark targets require explicit --allow-external: {}",
            external.join(", ")
        );
    }

    let checkout_dir = if checkout_dir.is_absolute() {
        checkout_dir.to_path_buf()
    } else {
        env::current_dir()?.join(checkout_dir)
    };
    fs::create_dir_all(&checkout_dir)?;

    let rustc_version = tool_version("rustc");
    let cargo_version = tool_version("cargo");
    let mut summaries = Vec::with_capacity(selected.len());
    let mut failures = Vec::new();

    for target in selected {
        let mut summary = BenchmarkTargetSummary {
            id: target.id.clone(),
            kind: target.kind,
            status: "completed".to_owned(),
            reason: None,
            path: None,
            repository: target.repository.clone(),
            requested_revision: target.revision.clone(),
            resolved_revision: None,
            test_command: target.test_command.clone(),
            baseline: None,
            counts: None,
            score_percent: None,
            mutants: Vec::new(),
            note: target.note.clone(),
        };

        if target.kind == BenchmarkTargetKind::External && local_only {
            summary.status = "skipped".to_owned();
            summary.reason = Some(benchmark_empty_summary(
                &target.id,
                "skipped by --local-only",
            ));
            summaries.push(summary);
            continue;
        }

        let (root, resolved_revision) = match target.kind {
            BenchmarkTargetKind::Local => {
                let declared = target.path.as_deref().unwrap_or(Path::new(""));
                let resolved = declared.canonicalize().with_context(|| {
                    format!("cannot resolve local benchmark path {}", declared.display())
                })?;
                summary.path = Some(resolved.display().to_string());
                (resolved, None)
            }
            BenchmarkTargetKind::External => {
                let (checkout, resolved) = prepare_external_checkout(target, &checkout_dir)?;
                summary.path = Some(checkout.display().to_string());
                (checkout, Some(resolved))
            }
        };
        summary.resolved_revision = resolved_revision;

        let workspace_dir = checkout_dir.join(&target.id);
        let target_dir = workspace_dir.join("target");
        // #183: benchmark manifests are JSON input; reject control bytes
        // before their test_command reaches `bash -lc`.
        command::validate_shell_command(&target.test_command, "benchmark test_command")?;
        let baseline_command = format!("bash -lc '{}'", target.test_command.replace('\'', "'\\''"));
        let (baseline, _) = run_timed_command(
            {
                let mut command = Command::new("bash");
                command.arg("-lc").arg(&target.test_command);
                command
            },
            baseline_command,
            "baseline",
            timeout,
            &root,
            &target_dir,
            &workspace_dir,
        )?;
        summary.baseline = Some(baseline);

        // A red baseline invalidates every mutant outcome, so no scoring is
        // attempted and no mutant command is launched for this target.
        if summary
            .baseline
            .as_ref()
            .is_some_and(|record| record.outcome != "passed")
        {
            let reason = benchmark_empty_summary(
                &target.id,
                "baseline did not pass; mutation results were not scored",
            );
            summary.status = "failed".to_owned();
            summary.reason = Some(reason.clone());
            failures.push(reason);
            summaries.push(summary);
            continue;
        }

        let (mutants, _) = discover_mutants_with_suppressions(
            &root,
            None,
            target.operator.as_deref(),
            target.file.as_slice(),
            target.function.as_slice(),
            &exclusion_set(Vec::new())?,
        )?;

        let executable = env::current_exe()?;
        let mut args = vec![
            std::ffi::OsString::from("test"),
            root.as_os_str().to_os_string(),
            std::ffi::OsString::from("--target-dir"),
            target_dir.as_os_str().to_os_string(),
            std::ffi::OsString::from("--timeout"),
            std::ffi::OsString::from(timeout.to_string()),
            std::ffi::OsString::from("--test-command"),
            std::ffi::OsString::from(&target.test_command),
            std::ffi::OsString::from("--json"),
            // Benchmark evidence is never served from the interactive result cache.
            std::ffi::OsString::from("--no-cache"),
        ];
        if let Some(operator) = target.operator.as_deref() {
            args.push(std::ffi::OsString::from("--operator"));
            args.push(std::ffi::OsString::from(operator));
        }
        if let Some(file) = target.file.as_deref() {
            args.push(std::ffi::OsString::from("--file"));
            args.push(std::ffi::OsString::from(file));
        }
        if let Some(function) = target.function.as_deref() {
            args.push(std::ffi::OsString::from("--function"));
            args.push(std::ffi::OsString::from(function));
        }
        let label = format_command_line(executable.as_os_str(), &args);
        let mutant_timeout = timeout
            .saturating_mul(mutants.len().max(1) as u64)
            .saturating_add(60);
        let mut command = Command::new(&executable);
        command.args(&args);
        let (record, stdout) = run_timed_command(
            command,
            label.clone(),
            "mutants",
            mutant_timeout,
            &root,
            &target_dir,
            &workspace_dir,
        )?;

        if record.outcome != "passed" {
            let reason = benchmark_empty_summary(
                &target.id,
                &format!(
                    "mutant command exited with code {} ({})",
                    record.exit_code.unwrap_or(-1),
                    record.outcome
                ),
            );
            summary.status = "failed".to_owned();
            summary.reason = Some(reason.clone());
            failures.push(reason);
            summaries.push(summary);
            continue;
        }

        let report: BenchmarkTestReport = serde_json::from_str(&stdout).with_context(|| {
            format!(
                "benchmark target {} did not emit a valid mutation JSON report",
                target.id
            )
        })?;
        if report.schema_version != REPORT_SCHEMA_VERSION {
            bail!(
                "benchmark target {} emitted unsupported JSON schema_version {}",
                target.id,
                report.schema_version
            );
        }

        let mut counts = BenchmarkCounts {
            generated: report.results.len(),
            compile_viability_denominator: 0,
            compile_viability_percent: None,
            killed: 0,
            survived: 0,
            unviable: 0,
            timeout: 0,
        };
        for result in &report.results {
            match result.outcome {
                Outcome::Killed => counts.killed += 1,
                Outcome::Survived => counts.survived += 1,
                Outcome::Unviable => counts.unviable += 1,
                Outcome::Timeout => counts.timeout += 1,
            }
            summary.mutants.push(BenchmarkMutantRecord {
                id: result.mutant.id.clone(),
                operator: result.mutant.operator.clone(),
                file: result.mutant.file.display().to_string(),
                line: result.mutant.span.line,
                description: result.mutant.description.clone(),
                original: result.mutant.original.clone(),
                replacement: result.mutant.replacement.clone(),
                outcome: outcome_label(&result.outcome).to_owned(),
            });
        }
        let viable = counts.killed + counts.survived;
        counts.compile_viability_denominator = viable + counts.unviable;
        counts.compile_viability_percent = (counts.compile_viability_denominator > 0)
            .then(|| viable as f64 * 100.0 / counts.compile_viability_denominator as f64);
        summary.score_percent = Some(if viable == 0 {
            0.0
        } else {
            counts.killed as f64 * 100.0 / viable as f64
        });
        summary.counts = Some(counts);
        summaries.push(summary);
    }

    let summary = BenchmarkSummary {
        schema_version: BENCHMARK_MANIFEST_VERSION,
        generated_by: "cargo soro-mutants benchmark-matrix".to_owned(),
        notice: "Mutation-testing observation only; not a security finding about any third-party project.".to_owned(),
        description: manifest.description.clone(),
        allow_external,
        local_only,
        checkout_dir: checkout_dir.display().to_string(),
        timeout_seconds: timeout,
        rustc_version,
        cargo_version,
        targets: summaries,
    };
    if !failures.is_empty() {
        diagnostics::warning(&format!(
            "benchmark baseline/execution failures: {}",
            failures.join("; ")
        ));
    }
    Ok(summary)
}

fn print_benchmark_markdown(report: &mut dyn Write, summary: &BenchmarkSummary) -> Result<()> {
    writeln!(report, "# Benchmark matrix summary")?;
    writeln!(report)?;
    writeln!(report, "> {}", summary.notice)?;
    writeln!(report)?;
    if let Some(description) = summary.description.as_deref() {
        writeln!(report, "{description}")?;
        writeln!(report)?;
    }
    writeln!(report, "- Schema version: {}", summary.schema_version)?;
    writeln!(
        report,
        "- External targets allowed: {}",
        summary.allow_external
    )?;
    writeln!(report, "- Local-only mode: {}", summary.local_only)?;
    writeln!(report, "- Checkout directory: `{}`", summary.checkout_dir)?;
    writeln!(
        report,
        "- Per-command timeout: {}s",
        summary.timeout_seconds
    )?;
    writeln!(
        report,
        "- Toolchain: {} / {}",
        summary.rustc_version.as_deref().unwrap_or("rustc unknown"),
        summary.cargo_version.as_deref().unwrap_or("cargo unknown")
    )?;
    writeln!(report)?;

    for target in &summary.targets {
        writeln!(report, "## `{}` ({:?})", target.id, target.kind)?;
        writeln!(report)?;
        writeln!(report, "- Status: {}", target.status)?;
        if let Some(reason) = target.reason.as_deref() {
            writeln!(report, "- Reason: {reason}")?;
        }
        if let Some(path) = target.path.as_deref() {
            writeln!(report, "- Checked-out or local path: `{path}`")?;
        }
        if let Some(repository) = target.repository.as_deref() {
            writeln!(report, "- Repository: `{repository}`")?;
        }
        if let Some(revision) = target.requested_revision.as_deref() {
            writeln!(report, "- Pinned revision: `{revision}`")?;
        }
        if let Some(revision) = target.resolved_revision.as_deref() {
            writeln!(report, "- Resolved revision: `{revision}`")?;
        }
        writeln!(report, "- Test command: `{}`", target.test_command)?;
        if let Some(note) = target.note.as_deref() {
            writeln!(report, "- Note: {note}")?;
        }
        writeln!(report)?;

        if let Some(baseline) = target.baseline.as_ref() {
            writeln!(report, "### Baseline")?;
            writeln!(report)?;
            writeln!(
                report,
                "| Phase | Command | Exit code | Outcome | Duration |"
            )?;
            writeln!(report, "| --- | --- | --- | --- | --- |")?;
            writeln!(
                report,
                "| {} | `{}` | {} | {} | {} ms |",
                baseline.phase,
                baseline.command.replace('|', "\\|"),
                baseline
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "n/a".to_owned()),
                baseline.outcome,
                baseline.duration_ms
            )?;
            writeln!(report)?;
        }

        if let Some(counts) = target.counts.as_ref() {
            writeln!(
                report,
                "| Generated | Killed | Survived | Unviable | Timeout | Score |"
            )?;
            writeln!(report, "| --- | --- | --- | --- | --- | --- |")?;
            writeln!(
                report,
                "| {} | {} | {} | {} | {} | {:.1}% |",
                counts.generated,
                counts.killed,
                counts.survived,
                counts.unviable,
                counts.timeout,
                target.score_percent.unwrap_or(0.0)
            )?;
            let viability = counts
                .compile_viability_percent
                .map(|p| format!("{p:.1}%"))
                .unwrap_or_else(|| "n/a".to_owned());
            writeln!(
                report,
                "Compile viability: {viability} ({} classified; excludes timeouts).",
                counts.compile_viability_denominator
            )?;
            writeln!(report)?;
        }

        if !target.mutants.is_empty() {
            writeln!(report, "| Mutant | Operator | Location | Outcome |")?;
            writeln!(report, "| --- | --- | --- | --- |")?;
            for mutant in &target.mutants {
                writeln!(
                    report,
                    "| {} | {} | `{}:{}` | {} |",
                    mutant.id, mutant.operator, mutant.file, mutant.line, mutant.outcome
                )?;
            }
            writeln!(report)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// v1.0 supported-platform policy. The check is pure observation: it never
// changes the environment and returns structured findings instead of panics.
// ---------------------------------------------------------------------------

const PLATFORM_POLICY_VERSION: &str = "1.0";
const MSRV: (u32, u32, u32) = (1, 85, 0);

#[derive(Serialize)]
struct PlatformCheck {
    id: String,
    requirement: String,
    observed: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    remediation: Option<String>,
}

#[derive(Serialize)]
struct PlatformReport {
    schema_version: u32,
    policy_version: String,
    status: String,
    summary: String,
    msrv: String,
    host: String,
    rustc_version: Option<String>,
    cargo_version: Option<String>,
    checks: Vec<PlatformCheck>,
    limitations: Vec<String>,
}

fn parse_semver(raw: Option<&str>) -> Option<(u32, u32, u32)> {
    let raw = raw?;
    let token = raw
        .split_whitespace()
        .find(|token| token.as_bytes().first().is_some_and(u8::is_ascii_digit))?;
    let mut parts = token.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts
        .next()
        .and_then(|value| {
            value
                .chars()
                .take_while(|ch| ch.is_ascii_digit())
                .collect::<String>()
                .parse::<u32>()
                .ok()
        })
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn probe_tool(binary: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(binary).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn check_platform_policy() -> Result<PlatformReport> {
    let os = env::consts::OS;
    let arch = env::consts::ARCH;
    let rustc_raw = probe_tool("rustc", &["--version"]);
    let cargo_raw = probe_tool("cargo", &["--version"]);
    let rustc_verbose = probe_tool("rustc", &["-Vv"]);
    let rustc_version = parse_semver(rustc_raw.as_deref());
    let cargo_version = parse_semver(cargo_raw.as_deref());
    let host = rustc_verbose
        .as_deref()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("host: ").map(str::trim))
        })
        .unwrap_or("unknown")
        .to_owned();

    let mut checks = Vec::new();
    let mut push = |id: &str,
                    requirement: &str,
                    observed: String,
                    status: &str,
                    remediation: Option<String>| {
        checks.push(PlatformCheck {
            id: id.to_owned(),
            requirement: requirement.to_owned(),
            observed,
            status: status.to_owned(),
            remediation,
        });
    };

    let (os_status, os_remediation) = match os {
        "linux" | "macos" => ("pass", None),
        "windows" => (
            "warning",
            Some(
                "Use WSL2 with a Linux distribution for reproducible test and benchmark runs."
                    .to_owned(),
            ),
        ),
        _ => (
            "fail",
            Some("Use a supported Linux or macOS host, or WSL2 on Windows.".to_owned()),
        ),
    };
    push(
        "operating-system",
        "Linux or macOS; Windows is best-effort via WSL2",
        os.to_owned(),
        os_status,
        os_remediation,
    );

    let arch_ok = matches!(arch, "x86_64" | "aarch64");
    push(
        "architecture",
        "x86_64 or aarch64",
        arch.to_owned(),
        if arch_ok { "pass" } else { "fail" },
        (!arch_ok).then(|| "Use a 64-bit x86_64 or aarch64 host.".to_owned()),
    );

    let rustc_ok = rustc_version.is_some_and(|version| version >= MSRV);
    push(
        "rustc-msrv",
        "rustc >= 1.85.0 (MSRV)",
        rustc_raw.clone().unwrap_or_else(|| "not found".to_owned()),
        if rustc_ok { "pass" } else { "fail" },
        (!rustc_ok).then(|| "Install Rust 1.85.0 or newer with rustup and retry.".to_owned()),
    );

    let cargo_ok = cargo_version.is_some_and(|version| version >= MSRV);
    push(
        "cargo-version",
        "cargo >= 1.85.0, matching the selected Rust toolchain",
        cargo_raw.clone().unwrap_or_else(|| "not found".to_owned()),
        if cargo_ok { "pass" } else { "fail" },
        (!cargo_ok).then(|| "Install Cargo 1.85.0 or newer with rustup and retry.".to_owned()),
    );

    let toolchain_match = match (rustc_version, cargo_version) {
        (Some(rustc), Some(cargo)) => (rustc.0, rustc.1) == (cargo.0, cargo.1),
        _ => false,
    };
    push(
        "toolchain-pair",
        "cargo and rustc come from the same installed toolchain series",
        format!("rustc={:?}, cargo={:?}", rustc_version, cargo_version),
        if toolchain_match { "pass" } else { "warning" },
        (!toolchain_match).then(|| {
            "Use `rustup default stable` (or a pinned 1.85 toolchain) so Cargo and rustc match."
                .to_owned()
        }),
    );

    let bash_ok = probe_tool("bash", &["--version"]).is_some();
    push(
        "shell",
        "bash is on PATH (the runner executes test commands with bash -lc)",
        if bash_ok { "available" } else { "not found" }.to_owned(),
        if bash_ok { "pass" } else { "fail" },
        (!bash_ok)
            .then(|| "Install bash or use a supported Linux/macOS/WSL2 environment.".to_owned()),
    );

    let git_ok = probe_tool("git", &["--version"]).is_some();
    push(
        "git",
        "git is on PATH (required only for pinned external benchmark targets)",
        if git_ok { "available" } else { "not found" }.to_owned(),
        if git_ok { "pass" } else { "warning" },
        (!git_ok).then(|| "Install git, or run the benchmark matrix with --local-only.".to_owned()),
    );

    let status = if checks.iter().any(|check| check.status == "fail") {
        "unsupported"
    } else if checks.iter().any(|check| check.status == "warning") {
        "best-effort"
    } else {
        "supported"
    };
    let summary = match status {
        "supported" => "This environment meets the v1.0 supported-platform policy.".to_owned(),
        "best-effort" => {
            "This environment is supported on a best-effort basis; see warnings.".to_owned()
        }
        _ => "This environment does not meet the v1.0 supported-platform policy.".to_owned(),
    };

    Ok(PlatformReport {
        schema_version: 1,
        policy_version: PLATFORM_POLICY_VERSION.to_owned(),
        status: status.to_owned(),
        summary,
        msrv: format!("{}.{}.{}", MSRV.0, MSRV.1, MSRV.2),
        host,
        rustc_version: rustc_raw,
        cargo_version: cargo_raw,
        checks,
        limitations: vec![
            "Windows without WSL2 is best-effort because command execution uses bash -lc.".to_owned(),
            "External benchmark targets additionally require network access and git.".to_owned(),
            "Soroban host tests depend on the SDK's testutils feature and a compatible installed toolchain.".to_owned(),
        ],
    })
}

fn print_platform_report(report: &mut dyn Write, policy: &PlatformReport) -> Result<()> {
    writeln!(
        report,
        "Soro Mutants v{} platform check",
        policy.policy_version
    )?;
    writeln!(report, "Status: {}", policy.status)?;
    writeln!(report, "{}", policy.summary)?;
    writeln!(report, "MSRV: {}", policy.msrv)?;
    writeln!(report, "Host: {}", policy.host)?;
    writeln!(report)?;
    for check in &policy.checks {
        writeln!(
            report,
            "{:<18} {:<10} {} ({})",
            check.id, check.status, check.requirement, check.observed
        )?;
        if let Some(remediation) = check.remediation.as_deref() {
            writeln!(report, "  fix: {remediation}")?;
        }
    }
    writeln!(report)?;
    writeln!(report, "Known limitations:")?;
    for limitation in &policy.limitations {
        writeln!(report, "  - {limitation}")?;
    }
    writeln!(report)?;
    writeln!(report, "Policy: docs/supported-platforms.md")?;
    Ok(())
}

fn append_github_summary(
    results: &[MutantResult],
    sampling: Option<&SamplingMetadata>,
    options: &MarkdownOptions,
    partial_run: bool,
) -> Result<()> {
    let Some(path) = env::var_os("GITHUB_STEP_SUMMARY").filter(|value| !value.is_empty()) else {
        // An explicit opt-in remains safe for local runs and non-GitHub CI.
        return Ok(());
    };
    let path = PathBuf::from(path);
    let mut summary = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot append GitHub job summary at {}", path.display()))?;
    if partial_run {
        writeln!(
            summary,
            "> **Partial run:** score covers executed mutants only.\n"
        )?;
    }
    print_markdown_report(&mut summary, results, sampling, options)?;
    Ok(())
}

fn report_writer(output: Option<&Path>) -> Result<Box<dyn Write>> {
    match output {
        Some(path) => {
            if fs::symlink_metadata(path)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
            {
                bail!(
                    "refusing to write report through symbolic link {}",
                    path.display()
                );
            }
            let file = pathguard::create_report(path)
                .with_context(|| format!("cannot create report at {}", path.display()))?;
            Ok(Box::new(file))
        }
        None => Ok(Box::new(output::stdout())),
    }
}

/// File name looked up in the project root when `--config` is not given.
const PROJECT_CONFIG_FILE: &str = "soro-mutants.json";
const PROJECT_CONFIG_VERSION: u32 = 1;

/// Versioned project defaults (`docs/project-config.md`). Unknown keys are
/// rejected, and no key can carry a command to execute.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectConfig {
    version: u32,
    #[serde(default)]
    package: Vec<String>,
    operator: Option<String>,
    #[serde(default)]
    exclude_path: Vec<String>,
    #[serde(default)]
    include_path: Vec<String>,
    file: Option<String>,
    function: Option<String>,
    runner: Option<String>,
    timeout: Option<String>,
    jobs: Option<u16>,
}

fn load_project_config(path: &Path) -> Result<ProjectConfig> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("cannot read project config {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| anyhow::anyhow!("invalid project config {}: {error}", path.display()))?;
    if value.get("test_command").is_some() {
        bail!(
            "invalid project config {}: test_command is not allowed in a config file; pass --test-command explicitly",
            path.display()
        );
    }
    let config: ProjectConfig = serde_json::from_value(value)
        .map_err(|error| anyhow::anyhow!("invalid project config {}: {error}", path.display()))?;
    if config.version != PROJECT_CONFIG_VERSION {
        bail!(
            "unsupported project config version {} in {} (supported: {})",
            config.version,
            path.display(),
            PROJECT_CONFIG_VERSION
        );
    }
    if let Some(operator) = &config.operator {
        parse_operator(operator).map_err(|message| {
            anyhow::anyhow!("invalid project config {}: {message}", path.display())
        })?;
    }
    if let Some(runner) = &config.runner {
        if !matches!(runner.as_str(), "cargo-test" | "nextest") {
            bail!(
                "invalid project config {}: runner must be cargo-test or nextest, got {runner:?}",
                path.display()
            );
        }
    }
    Ok(config)
}

/// True when the command line already sets one of these flags (long form,
/// `--flag=value`, or a short flag with an attached value). Stops at `--`.
fn cli_sets_flag(args: &[OsString], long: &str, short: Option<char>) -> bool {
    for arg in args {
        let arg = arg.to_string_lossy();
        if arg == "--" {
            break;
        }
        if arg == long || arg.starts_with(&format!("{long}=")) {
            return true;
        }
        if let Some(short) = short {
            if !arg.starts_with("--") && arg.starts_with(&format!("-{short}")) {
                return true;
            }
        }
    }
    false
}

impl ProjectConfig {
    /// Options this config contributes for a `list` or `test` run, as
    /// `--flag=value` words in a fixed order. A flag the command line already
    /// sets is skipped, so CLI values always take precedence.
    fn as_args(&self, is_test: bool, cli_args: &[OsString]) -> Vec<OsString> {
        let mut out: Vec<OsString> = Vec::new();
        let mut add = |flag: &str, short: Option<char>, values: Vec<&str>| {
            if values.is_empty() || cli_sets_flag(cli_args, flag, short) {
                return;
            }
            for value in values {
                out.push(OsString::from(format!("{flag}={value}")));
            }
        };
        add(
            "--package",
            Some('p'),
            self.package.iter().map(String::as_str).collect(),
        );
        add(
            "--operator",
            None,
            self.operator.iter().map(String::as_str).collect(),
        );
        add(
            "--exclude-path",
            None,
            self.exclude_path.iter().map(String::as_str).collect(),
        );
        add(
            "--include-path",
            None,
            self.include_path.iter().map(String::as_str).collect(),
        );
        add(
            "--file",
            None,
            self.file.iter().map(String::as_str).collect(),
        );
        add(
            "--function",
            None,
            self.function.iter().map(String::as_str).collect(),
        );
        if is_test {
            add(
                "--runner",
                None,
                self.runner.iter().map(String::as_str).collect(),
            );
            add(
                "--timeout",
                None,
                self.timeout.iter().map(String::as_str).collect(),
            );
            let jobs = self.jobs.map(|jobs| jobs.to_string());
            add(
                "--jobs",
                Some('j'),
                jobs.iter().map(String::as_str).collect(),
            );
        }
        out
    }
}

/// Returns the argument list with project-config defaults spliced in right
/// after the `list`/`test`/`diff` subcommand, or `None` when no config applies.
///
/// `--no-config` skips the lookup entirely; `--config PATH` must exist; without
/// either, `soro-mutants.json` in the project root is used when present.
fn project_config_args(args: &[OsString], cli: &Cli) -> Result<Option<Vec<OsString>>> {
    let (path, is_test) = match &cli.command {
        Commands::List { path, .. } | Commands::Diff { path, .. } => (path, false),
        Commands::Test { path, .. } => (path, true),
        _ => return Ok(None),
    };
    if cli.no_config {
        return Ok(None);
    }
    let config_path = match &cli.config {
        Some(explicit) => explicit.clone(),
        None => {
            let candidate = path.join(PROJECT_CONFIG_FILE);
            if !candidate.is_file() {
                return Ok(None);
            }
            candidate
        }
    };
    let config = load_project_config(&config_path)?;
    let Some(subcommand) = args
        .iter()
        .skip(1)
        .position(|arg| arg == "list" || arg == "test" || arg == "diff")
        .map(|index| index + 1)
    else {
        return Ok(None);
    };
    let injected = config.as_args(is_test, &args[subcommand + 1..]);
    if injected.is_empty() {
        return Ok(None);
    }
    let mut configured = args.to_vec();
    configured.splice(subcommand + 1..subcommand + 1, injected);
    Ok(Some(configured))
}

fn normalized_args() -> Vec<OsString> {
    let mut args: Vec<OsString> = env::args_os().collect();
    if args
        .get(1)
        .map(|arg| arg.to_string_lossy() == "soro-mutants")
        .unwrap_or(false)
    {
        args.remove(1);
    }
    args
}

fn strip_raw_prefix(name: &str) -> &str {
    name.strip_prefix("r#")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(name)
}

fn ident_unraw(ident: &syn::Ident) -> String {
    strip_raw_prefix(&ident.to_string()).to_owned()
}

fn ident_eq(ident: &syn::Ident, expected: &str) -> bool {
    ident == expected || ident_unraw(ident) == expected
}

fn same_ident(a: &str, b: &str) -> bool {
    strip_raw_prefix(a) == strip_raw_prefix(b)
}

fn contains_ident(list: &[String], target: &str) -> bool {
    list.iter().any(|candidate| same_ident(candidate, target))
}

fn normalize_function_path(path: &str) -> String {
    path.split("::")
        .map(strip_raw_prefix)
        .collect::<Vec<_>>()
        .join("::")
}

fn function_name_matches(qualified: &str, requested: &str) -> bool {
    let qualified_norm = normalize_function_path(qualified);
    let requested_norm = normalize_function_path(requested);
    qualified_norm == requested_norm
        || qualified_norm.rsplit("::").next() == Some(requested_norm.as_str())
}

fn filter_changed_mutants(
    root: &Path,
    mutants: Vec<Mutant>,
    changed_files: &[PathBuf],
    diff_base: Option<&str>,
    functions_only: bool,
) -> Result<Vec<Mutant>> {
    use std::collections::{BTreeMap, BTreeSet};

    if changed_files.is_empty() && diff_base.is_none() {
        return Ok(mutants);
    }
    let root = root.canonicalize()?;
    let mut selected = BTreeSet::new();
    let mut git_top = None;

    if let Some(base) = diff_base {
        if base.starts_with('-') || base.is_empty() {
            bail!("invalid Git diff base revision");
        }
        let output = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .context("cannot locate Git repository")?;
        if !output.status.success() {
            bail!("cannot read Git repository metadata for --diff-base");
        }
        let top = PathBuf::from(String::from_utf8(output.stdout)?.trim()).canonicalize()?;
        let diff = Command::new("git")
            .arg("-C")
            .arg(&top)
            .args([
                "diff",
                "--no-ext-diff",
                "--find-renames",
                "--diff-filter=ACMR",
                "--name-only",
                "-z",
            ])
            .arg(base)
            .arg("--")
            .output()
            .context("cannot execute git diff")?;
        if !diff.status.success() {
            bail!(
                "git diff failed for base {base}: {}",
                String::from_utf8_lossy(&diff.stderr).trim()
            );
        }
        for file in diff
            .stdout
            .split(|byte| *byte == 0)
            .filter(|value| !value.is_empty())
        {
            let full = top.join(String::from_utf8_lossy(file).as_ref());
            if let Ok(relative) = full.strip_prefix(&root) {
                selected.insert(relative.to_string_lossy().replace('\\', "/"));
            }
        }
        git_top = Some(top);
    } else {
        for file in changed_files {
            let absolute = root.join(file);
            let relative = absolute.strip_prefix(&root).unwrap_or(file);
            if relative.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            }) {
                bail!(
                    "--changed-file must be a project-relative path without ..: {}",
                    file.display()
                );
            }
            selected.insert(relative.to_string_lossy().replace('\\', "/"));
        }
    }

    let mut matching: Vec<Mutant> = mutants
        .into_iter()
        .filter(|mutant| selected.contains(&mutant.file.to_string_lossy().replace('\\', "/")))
        .collect();
    if !functions_only || matching.is_empty() {
        return Ok(matching);
    }

    let Some(diff_base) = diff_base else {
        return Ok(matching);
    };
    let ranges = changed_line_ranges(&root, git_top.as_deref().unwrap_or(&root), diff_base)?;
    type FunctionSpan = (String, usize, usize);
    let mut touched: BTreeMap<String, Option<Vec<FunctionSpan>>> = BTreeMap::new();
    for mutant in &matching {
        let path = mutant.file.to_string_lossy().replace('\\', "/");
        if touched.contains_key(&path) {
            continue;
        }
        let Some(changes) = ranges.get(&path) else {
            touched.insert(path, None);
            continue;
        };
        let source_path = root.join(&mutant.file);
        let source = read_rust_source(&source_path)?;
        validate_source_nesting(&source, &source_path)?;
        let syntax = match syn::parse_file(&source) {
            Ok(syntax) => syntax,
            Err(_) => {
                touched.insert(path, None);
                continue;
            }
        };
        let mut collector = ChangedFunctionCollector { spans: Vec::new() };
        collector.visit_file(&syntax);
        let matching_functions: Vec<_> = collector
            .spans
            .into_iter()
            .filter(|(_, first, last)| {
                changes
                    .iter()
                    .any(|(from, to)| *first <= *to && *last >= *from)
            })
            .collect();
        touched.insert(
            path,
            if matching_functions.is_empty() {
                None
            } else {
                Some(matching_functions)
            },
        );
    }
    matching.retain(|mutant| {
        let path = mutant.file.to_string_lossy().replace('\\', "/");
        match touched.get(&path).and_then(|functions| functions.as_ref()) {
            // When the diff cannot be mapped to a function, retain file-level selection.
            None => true,
            Some(functions) => {
                let Some(name) = mutant.function.as_deref() else {
                    return true;
                };
                functions.iter().any(|(function, from, to)| {
                    function_name_matches(name, function)
                        && *from <= mutant.span.line
                        && mutant.span.line <= *to
                })
            }
        }
    });
    Ok(matching)
}

struct ChangedFunctionCollector {
    spans: Vec<(String, usize, usize)>,
}

impl<'ast> Visit<'ast> for ChangedFunctionCollector {
    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        let span = node.span();
        self.spans.push((
            node.sig.ident.to_string(),
            span.start().line,
            span.end().line,
        ));
        visit::visit_item_fn(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        let span = node.span();
        self.spans.push((
            node.sig.ident.to_string(),
            span.start().line,
            span.end().line,
        ));
        visit::visit_impl_item_fn(self, node);
    }
}

fn changed_line_ranges(
    root: &Path,
    git_top: &Path,
    base: &str,
) -> Result<std::collections::BTreeMap<String, Vec<(usize, usize)>>> {
    use std::collections::BTreeMap;
    let diff = Command::new("git")
        .args(["-c", "core.quotePath=false", "-C"])
        .arg(git_top)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--no-renames",
            "--unified=0",
        ])
        .arg(base)
        .arg("--")
        .output()
        .context("cannot execute git diff for changed functions")?;
    if !diff.status.success() {
        bail!(
            "git diff failed for base {base}: {}",
            String::from_utf8_lossy(&diff.stderr).trim()
        );
    }
    let mut ranges: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut current = None;
    for line in String::from_utf8_lossy(&diff.stdout).lines() {
        if let Some(name) = line.strip_prefix("+++ b/") {
            current = git_top
                .join(name)
                .strip_prefix(root)
                .ok()
                .map(|path| path.to_string_lossy().replace('\\', "/"));
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            let Some(path) = current.as_ref() else {
                continue;
            };
            let Some(new_lines) = hunk.split_whitespace().find(|part| part.starts_with('+')) else {
                continue;
            };
            let mut parts = new_lines.trim_start_matches('+').split(',');
            let Ok(start) = parts.next().unwrap_or("").parse::<usize>() else {
                continue;
            };
            let count = parts
                .next()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(1);
            let end = start.saturating_add(count.saturating_sub(1));
            ranges.entry(path.clone()).or_default().push((start, end));
        }
    }
    Ok(ranges)
}

#[derive(Clone, Debug, Serialize)]
struct SuppressedMutant {
    operator: String,
    reason: &'static str,
}

/// Stable candidate precedence: file and starting byte first, then operator
/// and replacement. Exact-range alternative replacements are independent
/// single-mutant experiments and remain valid. Distinct operator IDs are
/// also independent semantic experiments (e.g. TTL removal vs its arguments).
/// Conflicting non-identical ranges *within one operator* are suppressed.
fn mutant_order(a: &Mutant, b: &Mutant) -> std::cmp::Ordering {
    a.file
        .cmp(&b.file)
        .then(a.start_byte.cmp(&b.start_byte))
        .then(a.operator.cmp(&b.operator))
        .then(a.replacement.cmp(&b.replacement))
        .then(a.end_byte.cmp(&b.end_byte))
        .then(a.original.cmp(&b.original))
        .then(a.function.cmp(&b.function))
        .then(a.description.cmp(&b.description))
}

fn suppress_equivalent_mutants(mut mutants: Vec<Mutant>) -> (Vec<Mutant>, Vec<SuppressedMutant>) {
    use std::collections::HashSet;

    // Selection must not inherit recognizer registration or filesystem order.
    mutants.sort_by(mutant_order);

    let mut seen = HashSet::new();
    let mut retained = Vec::with_capacity(mutants.len());
    let mut suppressed = Vec::new();
    let mut file = None;
    let mut active_spans: Vec<(usize, usize, String)> = Vec::new();

    for mutant in mutants {
        if file.as_ref() != Some(&mutant.file) {
            file = Some(mutant.file.clone());
            active_spans.clear();
        }
        // Sorted starts make intervals ending before the next candidate safe
        // to forget; only concurrently active spans can overlap it.
        active_spans.retain(|(_, end, _)| *end > mutant.start_byte);

        let duplicate = (
            mutant.file.clone(),
            mutant.start_byte,
            mutant.end_byte,
            mutant.original.clone(),
            mutant.replacement.clone(),
        );
        let reason = if mutant.original == mutant.replacement {
            Some("unchanged replacement")
        } else if !seen.insert(duplicate) {
            Some("duplicate source edit")
        } else if active_spans.iter().any(|(start, end, operator)| {
            operator == &mutant.operator
                && *start < mutant.end_byte
                && mutant.start_byte < *end
                && (*start != mutant.start_byte || *end != mutant.end_byte)
        }) {
            Some("overlapping source span")
        } else {
            None
        };
        if let Some(reason) = reason {
            suppressed.push(SuppressedMutant {
                operator: mutant.operator,
                reason,
            });
        } else {
            active_spans.push((mutant.start_byte, mutant.end_byte, mutant.operator.clone()));
            retained.push(mutant);
        }
    }
    (retained, suppressed)
}

#[cfg(test)]
fn discover_mutants(
    root: &Path,
    operator: Option<&str>,
    file_filter: Option<&str>,
    function_filter: Option<&str>,
    exclusions: &GlobSet,
) -> Result<Vec<Mutant>> {
    let files: Vec<String> = file_filter.map(str::to_owned).into_iter().collect();
    let functions: Vec<String> = function_filter.map(str::to_owned).into_iter().collect();
    Ok(discover_mutants_with_suppressions(root, None, operator, &files, &functions, exclusions)?.0)
}

fn validate_source_nesting(source: &str, path: &Path) -> Result<()> {
    if parser::validate_nesting(source).is_err() {
        bail!(
            "Rust source nesting in {} exceeds supported depth {}",
            path.display(),
            MAX_RUST_SYNTAX_NESTING
        );
    }
    Ok(())
}

fn read_rust_source(path: &Path) -> Result<String> {
    let metadata =
        fs::metadata(path).with_context(|| format!("cannot inspect {}", path.display()))?;
    if metadata.len() > MAX_RUST_SOURCE_BYTES {
        bail!(
            "Rust source file {} is {} bytes; maximum supported size is {} bytes",
            path.display(),
            metadata.len(),
            MAX_RUST_SOURCE_BYTES
        );
    }
    fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

/// Whether `attribute` is the SDK attribute `name`: bare (`#[contractimpl]`)
/// or `#[soroban_sdk::contractimpl]`. Similarly named attributes such as
/// `#[my_contractimpl]` or `#[other::contractimpl]` do not match.
fn is_sdk_attribute(attribute: &syn::Attribute, name: &str) -> bool {
    let segments: Vec<String> = attribute
        .path()
        .segments
        .iter()
        .map(|segment| ident_unraw(&segment.ident))
        .collect();
    match segments.as_slice() {
        [only] => only == name,
        [krate, last] => krate == "soroban_sdk" && last == name,
        _ => false,
    }
}

/// The client type named by `#[contractclient(name = "...")]`, if given.
fn contractclient_name(attribute: &syn::Attribute) -> Option<String> {
    let mut name = None;
    let _ = attribute.parse_nested_meta(|meta| {
        if meta.path.is_ident("name") {
            let value: syn::LitStr = meta.value()?.parse()?;
            name = Some(value.value());
        } else if meta.input.peek(syn::Token![=]) {
            let _: Expr = meta.value()?.parse()?;
        }
        Ok(())
    });
    name
}

/// Client type names generated by `#[contractclient]` traits (inline modules
/// included): the explicit `name = "..."`, else `<Trait>Client`.
fn generated_client_names(items: &[Item]) -> std::collections::HashSet<String> {
    fn walk(items: &[Item], out: &mut std::collections::HashSet<String>) {
        for item in items {
            match item {
                Item::Trait(item_trait) => {
                    if let Some(attribute) = item_trait
                        .attrs
                        .iter()
                        .find(|attribute| is_sdk_attribute(attribute, "contractclient"))
                    {
                        out.insert(contractclient_name(attribute).unwrap_or_else(|| {
                            format!("{}Client", ident_unraw(&item_trait.ident))
                        }));
                    }
                }
                Item::Mod(item_mod) => {
                    if let Some((_, inner)) = &item_mod.content {
                        walk(inner, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = std::collections::HashSet::new();
    walk(items, &mut out);
    out
}

/// Stable textual key for a type, used only to compare declared callee
/// signatures for exact compatibility (CALL-004).
fn call_type_key(ty: &Type) -> String {
    match ty {
        Type::Path(type_path) => type_path
            .path
            .segments
            .iter()
            .map(|segment| {
                let args = match &segment.arguments {
                    syn::PathArguments::None => String::new(),
                    syn::PathArguments::AngleBracketed(args) => format!(
                        "<{}>",
                        args.args
                            .iter()
                            .map(|arg| match arg {
                                syn::GenericArgument::Type(inner) => call_type_key(inner),
                                _ => "?".to_owned(),
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                    syn::PathArguments::Parenthesized(args) => format!(
                        "({})",
                        args.inputs
                            .iter()
                            .map(call_type_key)
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                };
                format!("{}{args}", ident_unraw(&segment.ident))
            })
            .collect::<Vec<_>>()
            .join("::"),
        Type::Reference(reference) => format!("&{}", call_type_key(&reference.elem)),
        Type::Tuple(tuple) => format!(
            "({})",
            tuple
                .elems
                .iter()
                .map(call_type_key)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Type::Paren(paren) => call_type_key(&paren.elem),
        Type::Group(group) => call_type_key(&group.elem),
        _ => "?".to_owned(),
    }
}

/// `(name, signature key)` for every method declared by a
/// `#[contractclient]` trait in this file (inline modules included), in
/// declaration order. The signature key covers the argument types after the
/// leading `Env` parameter plus the return type, so two entries are
/// compatible only when both match exactly. Generic methods and methods
/// without an explicit leading `Env` parameter are not declared evidence.
fn declared_contractclient_methods(
    items: &[Item],
    aliases: &std::collections::HashMap<String, SorobanAlias>,
) -> Vec<(String, String)> {
    fn walk(
        items: &[Item],
        aliases: &std::collections::HashMap<String, SorobanAlias>,
        out: &mut Vec<(String, String)>,
    ) {
        for item in items {
            match item {
                Item::Trait(item_trait)
                    if item_trait
                        .attrs
                        .iter()
                        .any(|attribute| is_sdk_attribute(attribute, "contractclient")) =>
                {
                    for trait_item in &item_trait.items {
                        let syn::TraitItem::Fn(method) = trait_item else {
                            continue;
                        };
                        let sig = normalized_soroban_signature(&method.sig, aliases);
                        if !sig.generics.params.is_empty() {
                            continue;
                        }
                        let mut inputs = sig.inputs.iter();
                        let Some(FnArg::Typed(first)) = inputs.next() else {
                            continue;
                        };
                        if !type_is_env(&first.ty) {
                            continue;
                        }
                        let mut arg_keys = Vec::new();
                        let mut supported = true;
                        for input in inputs {
                            match input {
                                FnArg::Typed(typed) => arg_keys.push(call_type_key(&typed.ty)),
                                FnArg::Receiver(_) => supported = false,
                            }
                        }
                        if !supported {
                            continue;
                        }
                        let return_key = match &sig.output {
                            syn::ReturnType::Default => "()".to_owned(),
                            syn::ReturnType::Type(_, ty) => {
                                let mut ty = (**ty).clone();
                                normalize_soroban_type(&mut ty, aliases);
                                call_type_key(&ty)
                            }
                        };
                        let entry = (
                            ident_unraw(&sig.ident),
                            format!("({})->{}", arg_keys.join(","), return_key),
                        );
                        if !out.contains(&entry) {
                            out.push(entry);
                        }
                    }
                }
                Item::Mod(item_mod) => {
                    if let Some((_, inner)) = &item_mod.content {
                        let inner_aliases = soroban_aliases(inner);
                        walk(
                            inner,
                            if inner_aliases.is_empty() {
                                aliases
                            } else {
                                &inner_aliases
                            },
                            out,
                        );
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(items, aliases, &mut out);
    out
}

/// Recognizes the function-symbol argument of a direct `invoke_contract`
/// call: `&Symbol::new(&env, "name")` or `&symbol_short!("name")` where
/// `env` is an explicit `Env` parameter. Returns the declared name and a
/// builder for the same-shaped replacement naming another declared
/// function; `symbol_short!` replacements are refused for names over its
/// 9-character limit.
type InvokeSymbolReplacement = Box<dyn Fn(&str) -> Option<String>>;

fn invoke_symbol_literal(
    arg: &Expr,
    env_params: &[String],
) -> Option<(String, InvokeSymbolReplacement)> {
    let Expr::Reference(reference) = arg else {
        return None;
    };
    match reference.expr.as_ref() {
        Expr::Call(call) if call.args.len() == 2 => {
            let Expr::Path(path) = call.func.as_ref() else {
                return None;
            };
            let segments: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|segment| ident_unraw(&segment.ident))
                .collect();
            if !matches!(
                segments
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["Symbol", "new"] | ["soroban_sdk", "Symbol", "new"]
            ) {
                return None;
            }
            let env_name = match call.args.first() {
                Some(Expr::Reference(env_ref)) => receiver_ident(&env_ref.expr)?,
                _ => return None,
            };
            if !contains_ident(env_params, &env_name) {
                return None;
            }
            let Some(Expr::Lit(lit)) = call.args.iter().nth(1) else {
                return None;
            };
            let syn::Lit::Str(name) = &lit.lit else {
                return None;
            };
            Some((
                name.value(),
                Box::new(move |alternate: &str| {
                    Some(format!("&Symbol::new(&{env_name}, \"{alternate}\")"))
                }),
            ))
        }
        Expr::Macro(mac) => {
            let segments: Vec<String> = mac
                .mac
                .path
                .segments
                .iter()
                .map(|segment| ident_unraw(&segment.ident))
                .collect();
            if !matches!(
                segments
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["symbol_short"] | ["soroban_sdk", "symbol_short"]
            ) {
                return None;
            }
            let name: syn::LitStr = syn::parse2(mac.mac.tokens.clone()).ok()?;
            Some((
                name.value(),
                Box::new(|alternate: &str| {
                    (alternate.len() <= 9).then(|| format!("&symbol_short!(\"{alternate}\")"))
                }),
            ))
        }
        _ => None,
    }
}

/// Optional discovery behaviors (all off by default).
#[derive(Clone, Copy, Debug, Default)]
struct DiscoveryOptions<'a> {
    operators: &'a [String],
    excluded_operators: &'a [String],
    production_only: bool,
    /// Follow literal `include!("path")` items to files inside the project root.
    follow_includes: bool,
    /// Only mutate `#[contractimpl]` entrypoints.
    entrypoints_only: bool,
}

/// One `include!(...)` item found in a parsed file.
enum IncludeRef {
    Literal(String),
    NonLiteral,
}

#[derive(Default)]
struct IncludeCollector {
    references: Vec<IncludeRef>,
    production_only: bool,
}

impl<'ast> Visit<'ast> for IncludeCollector {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !(self.production_only && node.attrs.iter().any(is_test_only_attr)) {
            visit::visit_item_mod(self, node);
        }
    }
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if !(self.production_only && node.attrs.iter().any(is_test_only_attr)) {
            visit::visit_item_fn(self, node);
        }
    }
    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        let path = &node.mac.path;
        let is_include = path.is_ident("include")
            || (path.segments.len() == 2
                && path
                    .segments
                    .first()
                    .is_some_and(|segment| segment.ident == "std" || segment.ident == "core")
                && path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "include"));
        if is_include {
            match syn::parse2::<syn::LitStr>(node.mac.tokens.clone()) {
                Ok(literal) => self.references.push(IncludeRef::Literal(literal.value())),
                Err(_) => self.references.push(IncludeRef::NonLiteral),
            }
        }
        visit::visit_item_macro(self, node);
    }
}

fn collect_includes(file: &syn::File, production_only: bool) -> Vec<IncludeRef> {
    let mut collector = IncludeCollector {
        production_only,
        ..IncludeCollector::default()
    };
    collector.visit_file(file);
    collector.references
}

struct IncludeContext<'a> {
    production_only: bool,
    root: &'a Path,
    package_dirs: Option<&'a [PathBuf]>,
    exclusions: &'a GlobSet,
    entrypoints_only: bool,
    directives: &'a mut Vec<(PathBuf, usize, usize, String)>,
    /// Canonical paths already discovered, from the directory walk or an include.
    visited: std::collections::HashSet<PathBuf>,
}

/// Discovers files reached by literal `include!` items, conservatively.
///
/// Only string-literal paths that resolve (relative to the including file) to a
/// file inside the project root are followed. Expressions, absolute paths,
/// missing or external files, and cycles are skipped with a warning; files
/// already discovered (including the ones the directory walk found) are never
/// discovered twice. Exclusions and `--package` still apply.
fn follow_includes(
    includer: &Path,
    references: Vec<IncludeRef>,
    ctx: &mut IncludeContext<'_>,
    stack: &mut Vec<PathBuf>,
    mutants: &mut Vec<Mutant>,
    stats: &mut DiscoveryStats,
) -> Result<()> {
    let shown = normalized_report_path(includer.strip_prefix(ctx.root).unwrap_or(includer));
    for reference in references {
        let literal = match reference {
            IncludeRef::Literal(value) => value,
            IncludeRef::NonLiteral => {
                diagnostics::warning(&format!(
                    "include! in {shown} is not followed: only string literal paths are supported"
                ));
                continue;
            }
        };
        if Path::new(&literal).is_absolute() {
            diagnostics::warning(&format!(
                "include! of {literal:?} in {shown} is not followed: absolute paths are not supported"
            ));
            continue;
        }
        let Some(parent) = includer.parent() else {
            continue;
        };
        let Ok(target) = parent.join(&literal).canonicalize() else {
            diagnostics::warning(&format!(
                "include! of {literal:?} in {shown} is not followed: file not found"
            ));
            continue;
        };
        if !target.starts_with(ctx.root) {
            diagnostics::warning(&format!(
                "include! of {literal:?} in {shown} is not followed: path is outside the project root"
            ));
            continue;
        }
        if !target.is_file() {
            continue;
        }
        let relative = target
            .strip_prefix(ctx.root)
            .unwrap_or(&target)
            .to_path_buf();
        let in_ignored_dir = relative.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some(
                    ".git"
                        | "target"
                        | ".soro-mutants-target"
                        | ".soro-mutants-worktree"
                        | "mutants.out"
                        | "node_modules"
                )
            )
        });
        if in_ignored_dir
            || ctx.exclusions.is_match(&relative)
            || (ctx.production_only && is_test_only_path(&relative))
        {
            continue;
        }
        if let Some(allowed) = ctx.package_dirs {
            if !allowed.iter().any(|dir| target.starts_with(dir)) {
                continue;
            }
        }
        if stack.contains(&target) {
            diagnostics::warning(&format!(
                "include! of {literal:?} in {shown} is not followed: include cycle"
            ));
            continue;
        }
        if !ctx.visited.insert(target.clone()) {
            continue;
        }

        let source = read_rust_source(&target)?;
        validate_source_nesting(&source, &target)?;
        let mut syntax = match syn::parse_file(&source) {
            Ok(file) => file,
            Err(_) => {
                stats.unparsable_files.push(relative);
                continue;
            }
        };
        stats.files_scanned += 1;
        let test_ranges = if ctx.production_only {
            test_only_ranges(&source, &syntax)
        } else {
            Vec::new()
        };
        ctx.directives
            .extend(resolve_directives(&source, &relative, &syntax)?);
        sdk_reexports::normalize_with_external(&mut syntax, &target, ctx.root, ctx.exclusions);
        let nested = collect_includes(&syntax, ctx.production_only);
        let mut visitor =
            SemanticVisitor::new(&source, relative).with_entrypoints_only(ctx.entrypoints_only);
        visitor.visit_file(&syntax);
        mutants.extend(visitor.mutants.into_iter().filter(|m| {
            !test_ranges
                .iter()
                .any(|(start, end)| (*start..*end).contains(&m.start_byte))
        }));
        stats.skipped.extend(visitor.skipped);

        stack.push(target.clone());
        follow_includes(&target, nested, ctx, stack, mutants, stats)?;
        stack.pop();
    }
    Ok(())
}

const SUPPRESSED_BY_DIRECTIVE: &str = "source suppression directive";
const DIRECTIVE_PREFIX: &str = "soro-mutants:";

/// Rejects an operator that is both selected and excluded in one run.
fn validate_operator_selection(operators: &[String], excluded: &[String]) -> Result<()> {
    if let Some(operator) = operators.iter().find(|op| excluded.contains(*op)) {
        bail!(
            "operator {operator} is both selected with --operator and excluded with --exclude-operator; remove one of the two"
        );
    }
    Ok(())
}

/// Stable label for cache identity and reports: sorted, deduplicated operator
/// IDs, then any exclusions and the production-only profile. A single
/// --operator with no other options yields the same label as before.
fn selection_identity(
    operators: &[String],
    excluded: &[String],
    production_only: bool,
) -> Option<String> {
    use std::collections::BTreeSet;

    let selected: BTreeSet<&str> = operators.iter().map(String::as_str).collect();
    let excluded_ids: BTreeSet<&str> = excluded.iter().map(String::as_str).collect();
    let mut parts: Vec<String> = Vec::new();
    if !selected.is_empty() {
        parts.push(selected.into_iter().collect::<Vec<_>>().join(","));
    }
    if !excluded_ids.is_empty() {
        parts.push(format!(
            "exclude-operator={}",
            excluded_ids.into_iter().collect::<Vec<_>>().join(",")
        ));
    }
    if production_only {
        parts.push("production-only".to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(";"))
}

/// Test-only files: `tests/` or `test/` directories, `tests.rs`, `test.rs`,
/// and `*_test.rs` / `*_tests.rs` files.
fn is_test_only_path(relative: &Path) -> bool {
    let in_test_dir = relative
        .components()
        .any(|component| matches!(component.as_os_str().to_str(), Some("tests" | "test")));
    let file_name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    in_test_dir
        || file_name == "tests.rs"
        || file_name == "test.rs"
        || file_name.ends_with("_test.rs")
        || file_name.ends_with("_tests.rs")
}

fn is_test_only_attr(attr: &syn::Attribute) -> bool {
    if attr.path().is_ident("test") {
        return true;
    }
    if attr.path().is_ident("cfg") {
        if let syn::Meta::List(list) = &attr.meta {
            return list.tokens.to_string() == "test";
        }
    }
    false
}

/// Byte ranges of test-only modules and functions, including nested items.
fn test_only_ranges(source: &str, file: &syn::File) -> Vec<(usize, usize)> {
    use syn::spanned::Spanned;
    struct TestRanges<'a> {
        source: &'a str,
        ranges: Vec<(usize, usize)>,
    }
    impl<'ast> Visit<'ast> for TestRanges<'_> {
        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            if item.attrs.iter().any(is_test_only_attr) {
                if let Some((start, end, _)) = span_to_offsets(self.source, item.span()) {
                    self.ranges.push((start, end));
                }
            } else {
                visit::visit_item_mod(self, item);
            }
        }
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            if item.attrs.iter().any(is_test_only_attr) {
                if let Some((start, end, _)) = span_to_offsets(self.source, item.span()) {
                    self.ranges.push((start, end));
                }
            } else {
                visit::visit_item_fn(self, item);
            }
        }
    }
    let mut visitor = TestRanges {
        source,
        ranges: Vec::new(),
    };
    visitor.visit_file(file);
    visitor.ranges
}

/// Parses `allow(OPERATOR) reason: TEXT` after the directive prefix.
fn parse_directive_operator(body: &str) -> std::result::Result<String, String> {
    let rest = body
        .strip_prefix("allow(")
        .ok_or("expected allow(OPERATOR) reason: TEXT")?;
    let (id, rest) = rest
        .split_once(')')
        .ok_or("missing ')' after the operator ID")?;
    let operator = parse_operator(id.trim())?;
    let reason = rest
        .trim_start()
        .strip_prefix("reason:")
        .ok_or("a 'reason: TEXT' clause is mandatory")?;
    if reason.trim().is_empty() {
        return Err("the reason text must not be empty".to_owned());
    }
    Ok(operator)
}

/// Collects `// soro-mutants: allow(OPERATOR) reason: TEXT` line comments.
/// Each directive targets the next non-blank, non-comment line. Returns
/// (target line, operator) pairs; malformed directives are errors.
fn parse_suppression_directives(source: &str, relative: &Path) -> Result<Vec<(usize, String)>> {
    if !source.contains(DIRECTIVE_PREFIX) {
        return Ok(Vec::new());
    }
    // Mask literal spans before scanning comments so strings cannot imitate
    // either line comments or nested block-comment delimiters.
    fn mask_literals(
        source: &str,
        stream: proc_macro2::TokenStream,
        masked: &mut [u8],
    ) -> Result<()> {
        for token in stream {
            match token {
                proc_macro2::TokenTree::Literal(literal) => {
                    let (start, end, _) = span_to_offsets(source, literal.span())
                        .ok_or_else(|| anyhow::anyhow!("cannot resolve literal span"))?;
                    for byte in &mut masked[start..end] {
                        if *byte != b'\n' {
                            *byte = b' ';
                        }
                    }
                }
                proc_macro2::TokenTree::Group(group) => {
                    mask_literals(source, group.stream(), masked)?
                }
                _ => {}
            }
        }
        Ok(())
    }
    let tokens = source
        .parse::<proc_macro2::TokenStream>()
        .map_err(|error| anyhow::anyhow!("cannot tokenize {}: {error}", relative.display()))?;
    let mut masked = source.as_bytes().to_vec();
    mask_literals(source, tokens, &mut masked)?;
    let mut code = source.as_bytes().to_vec();
    let mut comment_lines = std::collections::HashSet::new();
    let mut depth = 0usize;
    let mut line = 1usize;
    let mut line_start = 0usize;
    let mut index = 0usize;
    while index < masked.len() {
        if masked[index] == b'\n' {
            line += 1;
            line_start = index + 1;
            index += 1;
            continue;
        }
        let next = masked.get(index + 1).copied();
        if depth == 0 && masked[index] == b'/' && next == Some(b'/') {
            if masked[line_start..index]
                .iter()
                .all(u8::is_ascii_whitespace)
            {
                comment_lines.insert(line);
            }
            while index < masked.len() && masked[index] != b'\n' {
                code[index] = b' ';
                index += 1;
            }
        } else if masked[index] == b'/' && next == Some(b'*') {
            depth += 1;
            code[index] = b' ';
            code[index + 1] = b' ';
            index += 2;
        } else if depth > 0 && masked[index] == b'*' && next == Some(b'/') {
            depth -= 1;
            code[index] = b' ';
            code[index + 1] = b' ';
            index += 2;
        } else {
            if depth > 0 {
                code[index] = b' ';
            }
            index += 1;
        }
    }
    let code = String::from_utf8(code)
        .map_err(|error| anyhow::anyhow!("invalid comment boundaries: {error}"))?;
    let code_lines: Vec<&str> = code.lines().collect();
    let lines: Vec<&str> = source.lines().collect();
    let mut directives = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !comment_lines.contains(&(index + 1)) {
            continue;
        }
        let Some(comment) = line.trim_start().strip_prefix("//") else {
            continue;
        };
        let Some(body) = comment.trim_start().strip_prefix(DIRECTIVE_PREFIX) else {
            continue;
        };
        let location = format!("{}:{}", relative.display(), index + 1);
        let operator = match parse_directive_operator(body.trim_start()) {
            Ok(operator) => operator,
            Err(reason) => bail!("{location}: malformed soro-mutants directive: {reason}"),
        };
        let target = code_lines
            .iter()
            .enumerate()
            .skip(index + 1)
            .find(|(_, next)| {
                let next = next.trim();
                !next.is_empty()
            })
            .map(|(target_index, _)| target_index + 1);
        match target {
            Some(target) => directives.push((target, operator)),
            None => bail!("{location}: soro-mutants directive is not followed by a statement"),
        }
    }
    Ok(directives)
}

/// Resolves each directive to the entire following statement, including multiline calls.
fn resolve_directives(
    source: &str,
    file: &Path,
    syntax: &syn::File,
) -> Result<Vec<(PathBuf, usize, usize, String)>> {
    use syn::spanned::Spanned;
    struct Statements<'a> {
        source: &'a str,
        ranges: Vec<(usize, usize, usize)>,
    }
    impl<'ast> Visit<'ast> for Statements<'_> {
        fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
            if let Some((start, end, span)) = span_to_offsets(self.source, stmt.span()) {
                self.ranges.push((span.line, start, end));
            }
            visit::visit_stmt(self, stmt);
        }
    }
    let mut statements = Statements {
        source,
        ranges: Vec::new(),
    };
    statements.visit_file(syntax);
    parse_suppression_directives(source, file)?
        .into_iter()
        .map(|(line, operator)| {
            let (_, start, end) = statements
                .ranges
                .iter()
                .filter(|(start_line, _, _)| *start_line == line)
                .min_by_key(|(_, start, end)| (*start, std::cmp::Reverse(end - start)))
                .copied()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "{}:{line}: directive must precede a Rust statement",
                        file.display()
                    )
                })?;
            Ok((file.to_path_buf(), start, end, operator))
        })
        .collect()
}

fn apply_suppression_directives(
    mutants: Vec<Mutant>,
    directives: &[(PathBuf, usize, usize, String)],
) -> (Vec<Mutant>, Vec<SuppressedMutant>) {
    let mut retained = Vec::with_capacity(mutants.len());
    let mut suppressed = Vec::new();
    for mutant in mutants {
        let directed = directives.iter().any(|(file, start, end, operator)| {
            *file == mutant.file
                && (*start..*end).contains(&mutant.start_byte)
                && *operator == mutant.operator
        });
        if directed {
            suppressed.push(SuppressedMutant {
                operator: mutant.operator,
                reason: SUPPRESSED_BY_DIRECTIVE,
            });
        } else {
            retained.push(mutant);
        }
    }
    (retained, suppressed)
}

fn discover_mutants_with_suppressions(
    root: &Path,
    package_dirs: Option<&[PathBuf]>,
    operator: Option<&str>,
    file_filter: &[String],
    function_filter: &[String],
    exclusions: &GlobSet,
) -> Result<(Vec<Mutant>, Vec<SuppressedMutant>)> {
    let discovery = discover_mutants_detailed(
        root,
        package_dirs,
        operator,
        file_filter,
        function_filter,
        exclusions,
    )?;
    Ok((discovery.mutants, discovery.suppressed))
}

/// Discovery output plus the facts needed to explain an empty selection.
struct Discovery {
    mutants: Vec<Mutant>,
    suppressed: Vec<SuppressedMutant>,
    stats: DiscoveryStats,
}

#[derive(Default)]
struct DiscoveryStats {
    /// Rust source files that were read and parsed successfully.
    files_scanned: usize,
    /// Project-relative Rust source files skipped because they failed to parse.
    unparsable_files: Vec<PathBuf>,
    /// Mutants found before operator/file/function filters and suppression.
    candidates: usize,
    /// Sink-like calls that produced no mutant, after `--file`/`--function`
    /// selection, in deterministic order (#371).
    skipped: Vec<SkippedCandidate>,
}

/// Why a call that looks like a supported Soroban sink produced no mutant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum SkipReason {
    /// The receiver is not a simple binding or a recognized `env`/client
    /// chain, e.g. `self.admin.require_auth()` or `get_admin(&e).require_auth()`.
    UnsupportedReceiver,
    /// The receiver is a simple binding, but nothing in the function proves
    /// its Soroban type (an untyped or lookalike `Address`, token client,
    /// `Env`, or event struct).
    MissingTypeEvidence,
    /// The method name matches, but the argument count is not a supported
    /// shape for it (e.g. `transfer` with two arguments).
    UnsupportedShape,
}

impl SkipReason {
    fn label(self) -> &'static str {
        match self {
            Self::UnsupportedReceiver => "unsupported receiver",
            Self::MissingTypeEvidence => "missing type evidence",
            Self::UnsupportedShape => "unsupported shape",
        }
    }
}

/// One skipped sink-like call. Carries no source text by design.
#[derive(Clone, Debug, Serialize)]
struct SkippedCandidate {
    #[serde(serialize_with = "serialize_portable_path")]
    file: PathBuf,
    function: Option<String>,
    line: usize,
    column: usize,
    method: String,
    reason: SkipReason,
}

/// Method names that some operator recognizes, with the argument counts it
/// supports. Calls with any other name are never reported as skipped.
fn supported_sink_arities(method: &str) -> Option<&'static [usize]> {
    match method {
        "require_auth" => Some(&[0]),
        "require_auth_for_args" => Some(&[1]),
        "transfer" | "invoke_contract" => Some(&[3]),
        "approve" | "transfer_from" => Some(&[4]),
        "allowance" => Some(&[2]),
        "burn_from" => Some(&[3]),
        // Typed events take `&env`; `env.events().publish(topics, data)` two.
        "publish" => Some(&[1, 2]),
        // Instance storage takes two arguments, keyed storage three.
        "extend_ttl" => Some(&[2, 3]),
        _ => None,
    }
}

/// `SkipReason` counts in a fixed order, every reason always present.
#[derive(Serialize)]
struct SkippedCounts {
    unsupported_receiver: usize,
    missing_type_evidence: usize,
    unsupported_shape: usize,
}

impl SkippedCounts {
    fn of(skipped: &[SkippedCandidate]) -> Self {
        let count = |reason| skipped.iter().filter(|c| c.reason == reason).count();
        Self {
            unsupported_receiver: count(SkipReason::UnsupportedReceiver),
            missing_type_evidence: count(SkipReason::MissingTypeEvidence),
            unsupported_shape: count(SkipReason::UnsupportedShape),
        }
    }
}

#[derive(Serialize)]
struct SkippedReport<'a> {
    total: usize,
    counts: SkippedCounts,
    candidates: &'a [SkippedCandidate],
}

impl<'a> SkippedReport<'a> {
    fn new(skipped: &'a [SkippedCandidate]) -> Self {
        Self {
            total: skipped.len(),
            counts: SkippedCounts::of(skipped),
            candidates: skipped,
        }
    }
}

fn print_skipped(report: &mut dyn Write, skipped: &[SkippedCandidate]) -> Result<()> {
    let counts = SkippedCounts::of(skipped);
    writeln!(
        report,
        "Skipped candidates: {} (unsupported receiver: {}, missing type evidence: {}, unsupported shape: {})",
        skipped.len(),
        counts.unsupported_receiver,
        counts.missing_type_evidence,
        counts.unsupported_shape
    )?;
    for candidate in skipped {
        writeln!(
            report,
            "  {}:{}:{} {} in {}: {}",
            normalized_report_path(&candidate.file),
            candidate.line,
            candidate.column,
            candidate.method,
            candidate.function.as_deref().unwrap_or("<no function>"),
            candidate.reason.label()
        )?;
    }
    Ok(())
}

fn discover_mutants_detailed(
    root: &Path,
    package_dirs: Option<&[PathBuf]>,
    operator: Option<&str>,
    file_filter: &[String],
    function_filter: &[String],
    exclusions: &GlobSet,
) -> Result<Discovery> {
    discover_mutants_with_options(
        root,
        package_dirs,
        operator,
        file_filter,
        function_filter,
        exclusions,
        DiscoveryOptions::default(),
    )
}

fn discover_mutants_with_options(
    root: &Path,
    package_dirs: Option<&[PathBuf]>,
    operator: Option<&str>,
    file_filter: &[String],
    function_filter: &[String],
    exclusions: &GlobSet,
    options: DiscoveryOptions<'_>,
) -> Result<Discovery> {
    let mut stats = DiscoveryStats::default();
    let mut visited_files = std::collections::HashSet::new();
    let mut pending_includes: Vec<(PathBuf, Vec<IncludeRef>)> = Vec::new();
    let mut directives = Vec::new();
    let root = root
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", root.display()))?;
    let mut mutants = Vec::new();

    for entry in WalkDir::new(&root).into_iter().filter_entry(|entry| {
        if ignored_entry(entry, &root) {
            return false;
        }
        if entry.path() != root
            && exclusions.is_match(entry.path().strip_prefix(&root).unwrap_or(entry.path()))
        {
            return false;
        }
        if let Some(allowed) = package_dirs {
            let p = entry.path();
            if entry.file_type().is_dir() {
                if !allowed
                    .iter()
                    .any(|dir| dir.starts_with(p) || p.starts_with(dir))
                {
                    return false;
                }
            } else if !allowed.iter().any(|dir| p.starts_with(dir)) {
                return false;
            }
        }
        true
    }) {
        let entry = entry?;
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|s| s.to_str()) != Some("rs")
        {
            continue;
        }

        if options.production_only
            && is_test_only_path(entry.path().strip_prefix(&root).unwrap_or(entry.path()))
        {
            continue;
        }
        let source = read_rust_source(entry.path())?;
        validate_source_nesting(&source, entry.path())?;
        let relative = entry
            .path()
            .strip_prefix(&root)
            .unwrap_or(entry.path())
            .to_path_buf();
        let mut syntax = match syn::parse_file(&source) {
            Ok(syntax) => syntax,
            Err(_) => {
                stats.unparsable_files.push(relative);
                continue;
            }
        };
        stats.files_scanned += 1;

        let test_ranges = if options.production_only {
            test_only_ranges(&source, &syntax)
        } else {
            Vec::new()
        };
        directives.extend(resolve_directives(&source, &relative, &syntax)?);

        // Resolve explicit SDK re-exports in this file and eligible sibling modules.
        sdk_reexports::normalize_with_external(&mut syntax, entry.path(), &root, exclusions);
        let mut visitor =
            SemanticVisitor::new(&source, relative).with_entrypoints_only(options.entrypoints_only);
        visitor.visit_file(&syntax);
        mutants.extend(visitor.mutants.into_iter().filter(|m| {
            !test_ranges
                .iter()
                .any(|(start, end)| (*start..*end).contains(&m.start_byte))
        }));
        stats.skipped.extend(visitor.skipped);
        if options.follow_includes {
            if let Ok(canonical) = entry.path().canonicalize() {
                visited_files.insert(canonical.clone());
                pending_includes.push((
                    canonical,
                    collect_includes(&syntax, options.production_only),
                ));
            }
        }
    }

    if options.follow_includes {
        // Sorted so warnings and traversal never depend on directory order.
        pending_includes.sort_by(|left, right| left.0.cmp(&right.0));
        let mut context = IncludeContext {
            root: &root,
            package_dirs,
            exclusions,
            entrypoints_only: options.entrypoints_only,
            production_only: options.production_only,
            directives: &mut directives,
            visited: visited_files,
        };
        for (includer, references) in pending_includes {
            let mut stack = vec![includer.clone()];
            follow_includes(
                &includer,
                references,
                &mut context,
                &mut stack,
                &mut mutants,
                &mut stats,
            )?;
        }
    }

    Ok(finish_discovery(
        mutants,
        stats,
        operator,
        file_filter,
        function_filter,
        &directives,
        (options.operators, options.excluded_operators),
    ))
}

/// Parses one source file and returns its unfiltered candidate mutants.
fn recognize_source(source: &str, file: &Path) -> syn::Result<Vec<Mutant>> {
    let mut syntax = syn::parse_file(source)?;
    // Resolve only explicit local pub use soroban_sdk re-exports inside
    // this parsed file. Never consult other modules, crates, or glob imports.
    sdk_reexports::normalize(&mut syntax);
    let mut visitor = SemanticVisitor::new(source, file.to_path_buf());
    visitor.visit_file(&syntax);
    Ok(visitor.mutants)
}

/// Applies filters, suppression, ordering, and ID assignment.
fn finish_discovery(
    mut mutants: Vec<Mutant>,
    mut stats: DiscoveryStats,
    operator: Option<&str>,
    file_filter: &[String],
    function_filter: &[String],
    directives: &[(PathBuf, usize, usize, String)],
    (operators, excluded_operators): (&[String], &[String]),
) -> Discovery {
    stats.candidates = mutants.len();
    if !operators.is_empty() {
        mutants.retain(|m| operators.contains(&m.operator));
    }
    mutants.retain(|m| !excluded_operators.contains(&m.operator));
    if let Some(operator) = operator {
        mutants.retain(|m| m.operator == operator);
    }
    // #369: repeated selectors are a union within their group (`--file a
    // --file b` keeps mutants in either file) and groups intersect (a mutant
    // must also match one `--function`). A mutant matching several selectors
    // is kept once, so overlapping or duplicate selectors never duplicate it.
    if !file_filter.is_empty() {
        let normalized: Vec<String> = file_filter.iter().map(|f| f.replace('\\', "/")).collect();
        mutants.retain(|m| {
            let file = m.file.to_string_lossy().replace('\\', "/");
            normalized
                .iter()
                .any(|filter| file.ends_with(filter.as_str()))
        });
    }
    if !function_filter.is_empty() {
        mutants.retain(|m| {
            m.function.as_deref().is_some_and(|name| {
                function_filter
                    .iter()
                    .any(|filter| function_name_matches(name, filter))
            })
        });
    }

    // Skipped candidates honor the same file and function selectors as
    // mutants; they have no operator, so `--operator` does not apply.
    let normalized_files: Vec<String> = file_filter.iter().map(|f| f.replace('\\', "/")).collect();
    stats.skipped.retain(|candidate| {
        let file = candidate.file.to_string_lossy().replace('\\', "/");
        (normalized_files.is_empty()
            || normalized_files
                .iter()
                .any(|filter| file.ends_with(filter.as_str())))
            && (function_filter.is_empty()
                || candidate.function.as_deref().is_some_and(|name| {
                    function_filter
                        .iter()
                        .any(|filter| function_name_matches(name, filter))
                }))
    });
    stats.skipped.sort_by(|a, b| {
        (&a.file, a.line, a.column, &a.method, a.reason)
            .cmp(&(&b.file, b.line, b.column, &b.method, b.reason))
    });

    let (mutants, mut suppressed) = apply_suppression_directives(mutants, directives);
    let (mut mutants, equivalent) = suppress_equivalent_mutants(mutants);
    suppressed.extend(equivalent);

    // Total ordering must never inherit WalkDir's filesystem-dependent traversal order.
    // Keep the first four keys stable: IDs and shard assignments depend on them.
    mutants.sort_by(mutant_order);

    for (index, mutant) in mutants.iter_mut().enumerate() {
        mutant.id = format!("M{:04}", index + 1);
    }

    stats.unparsable_files.sort();
    Discovery {
        mutants,
        suppressed,
        stats,
    }
}

/// Discovers mutants in Rust source read from `input`.
///
/// `filename` only labels the results. No file is opened and no process is run.
fn discover_stdin_source(
    input: impl Read,
    filename: &Path,
    operator: Option<&str>,
    function_filter: Option<&str>,
) -> Result<Discovery> {
    let source = parser::read_bounded_source(input, filename).map_err(anyhow::Error::msg)?;
    validate_source_nesting(&source, filename)?;
    let mutants = recognize_source(&source, filename).map_err(|error| {
        let position = error.span().start();
        anyhow::anyhow!(
            "cannot parse {}:{}:{}: {error}",
            filename.display(),
            position.line,
            position.column + 1
        )
    })?;
    let stats = DiscoveryStats {
        files_scanned: 1,
        ..DiscoveryStats::default()
    };
    Ok(finish_discovery(
        mutants,
        stats,
        operator,
        &[],
        &function_filter
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        &resolve_directives(&source, filename, &syn::parse_file(&source)?)?,
        (&[], &[]),
    ))
}

/// Names bound anywhere in a function body (let, closure, match and loop
/// patterns), excluding nested items. Used so that a local closure or value
/// shadowing a helper name is never mistaken for the helper (AUTH-004).
#[derive(Default)]
struct BindingNames(std::collections::HashSet<String>);

impl<'ast> Visit<'ast> for BindingNames {
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
        self.0.insert(ident_unraw(&node.ident));
        visit::visit_pat_ident(self, node);
    }
}

/// Recognizes the single supported AUTH-004 helper shape: a non-generic,
/// non-async, non-variadic free function returning `()` whose body consists
/// only of `param.require_auth();` statements, where every `param` is a
/// simple parameter explicitly typed `Address` or `&Address`.
fn auth_helper(function: &ItemFn) -> Option<AuthHelper> {
    let sig = &function.sig;
    if !sig.generics.params.is_empty()
        || sig.generics.where_clause.is_some()
        || sig.asyncness.is_some()
        || sig.constness.is_some()
        || sig.unsafety.is_some()
        || sig.abi.is_some()
        || sig.variadic.is_some()
        || !matches!(sig.output, syn::ReturnType::Default)
        || function.block.stmts.is_empty()
    {
        return None;
    }

    let mut address_params = std::collections::HashMap::new();
    for (index, input) in sig.inputs.iter().enumerate() {
        let FnArg::Typed(pat_type) = input else {
            return None;
        };
        if let (Pat::Ident(ident), true) = (pat_type.pat.as_ref(), type_is_address(&pat_type.ty)) {
            if ident.by_ref.is_none() && ident.subpat.is_none() {
                let is_ref = matches!(pat_type.ty.as_ref(), Type::Reference(_));
                address_params.insert(ident_unraw(&ident.ident), (index, is_ref));
            }
        }
    }

    let mut sinks: Vec<(usize, String, bool)> = Vec::new();
    for stmt in &function.block.stmts {
        let Stmt::Expr(Expr::MethodCall(call), Some(_)) = stmt else {
            return None;
        };
        if !ident_eq(&call.method, "require_auth")
            || !call.args.is_empty()
            || call.turbofish.is_some()
        {
            return None;
        }
        let Expr::Path(receiver) = call.receiver.as_ref() else {
            return None;
        };
        let name = receiver_ident(&Expr::Path(receiver.clone()))?;
        let (index, is_ref) = *address_params.get(strip_raw_prefix(&name))?;
        if !sinks.iter().any(|(existing, _, _)| *existing == index) {
            sinks.push((index, name, is_ref));
        }
    }

    Some(AuthHelper {
        arity: sig.inputs.len(),
        sinks,
    })
}

fn recognized_lifecycle(sig: &Signature, body: &syn::Block) -> Option<LifecycleKind> {
    let envs = env_params(sig);
    if envs.is_empty() || address_params(sig).is_empty() {
        return None;
    }
    match ident_unraw(&sig.ident).as_str() {
        "initialize" | "init" | "__constructor" | "constructor" => {
            Some(LifecycleKind::Initialization)
        }
        "upgrade" if block_contains_upgrade_wasm(body, &envs) => Some(LifecycleKind::Upgrade),
        _ => None,
    }
}

fn block_contains_upgrade_wasm(body: &syn::Block, env_names: &[String]) -> bool {
    struct UpgradeScan<'a> {
        env_names: &'a [String],
        found: bool,
    }
    impl<'ast> Visit<'ast> for UpgradeScan<'_> {
        fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
            if ident_eq(&call.method, "update_current_contract_wasm") && call.args.len() == 1 {
                if let Expr::MethodCall(deployer) = call.receiver.as_ref() {
                    if ident_eq(&deployer.method, "deployer")
                        && deployer.args.is_empty()
                        && receiver_ident(&deployer.receiver)
                            .is_some_and(|name| contains_ident(self.env_names, &name))
                    {
                        self.found = true;
                    }
                }
            }
            visit::visit_expr_method_call(self, call);
        }
    }
    let mut scan = UpgradeScan {
        env_names,
        found: false,
    };
    scan.visit_block(body);
    scan.found
}

fn address_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(pat_type) if type_is_address(&pat_type.ty) => {
                match pat_type.pat.as_ref() {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn impl_method_collisions(file: &syn::File) -> std::collections::HashSet<String> {
    fn visit_items(
        items: &[syn::Item],
        module_path: &mut Vec<String>,
        counts: &mut std::collections::HashMap<String, usize>,
    ) {
        for item in items {
            match item {
                syn::Item::Impl(item_impl) => {
                    for impl_item in &item_impl.items {
                        if let syn::ImplItem::Fn(function) = impl_item {
                            let name = ident_unraw(&function.sig.ident);
                            let key = if module_path.is_empty() {
                                name
                            } else {
                                format!("{}::{name}", module_path.join("::"))
                            };
                            *counts.entry(key).or_default() += 1;
                        }
                    }
                }
                syn::Item::Mod(item_mod) => {
                    if let Some((_, items)) = &item_mod.content {
                        module_path.push(ident_unraw(&item_mod.ident));
                        visit_items(items, module_path, counts);
                        module_path.pop();
                    }
                }
                _ => {}
            }
        }
    }

    let mut counts = std::collections::HashMap::new();
    visit_items(&file.items, &mut Vec::new(), &mut counts);
    counts
        .into_iter()
        .filter_map(|(name, count)| (count > 1).then_some(name))
        .collect()
}

fn type_display_name(ty: &Type) -> String {
    match ty {
        Type::Path(path) => path
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect::<Vec<_>>()
            .join("::"),
        Type::Reference(reference) => type_display_name(&reference.elem),
        _ => "impl".to_owned(),
    }
}

fn address_option_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(pat_type) if type_is_option_of_address(&pat_type.ty) => {
                match pat_type.pat.as_ref() {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn type_is_option_of_address(ty: &Type) -> bool {
    match ty {
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return false;
            };
            if !ident_eq(&segment.ident, "Option") {
                return false;
            }
            let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
                return false;
            };
            arguments.args.iter().any(|argument| {
                matches!(argument, syn::GenericArgument::Type(inner) if type_is_address(inner))
            })
        }
        Type::Reference(reference) => type_is_option_of_address(&reference.elem),
        _ => false,
    }
}

fn option_address_binding(pat: &Pat) -> Option<String> {
    match pat {
        Pat::TupleStruct(tuple)
            if tuple
                .path
                .segments
                .last()
                .is_some_and(|segment| ident_eq(&segment.ident, "Some"))
                && tuple.elems.len() == 1 =>
        {
            match tuple.elems.first() {
                Some(Pat::Ident(ident)) => Some(ident.ident.to_string()),
                Some(Pat::Reference(reference)) => match reference.pat.as_ref() {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => None,
                },
                _ => None,
            }
        }
        Pat::Reference(reference) => option_address_binding(&reference.pat),
        _ => None,
    }
}

fn address_vec_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(pat_type) if type_is_vec_of_address(&pat_type.ty) => {
                match pat_type.pat.as_ref() {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn type_is_vec_of_address(ty: &Type) -> bool {
    match ty {
        Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return false;
            };
            if !ident_eq(&segment.ident, "Vec") {
                return false;
            }
            let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
                return false;
            };
            arguments.args.iter().any(|argument| {
                matches!(argument, syn::GenericArgument::Type(inner) if type_is_address(inner))
            })
        }
        Type::Reference(reference) => type_is_vec_of_address(&reference.elem),
        _ => false,
    }
}

fn type_is_address(ty: &Type) -> bool {
    match ty {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| ident_eq(&segment.ident, "Address"))
            .unwrap_or(false),
        Type::Reference(reference) => type_is_address(&reference.elem),
        _ => false,
    }
}

fn numeric_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(pat_type) if type_is_numeric_primitive(&pat_type.ty) => {
                match pat_type.pat.as_ref() {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn type_is_numeric_primitive(ty: &Type) -> bool {
    match ty {
        Type::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => {
            matches!(
                ident_unraw(&path.path.segments[0].ident).as_str(),
                "i8" | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
            )
        }
        Type::Reference(reference) => type_is_numeric_primitive(&reference.elem),
        _ => false,
    }
}

fn env_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(pat_type) if type_is_env(&pat_type.ty) => match pat_type.pat.as_ref() {
                Pat::Ident(ident) => Some(ident.ident.to_string()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn type_is_env(ty: &Type) -> bool {
    match ty {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| ident_eq(&segment.ident, "Env"))
            .unwrap_or(false),
        Type::Reference(reference) => type_is_env(&reference.elem),
        _ => false,
    }
}

fn token_client_params(sig: &Signature) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            FnArg::Typed(pat_type) if type_is_token_client(&pat_type.ty) => {
                match pat_type.pat.as_ref() {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn type_is_token_client(ty: &Type) -> bool {
    match ty {
        Type::Path(type_path) => path_is_token_client(&type_path.path),
        Type::Reference(reference) => type_is_token_client(&reference.elem),
        _ => false,
    }
}

fn path_is_token_client(path: &syn::Path) -> bool {
    let names = path
        .segments
        .iter()
        .map(|segment| ident_unraw(&segment.ident).to_ascii_lowercase())
        .collect::<Vec<_>>();
    let Some(last) = names.last() else {
        return false;
    };

    last.contains("tokenclient")
        || (last == "client"
            && names[..names.len().saturating_sub(1)]
                .iter()
                .any(|name| name.contains("token")))
}

fn is_token_client_constructor(expr: &Expr) -> bool {
    match expr {
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(path) => {
                let names = path
                    .path
                    .segments
                    .iter()
                    .map(|segment| ident_unraw(&segment.ident).to_ascii_lowercase())
                    .collect::<Vec<_>>();
                names.last().map(|name| name == "new").unwrap_or(false)
                    && names[..names.len().saturating_sub(1)]
                        .iter()
                        .any(|name| name.contains("token"))
                    && names[..names.len().saturating_sub(1)]
                        .last()
                        .map(|name| name.contains("client"))
                        .unwrap_or(false)
            }
            _ => false,
        },
        Expr::Paren(paren) => is_token_client_constructor(&paren.expr),
        Expr::Reference(reference) => is_token_client_constructor(&reference.expr),
        _ => false,
    }
}

fn is_generated_contract_client_constructor(expr: &Expr) -> bool {
    match expr {
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(path) => {
                let names = path
                    .path
                    .segments
                    .iter()
                    .map(|segment| ident_unraw(&segment.ident))
                    .collect::<Vec<_>>();
                names.last().is_some_and(|name| name == "new")
                    && names.len() >= 2
                    && names[names.len() - 2].ends_with("Client")
                    && !names[..names.len() - 1]
                        .iter()
                        .any(|name| name.to_ascii_lowercase().contains("token"))
            }
            _ => false,
        },
        Expr::Paren(paren) => is_generated_contract_client_constructor(&paren.expr),
        Expr::Reference(reference) => is_generated_contract_client_constructor(&reference.expr),
        _ => false,
    }
}

fn is_generated_contract_client_method_call(expr: &Expr, known_clients: &[String]) -> bool {
    match expr {
        Expr::MethodCall(call) => {
            receiver_ident(&call.receiver).is_some_and(|name| contains_ident(known_clients, &name))
        }
        Expr::Paren(paren) => is_generated_contract_client_method_call(&paren.expr, known_clients),
        _ => false,
    }
}

/// Supported allowance-related Soroban token-interface calls for TOKEN-002,
/// keyed by method name and exact argument count. Returns the labels of the
/// two leading `Address` role arguments that the operator swaps.
///
/// - `approve(from, spender, amount, expiration_ledger)`
/// - `allowance(from, spender)`
/// - `transfer_from(spender, from, to, amount)`
/// - `burn_from(spender, from, amount)`
fn allowance_role_labels(method: &str, arg_count: usize) -> Option<(&'static str, &'static str)> {
    match (method, arg_count) {
        ("approve", 4) | ("allowance", 2) => Some(("owner", "spender")),
        ("transfer_from", 4) | ("burn_from", 3) => Some(("spender", "owner")),
        _ => None,
    }
}

fn is_token_transfer_receiver(expr: &Expr, known_clients: &[String]) -> bool {
    if is_token_client_constructor(expr) {
        return true;
    }

    receiver_ident(expr)
        .map(|name| contains_ident(known_clients, &name))
        .unwrap_or(false)
}

fn local_binding_name_and_init(local: &Local) -> Option<(String, &Expr)> {
    let init = local.init.as_ref()?;
    let ident = match &local.pat {
        Pat::Ident(ident) => ident,
        Pat::Type(typed) => match typed.pat.as_ref() {
            Pat::Ident(ident) => ident,
            _ => return None,
        },
        _ => return None,
    };
    Some((ident.ident.to_string(), init.expr.as_ref()))
}

fn is_direct_env_storage_receiver(expr: &Expr, env_params: &[String]) -> bool {
    match expr {
        Expr::MethodCall(call) if ident_eq(&call.method, "storage") && call.args.is_empty() => {
            receiver_ident(&call.receiver).is_some_and(|name| contains_ident(env_params, &name))
        }
        Expr::Paren(paren) => is_direct_env_storage_receiver(&paren.expr, env_params),
        Expr::Reference(reference) => is_direct_env_storage_receiver(&reference.expr, env_params),
        _ => false,
    }
}

fn is_soroban_storage_accessor(expr: &Expr, env_params: &[String]) -> bool {
    match expr {
        Expr::MethodCall(call)
            if matches!(
                ident_unraw(&call.method).as_str(),
                "instance" | "persistent" | "temporary"
            ) =>
        {
            is_direct_env_storage_receiver(&call.receiver, env_params)
        }
        Expr::Paren(paren) => is_soroban_storage_accessor(&paren.expr, env_params),
        Expr::Reference(reference) => is_soroban_storage_accessor(&reference.expr, env_params),
        _ => false,
    }
}

fn is_ttl_receiver(expr: &Expr, known_accessors: &[String], env_params: &[String]) -> bool {
    if is_soroban_storage_accessor(expr, env_params) {
        return true;
    }

    receiver_ident(expr)
        .map(|name| contains_ident(known_accessors, &name))
        .unwrap_or(false)
}

fn is_soroban_events_receiver(expr: &Expr, env_params: &[String]) -> bool {
    match expr {
        Expr::MethodCall(call) if ident_eq(&call.method, "events") => {
            receiver_ident(&call.receiver)
                .map(|name| contains_ident(env_params, &name))
                .unwrap_or(false)
        }
        Expr::Reference(reference) => is_soroban_events_receiver(&reference.expr, env_params),
        Expr::Paren(paren) => is_soroban_events_receiver(&paren.expr, env_params),
        _ => false,
    }
}

fn swapped_transfer_replacement(source: &str, node: &ExprMethodCall) -> Option<String> {
    let receiver = source_for_span(source, node.receiver.span())?;
    let mut args = node.args.iter();
    let first = source_for_span(source, args.next()?.span())?;
    let second = source_for_span(source, args.next()?.span())?;
    let third = source_for_span(source, args.next()?.span())?;

    if first.trim() == second.trim() {
        return None;
    }

    Some(format!(
        "{}.transfer({}, {}, {})",
        receiver, second, first, third
    ))
}

fn receiver_ident(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => path
            .path
            .segments
            .first()
            .map(|segment| segment.ident.to_string()),
        Expr::Reference(reference) => receiver_ident(&reference.expr),
        Expr::Paren(paren) => receiver_ident(&paren.expr),
        // `(*client)` reaches the same binding. The receiver is still matched
        // by name against known typed bindings, so a deref of an unknown smart
        // pointer (`*boxed`) is never recognized.
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) => {
            receiver_ident(&unary.expr)
        }
        _ => None,
    }
}

fn ignored_entry(entry: &DirEntry, root: &Path) -> bool {
    if entry.path() == root {
        return false;
    }

    matches!(
        entry.file_name().to_str(),
        Some(
            ".git"
                | "target"
                | ".soro-mutants-target"
                | ".soro-mutants-worktree"
                | "mutants.out"
                | "node_modules"
        )
    )
}

fn target_dir_base(root: &Path, target_dir: Option<&Path>) -> PathBuf {
    match target_dir {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => root.join(path),
        None => root.join(".soro-mutants-target"),
    }
}

fn target_dirs(root: &Path, target_dir: Option<&Path>) -> (PathBuf, PathBuf) {
    let base = target_dir_base(root, target_dir);
    (base.join("baseline"), base.join("mutants-shared"))
}

fn resolve_scratch_root(root: &Path, scratch_dir: Option<&Path>) -> Result<PathBuf> {
    let Some(requested) = scratch_dir else {
        return Ok(root.join(pathguard::SCRATCH_NAME));
    };

    let base = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        env::current_dir()
            .context("cannot resolve current directory for --scratch-dir")?
            .join(requested)
    };
    fs::create_dir_all(&base)
        .with_context(|| format!("cannot create --scratch-dir {}", base.display()))?;
    let base = base
        .canonicalize()
        .with_context(|| format!("cannot resolve --scratch-dir {}", base.display()))?;

    if base == root || root.starts_with(&base) {
        bail!(
            "--scratch-dir {} must not be the project root or one of its parents",
            base.display()
        );
    }

    let scratch_root = base.join(pathguard::SCRATCH_NAME);
    pathguard::require_owned_scratch_path_under(&scratch_root, &scratch_root)?;
    Ok(scratch_root)
}

fn validate_scratch_root_writable(scratch_root: &Path) -> Result<()> {
    pathguard::require_owned_scratch_path_under(scratch_root, scratch_root)?;
    let existed = scratch_root.exists();
    fs::create_dir_all(scratch_root).with_context(|| {
        format!(
            "scratch root {} cannot be created; choose a writable --scratch-dir",
            scratch_root.display()
        )
    })?;

    let probe = scratch_root.join(format!(".soro-mutants-write-probe-{}", std::process::id()));
    let probe_result = (|| -> Result<()> {
        fs::write(&probe, b"soro-mutants scratch probe").with_context(|| {
            format!(
                "scratch root {} is not writable; choose a writable --scratch-dir",
                scratch_root.display()
            )
        })?;
        fs::remove_file(&probe).with_context(|| {
            format!(
                "scratch root {} does not permit deleting temporary files",
                scratch_root.display()
            )
        })?;
        Ok(())
    })();

    if !existed {
        let _ = fs::remove_dir(scratch_root);
    }
    probe_result
}

fn reject_cleanup_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!(
                "refusing to clean symlinked Soro Mutants path {}",
                path.display()
            )
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// Root of the per-worker Cargo caches used by parallel execution (`--jobs` > 1).
///
/// It is a sibling of the baseline and serial mutant caches, never a parent or
/// child of either, so mutant builds cannot write into baseline artifacts.
fn parallel_target_root(root: &Path, target_dir: Option<&Path>) -> PathBuf {
    let (baseline, _) = target_dirs(root, target_dir);
    baseline
        .parent()
        .map(|base| base.join("mutants-parallel"))
        .unwrap_or_else(|| root.join(".soro-mutants-target/mutants-parallel"))
}

/// Scratch worktree and Cargo target directory for one parallel worker.
///
/// Each worker owns both paths for the whole run: no two workers ever share a
/// source tree or a `CARGO_TARGET_DIR`, while a worker's stable paths still let
/// Cargo reuse dependency builds between the mutants it executes.
fn worker_paths_with_scratch(
    root: &Path,
    target_dir: Option<&Path>,
    scratch_root: &Path,
    worker: usize,
) -> (PathBuf, PathBuf) {
    let name = format!("worker-{}", worker + 1);
    (
        scratch_root.join(&name),
        parallel_target_root(root, target_dir).join(name),
    )
}

#[cfg(test)]
fn worker_paths(root: &Path, target_dir: Option<&Path>, worker: usize) -> (PathBuf, PathBuf) {
    worker_paths_with_scratch(
        root,
        target_dir,
        &root.join(pathguard::SCRATCH_NAME),
        worker,
    )
}

fn managed_cleanup_paths(root: &Path, target_dir: Option<&Path>) -> Result<Vec<PathBuf>> {
    let scratch = root.join(".soro-mutants-worktree");
    let (baseline, mutants) = target_dirs(root, target_dir);
    let parallel = parallel_target_root(root, target_dir);
    let base = target_dir_base(root, target_dir);
    let progress = base.join("progress.json");
    let progress_lock = lock_path_for(&progress);
    let identity = base.join("cache-identity.json");
    let result_cache = ResultCache::path_in(&base);
    let target_root = baseline.parent().unwrap_or(root);
    reject_cleanup_symlink(&scratch)?;
    reject_cleanup_symlink(target_root)?;
    reject_cleanup_symlink(&baseline)?;
    reject_cleanup_symlink(&mutants)?;
    reject_cleanup_symlink(&parallel)?;
    let mut paths: Vec<PathBuf> = [
        scratch,
        baseline,
        mutants,
        parallel,
        progress,
        identity,
        result_cache,
    ]
    .into_iter()
    .filter(|path| path.exists())
    .collect();

    // The default cache root is also removed when no unrelated content remains.
    // Determine this without mutating anything, so a dry run is accurate.
    if target_dir.is_none() {
        let default_root = root.join(".soro-mutants-target");
        if default_root.is_dir() && !progress_lock.exists() {
            let entries = fs::read_dir(&default_root)
                .with_context(|| format!("failed to inspect {}", default_root.display()))?
                .collect::<std::io::Result<Vec<_>>>()?;
            if entries.iter().all(|entry| {
                matches!(
                    entry.file_name().to_str(),
                    Some(
                        "baseline"
                            | "mutants-shared"
                            | "mutants-parallel"
                            | "progress.json"
                            | "progress.json.lock"
                            | "cache-identity.json"
                            | "result-cache.json"
                    )
                ) && paths.iter().any(|path| path == &entry.path())
            }) {
                paths.push(default_root);
            }
        }
    }

    Ok(paths)
}

fn clean_generated_state(
    root: &Path,
    target_dir: Option<&Path>,
    dry_run: bool,
) -> Result<Vec<PathBuf>> {
    let default_progress = target_dir_base(root, target_dir).join("progress.json");
    let lock_path = lock_path_for(&default_progress);
    // Never unlink a Unix lock inode: another process could then acquire a new
    // inode at the same path while this lock is still held.
    let _progress_lock = if !dry_run && lock_path.exists() {
        Some(ProgressLock::acquire(&default_progress)?)
    } else {
        None
    };
    let paths = managed_cleanup_paths(root, target_dir)?;
    if !dry_run {
        for path in &paths {
            if target_dir.is_none() && path == &root.join(".soro-mutants-target") {
                // Content-based ownership for the cache root was already
                // verified in `managed_cleanup_paths` without mutating it.
                if path.exists() {
                    fs::remove_dir(path)
                        .with_context(|| format!("failed to remove {}", path.display()))?;
                }
            } else {
                // #184: cover the metadata files too, not just directories.
                let cache_root = target_dir_base(root, target_dir);
                if path.starts_with(root.join(pathguard::SCRATCH_NAME)) {
                    pathguard::require_owned_scratch_path(path, root)?;
                } else {
                    pathguard::require_owned_cache_path(path, &cache_root)?;
                }
                if path.is_file() {
                    fs::remove_file(path)
                        .with_context(|| format!("failed to remove {}", path.display()))?;
                } else if path.is_dir() {
                    fs::remove_dir_all(path)
                        .with_context(|| format!("failed to remove {}", path.display()))?;
                }
            }
        }
    }
    Ok(paths)
}

struct ExecutionSettings<'a> {
    test_dir: Option<&'a Path>,
    test_command: &'a str,
    failure_log_dir: Option<&'a Path>,
    /// Explicit `--compile-command` override, if any (#320). When `None`,
    /// each mutant's compile gate is inferred from `test_command` as before.
    compile_command: Option<&'a str>,
    timeouts: Timeouts,
    /// The user's `--target-dir`, if any; Soro Mutants derives its caches from it.
    target_dir: Option<&'a Path>,
    /// Resolved root directory for mutation worktrees.
    scratch_root: &'a Path,
    jobs: usize,
    timing: bool,
    /// Overall wall-clock budget in seconds for the execution phase (`None`
    /// runs every mutant to completion).
    run_budget: Option<u64>,
    /// `--fail-fast`: stop scheduling after the first surviving mutant.
    fail_fast: bool,
    /// Extra test-command attempts allowed per mutant (`--test-retries`).
    retries: u16,
}

/// Execute mutants and return their outcomes in input order.
///
/// `on_result` is called on the calling thread, in input order, as soon as the
/// next outcome in sequence is available. Output is therefore identical for
/// serial and parallel runs, independent of worker completion order.
///
/// Each slot holds `Some(execution)` for every mutant that ran. With
/// `fail_fast`, scheduling stops after the first surviving mutant and the
/// remaining slots stay `None`; without it, a `None` slot is an error.
///
/// With `jobs == 1` the historical serial layout is used: one scratch worktree
/// at `.soro-mutants-worktree` and the shared `mutants-shared` Cargo cache.
/// With `jobs > 1`, each worker gets its own scratch worktree under
/// `.soro-mutants-worktree/worker-N` and its own Cargo target directory under
/// `mutants-parallel/worker-N`, so concurrent mutants never share source files
/// or build output, and no worker can write to the baseline cache.
///
/// When `--run-budget` elapses, no further mutant is scheduled: in-flight
/// mutants finish and every already-reported outcome stays checkpointed. The
/// corresponding slots of unscheduled mutants are returned as `None`.
fn execute_mutants(
    root: &Path,
    mutants: &[Mutant],
    settings: &ExecutionSettings<'_>,
    on_result: &mut dyn FnMut(&Mutant, &Outcome) -> Result<()>,
) -> Result<Vec<Option<MutantExecution>>> {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };

    let deadline = settings
        .run_budget
        .and_then(|seconds| Instant::now().checked_add(Duration::from_secs(seconds)));
    let (baseline_target, serial_target) = target_dirs(root, settings.target_dir);
    let mut ignored = soro_target_base(root, settings.target_dir)
        .into_iter()
        .collect::<Vec<_>>();
    if settings.scratch_root.starts_with(root) {
        ignored.push(settings.scratch_root.to_path_buf());
    }
    if let Some(dir) = settings.failure_log_dir {
        if dir.starts_with(root) {
            ignored.push(dir.to_path_buf());
        }
    }
    let workers = settings.jobs.max(1).min(mutants.len());

    if workers <= 1 {
        let scratch = settings.scratch_root.to_path_buf();
        let mut executions: Vec<Option<MutantExecution>> = vec![None; mutants.len()];
        for (index, mutant) in mutants.iter().enumerate() {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            let execution = execute_mutant(
                root,
                mutant,
                settings.test_dir,
                settings.test_command,
                settings.failure_log_dir,
                settings.compile_command,
                settings.timeouts,
                &scratch,
                settings.scratch_root,
                &serial_target,
                &ignored,
                settings.timing,
                settings.retries,
            )?;
            on_result(mutant, &execution.outcome)?;
            let stop_after_survivor =
                settings.fail_fast && matches!(execution.outcome, Outcome::Survived);
            executions[index] = Some(execution);
            if stop_after_survivor {
                break;
            }
        }
        if !settings.fail_fast
            && settings.run_budget.is_none()
            && executions.iter().any(Option::is_none)
        {
            bail!("mutant execution ended without an outcome");
        }
        return Ok(executions);
    }

    let worker_dirs = (0..workers)
        .map(|worker| {
            worker_paths_with_scratch(root, settings.target_dir, settings.scratch_root, worker)
        })
        .collect::<Vec<_>>();
    for (_, target) in &worker_dirs {
        if target == &baseline_target || target.starts_with(&baseline_target) {
            bail!(
                "refusing to share the baseline cache {} with a mutant worker",
                baseline_target.display()
            );
        }
    }

    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let mut slots: Vec<Option<MutantExecution>> = vec![None; mutants.len()];
    let mut errors: Vec<(usize, anyhow::Error)> = Vec::new();

    std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel::<(usize, Result<MutantExecution>)>();
        for (scratch, target) in &worker_dirs {
            let sender = sender.clone();
            let (next, stop, ignored) = (&next, &stop, &ignored);
            scope.spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    let Some(mutant) = mutants.get(index) else {
                        break;
                    };
                    let result = execute_mutant(
                        root,
                        mutant,
                        settings.test_dir,
                        settings.test_command,
                        settings.failure_log_dir,
                        settings.compile_command,
                        settings.timeouts,
                        scratch,
                        settings.scratch_root,
                        target,
                        ignored,
                        settings.timing,
                        settings.retries,
                    );
                    let failed = result.is_err();
                    let survivor = settings.fail_fast
                        && matches!(&result, Ok(execution) if matches!(execution.outcome, Outcome::Survived));
                    if failed || survivor {
                        stop.store(true, Ordering::SeqCst);
                    }
                    if sender.send((index, result)).is_err() || failed {
                        break;
                    }
                }
            });
        }
        drop(sender);

        let mut reported = 0;
        for (index, result) in receiver {
            match result {
                Ok(execution) => slots[index] = Some(execution),
                Err(error) => {
                    stop.store(true, Ordering::SeqCst);
                    errors.push((index, error));
                }
            }
            while errors.is_empty() {
                let Some(Some(execution)) = slots.get(reported) else {
                    break;
                };
                if let Err(error) = on_result(&mutants[reported], &execution.outcome) {
                    stop.store(true, Ordering::SeqCst);
                    errors.push((reported, error));
                    break;
                }
                reported += 1;
            }
        }
    });

    pathguard::require_owned_scratch_path_under(settings.scratch_root, settings.scratch_root)?;
    let cleanup = if settings.scratch_root.exists() {
        fs::remove_dir_all(settings.scratch_root).with_context(|| {
            format!(
                "failed to clean mutation scratch {}",
                settings.scratch_root.display()
            )
        })
    } else {
        Ok(())
    };

    if let Some((_, error)) = errors.into_iter().min_by_key(|(index, _)| *index) {
        return Err(error);
    }
    cleanup?;
    if !settings.fail_fast && settings.run_budget.is_none() && slots.iter().any(Option::is_none) {
        bail!("parallel mutant execution ended without an outcome");
    }
    Ok(slots)
}

/// The Soro Mutants cache base when it lives inside the project root. It is
/// excluded from scratch copies so that one worker never copies another
/// worker's (concurrently changing) build output into its own source tree.
fn soro_target_base(root: &Path, target_dir: Option<&Path>) -> Option<PathBuf> {
    let (baseline, _) = target_dirs(root, target_dir);
    let base = baseline.parent()?.to_path_buf();
    (base != root && base.starts_with(root)).then_some(base)
}

#[allow(clippy::too_many_arguments)]
fn execute_mutant(
    root: &Path,
    mutant: &Mutant,
    test_dir: Option<&Path>,
    test_command: &str,
    failure_log_dir: Option<&Path>,
    compile_command: Option<&str>,
    timeouts: Timeouts,
    scratch: &Path,
    scratch_root: &Path,
    target_dir: &Path,
    ignored: &[PathBuf],
    timing: bool,
    retries: u16,
) -> Result<MutantExecution> {
    let total_started = Instant::now();

    // #184: verify ownership before either the pre-run clear or post-run cleanup.
    pathguard::require_owned_scratch_path_under(scratch, scratch_root)?;
    if scratch.exists() {
        fs::remove_dir_all(scratch)
            .with_context(|| format!("failed to clear scratch {}", scratch.display()))?;
    }
    copy_project(root, scratch, ignored)?;
    apply_mutant(scratch, mutant)?;

    let result = (|| -> Result<MutantExecution> {
        let scratch_cwd = test_dir
            .map(|dir| scratch.join(dir))
            .unwrap_or_else(|| scratch.to_path_buf());

        let build = |outcome: Outcome,
                     timeout_phase: Option<TimeoutPhase>,
                     failure_reason: Option<String>,
                     retry: Option<RetryMetadata>,
                     compile_ms: Option<u64>,
                     test_ms: Option<u64>| MutantExecution {
            outcome,
            timing: timing.then(|| MutantTiming {
                total_ms: duration_ms(total_started.elapsed()),
                compile_ms,
                test_ms,
            }),
            timeout_phase,
            failure_reason,
            retry,
        };

        let mut compile_ms = None;
        if let Some(compile_command) = effective_compile_command(compile_command, test_command) {
            let compile_started = Instant::now();
            let (compile_result, compile_kind) = run_process(
                &scratch_cwd,
                &compile_command,
                timeouts.compile,
                target_dir,
                failure_log_dir.map(|dir| (dir, mutant.id.as_str(), "compile")),
            )?;
            if timing {
                compile_ms = Some(duration_ms(compile_started.elapsed()));
            }
            match compile_result {
                ProcessResult::Failed => {
                    // Non-kill outcome: record the structured, non-secret reason.
                    let reason = compile_kind
                        .unwrap_or(ProcessFailureKind::Compile)
                        .label()
                        .to_owned();
                    return Ok(build(
                        Outcome::Unviable,
                        None,
                        Some(reason),
                        None,
                        compile_ms,
                        None,
                    ));
                }
                ProcessResult::Timeout => {
                    return Ok(build(
                        Outcome::Timeout,
                        Some(TimeoutPhase::Compile),
                        None,
                        None,
                        compile_ms,
                        None,
                    ));
                }
                ProcessResult::Passed => {}
            }
        }

        let test_started = Instant::now();
        let max_attempts = u32::from(retries) + 1;
        let mut attempts = 0u32;
        let mut failed_kinds: Vec<ProcessFailureKind> = Vec::new();
        loop {
            attempts += 1;
            let (test_result, test_kind) = run_process(
                &scratch_cwd,
                test_command,
                timeouts.test,
                target_dir,
                failure_log_dir.map(|dir| (dir, mutant.id.as_str(), "test")),
            )?;
            match test_result {
                ProcessResult::Passed => {
                    let retry = (attempts > 1).then(|| RetryMetadata {
                        attempts,
                        flaky: true,
                        inconsistent: kinds_disagree(&failed_kinds),
                    });
                    return Ok(build(
                        Outcome::Survived,
                        None,
                        None,
                        retry,
                        compile_ms,
                        Some(duration_ms(test_started.elapsed())),
                    ));
                }
                ProcessResult::Timeout => {
                    let retry = (attempts > 1).then(|| RetryMetadata {
                        attempts,
                        flaky: false,
                        inconsistent: kinds_disagree(&failed_kinds),
                    });
                    return Ok(build(
                        Outcome::Timeout,
                        Some(TimeoutPhase::Test),
                        None,
                        retry,
                        compile_ms,
                        Some(duration_ms(test_started.elapsed())),
                    ));
                }
                ProcessResult::Failed => {
                    let kind = test_kind.unwrap_or(ProcessFailureKind::Test);
                    if kind.is_infrastructure() {
                        // Never promote launch/signal failures to KILLED and
                        // never retry them; surface the structured reason.
                        let retry = (attempts > 1).then(|| {
                            let mut kinds = failed_kinds.clone();
                            kinds.push(kind);
                            RetryMetadata {
                                attempts,
                                flaky: false,
                                inconsistent: kinds_disagree(&kinds),
                            }
                        });
                        return Ok(build(
                            Outcome::Unviable,
                            None,
                            Some(kind.label().to_owned()),
                            retry,
                            compile_ms,
                            Some(duration_ms(test_started.elapsed())),
                        ));
                    }
                    failed_kinds.push(kind);
                    if attempts >= max_attempts {
                        let retry = (attempts > 1).then(|| RetryMetadata {
                            attempts,
                            flaky: false,
                            inconsistent: kinds_disagree(&failed_kinds),
                        });
                        return Ok(build(
                            Outcome::Killed,
                            None,
                            None,
                            retry,
                            compile_ms,
                            Some(duration_ms(test_started.elapsed())),
                        ));
                    }
                    // Opt-in repeat: run the test command again before deciding.
                }
            }
        }
    })();

    let cleanup_result = if scratch.exists() {
        fs::remove_dir_all(scratch)
            .with_context(|| format!("failed to clean mutation scratch {}", scratch.display()))
    } else {
        Ok(())
    };

    match (result, cleanup_result) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(cleanup_error)) => Err(cleanup_error),
        (Ok(execution), Ok(())) => Ok(execution),
    }
}

/// Whether failed attempts recorded more than one failure classification.
fn kinds_disagree(kinds: &[ProcessFailureKind]) -> bool {
    kinds
        .first()
        .is_some_and(|first| kinds.iter().any(|kind| kind != first))
}

/// Preserve the original I/O error while explaining a filesystem path-length failure.
fn path_io_error(action: &str, path: &Path, error: io::Error) -> anyhow::Error {
    // ENAMETOOLONG (Unix) and ERROR_FILENAME_EXCED_RANGE (Windows).
    if matches!(error.raw_os_error(), Some(36 | 206)) {
        anyhow::anyhow!(
            "filesystem path is too long while {action} {}: use a shorter project or --target-dir path ({error})",
            path.display()
        )
    } else {
        anyhow::anyhow!("failed while {action} {}: {error}", path.display())
    }
}

fn create_copy_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|error| path_io_error("creating directory", path, error))
}

fn copy_with_permissions(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        create_copy_directory(parent)?;
    }
    fs::copy(source, target).map_err(|error| path_io_error("copying file to", target, error))?;
    let permissions = fs::metadata(source)
        .map_err(|error| path_io_error("reading permissions of", source, error))?
        .permissions();
    fs::set_permissions(target, permissions)
        .map_err(|error| path_io_error("setting permissions on", target, error))?;
    Ok(())
}

fn copy_project(root: &Path, destination: &Path, ignored: &[PathBuf]) -> Result<()> {
    create_copy_directory(destination)?;
    // Restore directory permissions after copying children, otherwise read-only
    // source directories could prevent us from creating their contents.
    let mut directories = Vec::new();

    for entry in WalkDir::new(root).into_iter().filter_entry(|entry| {
        !ignored_entry(entry, root) && !ignored.iter().any(|path| entry.path() == path)
    }) {
        let entry = entry.with_context(|| format!("cannot traverse project {}", root.display()))?;
        let relative = entry.path().strip_prefix(root)?;
        if relative.as_os_str().is_empty() {
            continue;
        }

        let target = destination.join(relative);
        if entry.file_type().is_dir() {
            create_copy_directory(&target)?;
            directories.push((target, entry.metadata()?.permissions()));
        } else if entry.file_type().is_file() {
            copy_with_permissions(entry.path(), &target)?;
        }
    }

    copy_wasm_fixtures(root, destination, ignored)?;
    for (path, permissions) in directories.into_iter().rev() {
        fs::set_permissions(&path, permissions)
            .map_err(|error| path_io_error("restoring directory permissions on", &path, error))?;
    }
    Ok(())
}

fn copy_wasm_fixtures(root: &Path, destination: &Path, ignored: &[PathBuf]) -> Result<()> {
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

        let relative = entry.path().strip_prefix(root)?;
        let normalized = relative.to_string_lossy().replace('\\', "/");
        let is_fixture = normalized.contains("/target/wasm32-unknown-unknown/release/")
            || normalized.contains("/target/wasm32v1-none/release/")
            || normalized.contains("/target/wasm32-unknown-unknown/optimized/")
            || normalized.contains("/target/wasm32v1-none/optimized/")
            || normalized.starts_with("target/wasm32-unknown-unknown/release/")
            || normalized.starts_with("target/wasm32v1-none/release/")
            || normalized.starts_with("target/wasm32-unknown-unknown/optimized/")
            || normalized.starts_with("target/wasm32v1-none/optimized/");

        if !is_fixture {
            continue;
        }

        let target = destination.join(relative);
        copy_with_permissions(entry.path(), &target)?;
    }
    Ok(())
}

/// Split simple shell commands into words, respecting quotes and separators.
/// Opaque wrappers remain opaque: only direct Cargo invocations are checked.
fn package_scope_commands(command: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            word.push(ch);
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            word.push(ch);
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')') {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if matches!(ch, ';' | '&' | '|' | '(' | ')' | '\n') && !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

fn validate_package_scope(
    package: &[String],
    test_command: &str,
    root: &Path,
    test_dir: Option<&Path>,
) -> Result<()> {
    use std::collections::BTreeSet;
    let selected: BTreeSet<&str> = package.iter().map(String::as_str).collect();
    let selected_list = selected.iter().copied().collect::<Vec<_>>().join(", ");
    let mut changed_dir = false;
    for words in package_scope_commands(test_command) {
        let mut index = 0;
        if words.first().is_some_and(|w| w == "env") {
            index += 1;
        }
        while words
            .get(index)
            .is_some_and(|w| w.contains('=') && !w.starts_with('-'))
        {
            index += 1;
        }
        let Some(program) = words.get(index) else {
            continue;
        };
        if program == "cd" {
            changed_dir = true;
            continue;
        }
        let executable = Path::new(program)
            .file_name()
            .and_then(|x| x.to_str())
            .unwrap_or(program);
        if executable != "cargo" && executable != "cargo.exe" {
            continue;
        }
        if changed_dir {
            bail!("package selection conflict: --test-command changes directory before Cargo, so its package scope cannot be verified");
        }
        let mut explicit = BTreeSet::new();
        let mut manifest = None;
        let mut args = words[index + 1..].iter();
        while let Some(word) = args.next() {
            match word.as_str() {
                "--" => break,
                "--workspace" | "--all" | "--exclude" => bail!("package selection conflict: --package selects [{selected_list}] but --test-command widens the Cargo scope"),
                "-p" | "--package" => {
                    let value = args.next().ok_or_else(|| anyhow::anyhow!("package selection conflict: missing Cargo package value"))?;
                    explicit.insert(value.as_str());
                }
                "--manifest-path" => {
                    manifest = Some(args.next().ok_or_else(|| anyhow::anyhow!("package selection conflict: missing Cargo manifest path"))?.as_str());
                }
                _ if word.starts_with("--exclude=") => bail!("package selection conflict: --test-command uses --exclude"),
                _ if word.starts_with("--package=") => { explicit.insert(&word["--package=".len()..]); }
                _ if word.starts_with("--manifest-path=") => { manifest = Some(&word["--manifest-path=".len()..]); }
                _ if word.starts_with("-p") && word.len() > 2 => { explicit.insert(&word[2..]); }
                _ => {}
            }
        }
        if !explicit.is_empty() && explicit != selected {
            bail!("package selection conflict: --package selects [{selected_list}] but --test-command selects [{}]", explicit.iter().copied().collect::<Vec<_>>().join(", "));
        }
        if let Some(manifest) = manifest {
            if explicit.is_empty() {
                bail!("package selection conflict: --manifest-path requires the matching Cargo -p selection");
            }
            let cwd = test_dir.map_or_else(|| root.to_path_buf(), |dir| root.join(dir));
            let actual = cwd.join(manifest).canonicalize().ok();
            let expected = root.join("Cargo.toml").canonicalize().ok();
            if actual.is_none() || actual != expected {
                bail!("package selection conflict: --manifest-path does not identify the selected workspace manifest");
            }
        }
    }
    Ok(())
}

fn resolve_runner_command(runner: Runner, test_command: &str) -> Result<String> {
    let resolved = match runner {
        Runner::CargoTest => test_command.to_owned(),
        Runner::Nextest if test_command == "cargo test -q" => "cargo nextest run".to_owned(),
        Runner::Nextest => bail!(
            "cannot combine --runner nextest with --test-command; choose one execution method"
        ),
    };
    // #183: every CLI test command reaches a shell; reject corrupt bytes here
    // so the error is actionable before any worktree or cache is created.
    command::validate_shell_command(&resolved, "--test-command")?;
    Ok(resolved)
}

fn ensure_nextest_available() -> Result<()> {
    let available = Command::new("cargo")
        .args(["nextest", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !available {
        bail!(
            "cargo-nextest is not installed or cannot be executed; install it from https://nexte.st/ and retry --runner nextest"
        );
    }
    Ok(())
}

/// Validate an explicit `--compile-command` override (#320).
///
/// The value is evaluated by a shell exactly like `--test-command`, so shell
/// syntax (pipes, `&&`, environment assignments, wrapper scripts) is a
/// documented feature. Validation therefore mirrors `--test-command`: the
/// command must be non-empty, within the shell-command length limit, and
/// free of NUL/control bytes that could truncate or reinterpret it. A
/// whitespace-only value is rejected too: it would pass the shell as a
/// no-op gate and silently classify every mutant by its test result alone.
fn validate_compile_command(compile_command: Option<&str>) -> Result<Option<String>> {
    let Some(compile_command) = compile_command else {
        return Ok(None);
    };
    if compile_command.trim().is_empty() {
        bail!("empty --compile-command; pass a non-empty value");
    }
    command::validate_shell_command(compile_command, "--compile-command")?;
    Ok(Some(compile_command.to_owned()))
}

/// Resolve the compile gate for one mutant (#320 precedence).
///
/// An explicit `--compile-command` always wins, including over a gate that
/// could have been inferred from a recognizable Cargo test command and
/// including for shell/wrapper test commands where inference is impossible.
/// Without an override, the historical inference is used unchanged, which
/// may still yield no separate gate for a custom wrapper.
fn effective_compile_command(
    explicit_compile_command: Option<&str>,
    test_command: &str,
) -> Option<String> {
    explicit_compile_command
        .map(str::to_owned)
        .or_else(|| compile_command_for(test_command))
}

/// Build the baseline-gating error for a failed baseline phase, shared by
/// the baseline test command and the explicit baseline compile gate (#320)
/// so both report kind, directory, command, bounded output, and exit code
/// in the same shape and abort with the baseline exit code.
fn baseline_execution_failure(
    phase: &str,
    cwd: &Path,
    command: &str,
    execution: &ProcessExecution,
) -> BaselineFailure {
    let kind = execution.failure_kind.unwrap_or(ProcessFailureKind::Test);
    let mut message = format!(
        "{phase} failed ({}) in {} using `{}`; mutation results were not created",
        kind.label(),
        cwd.display(),
        redact_environment_secrets(command)
    );
    let stdout = one_line_excerpt(&execution.stdout);
    let stderr = one_line_excerpt(&execution.stderr);
    if !stdout.is_empty() {
        message.push_str(&format!("; stdout: {stdout}"));
    }
    if !stderr.is_empty() {
        message.push_str(&format!("; stderr: {stderr}"));
    }
    if let Some(code) = execution.exit_code {
        message.push_str(&format!("; exit code: {code}"));
    }
    BaselineFailure::new(message)
}

/// Derive the compile-viability command for a configured test command.
///
/// #321: Cargo feature selections (`--features`/`-F`, `--no-default-features`,
/// and `--all-features`) must reach the compile gate exactly as configured,
/// otherwise a mutant that only fails to compile under the selected features
/// is misclassified as KILLED by the test phase instead of UNVIABLE. The
/// derivation therefore only inserts `--no-run` immediately after the `test`
/// subcommand and leaves every following argument, including the feature
/// selection and any test-harness arguments after `--`, untouched. Commands
/// without a recognizable `cargo test` invocation decline inference (`None`) unless the legacy `--no-run` marker is present
/// and run entirely in the test phase, as before.
fn compile_command_for(test_command: &str) -> Option<String> {
    if let Some(stripped) = test_command.strip_prefix("cargo nextest run") {
        // Require a word boundary so `cargo nextest runfoo` declines instead
        // of being rewritten into a different command.
        if !stripped.is_empty() && !stripped.starts_with(char::is_whitespace) {
            return None;
        }
        let tail = stripped.trim();
        if tail.is_empty() {
            return Some("cargo test --no-run".to_string());
        } else {
            // The tail carries the feature selection verbatim, e.g.
            // `cargo nextest run --features extra` compiles with the same
            // features via `cargo test --no-run --features extra`.
            return Some(format!("cargo test --no-run {}", tail));
        }
    }

    let Some(cargo_index) = test_command.find("cargo ") else {
        // Preserve existing custom compile-command markers used by wrappers.
        return test_command
            .contains("--no-run")
            .then(|| test_command.to_owned());
    };
    let after_cargo = cargo_index + "cargo ".len();
    let tail = &test_command[after_cargo..];

    let test_offset = if tail.starts_with("test") {
        0
    } else if tail.starts_with('+') {
        let toolchain_end = tail.find(' ')?;
        let after_toolchain = &tail[toolchain_end + 1..];
        if after_toolchain.starts_with("test") {
            toolchain_end + 1
        } else {
            return None;
        }
    } else {
        return None;
    };

    let test_start = after_cargo + test_offset;
    let test_end = test_start + "test".len();

    // Require a word boundary so `cargo testfoo --features extra` declines
    // inference instead of becoming `cargo test --no-runfoo ...`.
    let after_test = &test_command[test_end..];
    if !after_test.is_empty() && !after_test.starts_with(char::is_whitespace) {
        return None;
    }

    // An existing Cargo `--no-run` already is a compile-only command, but
    // only when it appears as a Cargo argument. A `--no-run` after the `--`
    // separator belongs to the test harness, and one in an earlier shell
    // segment (for example `echo --no-run && cargo test ...`) says nothing
    // about this invocation, so neither may suppress the compile gate.
    let segments = package_scope_commands(after_test);
    let already_compile_only = segments.first().is_some_and(|args| {
        args.iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == "--no-run")
    });
    if already_compile_only {
        return Some(test_command.to_string());
    }

    Some(format!(
        "{}test --no-run{}",
        &test_command[..test_start],
        after_test
    ))
}

fn apply_mutant(root: &Path, mutant: &Mutant) -> Result<()> {
    let path = root.join(&mutant.file);
    let source = read_rust_source(&path)?;
    let mutated = replace_source_range(
        &source,
        mutant.start_byte,
        mutant.end_byte,
        &mutant.original,
        &mutant.replacement,
    )
    .with_context(|| format!("cannot apply {} at {}", mutant.id, mutant.file.display()))?;
    fs::write(path, mutated)?;
    Ok(())
}

/// Renders `mutant` as a unified diff against `source` (#372).
///
/// The diff names the project-relative path (forward slashes) on both sides
/// and holds a single hunk with only the lines the edit touches: no context
/// lines, so it shows the edit and nothing else. Every line keeps its exact
/// bytes, including `\r\n` endings and non-ASCII text, and a final line
/// without a newline is marked `\ No newline at end of file`. The edit is
/// applied with the same checked replacement as a real run, so a stale or
/// non-UTF-8-boundary span is an error rather than a wrong diff.
fn mutant_unified_diff(source: &str, mutant: &Mutant) -> Result<String> {
    let mutated = replace_source_range(
        source,
        mutant.start_byte,
        mutant.end_byte,
        &mutant.original,
        &mutant.replacement,
    )
    .with_context(|| format!("cannot render {} at {}", mutant.id, mutant.file.display()))?;

    let block_start = source[..mutant.start_byte]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let block_end = source[mutant.end_byte..]
        .find('\n')
        .map_or(source.len(), |index| mutant.end_byte + index + 1);
    let old_block = &source[block_start..block_end];
    let new_end = block_end + mutated.len() - source.len();
    let new_block = &mutated[block_start..new_end];

    let old_lines: Vec<&str> = old_block.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new_block.split_inclusive('\n').collect();
    let first_line = source[..block_start].matches('\n').count() + 1;
    let range = |count: usize| {
        if count == 0 {
            format!("{},0", first_line - 1)
        } else {
            format!("{first_line},{count}")
        }
    };

    let path = normalized_report_path(&mutant.file);
    let mut diff = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{} +{} @@\n",
        range(old_lines.len()),
        range(new_lines.len())
    );
    for (prefix, lines) in [('-', &old_lines), ('+', &new_lines)] {
        for line in lines.iter() {
            diff.push(prefix);
            diff.push_str(line);
            if !line.ends_with('\n') {
                diff.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    Ok(diff)
}

const PROCESS_EXCERPT_LIMIT: usize = 8 * 1024;
const TERMINATION_GRACE: Duration = Duration::from_millis(300);

fn read_bounded<R: Read>(mut reader: R) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let remaining = PROCESS_EXCERPT_LIMIT.saturating_sub(kept.len());
        if remaining > 0 {
            kept.extend_from_slice(&buffer[..count.min(remaining)]);
        }
    }
    Ok(kept)
}

fn one_line_excerpt(value: &str) -> String {
    redact_environment_secrets(value)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn classify_failed_process(exit_code: Option<i32>, stderr: &str) -> ProcessFailureKind {
    let lower = stderr.to_ascii_lowercase();
    if exit_code.is_none() {
        // The process never exited with a status: it was terminated by a signal.
        ProcessFailureKind::Signal
    } else if exit_code == Some(127) || lower.contains("command not found") {
        ProcessFailureKind::CommandNotFound
    } else if lower.contains("could not compile") {
        ProcessFailureKind::Compile
    } else {
        ProcessFailureKind::Test
    }
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn terminate_process_tree(child: &mut Child) -> io::Result<()> {
    let group = format!("-{}", child.id());
    let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
    let started = Instant::now();
    while started.elapsed() < TERMINATION_GRACE {
        let _ = child.try_wait()?;
        std::thread::sleep(Duration::from_millis(20));
    }
    // Always target the whole group after the grace period. The shell leader
    // may have exited while a descendant still owns stdout/stderr pipes.
    let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
    let _ = child.wait();
    Ok(())
}

#[cfg(not(unix))]
fn terminate_process_tree(child: &mut Child) -> io::Result<()> {
    child.kill()?;
    let _ = child.wait();
    Ok(())
}

fn run_process_detailed(
    cwd: &Path,
    command: &str,
    timeout_seconds: u64,
    target_dir: &Path,
) -> Result<ProcessExecution> {
    command::validate_shell_command(command, "test command")?;
    fs::create_dir_all(target_dir)?;

    let mut command_builder = Command::new("bash");
    command_builder
        .arg("-lc")
        .arg(command)
        .current_dir(cwd)
        .env("CARGO_TARGET_DIR", target_dir)
        .env_remove("RUSTUP_TOOLCHAIN")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut command_builder);

    let mut child = match command_builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ok(ProcessExecution {
                result: ProcessResult::Failed,
                failure_kind: Some(ProcessFailureKind::Spawn),
                stdout: String::new(),
                stderr: error.to_string(),
                exit_code: None,
            });
        }
    };

    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("cannot capture test command stdout"))?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("cannot capture test command stderr"))?;
    let stdout_reader = std::thread::spawn(move || read_bounded(child_stdout));
    let stderr_reader = std::thread::spawn(move || read_bounded(child_stderr));

    let (result, exit_code) = match child.wait_timeout(Duration::from_secs(timeout_seconds))? {
        Some(status) if status.success() => (ProcessResult::Passed, status.code()),
        Some(status) => (ProcessResult::Failed, status.code()),
        None => {
            terminate_process_tree(&mut child)?;
            (ProcessResult::Timeout, None)
        }
    };

    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("cannot collect test command stdout"))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("cannot collect test command stderr"))??;
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    let failure_kind = if result == ProcessResult::Failed {
        Some(classify_failed_process(exit_code, &stderr))
    } else {
        None
    };

    Ok(ProcessExecution {
        result,
        failure_kind,
        stdout,
        stderr,
        exit_code,
    })
}

/// Run one command, mirroring its stderr to this process's stderr.
///
/// Returns the process result plus the failure classification so callers can
/// distinguish test failures from infrastructure failures (launch or signal).
/// Launch failures stay fatal runner errors rather than mutant outcomes.
fn run_process(
    cwd: &Path,
    command: &str,
    timeout_seconds: u64,
    target_dir: &Path,
    failure_log: Option<(&Path, &str, &str)>,
) -> Result<(ProcessResult, Option<ProcessFailureKind>)> {
    let execution = run_process_detailed(cwd, command, timeout_seconds, target_dir)?;
    if !execution.stderr.is_empty() {
        io::stderr().write_all(redact_environment_secrets(&execution.stderr).as_bytes())?;
    }
    if execution.result != ProcessResult::Passed {
        if let Some((dir, mutant_id, phase)) = failure_log {
            write_failure_log(dir, mutant_id, phase, command, &execution)?;
        }
    }
    if let Some(kind @ (ProcessFailureKind::CommandNotFound | ProcessFailureKind::Spawn)) =
        execution.failure_kind
    {
        bail!(
            "test process launch failed ({}) in {} for `{}`",
            kind.label(),
            cwd.display(),
            redact_environment_secrets(command)
        );
    }
    Ok((execution.result, execution.failure_kind))
}

/// Resolve and prepare the opt-in `--failure-log-dir`.
///
/// Relative paths resolve against the current directory, like `--output`.
/// The directory must not be the project root or one of its parents, and
/// must not be reached through a symbolic link, so logs cannot be redirected
/// into the original checkout or an unrelated location. A marker file marks
/// the directory as managed by Soro Mutants; nothing already inside it is
/// deleted.
fn resolve_failure_log_dir(root: &Path, requested: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if fs::symlink_metadata(requested)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!(
            "refusing to write failure logs through symbolic link {}",
            requested.display()
        );
    }
    let dir = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        env::current_dir()
            .context("cannot resolve current directory for --failure-log-dir")?
            .join(requested)
    };
    fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create --failure-log-dir {}", dir.display()))?;
    let dir = dir
        .canonicalize()
        .with_context(|| format!("cannot resolve --failure-log-dir {}", dir.display()))?;
    if dir == root || root.starts_with(&dir) {
        bail!(
            "--failure-log-dir {} must not be the project root or one of its parents",
            dir.display()
        );
    }
    let marker = dir.join(".soro-mutants-failure-logs");
    if fs::symlink_metadata(&marker)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!(
            "refusing to write failure logs through symbolic link {}",
            marker.display()
        );
    }
    if !marker.exists() {
        fs::write(&marker, "soro-mutants failure logs\n")
            .with_context(|| format!("cannot mark --failure-log-dir {}", dir.display()))?;
    }
    Ok(Some(dir))
}

/// A mutant ID reduced to a single safe file-name component. IDs are
/// generated internally today, but the log writer must stay safe if that
/// ever changes: separators and parent references can never escape the
/// managed directory.
fn failure_log_stem(mutant_id: &str) -> String {
    let stem: String = mutant_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches('.');
    if stem.is_empty() {
        "mutant".to_owned()
    } else {
        stem.to_owned()
    }
}

fn bounded_redacted(value: &str) -> String {
    let redacted = redact_environment_secrets(value);
    if redacted.len() <= PROCESS_EXCERPT_LIMIT {
        return redacted;
    }
    let mut end = PROCESS_EXCERPT_LIMIT;
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated]\n", &redacted[..end])
}

/// Write one bounded, redacted failure log scoped by mutant ID and phase,
/// for example `M0001-compile.log` or `baseline-test.log`.
fn write_failure_log(
    dir: &Path,
    mutant_id: &str,
    phase: &str,
    command: &str,
    execution: &ProcessExecution,
) -> Result<PathBuf> {
    let path = dir.join(format!("{}-{phase}.log", failure_log_stem(mutant_id)));
    if fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!(
            "refusing to write failure log through symbolic link {}",
            path.display()
        );
    }
    let result = match execution.result {
        ProcessResult::Passed => "passed",
        ProcessResult::Failed => "failed",
        ProcessResult::Timeout => "timeout",
    };
    let exit_code = execution
        .exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "none".to_owned());
    let content = format!(
        "mutant: {mutant_id}\nphase: {phase}\nresult: {result}\nexit_code: {exit_code}\ncommand: {}\n\n--- stdout ---\n{}\n--- stderr ---\n{}",
        redact_environment_secrets(command),
        bounded_redacted(&execution.stdout),
        bounded_redacted(&execution.stderr),
    );
    fs::write(&path, content)
        .with_context(|| format!("cannot write failure log {}", path.display()))?;
    Ok(path)
}

fn print_report_banner(report: &mut dyn Write) -> Result<()> {
    writeln!(report, "{}", report::ReportMeta::current().text_line())?;
    Ok(())
}

fn print_mutants(report: &mut dyn Write, mutants: &[Mutant]) -> Result<()> {
    print_report_banner(report)?;
    writeln!(report, "Discovered {} semantic mutants\n", mutants.len())?;
    for mutant in mutants {
        let location = if mutant.span.line == mutant.span.end_line {
            mutant.span.line.to_string()
        } else {
            format!(
                "{}:{}-{}:{}",
                mutant.span.line, mutant.span.column, mutant.span.end_line, mutant.span.end_column
            )
        };
        writeln!(
            report,
            "{} {:<8} {}:{} {}",
            mutant.id,
            mutant.operator,
            mutant.file.display(),
            location,
            mutant.description
        )?;
        writeln!(report, "    - {}", mutant.original.trim())?;
        writeln!(report, "    + {}\n", mutant.replacement.trim())?;
    }
    Ok(())
}

/// Writes the result of a discovery-only command.
fn write_list_report(
    report: &mut dyn Write,
    mutants: &[Mutant],
    suppressed: &[SuppressedMutant],
    metadata: Option<SelectionMetadata>,
    json: bool,
    count_only: bool,
) -> Result<()> {
    if count_only {
        writeln!(report, "{}", mutants.len())?;
    } else if json {
        writeln!(
            report,
            "{}",
            serde_json::to_string_pretty(&ListReport {
                suppression: (!suppressed.is_empty()).then_some(SuppressionSummary {
                    count: suppressed.len(),
                    details: suppressed,
                }),
                ..list_report(mutants, metadata)
            })?
        )?;
    } else {
        print_mutants(report, mutants)?;
        print_suppression_summary(report, suppressed)?;
    }
    Ok(())
}

fn print_operators(report: &mut dyn Write) -> Result<()> {
    for (id, description) in BUILTIN_OPERATORS {
        writeln!(report, "{:<10}  {}", id, description)?;
    }
    writeln!(report, "\n{} built-in operators", BUILTIN_OPERATORS.len())?;
    Ok(())
}

#[derive(Serialize)]
struct OperatorsReport {
    schema_version: u32,
    tool_version: &'static str,
    build_revision: Option<&'static str>,
    target_triple: &'static str,
    operators: Vec<OperatorDescription>,
}

#[derive(Serialize)]
struct OperatorDescription {
    id: &'static str,
    description: &'static str,
}

impl OperatorsReport {
    fn current() -> Self {
        Self {
            schema_version: 1,
            tool_version: env!("CARGO_PKG_VERSION"),
            build_revision: option_env!("SORO_MUTANTS_BUILD_REVISION"),
            target_triple: env!("SORO_MUTANTS_TARGET"),
            operators: BUILTIN_OPERATORS
                .iter()
                .map(|(id, description)| OperatorDescription { id, description })
                .collect(),
        }
    }
}

fn print_suppression_summary(
    report: &mut dyn Write,
    suppressed: &[SuppressedMutant],
) -> Result<()> {
    use std::collections::BTreeMap;
    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for item in suppressed {
        *reasons.entry(item.reason).or_default() += 1;
    }
    writeln!(report, "Suppressed: {}", suppressed.len())?;
    for (reason, count) in reasons {
        writeln!(report, "  {reason}: {count}")?;
    }
    Ok(())
}

fn print_summary(
    report: &mut dyn Write,
    results: &[MutantResult],
    sampling: Option<&SamplingMetadata>,
) -> Result<()> {
    print_report_banner(report)?;
    let counts = OutcomeCounts::tally(results);

    writeln!(report, "\nSummary")?;
    writeln!(report, "  Generated : {}", counts.generated)?;
    writeln!(report, "  Killed    : {}", counts.killed)?;
    writeln!(report, "  Survived  : {}", counts.survived)?;
    writeln!(report, "  Unviable  : {}", counts.unviable)?;
    writeln!(report, "  Timeout   : {}", counts.timeout)?;
    writeln!(report, "  Score     : {:.1}%", counts.score())?;
    if let Some(sampling) = sampling {
        writeln!(report, "  Sample    : {}", sampling.summary())?;
    }
    Ok(())
}

fn mutant_location(mutant: &Mutant) -> String {
    let path = normalized_report_path(&mutant.file);
    if mutant.span.line == mutant.span.end_line {
        format!("{path}:{}", mutant.span.line)
    } else {
        format!(
            "{path}:{}:{}-{}:{}",
            mutant.span.line, mutant.span.column, mutant.span.end_line, mutant.span.end_column
        )
    }
}

fn mutant_fingerprint(mutant: &Mutant) -> String {
    let mut hasher = DeterministicHasher::new();
    hasher.write_str(&mutant.operator);
    hasher.write_str(&normalized_report_path(&mutant.file));
    hasher.write_str(&mutant.span.line.to_string());
    hasher.write_str(&mutant.span.column.to_string());
    hasher.write_str(&mutant.span.end_line.to_string());
    hasher.write_str(&mutant.span.end_column.to_string());
    hasher.write_str(&mutant.original);
    hasher.write_str(&mutant.replacement);
    hasher.hex()
}

fn sorted_results(results: &[MutantResult]) -> Vec<&MutantResult> {
    let mut ordered: Vec<&MutantResult> = results.iter().collect();
    ordered.sort_by(|a, b| {
        let ma = &a.mutant;
        let mb = &b.mutant;
        (
            normalized_report_path(&ma.file),
            ma.span.line,
            ma.span.column,
            ma.span.end_line,
            ma.span.end_column,
            ma.operator.as_str(),
            ma.id.as_str(),
            mutant_fingerprint(ma),
        )
            .cmp(&(
                normalized_report_path(&mb.file),
                mb.span.line,
                mb.span.column,
                mb.span.end_line,
                mb.span.end_column,
                mb.operator.as_str(),
                mb.id.as_str(),
                mutant_fingerprint(mb),
            ))
    });
    ordered
}

struct InlineDiff<'a> {
    prefix: &'a str,
    removed: &'a str,
    added: &'a str,
    suffix: &'a str,
}

fn compute_inline_diff<'a>(original: &'a str, replacement: &'a str) -> InlineDiff<'a> {
    let prefix_len = original
        .chars()
        .zip(replacement.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum::<usize>();
    let orig_rem = &original[prefix_len..];
    let repl_rem = &replacement[prefix_len..];
    let suffix_len = orig_rem
        .chars()
        .rev()
        .zip(repl_rem.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum::<usize>();
    let orig_mid_end = orig_rem.len() - suffix_len;
    let repl_mid_end = repl_rem.len() - suffix_len;
    InlineDiff {
        prefix: &original[..prefix_len],
        removed: &orig_rem[..orig_mid_end],
        added: &repl_rem[..repl_mid_end],
        suffix: &orig_rem[orig_mid_end..],
    }
}

fn is_valid_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{09}' | '\u{0A}' | '\u{0D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'
    )
}

fn escape_xml_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if is_valid_xml_char(c) => out.push(c),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            c if is_valid_xml_char(c) => out.push(c),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

fn escape_csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for ch in value.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
        out
    } else {
        value.to_owned()
    }
}

fn print_html_report(
    report: &mut dyn Write,
    results: &[MutantResult],
    sampling: Option<&SamplingMetadata>,
) -> Result<()> {
    use std::collections::BTreeMap;
    let counts = OutcomeCounts::tally(results);
    let (score, viable) = (counts.score(), counts.viable());
    let by_operator = summary_by_operator(results);
    let operator_indices: BTreeMap<&str, usize> = by_operator
        .keys()
        .enumerate()
        .map(|(idx, op)| (op.as_str(), idx))
        .collect();
    report.write_all(r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Soro Mutants Report</title>
<style>
:root { color-scheme: light; font: 16px/1.5 system-ui, sans-serif; background: #f5f7f9; color: #182b38; }
body { max-width: 1040px; margin: 2rem auto; padding: 0 1.5rem; }
h1, h2 { line-height: 1.25; }
section { padding: 1rem 1.5rem; margin: 1rem 0; background: white; border: 1px solid #dce4e9; border-radius: 10px; }
table { width: 100%; border-collapse: collapse; }
th, td { padding: .55rem; border-bottom: 1px solid #dce4e9; text-align: left; }
th { background: #edf2f5; }
article { border-top: 1px solid #dce4e9; padding: 1rem 0; }
pre { overflow-x: auto; padding: .75rem; background: #f1f4f5; border-radius: 6px; margin: .35rem 0 .75rem; }
small { color: #516577; }
.filters { display: grid; gap: .75rem; margin: .75rem 0 1rem; }
.filter-group { border: 1px solid #dce4e9; border-radius: 8px; padding: .6rem .9rem; margin: 0; display: flex; flex-wrap: wrap; gap: .5rem 1rem; align-items: center; }
.filter-group legend { font-weight: 600; padding: 0 .35rem; font-size: .95rem; }
.filter-option { display: inline-flex; align-items: center; gap: .35rem; cursor: pointer; font-size: .92rem; padding: .15rem .3rem; border-radius: 4px; }
.filter-option input { margin: 0; }
.filter-option input:focus-visible { outline: 2px solid #0b5cad; outline-offset: 2px; }
.filter-hint { margin: 0; font-size: .85rem; color: #516577; }
.mutant-results { display: flex; flex-direction: column; }
.mutant-results > .filter-status { order: -1; margin: 0 0 .75rem; padding: .5rem .75rem; background: #edf2f5; border-radius: 6px; font-size: .95rem; font-weight: 600; }
.filtered-count { display: none; }
.report:has(#filter-outcome-killed:checked) .mutant-list > article.mutant:not([data-outcome="KILLED"]),
.report:has(#filter-outcome-survived:checked) .mutant-list > article.mutant:not([data-outcome="SURVIVED"]),
.report:has(#filter-outcome-unviable:checked) .mutant-list > article.mutant:not([data-outcome="UNVIABLE"]),
.report:has(#filter-outcome-timeout:checked) .mutant-list > article.mutant:not([data-outcome="TIMEOUT"]) { display: none; }
"#.as_bytes())?;
    for idx in 0..operator_indices.len() {
        writeln!(
            report,
            ".report:has(#filter-op-{idx}:checked) .mutant-list > article.mutant:not([data-op-idx=\"{idx}\"]) {{ display: none; }}"
        )?;
    }
    for outcome in ["all", "killed", "survived", "unviable", "timeout"] {
        for op in std::iter::once("all".to_owned())
            .chain((0..operator_indices.len()).map(|idx| idx.to_string()))
        {
            writeln!(report, ".report:has(#filter-outcome-{outcome}:checked):has(#filter-op-{op}:checked) .filtered-count[data-outcome-filter=\"{outcome}\"][data-operator-filter=\"{op}\"] {{ display: inline; }}")?;
        }
    }
    report.write_all(r#"details.mutant-diff { margin-top: .5rem; border: 1px solid #dce4e9; border-radius: 6px; padding: .5rem .75rem; background: #fafbfc; }
details.mutant-diff > summary { cursor: pointer; font-weight: 600; }
details.mutant-diff > summary:focus-visible { outline: 2px solid #0b5cad; outline-offset: 2px; border-radius: 4px; }
.diff-view { margin-top: .5rem; }
.diff-label { margin: .5rem 0 .2rem; font-size: .9rem; font-weight: 600; }
.diff-del { background: #fde8e8; color: #7a1c1c; text-decoration: line-through; padding: 0 .15rem; border-radius: 3px; }
.diff-ins { background: #e6f4ea; color: #13552b; text-decoration: underline; padding: 0 .15rem; border-radius: 3px; }
</style>
</head>
<body>
<main class="report">
<h1>Soro Mutants Report</h1>
<section><h2>Summary</h2>
<table><thead><tr><th>Metric</th><th>Count</th></tr></thead><tbody>
"#.as_bytes())?;
    for (name, count) in [
        ("Generated", results.len()),
        ("Killed", counts.killed),
        ("Survived", counts.survived),
        ("Unviable", counts.unviable),
        ("Timeout", counts.timeout),
    ] {
        writeln!(report, "<tr><td>{name}</td><td>{count}</td></tr>")?;
    }
    writeln!(
        report,
        "</tbody></table><p><strong>Semantic score: {score:.1}%</strong> ({}/{viable} viable mutants killed).</p></section>",
        counts.killed
    )?;
    if let Some(sampling) = sampling {
        writeln!(
            report,
            "<section><h2>Sampled run</h2><p>{}</p></section>",
            escape_html(&sampling.summary())
        )?;
    }
    writeln!(report, "<section><h2>By operator</h2><table><thead><tr><th>Operator</th><th>Killed</th><th>Survived</th><th>Unviable</th><th>Timeout</th></tr></thead><tbody>")?;
    for (operator, values) in &by_operator {
        writeln!(
            report,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(operator),
            values.killed,
            values.survived,
            values.unviable,
            values.timeout
        )?;
    }
    writeln!(
        report,
        "</tbody></table></section><section aria-label=\"Mutant details\"><h2>Mutant details</h2>"
    )?;
    if results.is_empty() {
        writeln!(report, "<p>No matching mutants.</p>")?;
    } else {
        writeln!(
            report,
            "<form class=\"filters\" aria-label=\"Filter mutants\">"
        )?;
        writeln!(
            report,
            "<fieldset class=\"filter-group\"><legend>Filter by outcome</legend>"
        )?;
        writeln!(
            report,
            "<label class=\"filter-option\" for=\"filter-outcome-all\"><input type=\"radio\" id=\"filter-outcome-all\" name=\"outcome\" value=\"ALL\" checked>All outcomes ({})</label>",
            results.len()
        )?;
        for (id_suffix, value, label, count) in [
            ("killed", "KILLED", "KILLED", counts.killed),
            ("survived", "SURVIVED", "SURVIVED", counts.survived),
            ("unviable", "UNVIABLE", "UNVIABLE", counts.unviable),
            ("timeout", "TIMEOUT", "TIMEOUT", counts.timeout),
        ] {
            writeln!(
                report,
                "<label class=\"filter-option\" for=\"filter-outcome-{id_suffix}\"><input type=\"radio\" id=\"filter-outcome-{id_suffix}\" name=\"outcome\" value=\"{value}\">{label} ({count})</label>"
            )?;
        }
        writeln!(report, "</fieldset>")?;
        writeln!(
            report,
            "<fieldset class=\"filter-group\"><legend>Filter by operator</legend>"
        )?;
        writeln!(
            report,
            "<label class=\"filter-option\" for=\"filter-op-all\"><input type=\"radio\" id=\"filter-op-all\" name=\"operator\" value=\"ALL\" checked>All operators ({})</label>",
            results.len()
        )?;
        for (operator, values) in &by_operator {
            let idx = operator_indices[operator.as_str()];
            let total = values.generated;
            let escaped_op = escape_html(operator);
            writeln!(
                report,
                "<label class=\"filter-option\" for=\"filter-op-{idx}\"><input type=\"radio\" id=\"filter-op-{idx}\" name=\"operator\" value=\"{escaped_op}\">{escaped_op} ({total})</label>"
            )?;
        }
        writeln!(report, "</fieldset>")?;
        writeln!(
            report,
            "<p class=\"filter-hint\">Use Tab to switch filter groups and arrow keys to select a filter.</p></form>"
        )?;
        writeln!(
            report,
            "<div class=\"mutant-results\"><div class=\"mutant-list\">"
        )?;
        for result in results {
            let mutant = &result.mutant;
            let op_idx = operator_indices[mutant.operator.as_str()];
            let outcome = outcome_label(&result.outcome);
            let fingerprint = mutant_fingerprint(mutant);
            let location = mutant_location(mutant);
            let diff = compute_inline_diff(&mutant.original, &mutant.replacement);
            let mut inline_html = String::new();
            if !diff.prefix.is_empty() {
                inline_html.push_str("<span class=\"diff-ctx\">");
                inline_html.push_str(&escape_html(diff.prefix));
                inline_html.push_str("</span>");
            }
            if !diff.removed.is_empty() {
                inline_html.push_str("<del class=\"diff-del\">");
                inline_html.push_str(&escape_html(diff.removed));
                inline_html.push_str("</del>");
            }
            if !diff.added.is_empty() {
                inline_html.push_str("<ins class=\"diff-ins\">");
                inline_html.push_str(&escape_html(diff.added));
                inline_html.push_str("</ins>");
            }
            if !diff.suffix.is_empty() {
                inline_html.push_str("<span class=\"diff-ctx\">");
                inline_html.push_str(&escape_html(diff.suffix));
                inline_html.push_str("</span>");
            }
            writeln!(
                report,
                "<article class=\"mutant\" data-fingerprint=\"{fingerprint}\" data-operator=\"{}\" data-op-idx=\"{op_idx}\" data-outcome=\"{outcome}\"><h3>{} — {} — {}</h3><small>{} (function: {})</small><p>{}</p><details class=\"mutant-diff\"><summary>Original vs. mutant diff</summary><div class=\"diff-view\"><p class=\"diff-label\">Inline diff</p><pre class=\"inline-diff\"><code>{inline_html}</code></pre><p class=\"diff-label\">Original</p><pre><code>{}</code></pre><p class=\"diff-label\">Replacement</p><pre><code>{}</code></pre></div></details></article>",
                escape_html(&mutant.operator),
                escape_html(&mutant.id),
                escape_html(&mutant.operator),
                outcome,
                escape_html(&location),
                escape_html(mutant.function.as_deref().unwrap_or("unknown")),
                escape_html(&mutant.description),
                escape_html(&mutant.original),
                escape_html(&mutant.replacement)
            )?;
        }
        writeln!(
            report,
            "</div><p class=\"filter-status\" role=\"status\" aria-live=\"polite\">Showing "
        )?;
        for outcome_id in ["all", "killed", "survived", "unviable", "timeout"] {
            let value = |c: &OutcomeCounts| match outcome_id {
                "killed" => c.killed,
                "survived" => c.survived,
                "unviable" => c.unviable,
                "timeout" => c.timeout,
                _ => c.generated,
            };
            let count = value(&counts);
            write!(report, "<span class=\"filtered-count\" data-outcome-filter=\"{outcome_id}\" data-operator-filter=\"all\">{count}</span>")?;
            for (operator, tally) in &by_operator {
                let idx = operator_indices[operator.as_str()];
                let count = value(tally);
                write!(report, "<span class=\"filtered-count\" data-outcome-filter=\"{outcome_id}\" data-operator-filter=\"{idx}\">{count}</span>")?;
            }
        }
        writeln!(
            report,
            " of <span class=\"total-count\">{}</span> mutants</p></div>",
            results.len()
        )?;
    }
    writeln!(report, "</section></main></body></html>")?;
    Ok(())
}

fn print_csv_report(
    report: &mut dyn Write,
    results: &[MutantResult],
    partial_run: bool,
) -> Result<()> {
    write!(
        report,
        "fingerprint,id,operator,file,line,column,end_line,end_column,location,function,outcome,description,original,replacement{}\r\n", if partial_run { ",partial_run" } else { "" }
    )?;
    for result in sorted_results(results) {
        let mutant = &result.mutant;
        let fields = [
            mutant_fingerprint(mutant),
            mutant.id.clone(),
            mutant.operator.clone(),
            normalized_report_path(&mutant.file),
            mutant.span.line.to_string(),
            mutant.span.column.to_string(),
            mutant.span.end_line.to_string(),
            mutant.span.end_column.to_string(),
            mutant_location(mutant),
            mutant.function.clone().unwrap_or_default(),
            outcome_label(&result.outcome).to_owned(),
            mutant.description.clone(),
            mutant.original.clone(),
            mutant.replacement.clone(),
        ];
        let encoded = fields
            .iter()
            .map(|field| escape_csv_field(field))
            .collect::<Vec<_>>()
            .join(",");
        write!(
            report,
            "{encoded}{}\r\n",
            if partial_run { ",true" } else { "" }
        )?;
    }
    Ok(())
}

fn print_junit_report(
    report: &mut dyn Write,
    results: &[MutantResult],
    sampling: Option<&SamplingMetadata>,
    partial_run: bool,
) -> Result<()> {
    let ordered = sorted_results(results);
    let killed = ordered
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Killed))
        .count();
    let survived = ordered
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Survived))
        .count();
    let unviable = ordered
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Unviable))
        .count();
    let timeout = ordered
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Timeout))
        .count();
    let viable = killed + survived;
    let score = if viable == 0 {
        0.0
    } else {
        killed as f64 * 100.0 / viable as f64
    };

    writeln!(report, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
    writeln!(
        report,
        "<testsuites name=\"soro-mutants\" tests=\"{}\" failures=\"{survived}\" errors=\"{timeout}\" skipped=\"{unviable}\">",
        ordered.len()
    )?;
    writeln!(
        report,
        "  <testsuite name=\"soro-mutants\" tests=\"{}\" failures=\"{survived}\" errors=\"{timeout}\" skipped=\"{unviable}\">",
        ordered.len()
    )?;
    writeln!(report, "    <properties>")?;
    if partial_run {
        writeln!(
            report,
            "      <property name=\"partial_run\" value=\"true\"/>"
        )?;
    }
    writeln!(
        report,
        "      <property name=\"killed\" value=\"{killed}\"/>"
    )?;
    writeln!(
        report,
        "      <property name=\"survived\" value=\"{survived}\"/>"
    )?;
    writeln!(
        report,
        "      <property name=\"unviable\" value=\"{unviable}\"/>"
    )?;
    writeln!(
        report,
        "      <property name=\"timeout\" value=\"{timeout}\"/>"
    )?;
    writeln!(
        report,
        "      <property name=\"semantic_score\" value=\"{score:.1}\"/>"
    )?;
    if let Some(sampling) = sampling {
        writeln!(
            report,
            "      <property name=\"sampling\" value=\"{}\"/>",
            escape_xml_attr(&sampling.summary())
        )?;
    }
    writeln!(report, "    </properties>")?;

    for result in ordered {
        let mutant = &result.mutant;
        let fingerprint = mutant_fingerprint(mutant);
        let location = mutant_location(mutant);
        let function = mutant.function.as_deref().unwrap_or("unknown");
        let name = format!("{} {} ({})", mutant.id, location, function);
        let time_attr = result
            .timing
            .map(|t| format!(" time=\"{:.3}\"", t.total_ms as f64 / 1000.0))
            .unwrap_or_default();
        let file = normalized_report_path(&mutant.file);
        match result.outcome {
            Outcome::Killed => {
                writeln!(
                    report,
                    "    <testcase classname=\"{}\" name=\"{}\" file=\"{}\" line=\"{}\"{time_attr}/>",
                    escape_xml_attr(&mutant.operator),
                    escape_xml_attr(&name),
                    escape_xml_attr(&file),
                    mutant.span.line
                )?;
            }
            Outcome::Survived => {
                let message = format!(
                    "Surviving mutant {} ({}): tests did not detect {}",
                    mutant.id, mutant.operator, mutant.description
                );
                let body = format!(
                    "outcome=SURVIVED\nfingerprint={fingerprint}\noperator={}\nlocation={location}\nfunction={function}\ndescription={}\noriginal={}\nreplacement={}\nnote=Test-quality signal; does not establish a confirmed security vulnerability.",
                    mutant.operator, mutant.description, mutant.original, mutant.replacement
                );
                writeln!(
                    report,
                    "    <testcase classname=\"{}\" name=\"{}\" file=\"{}\" line=\"{}\"{time_attr}>",
                    escape_xml_attr(&mutant.operator),
                    escape_xml_attr(&name),
                    escape_xml_attr(&file),
                    mutant.span.line
                )?;
                writeln!(
                    report,
                    "      <failure type=\"SURVIVED\" message=\"{}\">{}</failure>",
                    escape_xml_attr(&message),
                    escape_xml_text(&body)
                )?;
                writeln!(report, "    </testcase>")?;
            }
            Outcome::Timeout => {
                let message = format!(
                    "Infrastructure outcome TIMEOUT for {} ({}); not counted as killed",
                    mutant.id, mutant.operator
                );
                let body = format!(
                    "outcome=TIMEOUT\nfingerprint={fingerprint}\noperator={}\nlocation={location}\nfunction={function}\ndescription={}\noriginal={}\nreplacement={}\nnote=TIMEOUT is an infrastructure outcome and is not counted as KILLED.",
                    mutant.operator, mutant.description, mutant.original, mutant.replacement
                );
                writeln!(
                    report,
                    "    <testcase classname=\"{}\" name=\"{}\" file=\"{}\" line=\"{}\"{time_attr}>",
                    escape_xml_attr(&mutant.operator),
                    escape_xml_attr(&name),
                    escape_xml_attr(&file),
                    mutant.span.line
                )?;
                writeln!(
                    report,
                    "      <error type=\"TIMEOUT\" message=\"{}\">{}</error>",
                    escape_xml_attr(&message),
                    escape_xml_text(&body)
                )?;
                writeln!(report, "    </testcase>")?;
            }
            Outcome::Unviable => {
                let message = format!(
                    "Infrastructure outcome UNVIABLE for {} ({}); not counted as killed",
                    mutant.id, mutant.operator
                );
                let body = format!(
                    "outcome=UNVIABLE\nfingerprint={fingerprint}\noperator={}\nlocation={location}\nfunction={function}\ndescription={}\noriginal={}\nreplacement={}\nnote=UNVIABLE is an infrastructure outcome and is not counted as KILLED.",
                    mutant.operator, mutant.description, mutant.original, mutant.replacement
                );
                writeln!(
                    report,
                    "    <testcase classname=\"{}\" name=\"{}\" file=\"{}\" line=\"{}\"{time_attr}>",
                    escape_xml_attr(&mutant.operator),
                    escape_xml_attr(&name),
                    escape_xml_attr(&file),
                    mutant.span.line
                )?;
                writeln!(
                    report,
                    "      <skipped type=\"UNVIABLE\" message=\"{}\">{}</skipped>",
                    escape_xml_attr(&message),
                    escape_xml_text(&body)
                )?;
                writeln!(report, "    </testcase>")?;
            }
        }
    }
    writeln!(report, "  </testsuite>")?;
    writeln!(report, "</testsuites>")?;
    Ok(())
}

fn print_markdown_report(
    report: &mut dyn Write,
    results: &[MutantResult],
    sampling: Option<&SamplingMetadata>,
    options: &MarkdownOptions,
) -> Result<()> {
    let counts = OutcomeCounts::tally(results);
    let (score, viable) = (counts.score(), counts.viable());
    let OutcomeCounts {
        killed,
        survived,
        unviable,
        timeout,
        ..
    } = counts;

    writeln!(report, "# Soro Mutants Report\n")?;
    writeln!(
        report,
        "{}\n",
        report::ReportMeta::current().markdown_line()
    )?;
    writeln!(report, "| Metric | Count |")?;
    writeln!(report, "| --- | ---: |")?;
    for (name, count) in [
        ("Generated", results.len()),
        ("Killed", killed),
        ("Survived", survived),
        ("Unviable", unviable),
        ("Timeout", timeout),
    ] {
        writeln!(report, "| {name} | {count} |")?;
    }
    writeln!(
        report,
        "\n**Semantic score: {score:.1}%** ({killed}/{viable} viable mutants killed).\n"
    )?;
    if let Some(sampling) = sampling {
        writeln!(report, "> **Sampled run:** {}\n", sampling.summary())?;
    }

    for (heading, label, count) in [
        ("Survived", "SURVIVED", survived),
        ("Killed", "KILLED", killed),
        ("Unviable", "UNVIABLE", unviable),
        ("Timeout", "TIMEOUT", timeout),
    ] {
        writeln!(report, "## {heading} ({count})\n")?;
        if count == 0 {
            writeln!(report, "_None._\n")?;
            continue;
        }
        let limit = if label == "SURVIVED" {
            options.survivor_limit.unwrap_or(usize::MAX)
        } else {
            usize::MAX
        };
        for result in results
            .iter()
            .filter(|r| outcome_label(&r.outcome) == label)
            .take(limit)
        {
            let mutant = &result.mutant;
            let path = normalized_report_path(&mutant.file);
            let path_target = encode_markdown_link_path(&path);
            let target = options
                .source_link_base
                .as_ref()
                .map_or(path_target.clone(), |base| format!("{base}/{path_target}"));
            let link_label = escape_markdown_link_label(&path);
            let description = mutant
                .description
                .replace(['\n', '\r'], " ")
                .replace('`', "\\`");
            let location_label = if mutant.span.line == mutant.span.end_line {
                format!("{}:{}", link_label, mutant.span.line)
            } else {
                format!(
                    "{}:{}:{}-{}:{}",
                    link_label,
                    mutant.span.line,
                    mutant.span.column,
                    mutant.span.end_line,
                    mutant.span.end_column
                )
            };
            let fragment = if mutant.span.line == mutant.span.end_line {
                format!("#L{}", mutant.span.line)
            } else {
                format!("#L{}-L{}", mutant.span.line, mutant.span.end_line)
            };
            writeln!(
                report,
                "- `{}` **{}** [{}]({}{}) — {}",
                mutant.id, mutant.operator, location_label, target, fragment, description
            )?;
        }
        if label == "SURVIVED" && count > limit {
            writeln!(report, "_{} surviving mutant(s) omitted._", count - limit)?;
        }
        writeln!(report)?;
    }
    Ok(())
}

fn encode_markdown_link_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn escape_markdown_link_label(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '\\' | '`' | '*' | '_' | '[' | ']' | '!') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn escape_github_annotation_property(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
        .replace(':', "%3A")
        .replace(',', "%2C")
}

fn escape_github_annotation_message(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn print_github_annotations(
    report: &mut dyn Write,
    results: &[MutantResult],
    level: AnnotationLevel,
    limit: Option<usize>,
) -> Result<()> {
    use std::collections::BTreeSet;
    let mut seen = BTreeSet::new();
    let mut emitted = 0usize;
    let mut omitted = 0usize;
    for result in results {
        if !matches!(result.outcome, Outcome::Survived) {
            continue;
        }
        let mutant = &result.mutant;
        let path = normalized_report_path(&mutant.file);
        let key = (
            path.clone(),
            mutant.operator.clone(),
            mutant.span.line,
            mutant.span.column,
            mutant.span.end_line,
            mutant.span.end_column,
            mutant.original.clone(),
            mutant.replacement.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        if limit.is_some_and(|maximum| emitted >= maximum) {
            omitted += 1;
            continue;
        }
        let message = format!("{} ({}) in {}: tests did not detect {} (test-quality signal, not a confirmed security issue)", mutant.id, mutant.operator, mutant.function.as_deref().unwrap_or("<unknown function>"), mutant.description);
        writeln!(
            report,
            "::{} file={},line={},col={},title={}::{}",
            level.as_str(),
            escape_github_annotation_property(&path),
            mutant.span.line,
            mutant.span.column,
            escape_github_annotation_property(&format!("Surviving mutant {}", mutant.operator)),
            escape_github_annotation_message(&message)
        )?;
        emitted += 1;
    }
    if omitted > 0 {
        writeln!(report, "note: {omitted} GitHub annotation(s) omitted by the limit; complete results remain in the report")?;
    }
    Ok(())
}

fn sarif_path_uri(path: &Path) -> String {
    let path = normalized_report_path(path);
    let mut encoded = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

fn print_sarif_report(
    report: &mut dyn Write,
    results: &[MutantResult],
    sampling: Option<&SamplingMetadata>,
) -> Result<()> {
    use std::collections::BTreeMap;

    // Surviving mutants expose test gaps, not confirmed security vulnerabilities.
    let survivors: Vec<&MutantResult> = results
        .iter()
        .filter(|result| matches!(result.outcome, Outcome::Survived))
        .collect();
    let mut rules = BTreeMap::new();
    for result in &survivors {
        let operator = result.mutant.operator.as_str();
        let description =
            operators::description(operator).unwrap_or(result.mutant.description.as_str());
        rules.insert(
            operator,
            serde_json::json!({
                "id": operator,
                "name": operator,
                "shortDescription": {"text": description},
                "properties": {"tags": ["mutation-testing", "test-quality"]}
            }),
        );
    }

    let findings: Vec<serde_json::Value> = survivors
        .iter()
        .map(|result| {
            let mutant = &result.mutant;
            let path = sarif_path_uri(&mutant.file);
            let mut region = serde_json::json!({
                "startLine": mutant.span.line,
                "startColumn": mutant.span.column
            });
            if mutant.span.end_line != mutant.span.line {
                region["endLine"] = serde_json::json!(mutant.span.end_line);
                region["endColumn"] = serde_json::json!(mutant.span.end_column);
            }
            serde_json::json!({
                "ruleId": mutant.operator,
                "partialFingerprints": { "soro-mutants/v1": mutant_fingerprint(mutant) },
                "level": "warning",
                "message": {
                    "text": format!(
                        "Surviving mutant {} ({}): tests did not detect {}. This is a test-quality signal; it does not establish a security flaw.",
                        mutant.id, mutant.operator, mutant.description
                    )
                },
                "locations": [{
                    "physicalLocation": {
                        "artifactLocation": {"uri": path},
                        "region": region
                    }
                }],
                "properties": {
                    "mutantId": mutant.id,
                    "function": mutant.function,
                    "operator": mutant.operator,
                    "outcome": outcome_label(&result.outcome),
                    "description": mutant.description,
                    "original": mutant.original,
                    "replacement": mutant.replacement
                }
            })
        })
        .collect();

    let mut sarif = serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "Soro Mutants",
                    "informationUri": "https://github.com/Ay-obami/soro-mutants",
                    "rules": rules.into_values().collect::<Vec<_>>()
                }
            },
            "results": findings
        }]
    });
    if let Some(sampling) = sampling {
        sarif["runs"][0]["properties"] = serde_json::json!({ "sampling": sampling });
    }
    writeln!(report, "{}", serde_json::to_string_pretty(&sarif)?)?;
    Ok(())
}

fn outcome_label(outcome: &Outcome) -> &'static str {
    outcome.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_length_failure_recommends_shorter_project_or_target_directory() {
        let error = path_io_error(
            "copying file to",
            Path::new("/deep/nested/file.rs"),
            io::Error::from_raw_os_error(36),
        );
        let message = error.to_string();
        assert!(message.contains("/deep/nested/file.rs"));
        assert!(message.contains("--target-dir"));
        assert!(message.contains("too long"));
    }

    #[test]
    fn ordinary_copy_errors_keep_the_original_cause() {
        let error = path_io_error(
            "copying file to",
            Path::new("example.rs"),
            io::Error::from_raw_os_error(2),
        );
        assert!(error.to_string().contains("example.rs"));
        assert!(
            error.to_string().contains("No such file") || error.to_string().contains("cannot find")
        );
    }

    #[cfg(unix)]
    #[test]
    fn copying_project_preserves_executable_and_directory_permission_bits() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture =
            env::temp_dir().join(format!("soro-copy-mode-{}-{nonce}", std::process::id()));
        let root = fixture.join("source");
        let destination = fixture.join("mutant");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(root.join("bin/run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::set_permissions(root.join("bin"), fs::Permissions::from_mode(0o750)).unwrap();
        copy_project(&root, &destination, &[]).unwrap();
        assert_eq!(
            fs::metadata(destination.join("bin/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(destination.join("bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn machine_report_paths_use_forward_slashes() {
        #[derive(Serialize)]
        struct PathReport {
            #[serde(serialize_with = "serialize_portable_path")]
            file: PathBuf,
        }

        let report = PathReport {
            file: PathBuf::from(r"src\space dir\lib.rs"),
        };
        assert_eq!(
            serde_json::to_string(&report).unwrap(),
            r#"{"file":"src/space dir/lib.rs"}"#
        );
    }

    #[test]
    fn markdown_link_paths_encode_special_characters() {
        assert_eq!(
            encode_markdown_link_path("src/space dir/a#b%[c](d)?e&é.rs"),
            "src/space%20dir/a%23b%25%5Bc%5D%28d%29%3Fe%26%C3%A9.rs"
        );
        assert_eq!(
            escape_markdown_link_label("src/[x]_y.rs"),
            "src/\\[x\\]\\_y.rs"
        );
    }

    #[test]
    fn property_source_replacements_preserve_bytes_outside_selected_range() {
        const CHARS: &[char] = &['a', 'Z', '0', ' ', '\n', 'é', 'λ', '🦀'];
        let mut state = 0x7f4a_7c15_d1ce_4e5b_u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 32) as usize
        };

        for case in 0..256 {
            let source_len = 2 + next() % 39;
            let source: String = (0..source_len)
                .map(|_| CHARS[next() % CHARS.len()])
                .collect();
            let boundaries: Vec<usize> = source
                .char_indices()
                .map(|(index, _)| index)
                .chain(std::iter::once(source.len()))
                .collect();
            let start_index = next() % (boundaries.len() - 1);
            let end_index = start_index + 1 + next() % (boundaries.len() - start_index - 1);
            let start_byte = boundaries[start_index];
            let end_byte = boundaries[end_index];
            let replacement: String = (0..next() % 9)
                .map(|_| CHARS[next() % CHARS.len()])
                .collect();
            let mutated = replace_source_range(
                &source,
                start_byte,
                end_byte,
                &source[start_byte..end_byte],
                &replacement,
            )
            .expect("generated valid source ranges should be replaceable");

            assert_eq!(
                &mutated.as_bytes()[..start_byte],
                &source.as_bytes()[..start_byte],
                "prefix changed outside case {case}"
            );
            assert_eq!(
                &mutated.as_bytes()[start_byte + replacement.len()..],
                &source.as_bytes()[end_byte..],
                "suffix changed outside case {case}"
            );
        }
    }

    #[test]
    fn source_replacement_preserves_comments_indentation_and_crlf_exactly() {
        let source =
            "fn f() {\r\n    call(/* before */ admin.require_auth() /* after */); // tail\r\n}\r\n";
        let target = "admin.require_auth()";
        let start = source.find(target).unwrap();
        let end = start + target.len();
        let mutated = replace_source_range(source, start, end, target, "other.require_auth()")
            .expect("minimal source replacement should succeed");
        assert_eq!(
            mutated,
            "fn f() {\r\n    call(/* before */ other.require_auth() /* after */); // tail\r\n}\r\n"
        );
    }

    #[test]
    fn source_replacement_rejects_invalid_utf8_boundaries_and_stale_text() {
        assert!(replace_source_range("aλb", 2, 3, "λ", "x").is_err());
        assert!(replace_source_range("abc", 1, 4, "bc", "x").is_err());
        assert!(replace_source_range("abc", 1, 2, "x", "y").is_err());
    }

    #[test]
    fn equivalent_suppression_recognizes_no_change_and_repeated_edit() {
        let mut candidates = discover_mutants(
            Path::new("fixtures/weak-auth"),
            None,
            None,
            None,
            &exclusion_set(Vec::new()).unwrap(),
        )
        .unwrap();
        let meaningful = candidates[0].clone();
        let mut unchanged = meaningful.clone();
        unchanged.replacement = unchanged.original.clone();
        let duplicate = meaningful.clone();
        let mut distinct = meaningful.clone();
        distinct.replacement = "some_other_edit()".to_owned();
        candidates = vec![meaningful.clone(), unchanged, duplicate, distinct];

        let (retained, reasons) = suppress_equivalent_mutants(candidates);
        assert_eq!(retained.len(), 2);
        assert!(retained
            .iter()
            .any(|m| m.replacement == "some_other_edit()"));
        assert!(retained
            .iter()
            .any(|m| m.replacement == meaningful.replacement));
        assert_eq!(
            reasons
                .iter()
                .filter(|r| r.reason == "unchanged replacement")
                .count(),
            1
        );
        assert_eq!(
            reasons
                .iter()
                .filter(|r| r.reason == "duplicate source edit")
                .count(),
            1
        );
    }

    #[test]
    fn suppression_summary_reports_total_and_reason_counts() {
        let suppressed = vec![
            SuppressedMutant {
                operator: "AUTH-001".to_owned(),
                reason: "unchanged replacement",
            },
            SuppressedMutant {
                operator: "AUTH-002".to_owned(),
                reason: "duplicate source edit",
            },
            SuppressedMutant {
                operator: "AUTH-003".to_owned(),
                reason: "duplicate source edit",
            },
        ];
        let mut output = Vec::new();
        print_suppression_summary(&mut output, &suppressed).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Suppressed: 3"));
        assert!(output.contains("duplicate source edit: 2"));
        assert!(output.contains("unchanged replacement: 1"));
    }

    #[test]
    fn equivalent_suppression_does_not_merge_edits_in_different_files_or_spans() {
        let mut candidates = discover_mutants(
            Path::new("fixtures/weak-auth"),
            None,
            None,
            None,
            &exclusion_set(Vec::new()).unwrap(),
        )
        .unwrap();
        let first = candidates.remove(0);
        let mut second = first.clone();
        second.file = PathBuf::from("other/src/lib.rs");
        let mut third = first.clone();
        // A distinct, non-overlapping synthetic edit in the same file.
        third.start_byte = first.end_byte;
        third.end_byte = first.end_byte + 2;
        let (retained, reasons) = suppress_equivalent_mutants(vec![first, second, third]);
        assert_eq!(retained.len(), 3);
        assert!(reasons.is_empty());
    }

    #[test]
    fn github_annotations_deduplicate_and_handle_files_outside_pr_diff() {
        let mutants = discover_mutants(
            Path::new("fixtures/weak-auth"),
            Some("AUTH-001"),
            None,
            None,
            &exclusion_set(Vec::new()).unwrap(),
        )
        .unwrap();
        let mut mutant = mutants.into_iter().next().unwrap();
        mutant.file = PathBuf::from("outside-pr-diff/src/lib.rs");
        let survived = MutantResult {
            mutant: mutant.clone(),
            outcome: Outcome::Survived,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        };
        let killed = MutantResult {
            mutant,
            outcome: Outcome::Killed,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        };
        let mut output = Vec::new();
        print_github_annotations(
            &mut output,
            &[survived.clone(), survived, killed],
            AnnotationLevel::Warning,
            None,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("file=outside-pr-diff/src/lib.rs,line=11,col=9"));
        assert!(text.contains("AUTH-001"));
    }

    #[test]
    fn sarif_fingerprints_remain_stable_when_ids_change() {
        let original = report_mutant();
        let mut renamed = original.clone();
        renamed.id = "M0100".to_owned();
        let render = |mutant| {
            let mut output = Vec::new();
            print_sarif_report(
                &mut output,
                &[MutantResult {
                    mutant,
                    outcome: Outcome::Survived,
                    timing: None,
                    timeout_phase: None,
                    failure_reason: None,
                    retry: None,
                }],
                None,
            )
            .unwrap();
            let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
            report["runs"][0]["results"][0]["partialFingerprints"]["soro-mutants/v1"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let before = render(original.clone());
        assert_eq!(before, render(renamed.clone()));
        let mut unrelated = original;
        unrelated.operator = "TOKEN-001".to_owned();
        unrelated.id = "M0001".to_owned();
        let results = [unrelated, renamed]
            .into_iter()
            .map(|mutant| MutantResult {
                mutant,
                outcome: Outcome::Survived,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            })
            .collect::<Vec<_>>();
        let mut output = Vec::new();
        print_sarif_report(&mut output, &results, None).unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            report["runs"][0]["results"][1]["partialFingerprints"]["soro-mutants/v1"],
            before
        );
    }

    #[test]
    fn annotation_fingerprint_ignores_ids_but_preserves_distinct_edits() {
        let first = report_mutant();
        let mut duplicate = first.clone();
        duplicate.id = "M9999".into();
        let mut alternative = first.clone();
        alternative.id = "M0002".into();
        alternative.replacement = "different".into();
        let results: Vec<_> = [first, duplicate, alternative]
            .into_iter()
            .map(|mutant| MutantResult {
                mutant,
                outcome: Outcome::Survived,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            })
            .collect();
        let mut output = Vec::new();
        print_github_annotations(&mut output, &results, AnnotationLevel::Error, None).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("::error "))
                .count(),
            2
        );
        let mut output = Vec::new();
        print_github_annotations(&mut output, &results, AnnotationLevel::Notice, Some(1)).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("::notice "))
                .count(),
            1
        );
        assert!(text.contains("1 GitHub annotation(s) omitted"));
    }

    #[test]
    fn github_annotation_escaping_prevents_workflow_command_injection() {
        assert_eq!(
            escape_github_annotation_property("a,b:c%\\n"),
            "a%2Cb%3Ac%25\\n"
        );
        assert_eq!(escape_github_annotation_message("a%\nb"), "a%25%0Ab");
    }

    #[test]
    fn nextest_runner_builds_its_command_and_compilation_gate() {
        let command = resolve_runner_command(Runner::Nextest, "cargo test -q").unwrap();
        assert_eq!(command, "cargo nextest run");
        assert_eq!(
            compile_command_for(&command).as_deref(),
            Some("cargo test --no-run")
        );
        assert_eq!(
            resolve_runner_command(Runner::CargoTest, "cargo test -q").unwrap(),
            "cargo test -q"
        );
    }

    fn runner_cleanup_unit_fixture(replacement: &str) -> (PathBuf, Mutant) {
        static FIXTURE_SEQUENCE: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = FIXTURE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "soro-runner-cleanup-unit-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"cleanup-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let source = "pub fn value() -> i32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn value_is_one() { assert_eq!(super::value(), 1); }\n}\n";
        fs::write(root.join("src/lib.rs"), source).unwrap();
        let marker = "{ 1 }";
        let start_byte = source.find(marker).unwrap() + 2;
        let mutant = Mutant {
            id: "M-CLEANUP".into(),
            operator: "TEST".into(),
            file: PathBuf::from("src/lib.rs"),
            function: Some("value".into()),
            span: SourceSpan {
                line: 1,
                column: 24,
                end_line: 1,
                end_column: 25,
            },
            original: "1".into(),
            replacement: replacement.into(),
            description: "cleanup regression".into(),
            start_byte,
            end_byte: start_byte + 1,
        };
        (root, mutant)
    }

    #[test]
    fn execute_mutant_cleans_scratch_after_compile_failure() {
        let (root, mutant) = runner_cleanup_unit_fixture("unknown_symbol");
        let scratch = root.join(".soro-mutants-worktree");
        let target = root
            .join(".soro-mutants-target")
            .join("unit-compile-failure");
        let outcome = execute_mutant(
            &root,
            &mutant,
            None,
            "cargo test -q",
            None,
            None,
            Timeouts {
                compile: 60,
                test: 60,
            },
            &scratch,
            &scratch,
            &target,
            &[],
            false,
            0,
        )
        .unwrap();
        assert_eq!(outcome.outcome, Outcome::Unviable);
        assert!(!scratch.exists(), "scratch worktree must be removed");
        assert!(fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("pub fn value() -> i32 { 1 }"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn execute_mutant_cleans_scratch_after_test_failure() {
        let (root, mutant) = runner_cleanup_unit_fixture("2");
        let scratch = root.join(".soro-mutants-worktree");
        let target = root.join(".soro-mutants-target").join("unit-test-failure");
        let outcome = execute_mutant(
            &root,
            &mutant,
            None,
            "cargo test -q",
            None,
            None,
            Timeouts {
                compile: 60,
                test: 60,
            },
            &scratch,
            &scratch,
            &target,
            &[],
            false,
            0,
        )
        .unwrap();
        assert_eq!(outcome.outcome, Outcome::Killed);
        assert!(!scratch.exists(), "scratch worktree must be removed");
        assert!(fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("pub fn value() -> i32 { 1 }"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failure_log_stem_cannot_escape_the_managed_directory() {
        assert_eq!(failure_log_stem("M0001"), "M0001");
        assert_eq!(failure_log_stem("../../etc/passwd"), "-..-etc-passwd");
        assert_eq!(failure_log_stem(".."), "mutant");
        assert_eq!(failure_log_stem(""), "mutant");
        assert_eq!(failure_log_stem("a/b\\c:d"), "a-b-c-d");
    }

    #[test]
    fn failure_log_is_bounded_and_scoped_by_mutant_and_phase() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "soro-failure-log-unit-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let execution = ProcessExecution {
            result: ProcessResult::Failed,
            failure_kind: Some(ProcessFailureKind::Test),
            stdout: "x".repeat(PROCESS_EXCERPT_LIMIT * 2),
            stderr: "boom".to_owned(),
            exit_code: Some(101),
        };
        let path = write_failure_log(&dir, "M0007", "test", "cargo test -q", &execution).unwrap();
        assert_eq!(path, dir.join("M0007-test.log"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("mutant: M0007"));
        assert!(content.contains("phase: test"));
        assert!(content.contains("exit_code: 101"));
        assert!(content.contains("[truncated]"));
        assert!(content.contains("boom"));
        assert!(content.len() < PROCESS_EXCERPT_LIMIT + 1024);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_compile_phase_writes_mutant_compile_log() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "soro-failure-log-compile-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let result = run_process(
            &dir,
            "echo compile-stdout; echo compile-stderr >&2; exit 1",
            10,
            &dir.join("target"),
            Some((&dir, "M0009", "compile")),
        )
        .unwrap();
        assert_eq!(result.0, ProcessResult::Failed);
        let log = fs::read_to_string(dir.join("M0009-compile.log")).unwrap();
        assert!(log.contains("phase: compile"), "{log}");
        assert!(log.contains("compile-stdout"), "{log}");
        assert!(log.contains("compile-stderr"), "{log}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn package_scope_accepts_matching_and_unscoped_commands() {
        let package = vec!["package-a".to_owned()];
        for command in [
            "cargo test -q",
            "cargo nextest run",
            "cargo test -q -p package-a",
            "cargo test -q --package package-a",
            "cargo test -q --package=package-a",
            "cargo test -q -ppackage-a",
            "cargo test -q --manifest-path Cargo.toml -p package-a",
            "./scripts/test.sh",
            "./scripts/test.sh --package custom-script-argument",
            "env RUST_LOG=info cargo test -p package-a",
            "echo 'cargo test -p package-b' && cargo test -p package-a",
            // Package-looking words after `--` belong to the test binary.
            "cargo test -q -p package-a -- -p package-b",
        ] {
            assert!(
                validate_package_scope(&package, command, Path::new("."), None).is_ok(),
                "{command}"
            );
        }
        let both = vec!["package-b".to_owned(), "package-a".to_owned()];
        assert!(validate_package_scope(
            &both,
            "cargo test -q -p package-a -p package-b",
            Path::new("."),
            None
        )
        .is_ok());
    }

    #[test]
    fn package_scope_rejects_contradictory_commands() {
        let package = vec!["package-a".to_owned()];
        for command in [
            "cargo test -q -p package-b",
            "cargo test -q --package=package-b",
            "cargo test -q -p package-a -p package-b",
            "cargo test -q --workspace",
            "cargo test -q --all",
            "cargo test -q --manifest-path contracts/Cargo.toml",
            "cargo test -q --manifest-path=contracts/Cargo.toml",
            "cargo test -p package-a --manifest-path ../other/Cargo.toml",
            "cargo test -p package-a -- -p ignored; cargo test -p package-b",
            "cd ../other && cargo test -p package-a",
        ] {
            let error = validate_package_scope(&package, command, Path::new("."), None)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("package selection conflict"),
                "{command}: {error}"
            );
        }
    }

    #[test]
    fn nextest_runner_rejects_an_ambiguous_custom_command() {
        assert!(
            resolve_runner_command(Runner::Nextest, "cargo test --workspace")
                .unwrap_err()
                .to_string()
                .contains("cannot combine")
        );
    }

    #[test]
    fn builtin_operators_are_sorted_by_id() {
        let ids: Vec<&str> = BUILTIN_OPERATORS.iter().map(|(id, _)| *id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(
            ids, sorted,
            "BUILTIN_OPERATORS must be in ascending lexicographic order"
        );
    }

    #[test]
    fn builtin_operator_ids_are_unique() {
        let ids: Vec<&str> = BUILTIN_OPERATORS.iter().map(|(id, _)| *id).collect();
        let mut seen = std::collections::HashSet::new();
        for id in &ids {
            assert!(seen.insert(*id), "duplicate operator ID: {id}");
        }
    }

    #[test]
    fn builtin_operator_descriptions_are_non_empty() {
        for (id, desc) in BUILTIN_OPERATORS {
            assert!(!desc.is_empty(), "operator {id} has an empty description");
        }
    }

    #[test]
    fn print_operators_emits_every_id_with_count() {
        let mut buf = Vec::new();
        print_operators(&mut buf).expect("print_operators should succeed");
        let output = String::from_utf8(buf).unwrap();
        for (id, _desc) in BUILTIN_OPERATORS {
            assert!(
                output.contains(id),
                "output should contain operator id {id}"
            );
        }
        let count_line = format!("{} built-in operators", BUILTIN_OPERATORS.len());
        assert!(
            output.contains(&count_line),
            "output should contain operator count; got:\n{output}"
        );
    }

    fn report_mutant() -> Mutant {
        Mutant {
            id: "M0001".into(),
            operator: "AUTH-001".into(),
            file: PathBuf::from("src/lib.rs"),
            function: Some("guarded".into()),
            span: SourceSpan {
                line: 2,
                column: 4,
                end_line: 2,
                end_column: 23,
            },
            original: "user.require_auth()".into(),
            replacement: "()".into(),
            description: "remove user.require_auth()".into(),
            start_byte: 35,
            end_byte: 54,
        }
    }

    #[test]
    fn html_report_escapes_untrusted_mutant_source_and_description() {
        let mut mutant = report_mutant();
        mutant.original = "<script>alert('x' & \"y\")</script>".into();
        mutant.description = "<img src=x onerror=alert(1)>".into();
        let results = [MutantResult {
            mutant,
            outcome: Outcome::Survived,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        }];
        let mut output = Vec::new();
        print_html_report(&mut output, &results, None).unwrap();
        let html = String::from_utf8(output).unwrap();
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        assert!(
            html.contains("&lt;script&gt;alert(&#39;x&#39; &amp; &quot;y&quot;)&lt;/script&gt;")
        );
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    }

    #[test]
    fn html_report_includes_accessible_filters_and_expandable_inline_diff() {
        let mut hostile = report_mutant();
        hostile.id = "M0001".into();
        hostile.operator = "AUTH<script>\"]".into();
        hostile.original = "check(\"<script>old</script>\")".into();
        hostile.replacement = "check(\"<script>new</script>\")".into();

        let mut second = report_mutant();
        second.id = "M0002".into();
        second.operator = "TTL-001".into();
        second.span.line = 10;
        second.span.end_line = 10;
        second.original = "env.storage().extend_ttl(10, 20)".into();
        second.replacement = "()".into();

        let results = [
            MutantResult {
                mutant: hostile,
                outcome: Outcome::Survived,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            },
            MutantResult {
                mutant: second,
                outcome: Outcome::Killed,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            },
        ];

        let mut output = Vec::new();
        print_html_report(&mut output, &results, None).unwrap();
        let html = String::from_utf8(output).unwrap();

        // Offline, script-free, accessible filter controls
        assert!(!html.contains("<script"));
        assert!(!html.contains("https://"));
        assert!(!html.contains("http://"));
        assert!(html.contains("<form class=\"filters\" aria-label=\"Filter mutants\">"));
        assert!(html.contains("<legend>Filter by outcome</legend>"));
        assert!(html.contains("<legend>Filter by operator</legend>"));
        assert!(html.contains("type=\"radio\" id=\"filter-outcome-all\" name=\"outcome\""));
        assert!(html.contains("type=\"radio\" id=\"filter-op-all\" name=\"operator\""));
        assert!(html.contains("role=\"status\" aria-live=\"polite\""));
        assert!(html.contains("<span class=\"total-count\">2</span>"));
        assert!(html.contains("data-outcome-filter=\"all\" data-operator-filter=\"all\">2</span>"));
        assert!(
            html.contains("data-outcome-filter=\"survived\" data-operator-filter=\"all\">1</span>")
        );
        // Hostile operator escaped in markup and never interpolated into CSS selectors
        assert!(html.contains("AUTH&lt;script&gt;&quot;]"));
        assert!(!html.contains("#filter-op-AUTH"));
        assert!(html.contains("data-op-idx=\"0\""));
        assert!(html.contains("data-op-idx=\"1\""));
        // Expandable inline diff emphasizing only the changed span, safely escaped
        assert!(html.contains(
            "<details class=\"mutant-diff\"><summary>Original vs. mutant diff</summary>"
        ));
        assert!(html.contains("<span class=\"diff-ctx\">check(&quot;&lt;script&gt;</span><del class=\"diff-del\">old</del><ins class=\"diff-ins\">new</ins><span class=\"diff-ctx\">&lt;/script&gt;&quot;)</span>"));
    }

    #[test]
    fn inline_diff_handles_utf8_and_empty_changes_without_panicking() {
        let diff = compute_inline_diff("let msg = \"🦀 hello!\";", "let msg = \"🦀 world!\";");
        assert_eq!(diff.prefix, "let msg = \"🦀 ");
        assert_eq!(diff.removed, "hello");
        assert_eq!(diff.added, "world");
        assert_eq!(diff.suffix, "!\";");
        assert_eq!(
            format!("{}{}{}", diff.prefix, diff.removed, diff.suffix),
            "let msg = \"🦀 hello!\";"
        );
        assert_eq!(
            format!("{}{}{}", diff.prefix, diff.added, diff.suffix),
            "let msg = \"🦀 world!\";"
        );
        let identical = compute_inline_diff("same", "same");
        assert_eq!(identical.prefix, "same");
        assert!(identical.removed.is_empty());
        assert!(identical.added.is_empty());
        assert!(identical.suffix.is_empty());
    }

    #[test]
    fn csv_report_quotes_multiline_edits_and_orders_deterministically() {
        let mut a = report_mutant();
        a.id = "M0001".into();
        a.file = PathBuf::from("src/a.rs");
        a.span.line = 2;
        a.original = "foo(\"x\",\n\"y\")".into();
        a.replacement = "bar(\r\nbaz)".into();
        a.description = "multi, \"line\"\nedit".into();

        let mut b = report_mutant();
        b.id = "M0002".into();
        b.file = PathBuf::from("src/b.rs");
        b.span.line = 1;
        b.function = None;

        let forward = [
            MutantResult {
                mutant: b.clone(),
                outcome: Outcome::Unviable,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            },
            MutantResult {
                mutant: a.clone(),
                outcome: Outcome::Survived,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            },
        ];
        let reversed = [
            MutantResult {
                mutant: a.clone(),
                outcome: Outcome::Survived,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            },
            MutantResult {
                mutant: b,
                outcome: Outcome::Unviable,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            },
        ];

        let mut out1 = Vec::new();
        let mut out2 = Vec::new();
        print_csv_report(&mut out1, &forward, false).unwrap();
        print_csv_report(&mut out2, &reversed, false).unwrap();
        assert_eq!(out1, out2);

        let csv = String::from_utf8(out1).unwrap();
        assert!(csv.starts_with("fingerprint,id,operator,file,line,column,end_line,end_column,location,function,outcome,description,original,replacement\r\n"));
        let fp_a = mutant_fingerprint(&a);
        assert!(csv.contains(&format!("{fp_a},M0001,AUTH-001,src/a.rs,2,4,2,23,src/a.rs:2,guarded,SURVIVED,\"multi, \"\"line\"\"\nedit\",\"foo(\"\"x\"\",\n\"\"y\"\")\",\"bar(\r\nbaz)\"\r\n")));
        assert!(csv.contains(",M0002,AUTH-001,src/b.rs,1,4,2,23,src/b.rs:1:4-2:23,,UNVIABLE,"));

        // Fingerprint is stable across mutant IDs
        let mut renamed = a.clone();
        renamed.id = "M0099".into();
        assert_eq!(mutant_fingerprint(&a), mutant_fingerprint(&renamed));
    }

    #[test]
    fn junit_report_maps_outcomes_escapes_xml_and_excludes_infra_from_kills() {
        let make = |id: &str, line: usize, outcome: Outcome, original: &str| MutantResult {
            mutant: Mutant {
                id: id.into(),
                operator: "AUTH-001".into(),
                file: PathBuf::from("src/lib.rs"),
                function: Some("check&<\"'>\0".into()),
                span: SourceSpan {
                    line,
                    column: 1,
                    end_line: line,
                    end_column: 10,
                },
                original: original.into(),
                replacement: "()".into(),
                description: "remove <auth> & \"verify\"\t'it'\x0b".into(),
                start_byte: 0,
                end_byte: 0,
            },
            outcome,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        };

        let results = [
            make("M0004", 40, Outcome::Timeout, "timeout_call()"),
            make("M0002", 20, Outcome::Survived, "bad <xml> & \"q\" 's' \0"),
            make("M0003", 30, Outcome::Unviable, "broken()"),
            make("M0001", 10, Outcome::Killed, "killed_call()"),
        ];

        let mut out = Vec::new();
        print_junit_report(&mut out, &results, None, false).unwrap();
        let xml = String::from_utf8(out).unwrap();

        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(xml.contains("tests=\"4\" failures=\"1\" errors=\"1\" skipped=\"1\""));
        assert!(xml.contains("<property name=\"killed\" value=\"1\"/>"));
        assert!(xml.contains("<property name=\"survived\" value=\"1\"/>"));
        assert!(xml.contains("<property name=\"unviable\" value=\"1\"/>"));
        assert!(xml.contains("<property name=\"timeout\" value=\"1\"/>"));
        assert!(xml.contains("<property name=\"semantic_score\" value=\"50.0\"/>"));
        assert!(xml.contains("<failure type=\"SURVIVED\""));
        assert!(xml.contains("<error type=\"TIMEOUT\""));
        assert!(xml.contains("<skipped type=\"UNVIABLE\""));
        // Invalid XML 1.0 control chars replaced and entities escaped
        assert!(!xml.contains('\0'));
        assert!(!xml.contains('\x0b'));
        assert!(xml.contains("&lt;xml&gt; &amp; &quot;q&quot; &apos;s&apos; \u{FFFD}"));
        assert!(xml.contains("&#9;"));
        // Deterministic ordering by file/line
        let pos1 = xml.find("M0001").unwrap();
        let pos2 = xml.find("M0002").unwrap();
        let pos3 = xml.find("M0003").unwrap();
        let pos4 = xml.find("M0004").unwrap();
        assert!(pos1 < pos2 && pos2 < pos3 && pos3 < pos4);

        // Score-independent outcome semantics: infra-only run has score 0.0 and explicit status
        let infra_only = [
            make("M0001", 1, Outcome::Unviable, "a"),
            make("M0002", 2, Outcome::Timeout, "b"),
        ];
        let mut infra_out = Vec::new();
        print_junit_report(&mut infra_out, &infra_only, None, false).unwrap();
        let infra_xml = String::from_utf8(infra_out).unwrap();
        assert!(infra_xml.contains("tests=\"2\" failures=\"0\" errors=\"1\" skipped=\"1\""));
        assert!(infra_xml.contains("<property name=\"killed\" value=\"0\"/>"));
        assert!(infra_xml.contains("<property name=\"semantic_score\" value=\"0.0\"/>"));
    }

    #[test]
    fn json_list_preserves_mutant_fields() {
        let mutants = [report_mutant()];
        let report = serde_json::to_value(list_report(&mutants, None)).unwrap();
        assert_eq!(
            report,
            serde_json::json!({
                "schema_version": 1,
                "mutants": [{
                "id": "M0001", "operator": "AUTH-001",
                    "file": "src/lib.rs", "function": "guarded",
                "span": {"line": 2, "column": 4, "end_line": 2, "end_column": 23},
                "original": "user.require_auth()", "replacement": "()",
                "description": "remove user.require_auth()"
                }]
            })
        );
        let mut mutant = report_mutant();
        mutant.function = None;
        let report = serde_json::to_value(list_report(&[mutant], None)).unwrap();
        assert!(report["mutants"][0]["function"].is_null());
    }

    #[test]
    fn cross_format_outcomes_agree_and_sarif_contains_survivors_only() {
        let results: Vec<_> = [
            Outcome::Killed,
            Outcome::Survived,
            Outcome::Unviable,
            Outcome::Timeout,
        ]
        .into_iter()
        .map(|outcome| MutantResult {
            mutant: report_mutant(),
            outcome,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        })
        .collect();
        let mut text = Vec::new();
        let mut markdown = Vec::new();
        let mut html = Vec::new();
        let mut sarif = Vec::new();
        print_summary(&mut text, &results, None).unwrap();
        print_markdown_report(&mut markdown, &results, None, &MarkdownOptions::default()).unwrap();
        print_html_report(&mut html, &results, None).unwrap();
        print_sarif_report(&mut sarif, &results, None).unwrap();
        let text = String::from_utf8(text).unwrap();
        let markdown = String::from_utf8(markdown).unwrap();
        let html = String::from_utf8(html).unwrap();
        for name in ["Killed", "Survived", "Unviable", "Timeout"] {
            assert!(markdown.contains(&format!("| {name} | 1 |")), "{markdown}");
            assert!(
                html.contains(&format!("<tr><td>{name}</td><td>1</td></tr>")),
                "{html}"
            );
        }
        assert!(text.contains("  Score     : 50.0%"));
        assert!(markdown.contains("Semantic score: 50.0%"));
        assert!(html.contains("Semantic score: 50.0%"));
        let json = serde_json::to_value(test_report(&results)).unwrap();
        for name in ["KILLED", "SURVIVED", "UNVIABLE", "TIMEOUT"] {
            assert_eq!(
                json["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|v| v["outcome"] == name)
                    .count(),
                1
            );
        }
        let sarif: serde_json::Value = serde_json::from_slice(&sarif).unwrap();
        assert_eq!(sarif["runs"][0]["results"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn semantic_threshold_excludes_unviable_and_timeout_and_passes_exact_boundary() {
        let results = [
            Outcome::Killed,
            Outcome::Survived,
            Outcome::Unviable,
            Outcome::Timeout,
        ]
        .into_iter()
        .map(|outcome| MutantResult {
            mutant: report_mutant(),
            outcome,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        })
        .collect::<Vec<_>>();
        assert!(ensure_min_score(&results, Some(50.0)).is_ok());
        let failure = ensure_min_score(&results, Some(50.01)).unwrap_err();
        assert!(failure.downcast_ref::<ScoreThresholdFailure>().is_some());
        assert!(ensure_min_score(&results, None).is_ok());
    }

    #[test]
    fn json_test_preserves_results_and_outcome_labels() {
        for (outcome, label) in [
            (Outcome::Killed, "KILLED"),
            (Outcome::Survived, "SURVIVED"),
            (Outcome::Unviable, "UNVIABLE"),
            (Outcome::Timeout, "TIMEOUT"),
        ] {
            let results = [MutantResult {
                mutant: report_mutant(),
                outcome,
                timing: None,
                timeout_phase: None,
                failure_reason: None,
                retry: None,
            }];
            let report = serde_json::to_value(test_report(&results)).unwrap();
            let example: serde_json::Value =
                serde_json::from_str(include_str!("../docs/json-report-example.json")).unwrap();
            let mut expected_results = example["results"].clone();
            expected_results[0]["outcome"] = label.into();
            assert_eq!(report["schema_version"], example["schema_version"]);
            assert_eq!(report["results"], expected_results);
            assert_eq!(report["by_operator"]["AUTH-001"]["generated"], 1);
            assert_eq!(report["by_file"]["src/lib.rs"]["generated"], 1);
            assert_eq!(report["by_function"]["guarded"]["generated"], 1);
        }
    }

    #[test]
    fn empty_json_reports_are_versioned() {
        assert_eq!(
            serde_json::to_value(list_report(&[], None)).unwrap(),
            serde_json::json!({"schema_version": 1, "mutants": []})
        );
        assert_eq!(
            serde_json::to_value(test_report(&[])).unwrap(),
            serde_json::json!({
                "schema_version": 1,
                "results": [],
                "by_operator": {},
                "by_file": {},
                "by_function": {},
                "by_file_and_function": {}
            })
        );
    }

    fn mutations_for(source: &str) -> Vec<Mutant> {
        let syntax = syn::parse_file(source).expect("test source should parse");
        let mut visitor = SemanticVisitor::new(source, PathBuf::from("src/lib.rs"));
        visitor.visit_file(&syntax);
        visitor.mutants
    }

    fn mutations_entrypoints_only(source: &str) -> Vec<Mutant> {
        let syntax = syn::parse_file(source).expect("test source should parse");
        let mut visitor =
            SemanticVisitor::new(source, PathBuf::from("src/lib.rs")).with_entrypoints_only(true);
        visitor.visit_file(&syntax);
        visitor.mutants
    }

    fn auth_functions(mutants: &[Mutant]) -> Vec<String> {
        let mut names: Vec<String> = mutants
            .iter()
            .filter(|m| m.operator == "AUTH-001")
            .filter_map(|m| m.function.clone())
            .collect();
        names.sort();
        names
    }

    const ENTRYPOINT_SOURCE: &str = r#"
        use soroban_sdk::{contract, contractimpl, Address, Env};
        #[contract] pub struct Vault;
        fn helper(who: Address) { who.require_auth(); }
        #[contractimpl]
        impl Vault {
            pub fn deposit(env: Env, who: Address) { who.require_auth(); }
            fn private_helper(env: Env, who: Address) { who.require_auth(); }
        }
        #[soroban_sdk::contractimpl(crate_path = "soroban_sdk")]
        impl Vault {
            pub fn withdraw(env: Env, who: Address) { who.require_auth(); }
        }
        #[contractimpl]
        impl Admin for Vault {
            fn set_admin(env: Env, who: Address) { who.require_auth(); }
        }
        #[my_contractimpl]
        impl Other { pub fn fake(env: Env, who: Address) { who.require_auth(); } }
        #[other::contractimpl]
        impl Other2 { pub fn fake2(env: Env, who: Address) { who.require_auth(); } }
        impl Plain { pub fn plain(env: Env, who: Address) { who.require_auth(); } }
    "#;

    #[test]
    fn entrypoints_only_keeps_exported_contractimpl_methods() {
        assert_eq!(
            auth_functions(&mutations_entrypoints_only(ENTRYPOINT_SOURCE)),
            ["deposit", "set_admin", "withdraw"]
        );
    }

    #[test]
    fn default_discovery_still_covers_helpers_and_lookalike_attributes() {
        assert_eq!(
            auth_functions(&mutations_for(ENTRYPOINT_SOURCE)),
            [
                "deposit",
                "fake",
                "fake2",
                "helper",
                "plain",
                "private_helper",
                "set_admin",
                "withdraw"
            ]
        );
    }

    #[test]
    fn contractclient_generated_declarations_and_impls_are_skipped() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::{contract, contractclient, contractimpl, Address, Env};
            #[contractclient(name = "VaultClient")]
            pub trait VaultInterface { fn bump(env: Env, who: Address) { who.require_auth(); } }
            impl<'a> VaultClient<'a> { pub fn bump_all(&self, who: Address) { who.require_auth(); } }
            #[contractclient]
            pub trait Oracle { fn read(env: Env, who: Address) { who.require_auth(); } }
            impl OracleClient<'_> { pub fn read_all(&self, who: Address) { who.require_auth(); } }
            #[contract] pub struct Vault;
            #[contractimpl]
            impl Vault { pub fn deposit(env: Env, who: Address) { who.require_auth(); } }
            "#,
        );
        assert_eq!(auth_functions(&mutants), ["deposit"]);
    }

    #[test]
    fn user_authored_client_uses_stay_discoverable_next_to_a_generated_client() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::{contract, contractclient, contractimpl, Address, Env};
            #[contractclient(name = "OracleClient")]
            pub trait OracleInterface { fn value(env: Env) -> u32; }
            #[contract] pub struct Verifier;
            #[contractimpl]
            impl Verifier {
                pub fn verify(env: Env, dependency: Address, expected: u32) -> bool {
                    let client = OracleClient::new(&env, &dependency);
                    if client.value() != expected { panic!("unexpected return"); }
                    true
                }
            }
            "#,
        );
        assert!(mutants.iter().any(|m| m.operator == "CALL-003"));
    }

    fn call_targets(source: &str) -> Vec<String> {
        mutations_for(source)
            .into_iter()
            .filter(|m| m.operator == "CALL-001")
            .map(|m| m.original)
            .collect()
    }

    #[test]
    fn option_address_binding_is_visible_in_match_guard_and_body() {
        let guard = call_targets(
            r#"
            fn f(env: Env, admin: Address, maybe: Option<Address>, sym: Symbol, args: Vec<Val>) {
                match maybe {
                    Some(target) if env.invoke_contract::<bool>(&target, &sym, args.clone()) => {}
                    _ => {}
                }
            }
            "#,
        );
        assert_eq!(guard, ["&target"]);

        let body = call_targets(
            r#"
            fn f(env: Env, admin: Address, maybe: Option<Address>, sym: Symbol, args: Vec<Val>) {
                match maybe {
                    Some(target) => { env.invoke_contract::<()>(&target, &sym, args.clone()); }
                    None => {}
                }
            }
            "#,
        );
        assert_eq!(body, ["&target"]);
    }

    #[test]
    fn option_address_binding_does_not_leak_into_other_arms_or_after_the_match() {
        let targets = call_targets(
            r#"
            fn f(env: Env, admin: Address, maybe: Option<Address>, sym: Symbol, args: Vec<Val>) {
                match maybe {
                    Some(target) if env.invoke_contract::<bool>(&target, &sym, args.clone()) => {}
                    None => { env.invoke_contract::<()>(&target, &sym, args.clone()); }
                    _ => {}
                }
                env.invoke_contract::<()>(&target, &sym, args.clone());
            }
            "#,
        );
        assert_eq!(targets, ["&target"]);
    }

    #[test]
    fn typed_local_option_address_is_explicit_binding_evidence() {
        let typed = call_targets(
            r#"
            fn f(env: Env, admin: Address, sym: Symbol, args: Vec<Val>) {
                let maybe: Option<Address> = None;
                match maybe {
                    Some(target) if env.invoke_contract::<bool>(&target, &sym, args.clone()) => {}
                    _ => {}
                }
            }
            "#,
        );
        assert_eq!(typed, ["&target"]);

        // An unannotated scrutinee is not evidence of an Address payload.
        let untyped = call_targets(
            r#"
            fn f(env: Env, admin: Address, sym: Symbol, args: Vec<Val>) {
                match lookup(&env) {
                    Some(target) if env.invoke_contract::<bool>(&target, &sym, args.clone()) => {}
                    _ => {}
                }
            }
            "#,
        );
        assert!(untyped.is_empty());
    }

    #[test]
    fn project_config_fills_only_options_the_command_line_leaves_unset() {
        let config: ProjectConfig = serde_json::from_str(
            r#"{"version":1,"package":["a","b"],"operator":"AUTH-001","include_path":["src/**"],"runner":"nextest","jobs":3}"#,
        )
        .unwrap();
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();

        // Nothing set on the command line: every config key applies, in fixed order.
        assert_eq!(
            config.as_args(true, &args(&["."])),
            args(&[
                "--package=a",
                "--package=b",
                "--operator=AUTH-001",
                "--include-path=src/**",
                "--runner=nextest",
                "--jobs=3",
            ])
        );
        // Explicit CLI flags (long, `=`, and attached short forms) win.
        assert_eq!(
            config.as_args(
                true,
                &args(&[
                    ".",
                    "--operator",
                    "TTL-001",
                    "-pvault",
                    "--runner=cargo-test",
                    "-j2"
                ])
            ),
            args(&["--include-path=src/**"])
        );
        // `list` has no runner options, so those keys are not injected.
        assert_eq!(
            config.as_args(false, &args(&["."])),
            args(&[
                "--package=a",
                "--package=b",
                "--operator=AUTH-001",
                "--include-path=src/**"
            ])
        );
        // Flags after `--` are not options.
        assert!(cli_sets_flag(
            &args(&["--operator", "X"]),
            "--operator",
            None
        ));
        assert!(!cli_sets_flag(
            &args(&["--", "--operator"]),
            "--operator",
            None
        ));
    }

    #[test]
    fn project_config_rejects_unknown_keys_commands_and_bad_versions() {
        let dir = std::env::temp_dir().join(format!("soro-config-unit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            fs::write(&path, text).unwrap();
            path
        };
        let error = |text: &str| {
            load_project_config(&write("case.json", text))
                .unwrap_err()
                .to_string()
        };

        assert!(load_project_config(&write("ok.json", r#"{"version":1,"package":["a"]}"#)).is_ok());
        assert!(error(r#"{"version":1,"bogus":true}"#).contains("invalid project config"));
        assert!(error(r#"{"version":2}"#).contains("unsupported project config version 2"));
        assert!(error(r#"{"version":1,"test_command":"rm -rf /"}"#)
            .contains("test_command is not allowed"));
        assert!(error(r#"{"version":1,"operator":"NOPE-1"}"#).contains("unknown operator"));
        assert!(error(r#"{"version":1,"runner":"make"}"#).contains("runner must be"));
        assert!(error("{").contains("invalid project config"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_removes_only_generated_state() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = env::temp_dir().join(format!("soro-mutants-clean-{nonce}"));
        fs::create_dir_all(root.join(".soro-mutants-worktree"))
            .expect("scratch directory should be created");
        fs::create_dir_all(root.join(".soro-mutants-target/baseline"))
            .expect("baseline directory should be created");
        fs::create_dir_all(root.join(".soro-mutants-target/mutants-shared"))
            .expect("mutant cache should be created");
        fs::write(root.join("keep.txt"), "source").expect("source sentinel should be written");

        let removed = clean_generated_state(&root, None, false).expect("cleanup should succeed");

        assert_eq!(removed.len(), 4);
        assert!(!root.join(".soro-mutants-worktree").exists());
        assert!(!root.join(".soro-mutants-target").exists());
        assert_eq!(
            fs::read_to_string(root.join("keep.txt")).expect("source sentinel should remain"),
            "source"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn baseline_and_mutant_targets_are_always_separate() {
        let root = Path::new("/tmp/example-project");

        let (baseline, mutants) = target_dirs(root, None);
        assert_eq!(baseline, root.join(".soro-mutants-target/baseline"));
        assert_eq!(mutants, root.join(".soro-mutants-target/mutants-shared"));
        assert_ne!(baseline, mutants);

        let (baseline, mutants) = target_dirs(root, Some(Path::new("custom-target")));
        assert_eq!(baseline, root.join("custom-target/baseline"));
        assert_eq!(mutants, root.join("custom-target/mutants-shared"));
        assert_ne!(baseline, mutants);

        let (baseline, mutants) = target_dirs(root, Some(Path::new("/tmp/shared-cache")));
        assert_eq!(baseline, PathBuf::from("/tmp/shared-cache/baseline"));
        assert_eq!(mutants, PathBuf::from("/tmp/shared-cache/mutants-shared"));
        assert_ne!(baseline, mutants);
    }

    #[test]
    fn discovers_auth_removal_and_wrong_address_mutants() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::{Address, Env};

            fn transfer(env: Env, from: Address, to: Address) {
                from.require_auth();
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "AUTH-001"));
        assert!(mutants
            .iter()
            .any(|m| { m.operator == "AUTH-002" && m.replacement.contains("to.require_auth()") }));
    }

    #[test]
    fn event_transfer_helper_is_not_treated_as_token_transfer() {
        let mutants = mutations_for(
            r#"
            fn transfer_event(e: Env, from: Address, to: Address, amount: i128) {
                TokenUtils::new(&e).events().transfer(from, to, amount);
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "TOKEN-001"));
    }

    #[test]
    fn generic_three_argument_transfer_is_not_treated_as_token_transfer() {
        let mutants = mutations_for(
            r#"
            fn move_data(bus: MessageBus, from: Address, to: Address, amount: i128) {
                bus.transfer(&from, &to, &amount);
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "TOKEN-001"));
    }

    #[test]
    fn local_token_client_binding_gets_token_direction_mutant() {
        let mutants = mutations_for(
            r#"
            fn pay(env: Env, token: Address, from: Address, to: Address, amount: i128) {
                let token_client = token::Client::new(&env, &token);
                token_client.transfer(&from, &to, &amount);
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "TOKEN-001"));
    }

    #[test]
    fn direct_token_client_constructor_gets_token_direction_mutant() {
        let mutants = mutations_for(
            r#"
            fn pay(env: Env, token: Address, from: Address, to: Address, amount: i128) {
                token_contract::Client::new(&env, &token).transfer(&from, &to, &amount);
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "TOKEN-001"));
    }

    #[test]
    fn generated_contract_client_arguments_substitute_only_compatible_params() {
        let mutants = mutations_for(
            r#"
            fn route(env: Env, dep: Address, actor: Address, alternate: Address, amount: i128, other: i128) {
                let client = RecorderClient::new(&env, &dep);
                client.record(&actor, &amount);
            }
            "#,
        );
        let calls: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "CALL-002")
            .collect();
        assert_eq!(calls.len(), 3);
        assert!(calls
            .iter()
            .any(|m| m.original == "&actor" && m.replacement == "&dep"));
        assert!(calls
            .iter()
            .any(|m| m.original == "&actor" && m.replacement == "&alternate"));
        assert!(calls
            .iter()
            .any(|m| m.original == "&amount" && m.replacement == "&other"));
    }

    #[test]
    fn call_argument_substitution_ignores_unrecognized_clients_and_expressions() {
        let mutants = mutations_for(
            r#"
            fn route(env: Env, dep: Address, actor: Address, alternate: Address, amount: i128) {
                helper.record(&actor, &amount);
                let client = RecorderClient::new(&env, &dep);
                client.record(&actor.clone(), &(amount + 1));
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "CALL-002"));
    }

    #[test]
    fn direct_transfer_call_gets_token_direction_mutant() {
        let mutants = mutations_for(
            r#"
            fn pay(token: TokenClient, from: Address, to: Address, amount: i128) {
                token.transfer(&from, &to, &amount);
            }
            "#,
        );

        let mutant = mutants
            .iter()
            .find(|m| m.operator == "TOKEN-001")
            .expect("TOKEN-001 should be generated");

        assert!(mutant.replacement.contains("transfer(&to, &from, &amount)"));
    }

    #[test]
    fn generated_client_return_mismatch_check_can_be_bypassed() {
        let mutants = mutations_for(
            r#"
            fn verify(env: Env, dep: Address, expected: u32) -> bool {
                let client = OracleClient::new(&env, &dep);
                if client.value() != expected { panic!("mismatch"); }
                true
            }
            "#,
        );
        let calls: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "CALL-003")
            .collect();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].original.contains("client.value() != expected"));
        assert_eq!(calls[0].replacement, "false");
    }

    #[test]
    fn call_return_check_ignores_ordinary_local_results() {
        let mutants = mutations_for(
            r#"
            fn verify(expected: u32) -> bool {
                if local_value() != expected { panic!("mismatch"); }
                true
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "CALL-003"));
    }

    #[test]
    fn call_target_mutates_only_typed_dependency_address() {
        let source = r#"
            fn route(env: Env, primary: Address, alternate: Address) -> u32 {
                env.invoke_contract::<u32>(&primary, &Symbol::new(&env, "ping"), Vec::new(&env))
            }
        "#;
        let mutants = mutations_for(source);
        let found: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "CALL-001")
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].original, "&primary");
        assert_eq!(found[0].replacement, "&alternate");
        assert!(found[0]
            .description
            .contains("alternate instead of primary"));
    }

    #[test]
    fn call_target_ignores_untyped_or_dynamic_receivers() {
        let mutants = mutations_for(
            r#"
            fn route(env: Env, primary: Address, alternate: Address, helper: Helper) {
                helper.invoke_contract(&primary, &alternate, ());
                env.invoke_contract::<u32>(&get_target(), &Symbol::new(&env, "ping"), Vec::new(&env));
                env.invoke_contract::<u32>(&some_addr, &Symbol::new(&env, "ping"), Vec::new(&env));
            }
        "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "CALL-001"));
    }

    #[test]
    fn call_symbol_substitutes_only_declared_compatible_functions() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::{contractclient, Address, Env, Symbol, Vec};
            #[contractclient(name = "CalleeClient")]
            pub trait Callee {
                fn ping(env: Env, amount: i128) -> u32;
                fn pong(env: Env, amount: i128) -> u32;
                fn other(env: Env, amount: u32) -> u32;
                fn label(env: Env, amount: i128) -> Symbol;
            }
            fn route(env: Env, target: Address, amount: i128) -> u32 {
                env.invoke_contract::<u32>(
                    &target,
                    &Symbol::new(&env, "ping"),
                    Vec::new(&env),
                )
            }
            "#,
        );
        let found: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "CALL-004")
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].original, "&Symbol::new(&env, \"ping\")");
        assert_eq!(found[0].replacement, "&Symbol::new(&env, \"pong\")");
        assert!(found[0].description.contains("pong instead of ping"));
    }

    #[test]
    fn call_symbol_supports_symbol_short_and_skips_long_alternates() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::{contractclient, symbol_short, Address, Env, Vec};
            #[contractclient(name = "CalleeClient")]
            pub trait Callee {
                fn ping(env: Env) -> u32;
                fn pong(env: Env) -> u32;
                fn very_long_name(env: Env) -> u32;
            }
            fn route(env: Env, target: Address) -> u32 {
                env.invoke_contract::<u32>(&target, &symbol_short!("ping"), Vec::new(&env))
            }
            "#,
        );
        let found: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "CALL-004")
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].replacement, "&symbol_short!(\"pong\")");
    }

    #[test]
    fn call_symbol_ignores_undeclared_and_lookalike_declarations() {
        // No `#[contractclient]` evidence: a plain trait with the same
        // method names, an undeclared symbol, a dynamic symbol and a
        // non-Env receiver must all be ignored; names are never invented.
        let mutants = mutations_for(
            r#"
            use soroban_sdk::{Address, Env, Symbol, Vec};
            pub trait Callee {
                fn ping(env: Env) -> u32;
                fn pong(env: Env) -> u32;
            }
            fn route(env: Env, target: Address, helper: Helper, sym: Symbol) -> u32 {
                let _ = env.invoke_contract::<u32>(
                    &target,
                    &Symbol::new(&env, "ping"),
                    Vec::new(&env),
                );
                let _ = env.invoke_contract::<u32>(
                    &target,
                    &Symbol::new(&env, "missing"),
                    Vec::new(&env),
                );
                let _ = env.invoke_contract::<u32>(&target, &sym, Vec::new(&env));
                helper.invoke_contract(&target, &Symbol::new(&env, "ping"), Vec::new(&env))
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "CALL-004"));
    }

    #[test]
    fn storage_class_substitution_targets_only_direct_env_storage_accessors() {
        let mutants = mutations_for(
            r#"
            fn write(env: Env, key: u32, value: u32) {
                env.storage().persistent().set(&key, &value);
            }
            "#,
        );
        let storage: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "STORAGE-001")
            .collect();
        assert_eq!(storage.len(), 2);
        assert!(storage
            .iter()
            .any(|m| m.replacement.ends_with(".instance()")));
        assert!(storage
            .iter()
            .any(|m| m.replacement.ends_with(".temporary()")));
    }

    #[test]
    fn storage_class_substitution_ignores_unrelated_storage_chains() {
        let mutants = mutations_for(
            r#"
            fn write(env: Env, cache: Cache, key: u32, value: u32) {
                cache.storage().persistent().set(&key, &value);
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "STORAGE-001"));
    }

    #[test]
    fn discovers_ttl_removal_mutant() {
        let mutants = mutations_for(
            r#"
            fn keep_alive(env: Env) {
                env.storage().instance().extend_ttl(100, 1000);
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "TTL-001"));
    }

    #[test]
    fn ttl_lifecycle_mutants_keep_call_and_key() {
        let mutants = mutations_for(
            r#"
            fn keep_alive(env: Env, key: DataKey) {
                env.storage().instance().extend_ttl(100, 1000);
                env.storage().persistent().extend_ttl(&key, 100, 1000);
            }
        "#,
        );
        assert_eq!(
            mutants.iter().filter(|m| m.operator == "TTL-002").count(),
            2
        );
        assert_eq!(
            mutants.iter().filter(|m| m.operator == "TTL-003").count(),
            2
        );
        assert!(mutants
            .iter()
            .filter(|m| m.operator == "TTL-002")
            .all(|m| m.original == "100" && m.replacement == "0"));
        assert!(mutants
            .iter()
            .filter(|m| m.operator == "TTL-003")
            .all(|m| m.original == "1000" && m.replacement == "100"));
    }

    #[test]
    fn ttl_lifecycle_skips_noop_and_non_storage_calls() {
        let mutants = mutations_for(
            r#"
            fn work(env: Env, cache: Cache) {
                env.storage().instance().extend_ttl(0, 0);
                cache.extend_ttl(100, 1000);
            }
        "#,
        );
        assert!(!mutants
            .iter()
            .any(|m| matches!(m.operator.as_str(), "TTL-002" | "TTL-003")));
    }

    #[test]
    fn generic_extend_ttl_method_is_not_treated_as_soroban_storage() {
        let mutants = mutations_for(
            r#"
            fn keep_alive(cache: Cache) {
                cache.extend_ttl(100, 1000);
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "TTL-001"));
    }

    #[test]
    fn local_storage_accessor_gets_ttl_mutant() {
        let mutants = mutations_for(
            r#"
            fn keep_alive(env: Env, key: DataKey) {
                let persistent = env.storage().persistent();
                persistent.extend_ttl(&key, 100, 1000);
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "TTL-001"));
    }

    #[test]
    fn parenthesized_and_dereferenced_known_accessor_gets_ttl_mutant() {
        let parenthesized = mutations_for(
            r#"
            fn keep_alive(env: Env, key: DataKey) {
                let persistent = env.storage().persistent();
                (persistent).extend_ttl(&key, 100, 1000);
            }
            "#,
        );
        assert_eq!(
            parenthesized
                .iter()
                .filter(|m| m.operator == "TTL-001")
                .count(),
            1
        );

        let dereferenced = mutations_for(
            r#"
            fn keep_alive(persistent: &soroban_sdk::storage::Persistent, key: DataKey) {
                (*persistent).extend_ttl(&key, 100, 1000);
            }
            "#,
        );
        let removal = dereferenced
            .iter()
            .find(|m| m.operator == "TTL-001")
            .expect("deref of a known typed accessor should be recognized");
        assert!(removal.original.contains("(*persistent)"));
    }

    #[test]
    fn dereferenced_unknown_smart_pointer_gets_no_ttl_mutant() {
        let mutants = mutations_for(
            r#"
            fn keep_alive(cache: Box<Cache>, boxed: Box<soroban_sdk::storage::Persistent>, key: DataKey) {
                (*cache).extend_ttl(&key, 100, 1000);
                (*boxed).extend_ttl(&key, 100, 1000);
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "TTL-001"));
    }

    #[test]
    fn deref_receiver_ident_unwraps_only_plain_bindings() {
        let ident = |source: &str| receiver_ident(&syn::parse_str::<Expr>(source).unwrap());
        assert_eq!(ident("(*client)").as_deref(), Some("client"));
        assert_eq!(ident("*&client").as_deref(), Some("client"));
        assert_eq!(ident("*self.client"), None);
        assert_eq!(ident("-value"), None);
    }

    #[test]
    fn typed_local_storage_accessor_gets_ttl_mutants_without_following_aliases() {
        let mutants = mutations_for(
            r#"
            fn keep_alive(env: Env, key: DataKey) {
                let persistent: soroban_sdk::storage::Persistent = env.storage().persistent();
                persistent.extend_ttl(&key, 100, 1000);
                let alias = persistent;
                alias.extend_ttl(&key, 100, 1000);
            }
            "#,
        );

        assert_eq!(
            mutants.iter().filter(|m| m.operator == "TTL-001").count(),
            1
        );
        assert_eq!(
            mutants.iter().filter(|m| m.operator == "TTL-002").count(),
            1
        );
        assert_eq!(
            mutants.iter().filter(|m| m.operator == "TTL-003").count(),
            1
        );
        assert!(mutants
            .iter()
            .all(|m| !m.original.contains("alias.extend_ttl")));
    }

    #[test]
    fn typed_event_publish_statement_yields_only_event_deletion() {
        let source = r#"
            #[contractevent]
            struct TransferNotice { from: Address, amount: i128 }
            fn record(env: Env, from: Address, amount: i128) {
                TransferNotice { from, amount }.publish(&env);
            }
        "#;
        let mutants = mutations_for(source);
        let typed: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "EVENT-002")
            .collect();
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0].replacement, "()");
        assert!(typed[0]
            .original
            .contains("TransferNotice { from, amount }.publish(&env)"));
        let mutant = typed[0];
        let transformed = format!(
            "{}{}{}",
            &source[..mutant.start_byte],
            mutant.replacement,
            &source[mutant.end_byte..]
        );
        assert!(transformed.contains("();"));
        assert!(syn::parse_file(&transformed).is_ok());
    }

    #[test]
    fn typed_event_actor_substitution_uses_only_explicit_address_parameters() {
        let mutants = mutations_for(
            r#"
            #[contractevent]
            struct TransferNotice { actor: Address, amount: i128 }
            fn record(env: Env, actor: Address, alternate: Address, amount: i128) {
                TransferNotice { actor, amount }.publish(&env);
            }
            "#,
        );
        let actor = mutants
            .iter()
            .find(|m| m.operator == "EVENT-003")
            .expect("EVENT-003 mutant");
        assert_eq!(actor.original, "actor");
        assert_eq!(actor.replacement, "actor: alternate");
        assert!(actor.description.contains("alternate instead of actor"));
    }

    #[test]
    fn event_actor_substitution_ignores_untyped_and_non_event_structs() {
        let mutants = mutations_for(
            r#"
            struct FakeEvent { actor: Address }
            #[contractevent]
            struct RealEvent { actor: Address }
            fn record(env: Env, actor: Address, alternate: String) {
                FakeEvent { actor }.publish(&env);
                RealEvent { actor }.publish(&env);
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "EVENT-003"));
    }

    #[test]
    fn typed_event_numeric_value_substitution_targets_primitive_numeric_params() {
        let mutants = mutations_for(
            r#"
            #[contractevent]
            struct TransferNotice { recipient: Address, amount: i128 }
            fn record(env: Env, recipient: Address, amount: i128) {
                TransferNotice { recipient, amount }.publish(&env);
            }
            "#,
        );
        let value = mutants
            .iter()
            .find(|m| m.operator == "EVENT-004")
            .expect("EVENT-004 mutant");
        assert_eq!(value.original, "amount");
        assert_eq!(value.replacement, "amount: 0");
    }

    #[test]
    fn event_value_substitution_ignores_non_numeric_and_non_event_fields() {
        let mutants = mutations_for(
            r#"
            struct FakeEvent { amount: i128 }
            #[contractevent]
            struct RealEvent { label: String }
            fn record(env: Env, amount: i128, label: String) {
                FakeEvent { amount }.publish(&env);
                RealEvent { label }.publish(&env);
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "EVENT-004"));
    }

    #[test]
    fn typed_event_topic_substitution_requires_topic_attribute_and_address_params() {
        let mutants = mutations_for(
            r#"
            #[contractevent]
            struct TransferNotice { #[topic] actor: Address, recipient: Address }
            fn record(env: Env, actor: Address, alternate: Address, recipient: Address) {
                TransferNotice { actor, recipient }.publish(&env);
            }
            "#,
        );
        let topics: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "EVENT-005")
            .collect();
        assert_eq!(topics.len(), 2);
        assert!(topics.iter().all(|m| m.original == "actor"));
        assert!(topics.iter().any(|m| m.replacement == "actor: alternate"));
        assert!(topics.iter().any(|m| m.replacement == "actor: recipient"));
    }

    #[test]
    fn event_topic_substitution_ignores_non_topic_fields_and_arbitrary_structs() {
        let mutants = mutations_for(
            r#"
            struct FakeEvent { actor: Address }
            #[contractevent]
            struct RealEvent { actor: Address }
            fn record(env: Env, actor: Address, alternate: Address) {
                FakeEvent { actor }.publish(&env);
                RealEvent { actor }.publish(&env);
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "EVENT-005"));
    }

    #[test]
    fn typed_event_matcher_rejects_non_event_publish_and_non_statement() {
        let source = r#"
            struct FakeEvent { value: u32 }
            #[contractevent]
            struct ValidEvent { value: u32 }
            fn dispatch(env: Env, other: Logger) {
                FakeEvent { value: 1 }.publish(&env);
                ValidEvent { value: 2 }.publish(&other);
                let ignored = ValidEvent { value: 3 }.publish(&env);
                TokenHelper::new(&env).events().transfer(1, 2, 3);
            }
        "#;
        let mutants = mutations_for(source);
        assert!(!mutants.iter().any(|m| m.operator == "EVENT-002"));
        assert!(!mutants.iter().any(|m| m.operator == "TOKEN-001"));
    }

    #[test]
    fn discovers_event_publication_removal_mutant() {
        let mutants = mutations_for(
            r#"
            fn emit(env: Env) {
                env.events().publish(("admin", "changed"), ());
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "EVENT-001"));
    }

    #[test]
    fn auth_args_mutation_changes_only_argument_expression() {
        let source = r#"
            use soroban_sdk::{Address, Env, IntoVal};
            fn transfer(env: Env, admin: Address, recipient: Address) {
                admin.require_auth_for_args((recipient.clone(),).into_val(&env));
            }
        "#;
        let mutants = mutations_for(source);
        let mutant = mutants
            .iter()
            .find(|m| m.operator == "AUTH-003")
            .expect("AUTH-003 mutant");
        assert_eq!(mutant.function.as_deref(), Some("transfer"));
        assert_eq!(mutant.original, "(recipient.clone(),).into_val(&env)");
        assert_eq!(mutant.replacement, "soroban_sdk::Vec::new(&env)");
        let transformed = format!(
            "{}{}{}",
            &source[..mutant.start_byte],
            mutant.replacement,
            &source[mutant.end_byte..]
        );
        assert!(transformed.contains("admin.require_auth_for_args(soroban_sdk::Vec::new(&env));"));
        assert!(transformed.contains("use soroban_sdk::{Address, Env, IntoVal};"));
    }

    #[test]
    fn auth_args_ignores_unrelated_methods_and_unsupported_receiver_patterns() {
        let mutants = mutations_for(
            r#"
            fn unrelated(env: Env, session: Session, owner: Address) {
                session.require_auth_for_args(soroban_sdk::Vec::new(&env));
                owner.clone().require_auth_for_args(soroban_sdk::Vec::new(&env));
            }
            fn no_env(owner: Address, args: Args) {
                owner.require_auth_for_args(args);
            }
        "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "AUTH-003"));
    }

    fn auth_005(source: &str) -> Vec<(String, String, String)> {
        mutations_for(source)
            .into_iter()
            .filter(|m| m.operator == "AUTH-005")
            .map(|m| (m.original, m.replacement, m.description))
            .collect()
    }

    #[test]
    fn stored_admin_authority_is_replaced_with_each_address_parameter() {
        let mutants = auth_005(
            r#"
            fn set_admin(env: Env, new_admin: Address, observer: &Address) {
                let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                admin.require_auth();
                env.storage().instance().set(&DataKey::Admin, &new_admin);
            }
            "#,
        );
        let lookup = "env.storage().instance().get(&DataKey::Admin).unwrap()".to_owned();
        assert_eq!(
            mutants,
            vec![
                (
                    lookup.clone(),
                    "new_admin.clone()".to_owned(),
                    "use new_admin instead of stored authority admin".to_owned(),
                ),
                (
                    lookup,
                    "observer.clone()".to_owned(),
                    "use observer instead of stored authority admin".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn stored_authority_supports_turbofish_expect_and_auth_for_args() {
        let mutants = auth_005(
            r#"
            fn rotate(env: &Env, candidate: Address) {
                let owner = env
                    .storage()
                    .persistent()
                    .get::<_, Address>(&DataKey::Owner)
                    .expect("owner must be initialized");
                owner.require_auth_for_args((candidate.clone(),).into_val(env));
            }
            "#,
        );
        assert_eq!(mutants.len(), 1, "{mutants:#?}");
        assert_eq!(mutants[0].1, "candidate.clone()");
        assert!(mutants[0].0.starts_with("env\n"));
        assert!(mutants[0]
            .0
            .ends_with(".expect(\"owner must be initialized\")"));
    }

    #[test]
    fn generic_state_lookups_are_not_treated_as_privileged_authorities() {
        let mutants = auth_005(
            r#"
            fn not_authorities(env: Env, user: Address, amount: i128) {
                // A typed Address loaded from storage but never used as an auth sink.
                let recipient: Address = env.storage().instance().get(&DataKey::Recipient).unwrap();
                token.transfer(&user, &recipient, &amount);

                // Non-Address state, even when it is unwrapped.
                let balance: i128 = env.storage().persistent().get(&user).unwrap();
                let fee: u32 = env.storage().instance().get(&DataKey::Fee).unwrap_or(0);

                // A name that merely sounds privileged is not enough on its own.
                let admin_count: u32 = env.storage().instance().get(&DataKey::Admins).unwrap();
            }

            fn untyped(env: Env, user: Address) {
                let admin = env.storage().instance().get(&DataKey::Admin).unwrap();
                admin.require_auth();
            }

            fn fallback_or_option(env: Env, user: Address) {
                let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap_or(user.clone());
                admin.require_auth();
                let owner: Option<Address> = env.storage().instance().get(&DataKey::Owner);
                owner.unwrap().require_auth();
            }

            fn not_env_storage(env: Env, store: Store, user: Address) {
                let admin: Address = store.storage().instance().get(&DataKey::Admin).unwrap();
                admin.require_auth();
                let owner: Address = load_owner(&env);
                owner.require_auth();
                let storage = env.storage().instance();
                let manager: Address = storage.get(&DataKey::Manager).unwrap();
                manager.require_auth();
            }

            fn shadowed(env: Env, user: Address) {
                let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                let admin = user.clone();
                admin.require_auth();
            }

            fn no_alternate(env: Env) {
                let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                admin.require_auth();
            }

            fn no_env(user: Address, storage: Storage) {
                let admin: Address = storage.instance().get(&DataKey::Admin).unwrap();
                admin.require_auth();
            }
            "#,
        );
        assert!(mutants.is_empty(), "{mutants:#?}");
    }

    #[test]
    fn stored_authority_scan_does_not_cross_nested_functions() {
        let mutants = auth_005(
            r#"
            fn outer(env: Env, user: Address) {
                let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                fn inner(admin: Address) {
                    admin.require_auth();
                }
                inner(admin);
            }
            "#,
        );
        assert!(mutants.is_empty(), "{mutants:#?}");
    }

    fn auth_004(source: &str) -> Vec<(Option<String>, String, String, String)> {
        mutations_for(source)
            .into_iter()
            .filter(|m| m.operator == "AUTH-004")
            .map(|m| (m.function, m.original, m.replacement, m.description))
            .collect()
    }

    #[test]
    fn helper_authorization_is_mutated_at_each_call_site() {
        let mutants = auth_004(
            r#"
            fn require_owner(owner: &Address) {
                owner.require_auth();
            }

            fn transfer(env: Env, from: Address, to: Address, amount: i128) {
                require_owner(&from);
                move_balance(&env, &from, &to, amount);
            }
            "#,
        );
        assert_eq!(
            mutants,
            vec![
                (
                    Some("transfer".to_owned()),
                    "require_owner(&from)".to_owned(),
                    "()".to_owned(),
                    "skip require_owner() authorization of from (sink: owner.require_auth())"
                        .to_owned(),
                ),
                (
                    Some("transfer".to_owned()),
                    "&from".to_owned(),
                    "&to".to_owned(),
                    "authenticate to instead of from via require_owner() (sink: owner.require_auth())"
                        .to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn helper_authorization_supports_by_value_and_multi_sink_helpers() {
        let mutants = auth_004(
            r#"
            fn require_both(env: &Env, first: Address, second: &Address) {
                first.require_auth();
                second.require_auth();
                first.require_auth();
            }

            impl Contract {
                pub fn swap(env: Env, buyer: Address, seller: Address, arbiter: Address) {
                    require_both(&env, buyer.clone(), &seller);
                }
            }
            "#,
        );
        let edits = mutants
            .iter()
            .map(|(_, original, replacement, _)| (original.as_str(), replacement.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            edits,
            vec![
                ("require_both(&env, buyer.clone(), &seller)", "()"),
                ("buyer.clone()", "seller.clone()"),
                ("buyer.clone()", "arbiter.clone()"),
                ("&seller", "&buyer"),
                ("&seller", "&arbiter"),
            ]
        );
        assert!(mutants[0]
            .3
            .contains("of buyer, seller (sink: first.require_auth(), second.require_auth())"));
    }

    #[test]
    fn helper_authorization_rejects_unsupported_helper_shapes() {
        let mutants = auth_004(
            r#"
            fn has_side_effects(owner: &Address, env: &Env) {
                owner.require_auth();
                env.storage().instance().set(&DataKey::Seen, &true);
            }
            fn authorizes_stored_admin(env: &Env) {
                let admin: Address = env.storage().instance().get(&DataKey::Admin).unwrap();
                admin.require_auth();
            }
            fn untyped_param(owner: &Account) {
                owner.require_auth();
            }
            fn conditional(owner: &Address, enabled: bool) {
                if enabled {
                    owner.require_auth();
                }
            }
            fn returns_value(owner: &Address) -> bool {
                owner.require_auth();
                true
            }
            fn generic<A: Auth>(owner: &A) {
                owner.require_auth();
            }
            fn with_args(owner: &Address, env: &Env) {
                owner.require_auth_for_args(soroban_sdk::Vec::new(env));
            }
            fn empty(owner: &Address) {}

            fn caller(env: Env, from: Address, to: Address) {
                has_side_effects(&from, &env);
                authorizes_stored_admin(&env);
                untyped_param(&from);
                conditional(&from, true);
                let _ = returns_value(&from);
                generic(&from);
                with_args(&from, &env);
                empty(&from);
            }
            "#,
        );
        assert!(mutants.is_empty(), "{mutants:#?}");
    }

    #[test]
    fn helper_authorization_rejects_unsupported_call_sites() {
        let mutants = auth_004(
            r#"
            fn require_owner(owner: &Address) {
                owner.require_auth();
            }

            fn no_soroban_context(count: u32) {
                require_owner(&OWNER);
            }

            fn shadowed(env: Env, from: Address) {
                let require_owner = |owner: &Address| {};
                require_owner(&from);
            }

            fn qualified_or_method(env: Env, from: Address, auth: Auth) {
                Self::require_owner(&from);
                crate::require_owner(&from);
                auth.require_owner(&from);
                other::require_owner(&from);
                (require_owner)(&from);
                require_owner(&from, &from);
            }

            fn embedded(env: Env, from: Address) -> () {
                require_owner(&from)
            }

            mod nested {
                fn caller(env: Env, from: Address, to: Address) {
                    require_owner(&from);
                }
            }
            "#,
        );
        assert!(mutants.is_empty(), "{mutants:#?}");
    }

    #[test]
    fn helper_authorization_removes_but_does_not_redirect_untyped_arguments() {
        let mutants = auth_004(
            r#"
            fn require_owner(owner: &Address) {
                owner.require_auth();
            }

            fn caller(env: Env, from: Address, to: Address) {
                let stored = load_owner(&env);
                require_owner(&stored);
                require_owner(&from);
            }
            "#,
        );
        let edits = mutants
            .iter()
            .map(|(_, original, replacement, _)| (original.as_str(), replacement.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            edits,
            vec![
                ("require_owner(&stored)", "()"),
                ("require_owner(&from)", "()"),
                ("&from", "&to"),
            ]
        );
        assert!(mutants[0].3.contains("authorization of an argument"));
    }

    #[test]
    fn helper_sink_still_gets_direct_auth_removal() {
        let mutants = mutations_for(
            r#"
            fn require_owner(owner: &Address) {
                owner.require_auth();
            }
            "#,
        );
        assert!(mutants
            .iter()
            .any(|m| m.operator == "AUTH-001" && m.function.as_deref() == Some("require_owner")));
        assert!(mutants.iter().all(|m| m.operator != "AUTH-004"));
    }

    #[test]
    fn generic_require_auth_is_not_treated_as_soroban_authorization() {
        let mutants = mutations_for(
            r#"
            fn authenticate(session: Session) {
                session.require_auth();
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "AUTH-001"));
        assert!(!mutants.iter().any(|m| m.operator == "AUTH-002"));
    }

    #[test]
    fn auth_wrong_address_ignores_non_address_parameters() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::Address;

            fn update(admin: Address, label: String, amount: i128) {
                admin.require_auth();
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "AUTH-001"));
        assert!(!mutants.iter().any(|m| m.operator == "AUTH-002"));
    }

    #[test]
    fn auth_wrong_address_requires_a_distinct_address_parameter() {
        let mutants = mutations_for(
            r#"
            use soroban_sdk::Address;

            fn update(admin: Address) {
                admin.require_auth();
            }
            "#,
        );

        assert_eq!(
            mutants.iter().filter(|m| m.operator == "AUTH-001").count(),
            1
        );
        assert_eq!(
            mutants.iter().filter(|m| m.operator == "AUTH-002").count(),
            0
        );
    }

    #[test]
    fn generic_publish_is_not_treated_as_soroban_event_publication() {
        let mutants = mutations_for(
            r#"
            fn log(logger: Logger) {
                logger.publish("hello");
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "EVENT-001"));
    }

    #[test]
    fn generic_events_publish_chain_is_not_treated_as_soroban_event_publication() {
        let mutants = mutations_for(
            r#"
            fn log(logger: Logger) {
                logger.events().publish("hello");
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "EVENT-001"));
    }

    #[test]
    fn borrowed_env_event_publication_is_detected() {
        let mutants = mutations_for(
            r#"
            fn emit(env: &Env) {
                env.events().publish(("admin", "changed"), ());
            }
            "#,
        );

        assert!(mutants.iter().any(|m| m.operator == "EVENT-001"));
    }

    #[test]
    fn token_client_substitution_uses_other_recognized_clients_in_order() {
        let mutants = mutations_for(
            r#"
            fn pay(env: Env, a: Address, b: Address, from: Address, to: Address, amount: i128) {
                let primary = token::Client::new(&env, &a);
                let secondary = token::Client::new(&env, &b);
                primary.transfer(&from, &to, &amount);
            }
            "#,
        );
        let clients: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "TOKEN-004")
            .collect();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].original, "primary");
        assert_eq!(clients[0].replacement, "secondary");
    }

    #[test]
    fn token_client_substitution_ignores_constructor_and_unrecognized_receivers() {
        let mutants = mutations_for(
            r#"
            fn pay(env: Env, a: Address, from: Address, to: Address, amount: i128) {
                token::Client::new(&env, &a).transfer(&from, &to, &amount);
                helper.transfer(&from, &to, &amount);
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "TOKEN-004"));
    }

    #[test]
    fn allowance_role_swaps_cover_supported_token_calls() {
        let mutants = mutations_for(
            r#"
            fn allowances(env: Env, token: Address, owner: Address, spender: Address, to: Address, amount: i128, expiration_ledger: u32) -> i128 {
                let client = token::Client::new(&env, &token);
                client.approve(&owner, &spender, &amount, &expiration_ledger);
                client.transfer_from(&spender, &owner, &to, &amount);
                client.burn_from(&spender, &owner, &amount);
                client.allowance(&owner, &spender)
            }
            "#,
        );
        let swaps = mutants
            .iter()
            .filter(|m| m.operator == "TOKEN-002")
            .map(|m| {
                (
                    m.original.as_str(),
                    m.replacement.as_str(),
                    m.description.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            swaps,
            vec![
                (
                    "&owner, &spender",
                    "&spender, &owner",
                    "swap token approve() owner/spender arguments (owner <-> spender)",
                ),
                (
                    "&spender, &owner",
                    "&owner, &spender",
                    "swap token transfer_from() spender/owner arguments (spender <-> owner)",
                ),
                (
                    "&spender, &owner",
                    "&owner, &spender",
                    "swap token burn_from() spender/owner arguments (spender <-> owner)",
                ),
                (
                    "&owner, &spender",
                    "&spender, &owner",
                    "swap token allowance() owner/spender arguments (owner <-> spender)",
                ),
            ]
        );
    }

    #[test]
    fn allowance_role_swap_preserves_separator_and_other_arguments() {
        let source = r#"
            fn approve(env: Env, token: TokenClient, from: Address, spender: Address, amount: i128) {
                token.approve(&from,   /* role */ &spender, &amount, &200);
            }
            "#;
        let mutants = mutations_for(source);
        let swap = mutants
            .iter()
            .find(|m| m.operator == "TOKEN-002")
            .expect("typed token-client parameter should be recognized");
        assert_eq!(swap.original, "&from,   /* role */ &spender");
        assert_eq!(swap.replacement, "&spender,   /* role */ &from");
        assert_eq!(&source[swap.start_byte..swap.end_byte], swap.original);
    }

    #[test]
    fn allowance_role_swap_ignores_unrelated_receivers_shapes_and_values() {
        let mutants = mutations_for(
            r#"
            fn not_token(env: Env, registry: Registry, owner: Address, spender: Address, amount: i128) {
                registry.approve(&owner, &spender, &amount, &100);
                TokenUtils::new(&env).events().approve(&owner, &spender, &amount, &100);
                env.events().publish((symbol_short!("approve"),), (&owner, &spender));
            }

            fn unsupported(env: Env, token: Address, owner: Address, spender: Address, amount: i128) {
                let client = token::Client::new(&env, &token);
                let alias = owner.clone();
                client.approve(&alias, &spender, &amount, &100);
                client.approve(&owner, &owner, &amount, &100);
                client.approve(&owner.clone(), &spender, &amount, &100);
                client.approve(&owner, &spender, &amount);
                client.transfer_from(&spender, &owner, &amount);
                client.allowance(&owner);
                client.transfer(&owner, &spender, &amount);
            }
            "#,
        );
        assert!(
            mutants.iter().all(|m| m.operator != "TOKEN-002"),
            "{mutants:#?}"
        );
    }

    #[test]
    fn token_amount_mutants_use_zero_and_one_for_typed_numeric_reference() {
        let mutants = mutations_for(
            r#"
            fn pay(token: TokenClient, from: Address, to: Address, amount: i128) {
                token.transfer(&from, &to, &amount);
            }
            "#,
        );
        let amounts: Vec<_> = mutants
            .iter()
            .filter(|m| m.operator == "TOKEN-003")
            .collect();
        assert_eq!(amounts.len(), 2);
        assert_eq!(amounts[0].original, "&amount");
        assert!(amounts.iter().any(|m| m.replacement == "&0"));
        assert!(amounts.iter().any(|m| m.replacement == "&1"));
    }

    #[test]
    fn token_amount_mutation_rejects_untyped_or_computed_amounts() {
        let mutants = mutations_for(
            r#"
            fn pay(token: TokenClient, from: Address, to: Address, amount: Amount, count: i128) {
                token.transfer(&from, &to, &amount);
                token.transfer(&from, &to, &(count + 1));
            }
            "#,
        );
        assert!(!mutants.iter().any(|m| m.operator == "TOKEN-003"));
    }

    #[test]
    fn token_direction_mutant_preserves_complex_amount_expression() {
        let mutants = mutations_for(
            r#"
            fn pay(token: TokenClient, from: Address, to: Address, amount: i128) {
                token.transfer(&from, &to, &(amount - 1));
            }
            "#,
        );

        let mutant = mutants
            .iter()
            .find(|m| m.operator == "TOKEN-001")
            .expect("TOKEN-001 should be generated");

        assert!(mutant
            .replacement
            .contains("transfer(&to, &from, &(amount - 1))"));
    }

    #[test]
    fn token_direction_skips_identical_sender_and_recipient() {
        let mutants = mutations_for(
            r#"
            fn pay(token: TokenClient, owner: Address, amount: i128) {
                token.transfer(&owner, &owner, &amount);
            }
            "#,
        );

        assert!(!mutants.iter().any(|m| m.operator == "TOKEN-001"));
    }

    #[test]
    fn separate_timeout_overrides_do_not_change_other_phase() {
        assert_eq!(
            Timeouts::resolve(120, None, None),
            Timeouts {
                compile: 120,
                test: 120
            }
        );
        assert_eq!(
            Timeouts::resolve(120, Some(10), None),
            Timeouts {
                compile: 10,
                test: 120
            }
        );
        assert_eq!(
            Timeouts::resolve(120, None, Some(20)),
            Timeouts {
                compile: 120,
                test: 20
            }
        );
        assert_eq!(
            Timeouts::resolve(120, Some(10), Some(20)),
            Timeouts {
                compile: 10,
                test: 20
            }
        );
    }

    #[test]
    fn execute_mutant_cleans_scratch_worktree() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = env::temp_dir().join(format!("soro-mutants-runner-{nonce}"));
        let target = env::temp_dir().join(format!("soro-mutants-runner-target-{nonce}"));
        fs::create_dir_all(root.join("src")).expect("fixture directory should be created");
        fs::write(
            root.join("Cargo.toml"),
            r#"[package]
name = "runner-fixture"
version = "0.1.0"
edition = "2021"
"#,
        )
        .expect("fixture manifest should be written");
        fs::write(
            root.join("src/lib.rs"),
            r#"
pub struct Address;

impl Address {
    pub fn require_auth(&self) {}
}

pub fn guarded(user: Address) {
    user.require_auth();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functional_only() {
        guarded(Address);
    }
}
"#,
        )
        .expect("fixture source should be written");

        let mutants = discover_mutants(&root, Some("AUTH-001"), None, None, &GlobSet::empty())
            .expect("fixture mutation discovery should work");
        let mutant = mutants.first().expect("AUTH-001 should be discovered");

        let outcome = execute_mutant(
            &root,
            mutant,
            None,
            "cargo test -q",
            None,
            None,
            Timeouts::resolve(30, None, None),
            &root.join(".soro-mutants-worktree"),
            &root.join(".soro-mutants-worktree"),
            &target,
            &[],
            false,
            0,
        )
        .expect("mutant execution should succeed");

        assert!(matches!(outcome.outcome, Outcome::Survived));
        assert!(!root.join(".soro-mutants-worktree").exists());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn parallel_workers_never_share_scratch_or_cargo_state_with_each_other_or_baseline() {
        for (root, target_dir) in [
            (Path::new("/tmp/example-project"), None),
            (Path::new("/tmp/example-project"), Some(Path::new("custom"))),
            (
                Path::new("/tmp/example-project"),
                Some(Path::new("/tmp/shared-cache")),
            ),
        ] {
            let (baseline, serial) = target_dirs(root, target_dir);
            let parallel = parallel_target_root(root, target_dir);
            assert_eq!(parallel.parent(), baseline.parent());
            assert!(!parallel.starts_with(&baseline) && !baseline.starts_with(&parallel));
            assert!(!parallel.starts_with(&serial) && !serial.starts_with(&parallel));

            let workers = (0..4)
                .map(|worker| worker_paths(root, target_dir, worker))
                .collect::<Vec<_>>();
            for (index, (scratch, target)) in workers.iter().enumerate() {
                assert!(scratch.starts_with(root.join(".soro-mutants-worktree")));
                assert!(target.starts_with(&parallel));
                assert!(!target.starts_with(&baseline));
                for (other_scratch, other_target) in &workers[index + 1..] {
                    assert!(!scratch.starts_with(other_scratch));
                    assert!(!other_scratch.starts_with(scratch));
                    assert!(!target.starts_with(other_target));
                    assert!(!other_target.starts_with(target));
                }
            }
        }
    }

    #[test]
    fn clean_also_removes_parallel_worker_caches() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = env::temp_dir().join(format!("soro-mutants-clean-parallel-{nonce}"));
        let (_, worker_target) = worker_paths(&root, None, 0);
        fs::create_dir_all(&worker_target).expect("worker cache should be created");
        fs::create_dir_all(root.join(".soro-mutants-target/baseline"))
            .expect("baseline directory should be created");

        let removed = clean_generated_state(&root, None, false).expect("cleanup should succeed");

        assert!(removed.contains(&parallel_target_root(&root, None)));
        assert!(!root.join(".soro-mutants-target").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// Three AUTH-001 mutants whose expected outcomes differ. The test suite
    /// tolerates exactly one missing guard, so if any mutant leaked into another
    /// mutant's source tree (two guards missing at once) `b` or `c` would be
    /// KILLED instead of SURVIVED.
    fn write_leak_detection_fixture(root: &Path) {
        fs::create_dir_all(root.join("src")).expect("fixture directory should be created");
        fs::write(
            root.join("Cargo.toml"),
            r#"[package]
name = "parallel-leak-fixture"
version = "0.1.0"
edition = "2021"

[workspace]
"#,
        )
        .expect("fixture manifest should be written");
        fs::write(
            root.join("src/lib.rs"),
            r#"
use std::cell::Cell;

thread_local! {
    static AUTHS: Cell<u32> = const { Cell::new(0) };
}

pub struct Address;

impl Address {
    pub fn require_auth(&self) {
        AUTHS.with(|count| count.set(count.get() + 1));
    }
}

pub fn auths() -> u32 {
    AUTHS.with(Cell::get)
}

pub fn a(user: Address) {
    user.require_auth();
}

pub fn b(user: Address) {
    user.require_auth();
}

pub fn c(user: Address) {
    user.require_auth();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_is_guarded() {
        a(Address);
        assert_eq!(auths(), 1);
    }

    #[test]
    fn at_most_one_guard_is_missing() {
        a(Address);
        b(Address);
        c(Address);
        assert!(auths() >= 2);
    }
}
"#,
        )
        .expect("fixture source should be written");
    }

    #[test]
    fn parallel_execution_isolates_mutants_and_reports_in_input_order() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = env::temp_dir().join(format!("soro-mutants-parallel-{nonce}"));
        let cache = env::temp_dir().join(format!("soro-mutants-parallel-cache-{nonce}"));
        write_leak_detection_fixture(&root);
        let original_source = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let (baseline, _) = target_dirs(&root, Some(&cache));
        fs::create_dir_all(&baseline).unwrap();
        fs::write(baseline.join("sentinel"), "baseline").unwrap();

        let mutants = discover_mutants(&root, Some("AUTH-001"), None, None, &GlobSet::empty())
            .expect("fixture mutation discovery should work");
        let functions = mutants
            .iter()
            .map(|m| m.function.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(functions, ["a", "b", "c"]);

        for jobs in [1, 3, 8] {
            let mut reported = Vec::new();
            let outcomes = execute_mutants(
                &root,
                &mutants,
                &ExecutionSettings {
                    test_dir: None,
                    test_command: "cargo test -q",
                    failure_log_dir: None,
                    compile_command: None,
                    timeouts: Timeouts::resolve(120, None, None),
                    target_dir: Some(&cache),
                    scratch_root: &root.join(pathguard::SCRATCH_NAME),
                    jobs,
                    timing: false,
                    run_budget: None,
                    fail_fast: false,
                    retries: 0,
                },
                &mut |mutant, outcome| {
                    reported.push((mutant.id.clone(), outcome_label(outcome)));
                    Ok(())
                },
            )
            .expect("mutant execution should succeed");

            let labels = outcomes
                .iter()
                .map(|execution| {
                    outcome_label(
                        &execution
                            .as_ref()
                            .expect("every mutant should have an outcome")
                            .outcome,
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(labels, ["KILLED", "SURVIVED", "SURVIVED"], "jobs={jobs}");
            assert_eq!(
                reported,
                [
                    ("M0001".to_owned(), "KILLED"),
                    ("M0002".to_owned(), "SURVIVED"),
                    ("M0003".to_owned(), "SURVIVED"),
                ],
                "jobs={jobs}: results must be reported in mutant order"
            );
            assert!(!root.join(".soro-mutants-worktree").exists(), "jobs={jobs}");
            assert_eq!(
                fs::read_to_string(root.join("src/lib.rs")).unwrap(),
                original_source,
                "jobs={jobs}: the target repository must never be mutated"
            );
        }

        // Mutant builds never touched the baseline cache.
        let baseline_entries = fs::read_dir(&baseline)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(baseline_entries, ["sentinel"]);
        for worker in 0..3 {
            assert!(worker_paths(&root, Some(&cache), worker).1.exists());
        }

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn jobs_defaults_to_serial_and_rejects_non_positive_values() {
        let jobs = |args: &[&str]| {
            Cli::try_parse_from(["cargo-soro-mutants", "test", "."].iter().chain(args)).map(|cli| {
                match cli.command {
                    Commands::Test { jobs, .. } => jobs,
                    _ => unreachable!("test subcommand"),
                }
            })
        };
        assert_eq!(jobs(&[]).unwrap(), 1);
        assert_eq!(jobs(&["--jobs", "4"]).unwrap(), 4);
        assert_eq!(jobs(&["-j", "2"]).unwrap(), 2);
        for invalid in ["0", "-1", "two"] {
            assert!(jobs(&["--jobs", invalid]).is_err(), "--jobs {invalid}");
        }
    }

    #[test]
    fn timing_and_scratch_flags_are_opt_in_and_parse_together() {
        let parsed = Cli::try_parse_from([
            "cargo-soro-mutants",
            "test",
            ".",
            "--timing",
            "--scratch-dir",
            "/tmp/soro-mutants-scratch",
        ])
        .unwrap();
        match parsed.command {
            Commands::Test {
                timing,
                scratch_dir,
                ..
            } => {
                assert!(timing);
                assert_eq!(
                    scratch_dir.as_deref(),
                    Some(Path::new("/tmp/soro-mutants-scratch"))
                );
            }
            _ => unreachable!("test subcommand"),
        }

        let defaults = Cli::try_parse_from(["cargo-soro-mutants", "test", "."]).unwrap();
        match defaults.command {
            Commands::Test {
                timing,
                scratch_dir,
                ..
            } => {
                assert!(!timing);
                assert!(scratch_dir.is_none());
            }
            _ => unreachable!("test subcommand"),
        }
    }

    #[test]
    fn optional_timing_fields_serialize_only_when_enabled() {
        let mutant = report_mutant();
        let without = serde_json::to_value(MutantResult {
            mutant: mutant.clone(),
            outcome: Outcome::Survived,
            timing: None,
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        })
        .unwrap();
        assert!(without.get("timing").is_none());

        let with = serde_json::to_value(MutantResult {
            mutant,
            outcome: Outcome::Killed,
            timing: Some(MutantTiming {
                total_ms: 9,
                compile_ms: Some(4),
                test_ms: Some(3),
            }),
            timeout_phase: None,
            failure_reason: None,
            retry: None,
        })
        .unwrap();
        assert_eq!(with["timing"]["total_ms"], 9);
        assert_eq!(with["timing"]["compile_ms"], 4);
        assert_eq!(with["timing"]["test_ms"], 3);
    }

    #[test]
    fn duration_parser_accepts_human_suffixes_and_rejects_zero() {
        assert_eq!(parse_duration("2s"), Ok(2));
        assert_eq!(parse_duration("3m"), Ok(180));
        assert_eq!(parse_duration("1h"), Ok(3_600));
        assert_eq!(parse_duration("1d"), Ok(86_400));
        assert_eq!(parse_duration("7"), Ok(7));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("1w").is_err());
    }

    #[test]
    fn compile_gate_preserves_test_prefix_and_arguments() {
        assert_eq!(
            compile_command_for("RUSTFLAGS='-Dwarnings' cargo test -q -p pool auth").as_deref(),
            Some("RUSTFLAGS='-Dwarnings' cargo test --no-run -q -p pool auth")
        );
        assert_eq!(
            compile_command_for("cargo test --no-run -q").as_deref(),
            Some("cargo test --no-run -q")
        );
        assert_eq!(
            compile_command_for("cargo +1.91.0 test -q -p pool").as_deref(),
            Some("cargo +1.91.0 test --no-run -q -p pool")
        );
        assert_eq!(
            compile_command_for("cd contracts && cargo +stable test auth").as_deref(),
            Some("cd contracts && cargo +stable test --no-run auth")
        );
        assert_eq!(
            compile_command_for("cargo nextest run").as_deref(),
            Some("cargo test --no-run")
        );
        // A wrapper test command has no inferable gate on its own (#320).
        assert_eq!(compile_command_for("./scripts/test.sh"), None);
    }

    #[test]
    fn explicit_compile_command_takes_precedence_over_inference() {
        // Wrapper: inference is impossible, the override supplies the gate.
        assert_eq!(
            effective_compile_command(Some("cargo test --no-run -q"), "./scripts/test.sh")
                .as_deref(),
            Some("cargo test --no-run -q")
        );
        // Recognizable Cargo command: the override still wins over the
        // inferred `cargo test --no-run -q` gate.
        assert_eq!(
            effective_compile_command(Some("./scripts/build.sh"), "cargo test -q").as_deref(),
            Some("./scripts/build.sh")
        );
        // Nextest: the override wins over the inferred gate as well.
        assert_eq!(
            effective_compile_command(Some("cargo check -q"), "cargo nextest run").as_deref(),
            Some("cargo check -q")
        );
        // No override: historical inference is unchanged.
        assert_eq!(
            effective_compile_command(None, "cargo test -q").as_deref(),
            Some("cargo test --no-run -q")
        );
        assert_eq!(effective_compile_command(None, "./scripts/test.sh"), None);
    }

    #[test]
    fn explicit_compile_command_is_validated_like_the_test_command() {
        assert_eq!(validate_compile_command(None).unwrap(), None);
        assert_eq!(
            validate_compile_command(Some("cd contracts && cargo test --no-run -q"))
                .unwrap()
                .as_deref(),
            Some("cd contracts && cargo test --no-run -q")
        );
        for invalid in ["", "   ", "cargo\r test", "cargo\u{0} test"] {
            let error = validate_compile_command(Some(invalid))
                .expect_err("invalid compile command must be rejected");
            assert!(
                error.to_string().contains("--compile-command"),
                "{invalid:?}: {error}"
            );
        }
    }

    #[test]
    fn compile_gate_preserves_cargo_feature_selections() {
        // #321: every feature-selection form must reach the compile gate
        // unchanged, in its original position relative to other arguments.
        for (test_command, expected) in [
            (
                "cargo test -q --features extra",
                "cargo test --no-run -q --features extra",
            ),
            (
                "cargo test --features=extra,other -q",
                "cargo test --no-run --features=extra,other -q",
            ),
            (
                "cargo test --features 'extra other'",
                "cargo test --no-run --features 'extra other'",
            ),
            ("cargo test -F extra", "cargo test --no-run -F extra"),
            (
                "cargo test -q --no-default-features",
                "cargo test --no-run -q --no-default-features",
            ),
            (
                "cargo test --no-default-features --features extra",
                "cargo test --no-run --no-default-features --features extra",
            ),
            (
                "cargo test -q --all-features",
                "cargo test --no-run -q --all-features",
            ),
            (
                "RUSTFLAGS='-Dwarnings' cargo +stable test -p pool --all-features auth",
                "RUSTFLAGS='-Dwarnings' cargo +stable test --no-run -p pool --all-features auth",
            ),
            (
                "cd contracts && cargo test --no-default-features --features extra",
                "cd contracts && cargo test --no-run --no-default-features --features extra",
            ),
            // An existing compile-only command keeps its feature selection
            // and is not rewritten.
            (
                "cargo test --no-run --features extra",
                "cargo test --no-run --features extra",
            ),
            (
                "cargo test --all-features --no-run -q",
                "cargo test --all-features --no-run -q",
            ),
            // Test-harness arguments after `--` stay after the separator.
            (
                "cargo test --features extra -- auth --exact",
                "cargo test --no-run --features extra -- auth --exact",
            ),
            // A harness `--no-run` after `--` is not a Cargo argument, so
            // the compile gate must still be derived.
            (
                "cargo test --features extra -- --no-run",
                "cargo test --no-run --features extra -- --no-run",
            ),
            // A `--no-run` in an earlier shell segment must not suppress
            // the compile gate for the Cargo invocation.
            (
                "echo --no-run && cargo test --all-features",
                "echo --no-run && cargo test --no-run --all-features",
            ),
            // Nextest selections compile through the equivalent Cargo gate.
            (
                "cargo nextest run --features extra",
                "cargo test --no-run --features extra",
            ),
            (
                "cargo nextest run --no-default-features",
                "cargo test --no-run --no-default-features",
            ),
            (
                "cargo nextest run --all-features",
                "cargo test --no-run --all-features",
            ),
        ] {
            assert_eq!(
                compile_command_for(test_command).as_deref(),
                Some(expected),
                "{test_command}"
            );
        }

        // Unrecognized subcommands decline inference instead of being
        // rewritten into a different command.
        assert_eq!(
            compile_command_for("cargo test --features extra && echo --no-run").as_deref(),
            Some("cargo test --no-run --features extra && echo --no-run")
        );
        assert_eq!(
            compile_command_for("cargo test --features extra; echo --no-run").as_deref(),
            Some("cargo test --no-run --features extra; echo --no-run")
        );
        assert_eq!(compile_command_for("cargo testfoo --features extra"), None);
        assert_eq!(compile_command_for("cargo +stable testfoo"), None);
        assert_eq!(compile_command_for("cargo nextest runfoo"), None);
        assert_eq!(compile_command_for("cargo check --all-features"), None);
    }
}

#[cfg(test)]
mod discovery_quality_regressions {
    use super::*;

    fn in_memory(source: &str) -> Vec<Mutant> {
        let mut file = syn::parse_file(source).expect("fixture must parse");
        sdk_reexports::normalize(&mut file);
        let mut visitor = SemanticVisitor::new(source, PathBuf::from("src/lib.rs"));
        visitor.visit_file(&file);
        let (mut mutants, _) = suppress_equivalent_mutants(visitor.mutants);
        mutants.sort_by(mutant_order);
        for (index, mutant) in mutants.iter_mut().enumerate() {
            mutant.id = format!("M{:04}", index + 1);
        }
        mutants
    }

    #[test]
    fn overlap_suppresses_containment_and_partial_edits_deterministically() {
        let source = "fn guard(a: Address, b: Address) { a.require_auth(); }";
        let base = in_memory(source).into_iter().next().unwrap();
        let mut nested = base.clone();
        nested.start_byte += 2;
        nested.end_byte -= 2;
        nested.operator = base.operator.clone();
        let mut partial = base.clone();
        partial.start_byte = base.end_byte - 3;
        partial.end_byte = base.end_byte + 2;
        partial.operator = base.operator.clone();
        let other_file = Mutant {
            file: PathBuf::from("src/other.rs"),
            ..nested.clone()
        };

        let expected = suppress_equivalent_mutants(vec![
            partial.clone(),
            other_file.clone(),
            nested.clone(),
            base.clone(),
        ]);
        for _ in 0..8 {
            let (mut retained, suppressed) = suppress_equivalent_mutants(vec![
                nested.clone(),
                base.clone(),
                partial.clone(),
                other_file.clone(),
            ]);
            retained.sort_by(mutant_order);
            let (mut canonical, reasons) = expected.clone();
            canonical.sort_by(mutant_order);
            assert_eq!(
                retained
                    .iter()
                    .map(|m| (&m.file, m.start_byte, m.end_byte, &m.operator))
                    .collect::<Vec<_>>(),
                canonical
                    .iter()
                    .map(|m| (&m.file, m.start_byte, m.end_byte, &m.operator))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                suppressed.iter().map(|s| s.reason).collect::<Vec<_>>(),
                reasons.iter().map(|s| s.reason).collect::<Vec<_>>()
            );
            assert!(suppressed
                .iter()
                .any(|s| s.reason == "overlapping source span"));
        }
    }

    #[test]
    fn exact_span_alternatives_are_preserved_and_duplicates_are_suppressed() {
        // Each alternative is executed independently, so identical spans with
        // distinct replacements are not the ambiguous *partial* overlap case.
        let source = "fn guard(a: Address, b: Address) { a.require_auth(); }";
        let original = in_memory(source).into_iter().next().unwrap();
        let mut alternate = original.clone();
        alternate.operator = "AUTH-002".to_string();
        alternate.replacement = "b.require_auth()".to_string();
        let (retained, suppressed) =
            suppress_equivalent_mutants(vec![alternate, original.clone(), original]);
        assert_eq!(retained.len(), 2);
        assert_eq!(suppressed.len(), 1);
        assert_eq!(suppressed[0].reason, "duplicate source edit");
    }

    #[test]
    fn distinct_operators_keep_independent_nested_edits() {
        let source = "fn guard(a: Address) { a.require_auth(); }";
        let outer = in_memory(source).into_iter().next().unwrap();
        let mut inner = outer.clone();
        inner.operator = "TTL-002".to_owned();
        inner.start_byte += 2;
        inner.end_byte -= 2;
        inner.replacement = "0".to_owned();
        let (retained, suppressed) = suppress_equivalent_mutants(vec![inner, outer]);
        assert_eq!(retained.len(), 2);
        assert!(suppressed.is_empty());
    }

    #[test]
    fn real_nested_recognizers_have_stable_ids_after_overlap_resolution() {
        let source = "fn initialize(env: Env, admin: Address, replacement: Address) { admin.require_auth(); }";
        let first = in_memory(source);
        let second = in_memory(source);
        assert_eq!(
            first
                .iter()
                .map(|m| (&m.id, &m.operator, &m.replacement))
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(|m| (&m.id, &m.operator, &m.replacement))
                .collect::<Vec<_>>()
        );
        assert!(!first.is_empty());
        assert_eq!(first[0].id, "M0001");
    }

    #[test]
    fn unicode_offsets_and_spans_preserve_rust_source_and_parse() {
        let cases = [
            "use soroban_sdk::Address;\n// 🦀 before\nfn guarded(user: Address) { let café = \"日本語\"; user.require_auth(); // ✅ after\n}\n",
            "use soroban_sdk::Address;\nfn guarded(user: Address) { let δεδομένα = \"🔥\"; /* 🍀 */ user.require_auth(); }\n",
            "use soroban_sdk::Address;\nfn guarded(user: Address) { user.require_auth(); let résumé = \"🧪\"; }\n",
        ];
        for source in cases {
            let mutants = in_memory(source);
            assert!(!mutants.is_empty(), "must discover auth in Unicode source");
            for mutant in &mutants {
                let edited = replace_source_range(
                    source,
                    mutant.start_byte,
                    mutant.end_byte,
                    &mutant.original,
                    &mutant.replacement,
                )
                .expect("byte-safe mutation");
                assert!(
                    syn::parse_file(&edited).is_ok(),
                    "mutated fixture must parse"
                );
                assert_eq!(
                    &edited.as_bytes()[..mutant.start_byte],
                    &source.as_bytes()[..mutant.start_byte]
                );
                assert_eq!(
                    &edited.as_bytes()[mutant.start_byte + mutant.replacement.len()..],
                    &source.as_bytes()[mutant.end_byte..]
                );
                let current = source.lines().nth(mutant.span.line - 1).unwrap();
                let byte_column = current.find(&mutant.original).unwrap() + 1;
                assert_eq!(mutant.span.column, byte_column);
            }
        }
    }

    #[test]
    fn utf8_column_conversion_rejects_mid_character_and_bad_ranges() {
        use cargo_soro_mutants::span::line_column_to_offset;

        assert_eq!(line_column_to_offset("λx\n", 1, 1), Some(2));
        assert_eq!(line_column_to_offset("λx\n", 1, 2), Some(3));
        assert_eq!(line_column_to_offset("🦀\n", 1, 1), Some(4));
        assert_eq!(line_column_to_offset("🦀\n", 1, 3), None);
        assert!(replace_source_range("🐛require_auth()", 1, 10, "", "()").is_err());
    }

    #[test]
    fn sdk_local_reexports_are_conservative_and_operator_counts_repeatable() {
        let renamed = "pub use soroban_sdk::{Address as Person, Env as Host};\n\
             fn guard(_env: Host, user: Person) { user.require_auth(); }\n";
        let direct = "pub use soroban_sdk::Address;\n\
             fn guard(user: Address) { user.require_auth(); }\n";
        let qualified = "mod sdk_types { pub use soroban_sdk::Address as Person; }\n\
             fn guard(user: crate::sdk_types::Person) { user.require_auth(); }\n";
        let unrelated = "pub use other_sdk::Address as Person;\n\
             fn guard(user: Person) { user.require_auth(); }\n";
        for source in [renamed, direct, qualified] {
            let first = in_memory(source);
            let second = in_memory(source);
            assert!(first.iter().any(|m| m.operator == "AUTH-001"));
            assert_eq!(first.len(), second.len());
            assert_eq!(
                first
                    .iter()
                    .map(|m| (&m.id, &m.operator))
                    .collect::<Vec<_>>(),
                second
                    .iter()
                    .map(|m| (&m.id, &m.operator))
                    .collect::<Vec<_>>()
            );
        }
        assert!(in_memory(unrelated).is_empty());
    }
}

#[cfg(test)]
mod selection_profile_tests {
    use super::*;

    #[test]
    fn operator_union_label_is_sorted_and_deduplicated() {
        let operators = vec![
            "TOKEN-001".to_owned(),
            "AUTH-001".to_owned(),
            "TOKEN-001".to_owned(),
        ];
        assert_eq!(
            selection_identity(&operators, &[], false).as_deref(),
            Some("AUTH-001,TOKEN-001")
        );
        assert_eq!(
            selection_identity(&["AUTH-001".to_owned()], &[], false).as_deref(),
            Some("AUTH-001")
        );
        assert_eq!(selection_identity(&[], &[], false), None);
    }

    #[test]
    fn exclude_operator_conflicting_with_selection_is_rejected() {
        let operators = vec!["AUTH-001".to_owned()];
        assert!(validate_operator_selection(&operators, &["AUTH-001".to_owned()]).is_err());
        assert!(validate_operator_selection(&operators, &["TOKEN-001".to_owned()]).is_ok());
    }

    #[test]
    fn production_only_skips_test_paths_and_test_items() {
        assert!(is_test_only_path(Path::new("tests/foo.rs")));
        assert!(is_test_only_path(Path::new("src/foo_tests.rs")));
        assert!(!is_test_only_path(Path::new("src/foo.rs")));
        let source = "pub fn live() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n#[test]\nfn top() {}\n";
        let file = syn::parse_file(source).expect("fixture should parse");
        let ranges = test_only_ranges(source, &file);
        assert_eq!(ranges.len(), 2);
        assert!(!ranges
            .iter()
            .any(|(start, end)| (*start..*end).contains(&source.find("live").unwrap())));
        assert!(ranges
            .iter()
            .any(|(start, end)| (*start..*end).contains(&source.find("mod tests").unwrap())));
    }

    #[test]
    fn suppression_directives_are_parsed_and_validated() {
        let source = "fn a() {\n    // soro-mutants: allow(AUTH-001) reason: guard is intentional\n    check();\n}\n";
        let parsed = parse_suppression_directives(source, Path::new("src/lib.rs"))
            .expect("valid directive should parse");
        assert_eq!(parsed, vec![(3, "AUTH-001".to_owned())]);

        let missing_reason = "// soro-mutants: allow(AUTH-001)\nfn a() {}\n";
        assert!(parse_suppression_directives(missing_reason, Path::new("src/lib.rs")).is_err());
        let unknown_operator = "// soro-mutants: allow(NOPE-999) reason: x\nfn a() {}\n";
        assert!(parse_suppression_directives(unknown_operator, Path::new("src/lib.rs")).is_err());
    }
}

#[cfg(test)]
mod maintainer_nested_test_regression {
    use super::*;
    #[test]
    fn production_profile_does_not_follow_includes_in_test_modules() {
        let file = syn::parse_file(
            "#[cfg(test)] mod tests { include!(\"only-test.inc\"); } include!(\"live.inc\");",
        )
        .unwrap();
        let all = collect_includes(&file, false);
        let production = collect_includes(&file, true);
        assert_eq!(all.len(), 2);
        assert_eq!(production.len(), 1);
        assert!(matches!(&production[0], IncludeRef::Literal(path) if path == "live.inc"));
    }

    #[test]
    fn same_line_production_code_is_not_excluded() {
        let source = "#[cfg(test)] mod tests { fn helper() {} } fn production() {}";
        let syntax = syn::parse_file(source).unwrap();
        let ranges = test_only_ranges(source, &syntax);
        assert!(ranges
            .iter()
            .any(|(start, end)| (*start..*end).contains(&source.find("helper").unwrap())));
        assert!(!ranges
            .iter()
            .any(|(start, end)| (*start..*end).contains(&source.find("production").unwrap())));
    }

    #[test]
    fn nested_cfg_test_modules_are_excluded() {
        let source = "mod outer {\n #[cfg(test)]\n mod tests {\n  fn test_only() {}\n }\n}\n";
        let syntax = syn::parse_file(source).unwrap();
        let ranges = test_only_ranges(source, &syntax);
        assert!(
            ranges
                .iter()
                .any(|(start, end)| (*start..*end).contains(&source.find("fn test_only").unwrap())),
            "nested test module not detected: {ranges:?}"
        );
    }
}

#[cfg(test)]
mod maintainer_raw_string_regression {
    use super::*;
    #[test]
    fn raw_string_is_not_a_directive() {
        let source = "const EXAMPLE: &str = r#\"\n// soro-mutants: allow(AUTH-001) reason: example\n\"#;\nfn actual() {}\n";
        assert!(
            parse_suppression_directives(source, Path::new("src/lib.rs"))
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod maintainer_block_comment_regression {
    use super::*;
    #[test]
    fn block_comment_content_is_not_a_directive() {
        let source = "/*\n// soro-mutants: allow(AUTH-001) reason: example\n*/\nfn actual() {}\n";
        assert!(
            parse_suppression_directives(source, Path::new("src/lib.rs"))
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn real_directive_skips_nested_block_comments_and_string_delimiters() {
        let source = "const S: &str = \"/* 🦀\";\n// soro-mutants: allow(AUTH-001) reason: intended\n/* nested /* comment */ still comment */\nfn actual() {}\n";
        assert_eq!(
            parse_suppression_directives(source, Path::new("src/lib.rs")).unwrap(),
            vec![(4, "AUTH-001".to_owned())]
        );
    }
}

#[cfg(test)]
mod maintainer_type_alias_regression {
    use super::*;
    #[test]
    fn resolves_only_finite_nongeneric_explicit_sdk_chains() {
        let f = syn::parse_file("type First = soroban_sdk::Address; type Second = First; type Generic<T> = soroban_sdk::Address; type A = B; type B = A; type Other = something::Address;").unwrap();
        let aliases = soroban_aliases(&f.items);
        assert_eq!(aliases.get("Second"), Some(&SorobanAlias::Address));
        for name in ["Generic", "A", "B", "Other"] {
            assert!(!aliases.contains_key(name));
        }
    }
}
