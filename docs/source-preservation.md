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
