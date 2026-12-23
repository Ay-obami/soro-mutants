# JUnit XML reporting

Use `cargo soro-mutants test PATH --junit` to emit a JUnit XML report for CI test dashboards. `--junit` is mutually exclusive with `--json`, `--markdown`, `--html`, `--sarif`, and `--csv`. Existing JSON, Markdown, HTML, and SARIF contracts are unchanged.

## Outcome mapping

Every mutant is emitted as one `<testcase>` element inside a single `<testsuite name="soro-mutants">`. Outcomes are score-independent: `UNVIABLE` and `TIMEOUT` are never counted as `KILLED`.

| Outcome | JUnit representation | `<testsuite>` counter | Counted as killed? |
| --- | --- | --- | --- |
| `KILLED` | Passing `<testcase .../>` | `tests` only | Yes |
| `SURVIVED` | `<failure type="SURVIVED" ...>` | `tests`, `failures` | No |
| `TIMEOUT` | `<error type="TIMEOUT" ...>` | `tests`, `errors` | No |
| `UNVIABLE` | `<skipped type="UNVIABLE" ...>` | `tests`, `skipped` | No |

Surviving mutants represent a **test-quality signal**, not a confirmed security vulnerability.

## Metadata and properties

`<testsuite>` includes `<properties>` with exact counts and the semantic mutation score (`killed / (killed + survived)`, or `0.0` when there are no viable mutants):

- `killed`
- `survived`
- `unviable`
- `timeout`
- `semantic_score`
- `sampling` (only for sampled runs; qualifies the score as sample-specific)

Each `<testcase>` sets `classname` to the operator ID, `name` to `<id> <location> (<function>)`, `file` to the portable forward-slash path, and `line` to the 1-based start line. When `--timing` is passed, `time` is emitted in seconds.

## Escaping, determinism, and empty runs

- XML text escapes `&`, `<`, `>`, `"`, and `'`.
- XML attributes additionally escape tabs (`&#9;`), LF (`&#10;`), and CR (`&#13;`).
- Characters illegal in XML 1.0 (such as NUL and most ASCII control characters) are replaced with `U+FFFD` so generated XML remains well-formed even for hostile source inputs.
- Test cases are sorted deterministically by normalized file path, span, operator ID, mutant ID, and fingerprint.
- Empty successful runs emit a valid JUnit document with `tests="0" failures="0" errors="0" skipped="0"` and `semantic_score="0.0"`.

## Example

```sh
cargo soro-mutants test . --junit --output soro-mutants.xml
```
