# Replaying one mutant

Mutant IDs such as `M0003` depend on the selection and on every mutant before them, so they change when unrelated code changes. A replay fingerprint names one edit without using its ID or line number.

## Usage

Read `replay_fingerprint` from `list --json` or `test --json`, then pass it to `list` or `test`:

```bash
cargo soro-mutants list . --json | jq -r '.mutants[] | "\(.replay_fingerprint) \(.operator) \(.file):\(.span.line)"'
cargo soro-mutants test . --fingerprint 0123456789abcdef
```

Use the same project `PATH`, because the file path relative to it is part of the fingerprint. The baseline still runs first.

## What keeps a fingerprint stable

The fingerprint covers the operator ID, the project-relative file, the enclosing function, the replacement, and the text of the source lines the edit touches. Runs of whitespace count as one space.

| Change | Result |
| --- | --- |
| Lines added or removed elsewhere, other mutants added, re-indenting | same fingerprint |
| The edited line itself, the function's name, or the file's path changes | no match |
| The same line appears twice in the function | ambiguous |

## No match and ambiguity

`--fingerprint` selects exactly one mutant or fails with exit code 1 before the baseline runs:

- **No match** reports how many mutants were considered. Other filters, such as `--operator`, `--file`, or `--diff-base`, apply first and can exclude the mutant.
- **Ambiguous** lists the ID and location of every identical edit. No copy is chosen for you, because its position among the copies can change.

`--fingerprint` cannot be combined with `--shard` or `--sample`.

## Other fingerprints

The `fingerprint` in CSV, HTML, and GitHub annotation output is a different value. It includes the line and column, and `--fingerprint` does not accept it as a match.
