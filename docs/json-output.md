# JSON output compatibility

Both `list --json` and `test --json` emit an object with the integer
`schema_version`, currently `1`. This version describes the JSON contract and is
independent of the package version. Text output is unchanged.

`list` returns `{"schema_version": 1, "mutants": [...]}` and, when any of `--operator`, `--file`, `--function`, `--shard`, or `--sample` is active, an additive `metadata` object containing the selected filters. Each mutant retains
`id`, `operator`, `file`, `function` (a string or null), `span` (`line`, `column`,
`end_line`, `end_column`), `original`, `replacement`, and `description`.
Internal byte offsets are not serialized.

`test` returns `{"schema_version": 1, "results": [...], "metadata": {...}}`. Each result contains
`mutant` with those same fields and `outcome`, one of `KILLED`, `SURVIVED`,
`UNVIABLE`, or `TIMEOUT`. Optional additive result fields appear only when
relevant: `timeout_phase` on `TIMEOUT` results, `failure_reason` on non-kill
outcomes, and `retry` when `--test-retries` retried the mutant; a top-level
`partial` flag marks `--fail-fast` runs that stopped early. See the
[illustrative legacy report](json-report-example.json).
The additional `metadata` object records `rustc_version` and `cargo_version` (strings,
or null when unavailable), `test_command` (the configured command after environment-secret redaction), `compile_command` (the explicit `--compile-command` gate after the same redaction, omitted when the gate is inferred),
`compile_timeout_seconds`, and `test_timeout_seconds` (the effective budgets after
legacy `--timeout` fallback), plus `operator_filter`, `file_filter`, `function_filter`,
`shard_index`, and `shard_total` (null when the corresponding selector is unset).
`--file` and `--function` are repeatable: with exactly one value the matching
`*_filter` field holds it, exactly as before. When a selector is repeated, the
`*_filter` field is `null` and an additive `file_filters` / `function_filters`
array lists every distinct value, sorted. The arrays are omitted otherwise. This makes
selection settings observable when reproducing a run. The metadata is also present for successful runs
with no matching mutants. Empty successful reports retain an empty results array.
Baseline failures still fail the command instead of emitting a successful report.

Privacy: reports intentionally exclude environment-variable dumps, host names,
user names, absolute working directories, and Cargo target-cache paths. The
configured `test_command` is included verbatim for reproducibility, so avoid
embedding passwords or tokens in that command and review reports before sharing
them publicly. Toolchain versions are queried via `rustc --version` and
`cargo --version`; failures to query either tool do not fail a mutation run.

## Compatibility policy

Version 1 introduces an envelope around the previous unversioned arrays. Existing
consumers must read `.mutants` for `list` and `.results` for `test` instead of
iterating the root array. Historical arrays have no schema version; no automatic
migration is provided.

Increment `schema_version` for incompatible changes, including removal or renaming
of fields, changes to field types or meanings, changes to the envelope, and changes
to the set or meaning of outcome labels. Adding optional fields may keep the same
version: consumers must ignore unknown fields and check the version before reading
a report. JSON whitespace and object key ordering are not part of the contract.
New operator IDs may be added without a schema bump; existing IDs must never be
repurposed. Report values and the number of discovered mutants can change as
recognizers improve without changing the schema.

## Field nullability, optionality, and zero-value semantics

To enable robust client-side deserialization, the following field guarantees apply to schema version 1:

