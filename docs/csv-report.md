# CSV result table reporting

Use `cargo soro-mutants test PATH --csv` to emit an RFC 4180 CSV table of mutation results for offline analysis. `--csv` is mutually exclusive with `--json`, `--markdown`, `--html`, `--sarif`, and `--junit`. Existing report formats are unchanged.

## Output contract

The header row is always emitted with CRLF (`\r\n`) line endings:

```text
fingerprint,id,operator,file,line,column,end_line,end_column,location,function,outcome,description,original,replacement
```

| Column | Description |
| --- | --- |
| `fingerprint` | Position-dependent; not the value `--fingerprint` takes (see [mutant replay](mutant-replay.md)). Deterministic 16-character lowercase hex FNV-1a hash of operator, normalized path, span, original snippet, and replacement snippet (independent of sequential `id`). |
| `id` | Sequential mutant ID (e.g. `M0001`). |
| `operator` | Semantic operator ID (e.g. `AUTH-001`). |
| `file` | Project-relative path using forward slashes. |
| `line`, `column`, `end_line`, `end_column` | 1-based source span coordinates. |
| `location` | Human-readable source location (`path:line` for single-line spans or `path:line:col-end_line:end_col` for multi-line spans). |
| `function` | Enclosing function name, or empty when outside a function body. |
| `outcome` | Exact classification: `KILLED`, `SURVIVED`, `UNVIABLE`, or `TIMEOUT`. Infrastructure outcomes (`UNVIABLE`, `TIMEOUT`) are never counted as kills. |
| `description` | Human-readable description of the mutation. |
| `original` | Exact original source snippet. |
| `replacement` | Exact mutant replacement snippet. |

## Quoting, ordering, and empty runs

- Fields containing `,`, `"`, `\n`, or `\r` (including multi-line edits) are quoted with double quotes, and embedded `"` characters are doubled (`""`) per RFC 4180.
- Rows are terminated with `\r\n` and sorted deterministically by normalized file path, span, operator ID, mutant ID, and fingerprint.
- Empty successful runs emit the header row followed by `\r\n`.
- Source snippets are preserved verbatim rather than spreadsheet-formula-sanitized; when opening CSV exports from untrusted repositories in spreadsheet software, import columns as plain text.

## Example

```sh
cargo soro-mutants test . --csv --output soro-mutants.csv
```
