# Source preservation during mutation

Soro Mutants applies a mutant by replacing only the selected UTF-8 byte range. Bytes before and after that range are copied unchanged. This means leading and trailing comments, indentation, line endings (including CRLF), and unrelated formatting remain exactly as the target project wrote them.

For example, mutating `admin.require_auth()` in:

```rust
call(/* before */ admin.require_auth() /* after */); // tail
```

changes only the selected expression. Soro Mutants does not run `rustfmt` and does not reprint the surrounding syntax tree. Formatting inside the replacement text itself is operator-defined; whole-file formatting is intentionally out of scope.

All offset operations are checked against UTF-8 character boundaries.
`src/span.rs` is the only place that converts parser positions to byte offsets and
applies edits. An edit is refused if its range is empty, out of bounds, splits a
character, or no longer contains the expected text.

A leading UTF-8 byte order mark is preserved. The parser does not count it as a
column, so the first character after the mark is line 1, column 1.

Mutation locations are reported as 1-based line and 1-based **byte** column
positions (matching the parser's source spans), not Unicode code-point columns.
See [semantic discovery guarantees](semantic-discovery-quality.md).

## Diff preview

`cargo soro-mutants diff --id ID` builds the mutated text in memory with the
same checked replacement a mutation run uses. It fails if the span is not on a
UTF-8 character boundary or the source no longer matches the discovered text,
and it prints a unified diff of the touched lines only. It never writes the
source file, never creates a scratch worktree or target directory, and never
runs a build or test command.
Direct tests cover CRLF, byte order mark, and emoji boundaries:

```bash
cargo test --lib span::
```

All tests should pass.

## Source changes during a run

A mutant's location is only valid for the source it was discovered in. `test` therefore records a digest of every `.rs` file, `Cargo.toml`, and `Cargo.lock` before discovery, and checks it:

1. before a checkpoint or result cache is used;
2. after the baseline passes;
3. in every scratch copy, before its mutant is applied. The copy is checked rather than the project, so an edit cannot slip in between the check and the copy.

If a file changed, the run stops with exit code 1 and names it:

```text
error: project source changed during the run: src/lib.rs; mutant locations are stale, so run again once the files are stable
```

No report is written. Outcomes that finished before the edit stay in the progress file, because they were measured on verified copies. `--resume` refuses that file while the source differs, and accepts it again if the edit is undone.

The baseline may create or update `Cargo.lock` and may create new `.rs` files, for example from a build script. Changing or deleting an existing `.rs` file or `Cargo.toml` during the baseline counts as an edit.

Other files, such as test fixtures and data, are not checked. Neither is an edit that is undone before the next check.