| Field | Location | Presence | Type | Semantics & Nullability |
| --- | --- | --- | --- | --- |
| `schema_version` | Root | Required | Integer | Always positive integer (`1`). Never `null` or omitted. |
| `mutants` | `list --json` root | Required | Array | Array of mutant objects. Present and empty `[]` when no mutants are discovered; never `null` or omitted. |
| `results` | `test --json` root | Required | Array | Array of test result objects. Present and empty `[]` when no mutants are tested; never `null` or omitted. |
| `metadata` | `test --json` root | Required | Object | Present for all successful test runs, including zero-mutant runs. |
| `metadata.rustc_version` | `metadata` | Present | String or `null` | Non-empty string when `rustc --version` succeeds; `null` if the binary is missing or query fails. Never omitted. |
| `metadata.cargo_version` | `metadata` | Present | String or `null` | Non-empty string when `cargo --version` succeeds; `null` if the binary is missing or query fails. Never omitted. |
| `metadata.test_command` | `metadata` | Required | String | Configured test command after environment-secret redaction. Never `null`. |
| `metadata.compile_command` | `metadata` | Optional | String | Explicit `--compile-command` gate after environment-secret redaction. Omitted when no explicit gate was given and inference was used. |
| `metadata.compile_timeout_seconds` | `metadata` | Required | Integer | Non-negative effective compilation timeout in seconds. Never `null`. |
| `metadata.test_timeout_seconds` | `metadata` | Required | Integer | Non-negative effective test execution timeout in seconds. Never `null`. |
| `metadata.operator_filter` | `metadata` | Required for test; conditional for list | String or `null` | Active `--operator` filter, or `null` when unset. |
| `metadata.file_filter` | `metadata` | Required for test; conditional for list | String or `null` | Active `--file` suffix filter, or `null` when unset. |
| `metadata.function_filter` | `metadata` | Required for test; conditional for list | String or `null` | Active `--function` filter, or `null` when unset. |
| `metadata.file_filters` | `metadata` | Optional | Array of strings | Present only when `--file` was given two or more distinct values; sorted. `file_filter` is then `null`. |
| `metadata.function_filters` | `metadata` | Optional | Array of strings | Present only when `--function` was given two or more distinct values; sorted. `function_filter` is then `null`. |
| `metadata.shard_index` | `metadata` | Required for test; conditional for list | Integer or `null` | One-based active shard index, or `null` when `--shard` is unset. |
| `metadata.shard_total` | `metadata` | Required for test; conditional for list | Integer or `null` | Active shard total, or `null` when `--shard` is unset. |
| `metadata.sampling` | `metadata` | Optional | Object | Present only with `--sample`. See [Sampling fields](#sampling-fields). |
| `suppression` | `test --json` root | Optional | Object | Omitted / absent when no mutants are suppressed. Contains `count` (integer) and `details` (array) when present. |
| `skipped` | `list --json` root | Optional | Object | Present only with `--explain-skipped`. `total` (integer), `counts` (`unsupported_receiver`, `missing_type_evidence`, `unsupported_shape`, all always present), and `candidates`: objects with `file`, `function` (string or `null`), `line`, `column`, `method`, and `reason` (one of the three keys above). No source text. See [troubleshooting](troubleshooting.md#why-was-this-call-not-mutated). |
| `mutant.id` | Mutant object | Required | String | Non-empty deterministic identifier (e.g. `"M0001"`). Never `null`. |
| `mutant.operator` | Mutant object | Required | String | Non-empty operator code (e.g. `"AUTH-001"`). Never `null`. |
| `mutant.file` | Mutant object | Required | String | Project-relative file path using forward slashes. Never `null`. |
| `mutant.function` | Mutant object | Required | String or `null` | Name of enclosing function if discovered; `null` if the mutant is at module or const scope. |
| `mutant.span.line` | Mutant object | Required | Integer | 1-based start line. Never `null`. |
| `mutant.span.column` | Mutant object | Required | Integer | 1-based start column. Never `null`. |
| `mutant.original` | Mutant object | Required | String | Original source code snippet replaced. Never `null`. |
| `mutant.replacement` | Mutant object | Required | String | Mutant replacement code snippet. Never `null`. |
| `mutant.description` | Mutant object | Required | String | Human-readable explanation of the mutation. Never `null`. |
| `outcome` | Result object | Required | String | Enum string: `"KILLED"`, `"SURVIVED"`, `"UNVIABLE"`, or `"TIMEOUT"`. Never `null`. |
| `timeout_phase` | Result object | Optional | String | Present on `TIMEOUT` results only: `"compile"` or `"test"`, naming the phase that exceeded its budget. Absent otherwise. |
| `failure_reason` | Result object | Optional | String | Structured non-secret taxonomy on non-kill outcomes (for example `"compile_failure"` or `"signal"`). Fixed labels; never raw command output or environment secrets. Absent otherwise. |
| `retry` | Result object | Optional | Object | Present only when `--test-retries` actually retried the mutant: `attempts` (integer, total test-phase invocations), `flaky` (boolean, a later attempt passed after a failure), and `inconsistent` (boolean, failed attempts disagreed on their failure classification). |
| `partial` | `test --json` root | Optional | Boolean | `true` when `--fail-fast` stopped the run before every selected mutant executed. Absent for complete runs. |

### Absence vs. Null vs. Empty Array vs. Zero
- **Absent / Omitted**: Used exclusively for optional features that were not triggered (such as `suppression` when zero mutants were suppressed).
- **`null`**: Used only when a property is semantically applicable but unresolvable (e.g., `function: null` for mutations outside function bodies, or toolchain versions when querying fails).
- **Empty Array `[]`**: Used when a collection has zero elements (e.g., `mutants: []` or `results: []`). Collections are never serialized as `null`.
- **Zero `0`**: Used for numeric quantities where zero is meaningful (for example, zero result counts). Timeout CLI limits must be positive and reject zero before execution. Numeric report fields are never serialized as `null`.

### Concrete Example: Zero-Mutant Test Report

When a test run matches no mutants, an empty results array is emitted with complete execution metadata:

```json
{
  "schema_version": 1,
  "results": [],
  "metadata": {
    "rustc_version": "rustc 1.85.0 (4d91de4e4 2025-02-17)",
    "cargo_version": "cargo 1.85.0 (d49bee01b 2025-02-14)",
    "test_command": "cargo test -q",
    "compile_timeout_seconds": 60,
    "test_timeout_seconds": 60
  }
}
```

## Discovery diagnostics

`list --diagnostics json` is opt-in. Stdout keeps the usual text, count, or
`--json` mutant report. Stderr then contains only this document:

```json
{
  "schema_version": 1,
  "diagnostics": [
    {
      "code": "malformed_source",
      "message": "Rust source file could not be parsed and was skipped: src/lib.rs",
      "path": "src/lib.rs"
    },
    {
      "code": "empty_selection",
      "message": "no supported Soroban mutation sites were found in 1 scanned Rust source file(s); this is a valid empty result, not a discovery failure",
      "path": null
    }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `schema_version` | Integer diagnostic schema, currently `1`. |
| `diagnostics` | Deterministically ordered array. Empty when discovery succeeds with matches and no skipped files. |
| `code` | Stable identifier: `malformed_source`, `empty_selection`, `no_source_files`, or `invalid_discovery_input`. |
| `message` | Human-readable explanation. |
| `path` | Project-relative file path when the diagnostic is about one source file, the user-supplied project path for invalid discovery input, otherwise `null`. |

The default `--diagnostics human` mode is unchanged. JSON diagnostics never mix
`error:` / `warning:` / `note:` prose into the JSON stream. Discovery failures
still exit nonzero; empty selections remain successful unless another command
rule fails the run. `list` remains discovery-only and does not modify sources.

## Sampling fields

With `--sample COUNT --sample-seed SEED`, `list` and `test` add `metadata.sampling`. It is absent otherwise.

| Field | Type | Meaning |
| --- | --- | --- |
| `seed` | String | Decimal seed. A string, because some JSON consumers round integers above 2^53. |
| `requested` | Integer | The `--sample` value. |
| `population` | Integer | Mutants left after all filters, before sampling and sharding. |
| `selected` | Integer | Mutants kept by the sample, before sharding. |
| `complete` | Boolean | `true` only when the sample kept the whole population. |

When `complete` is `false`, outcome counts and any score computed from them describe the sample, not full coverage. SARIF output carries the same object at `runs[0].properties.sampling`.

## Timing fields

When `test --timing` is set, `metadata.timing` holds run-level phase durations in milliseconds: `discovery_ms`, `baseline_ms`, `mutant_wall_ms`, `compile_ms`, and `test_ms`. Each result then has `timing` with `total_ms`, and `compile_ms` and `test_ms` when those gates ran. Both fields are absent without the flag, so existing consumers are unaffected. The values vary between runs.

### File-qualified function summaries and build identity

The additive by_file_and_function map groups counts first by normalized
project-relative file and then by qualified function name. The existing
by_function map remains available for consumers that rely on aggregate names.

Test metadata and operators JSON include the tool_version, target_triple and
build_revision. Build revision is null unless SORO_MUTANTS_BUILD_REVISION
is supplied when building. The build identity contains no timestamp.

### Selection metadata and baseline failures

List and test metadata record requested packages, diff base, changed-function
mode and excluded path globs when filtering is active. An empty packages list
means the whole workspace was selected.

With test --json --json-baseline-failure, baseline test failures and
timeouts emit a structured failure object with phase, classification and
exit code or timeout. It contains no mutation results or score, and does
not include raw command output. The command still exits with the normal
baseline-failure status.

### Discovery counts

Project `list --json` reports `discovery_counts`; `test --json` includes the
same fields in `metadata.discovery_counts`. `candidates` counts discovered
mutation candidates before operator, file and function selection; path and
production-only discovery restrictions apply earlier. `selected` is the final
count after filters, changed-file selection, sampling, sharding and suppression.
`directive_suppressed` and `equivalent_suppressed` count suppressions applied
after the initial operator, file and function filters. `filtered_out` is the
remaining number excluded by selection. These fields reconcile as candidates
= filtered_out + directive_suppressed + equivalent_suppressed + selected.

### Cross-format outcome consistency

Text, JSON, Markdown, and HTML describe the same outcome set. The semantic score
uses killed and survived mutants as its denominator; unviable and timed-out
mutants are not counted as kills. SARIF reports surviving mutants as findings,
so its result count can be lower than the total in the other formats.

Fail-fast reports set `partial: true` when execution stops before all selected
mutants run. Markdown and HTML include a visible partial-run notice; SARIF uses
`runs[0].properties.partialRun`; JUnit uses the `partial_run` property; and a
partial CSV adds a `partial_run` column. The GitHub job summary also identifies
partial runs. Complete-run output retains its existing shape.
