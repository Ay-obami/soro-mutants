# Compile Viability Fixture Suite

This document describes the compile viability gate and compile-only fixture suite in Soro Mutants.

## Background & Objective

Semantic mutants are designed to be type-preserving whenever possible. However, certain mutations (such as method substitution or storage-type mutation) may produce Rust code that does not compile against specific downstream dependencies.

Soro Mutants executes a dedicated, separate compile gate (by default using `cargo test --no-run`) before running tests on any mutant:
- If compilation fails, the mutant is classified as **`UNVIABLE`**.
- It is excluded from the test-quality score denominator (`100 * killed / viable`).
- It is never falsely counted as killed by tests.

## Explicit compile command for custom test wrappers

By default the gate is inferred from `--test-command`: a recognizable `cargo test ...` invocation becomes `cargo test --no-run ...` (preserving prefixes such as environment assignments, `cd ... &&`, and `cargo +<toolchain>`), and `--runner nextest` uses `cargo test --no-run`. A shell or wrapper test command such as `./scripts/test.sh` or `make test` contains no inferable Cargo invocation, so historically it ran with no separate gate and a non-compiling mutant was classified by the wrapper's exit status alone.

`--compile-command <COMMAND>` supplies the gate explicitly for those workspaces:

```bash
cargo soro-mutants test /path/to/project \
  --test-command './scripts/test.sh' \
  --compile-command 'cargo test --no-run -q -p my-contract'
```

Precedence and parity rules:

1. An explicit `--compile-command` always takes precedence over inference, including when `--test-command` is a recognizable Cargo command or `--runner nextest` is used. Without the flag, inference and all existing default behavior are unchanged.
2. The explicit gate runs on the clean baseline before the baseline test command, in the same working directory (`--test-dir` when set), with the baseline Cargo cache (`CARGO_TARGET_DIR`) and the compile timeout (`--compile-timeout`, falling back to `--timeout`). A baseline gate failure or timeout aborts the run as a baseline failure with exit code 3 and creates no mutation results. This proves the gate itself works on unmutated code before it classifies any mutant.
3. Each mutant runs the same gate in its isolated scratch worktree with its mutant Cargo cache, before its test command. Gate failure is `UNVIABLE` (the test command does not run for that mutant); gate timeout is `TIMEOUT`. This also applies to parallel `--jobs` workers.
4. The value is shell-evaluated exactly like `--test-command`, so wrapper scripts, pipes, and `&&` chains are supported. It is validated before any command runs: empty or whitespace-only values, NUL/control bytes, and over-long commands are rejected with an error naming `--compile-command`.
5. The command is used exactly as given; `--package` selection is not appended to it. Include any `-p <package>` flags the gate needs.
6. The explicit command is recorded in `--json` report metadata as `compile_command` (omitted when unset, after environment-secret redaction) and is part of the persistent result-cache and `--resume` identity, so cached or resumed outcomes are never reused across different gates.

The compile-only fixture suite verifies that representative mutants for all operator families produce syntactically valid Rust and reach this compile viability gate cleanly without parser failure or AST corruption.

## Cargo Feature Selections

When the configured test command selects Cargo features, the compile gate uses the equivalent selection. Only `--no-run` is inserted after the `test` subcommand; every other argument is preserved, so `--features`/`-F`, `--no-default-features`, and `--all-features` compile the mutant under the same features as the baseline and test phases:

```bash
cargo soro-mutants test . --test-command 'cargo test -q --no-default-features --features extra'
# compile gate: cargo test --no-run -q --no-default-features --features extra
```

The same preservation applies to a `cargo nextest run` test command, whose feature selection is compiled through `cargo test --no-run` with the same flags. A test command without a recognizable `cargo test` invocation runs entirely in the test phase, unless it contains the legacy `--no-run` compile-command marker. Regression coverage lives in `tests/compile_gate_cargo_features_cli.rs`:

```bash
cargo test --test compile_gate_cargo_features_cli
```

## Compile-Only Fixtures

Located under `fixtures/compile-only/`:
- `fixtures/compile-only/auth`: Covers `AUTH-001` through `AUTH-005` (authorization removal, receiver substitution, arg vector replacement, helper bypass, admin substitution).
- `fixtures/compile-only/token`: Covers `TOKEN-001` through `TOKEN-004` (transfer swap, allowance swap, multi-client receivers).
- `fixtures/compile-only/event`: Covers `EVENT-001` through `EVENT-006` (events publish, contractevent publications, event fields).
- `fixtures/compile-only/storage`: Covers `STORAGE-001`, `STORAGE-002` and `TTL-001` through `TTL-004` (storage instance/persistent/temporary classes, TTL extensions).

## Running Locally

To run the automated compile viability verification:

```bash
cargo test --test compile_viability_fixtures
```

This verifies that:
1. Every representative operator in the fixture suite generates candidates.
2. The modified Rust code parses into a valid abstract syntax tree (`syn::File`).
3. No syntactic regressions or corruptions occur during mutant injection.
