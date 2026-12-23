# Stable semantic discovery: overlap, Unicode, and local SDK re-exports

These guarantees apply to both `list` and `test` for built-in semantic
operators. They do not introduce higher-order mutants or change the meanings
of AUTH, EVENT, TTL, TOKEN, CALL, or STORAGE operators.

## Overlapping source ranges (#89)

A mutant replaces one contiguous source span per run. Candidate discovery is
sorted by project-relative file, starting byte offset, operator ID, replacement,
end offset, original source, function and description. Within a single
operator, the first recognized range wins against an intersecting range
with different boundaries. Subsequent contained or partially overlapping
ranges from that operator are suppressed with reason `overlapping source span`.
Ranges that only touch at a boundary do not overlap.

Mutants from **different semantic operator IDs** are also independent: for
example, TTL-001 removes an `extend_ttl()` call, while TTL-002 mutates its
threshold argument. Both remain discoverable despite overlapping spans,
preserving established operator behavior. Mutants with an **identical start
and end offset** but distinct replacements are likewise valid alternatives
because they execute in separate test runs.
Unchanged replacements are suppressed as `unchanged replacement`, and
identical file/range/source/replacement edits as `duplicate source edit`.

For example, a recognized local helper call
`authorize(&admin)` can produce one edit replacing the whole call and
another editing only `&admin`. When those ranges conflict, only the
deterministically preferred range for that operator survives. No conflicting
partial ranges from a single operator reach the normal mutant list. Suppression reasons use the existing summary
output and optional JSON `suppression.details` field; the report schema and
result statuses are unchanged. Mutant IDs are generated **after** suppression,
in stable `M0001`, `M0002`, ... order.

## UTF-8 safe source edits and positions (#90)

Mutation offsets are **UTF-8 byte offsets**, checked against valid character
boundaries before slicing. Bytes outside the selected span, including
whitespace, indentation, CRLF, and Unicode content, are unchanged.

For example:

```rust
// 🦀 Preserve this comment.
fn guard(user: Address) {
    let café = "日本語";
    user.require_auth();
}
```

An AUTH-001 replacement changes only `user.require_auth()` to `()`.
The comment, non-ASCII identifier, and multi-byte string are preserved exactly.
Source reports use 1-based **line and UTF-8 byte column** coordinates.
Columns count UTF-8 bytes, so columns after a non-ASCII character are larger
than their Unicode character index. Invalid spans (including those splitting
a multi-byte character) cannot be applied. Supported Rust mutations are
reparsed in regression tests.

Non-UTF-8 source and changes to output encoding are out of scope.

## Explicit local SDK re-exports (#98)

Only public, explicit `pub use` declarations directly naming these SDK
items are recognized inside the current parsed Rust file, inline modules, and unambiguous directly declared sibling module files:

- `soroban_sdk::Address`, including `as` renames.
- `soroban_sdk::Env`, including `as` renames.
- `soroban_sdk::token::Client`, including `as` renames.

Example:

```rust
pub use soroban_sdk::{Address as Account, Env as HostEnv};

fn authorize(_env: HostEnv, user: Account) {
    user.require_auth();
}
```

The explicit alias `Account` is treated as an SDK `Address` in the
existing AUTH recognizers. Qualified references into a local inline module
also work, for example
`mod sdk { pub use soroban_sdk::Address as Account; }` followed by
`crate::sdk::Account`.

The following are **not** inferred: `pub use soroban_sdk::*`,
`pub use third_party::Address as Account`, transitive imports through
other crates, transitive cross-file re-export chains, `#[path]` module declarations, macro expansion, generic aliases, and unresolved `type` aliases. Direct non-generic aliases and finite chains rooted in explicitly qualified SDK types are recognized. If both `module.rs` and `module/mod.rs` exist, neither is inferred. Files outside the project root are not read. Module-scoped declarations do not leak into sibling modules.
Unsupported forms are ignored rather than guessed; a simple name that was
already supported by existing built-in recognizers is otherwise unchanged.

Run the regression tests with `cargo test --all`, and inspect the example
fixture in `fixtures/equivalence-semantic-edge-cases/src/lib.rs`.


