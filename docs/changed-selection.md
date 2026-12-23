# Selecting changed files and functions

Soro Mutants can restrict mutation discovery and test execution to changed source files. These filters work with both `list` and `test` and intersect with existing `--operator`, `--file`, `--function`, exclusions, and sharding.

## Explicit changed-file set

Pass paths **relative to the project argument**:

```sh
cargo soro-mutants list . --changed-file src/lib.rs --changed-file src/admin.rs --json
cargo soro-mutants test . --changed-file src/lib.rs --test-command 'cargo test -q'
```

Paths are exact matches (not globs). Repeat `--changed-file` for multiple files. Only discovered mutants in matching files are selected; an empty selection skips baseline and mutant execution. The regular CLI filters are applied first, and mutant IDs remain deterministic.

## Git diff base

Choose a local Git revision, such as a mainline commit:

```sh
cargo soro-mutants list . --diff-base origin/main --json
cargo soro-mutants test . --diff-base HEAD~1 --changed-functions
```

`--diff-base` uses Git's tracked-file diff, including staged changes, changed tracked files, and detected renames. For renames, the **new destination path** is selected. Git-staged added files are included; **untracked files must first be added to Git** or passed via `--changed-file`. Deleted files do not contain source mutants and are ignored. Files outside the selected project subdirectory are ignored.

### Renames and binary diffs

| Change | `--diff-base` | with `--changed-functions` |
| --- | --- | --- |
| Rename with edits | whole file, under its new path | only functions containing edited lines |
| Pure rename | whole file, under its new path | whole file: there are no changed lines to narrow by |
| Rust file Git treats as binary (for example `*.rs binary` in `.gitattributes`) | whole file | whole file: Git reports no line numbers |
| Other binary files | ignored | ignored |

A rename whose content changed too much for Git's default similarity threshold is an added file, so all of its lines count as changed. User settings such as `diff.noprefix`, `diff.renames`, and `diff.interHunkContext` do not affect selection.

### Worktrees and nested repositories

`PATH` may be a package below the repository root, a linked `git worktree`, or a repository nested inside another one. The innermost repository or worktree that contains `PATH` is used, and its repository-relative paths are mapped to `PATH`. Changes in another worktree, or in a repository nested below `PATH`, are not seen.

`GIT_DIR`, `GIT_WORK_TREE`, and related variables, which Git exports to hooks, are ignored so that `PATH` alone decides the repository. Selection only reads from Git: it does not refresh the index or write other repository metadata.

With `--changed-functions`, the tool compares zero-context Git diff hunks with parsed Rust function spans and selects all mutants in affected functions, not just mutations located on edited lines. The option requires `--diff-base` and cannot be combined with `--changed-file`.

Function spans may be ambiguous (for example, unusual quoted Git patch paths, binary diffs, deleted-only hunks, or malformed Rust). For those files the tool conservatively retains **file-level selection** rather than missing potential mutants. Edits outside all recognized functions likewise retain file-level selection.

## Requirements and scope

- `--diff-base` requires a Git repository, the `git` executable, and a valid local revision. A clear error is reported if Git metadata or the revision is unavailable.
- `--changed-file` works without Git metadata.
- This is source-local selection, not semantic dependency analysis. Code indirectly affected by a change in another file is not automatically included.
- The selection does not change the meaning of KILLED, SURVIVED, UNVIABLE, or TIMEOUT outcomes.
- Parallel execution and remote CI integration are not included.
