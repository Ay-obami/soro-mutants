# Compile-time custom operator registry

Soro Mutants exposes an opt-in, versioned extension boundary at
`cargo_soro_mutants::extension::v1`.

An extension implements `SemanticOperator`, receives immutable
`OperatorContext` and the parsed `syn::File`, and returns byte-range
`MutationCandidate` edits. The boundary validates operator IDs, source
parsing, ranges, and UTF-8 boundaries.

`OperatorRegistry::register` explicitly links an operator into an embedding
program. Empty/invalid IDs and duplicate registrations return errors.
`OperatorRegistry::discover` runs the registered operators and returns a
`DiscoveryReport`. Operator names are sorted; candidates are ordered by
byte range, operator, replacement, and description. The existing standalone
`discover(&operator, source, file)` entry point remains available.

## Alternate executable

`examples/custom_operator.rs` is a separate executable registering
`CUSTOM-001` at compile time. Its educational boolean operator uses the
AST, so comments, strings, and identifiers containing `true` are ignored.
It converts Unicode character columns to UTF-8 byte offsets.

Reproduce discovery and reporting with:

```bash
cargo run --locked --example custom_operator -- examples/fixtures/boolean.rs
cargo run --locked --example custom_operator -- examples/fixtures/boolean.rs --json
cargo test --locked --example custom_operator
cargo test --locked --test extension_api
```

Expected: the text report contains one `CUSTOM-001` edit and
`1 custom mutation(s)`. The JSON report has `operators: ["CUSTOM-001"]`
and one mutation with `original: "true"`, `replacement: "false"`,
validated `start_byte`/`end_byte`, and the operator ID. The example
tests cover JSON reporting, Unicode, negative lexical cases, and false-only
source. Registry tests cover failures, invalid/duplicate IDs, and ordering.

The alternate executable reads one Rust source file and reports candidates;
it does not edit that file or execute mutants. Its JSON discovery report
(`format_version: 1`) is a distinct extension format, not the stock CLI
execution-report schema, and contains no outcome classifications.

The stock `cargo soro-mutants` executable, its 27 built-in operators,
filters, mutation semantics, and report schemas are unchanged. The example
is not a production Soroban semantic operator.

## Failure isolation

Extensions receive no mutable baseline or runner-outcome state. If any
operator returns an error or invalid edit, registry discovery returns an error
instead of a partial report. Discovery errors are never presented as
`KILLED` or `SURVIVED` evidence.

## Versioning and trust

The API lives under `extension::v1`. Additive changes can remain in v1;
breaking changes need a new module. Internal CLI mutant/outcome types stay
private.

Custom operators are trusted native Rust code selected when compiling the
embedding executable. There is no dynamic native-library loading, downloaded
operator code, remote execution, or plugin marketplace.