## Independently labeled discovery corpus

`fixtures/discovery-quality/corpus.json` is a separate source-pattern
corpus, not a copy of the weak/strong contract fixtures and not generated
from recognizer output. Each manually authored case has an explicit family,
positive/negative label, unique source-span pattern, and rationale. The
labels follow the documented operator contracts; they are reviewable
reference annotations, not a claim of external annotation review.

The initial corpus has **24 cases**: two positive patterns and two negative
boundaries for each representative family below. Positive variants include
direct, qualified, inline, and multiline syntax. Negative variants cover
unrelated receiver types and method spellings inside strings.

| Family | Scoped operator | Positive cases | Negative cases |
| --- | --- | ---: | ---: |
| AUTH | AUTH-001 | 2 | 2 |
| CALL | CALL-001 | 2 | 2 |
| EVENT | EVENT-001 | 2 | 2 |
| STORAGE | STORAGE-001 | 2 | 2 |
| TOKEN | TOKEN-001 | 2 | 2 |
| TTL | TTL-001 | 2 | 2 |

This is a bounded benchmark of six representative IDs, **not** an exhaustive
measurement of all 23 operators. Other IDs emitted by the CLI are excluded
from its scope. Source is parsed/discovered without compiling the snippets
or requiring an SDK dependency in the temporary projects.

### Measurement definitions

The unit is a labeled source location for the scoped operator, identified
by UTF-8 byte range. Alternate replacements for the same range are one
discovery prediction, so STORAGE-001's two alternative classes do not count
twice.

- **TP**: a positive labeled range is discovered by the scoped operator.
- **FN**: a positive labeled range is not discovered.
- **FP**: a negative labeled range is discovered, or an extra, unannotated
  range is discovered in a case.
- **TN**: the negative labeled range is not discovered.
- **Precision** = TP / (TP + FP).
- **Recall** = TP / (TP + FN).

Zero denominators produce JSON `null` and human-readable `n/a`,
not a perfect score. Counts are aggregated per family before computing ratios.
Every discovered range is checked against the CLI's original-source text.

### Reproduction and expected reference output

```bash
cargo test --locked --test semantic_discovery_quality -- --nocapture
```

The test runs the actual discovery CLI, prints a per-family count/ratio
table and a deterministic JSON report, then asserts agreement with the
reference annotations. It prints measurements before asserting, retaining
actual evidence when a regression causes a failure. Separate scoring tests
cover false positives, missed patterns, extra locations, and empty denominators.

The following are **expected reference values to validate**, not locally
observed benchmark results for this change:

| Family | TP | FP | FN | TN | Expected precision | Expected recall |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| AUTH | 2 | 0 | 0 | 2 | 1.000 | 1.000 |
| CALL | 2 | 0 | 0 | 2 | 1.000 | 1.000 |
| EVENT | 2 | 0 | 0 | 2 | 1.000 | 1.000 |
| STORAGE | 2 | 0 | 0 | 2 | 1.000 | 1.000 |
| TOKEN | 2 | 0 | 0 | 2 | 1.000 | 1.000 |
| TTL | 2 | 0 | 0 | 2 | 1.000 | 1.000 |

Report the actual command output and revision when publishing measurements.
Do not present this expected-output table as an executed experiment.

### Unsupported and unmeasured cases

The manifest records limits for every family:

- AUTH: macro-generated calls and unresolved cross-crate receiver types.
- CALL: computed dependency addresses and indirect wrapper calls.
- EVENT: typed contract events, which belong to EVENT-002.
- STORAGE: storage handles returned by arbitrary helpers.
- TOKEN: custom token wrappers and transfer_from recognition.
- TTL: interprocedural storage aliases and numeric lifetime-policy correctness.

These forms are outside this corpus, not labeled negative merely because
discovery cannot resolve them. No recall claim applies to unsupported forms,
other operator IDs, or arbitrary real-world projects. Adding support requires
new independently justified labels, rather than copying current predictions
into the expected data.

This benchmark measures **discovery precision and recall** only. It does not
measure runtime mutation detection, test-suite adequacy, exploitability, or
vulnerabilities. A surviving mutant remains a test-sensitivity signal.
