# Project config file

A project can keep its reusable selection and runner defaults in a versioned
JSON file instead of repeating them on every command line.

## Where it is read from

| Situation | Behavior |
|---|---|
| `soro-mutants.json` exists in the project root (`PATH`) | Used automatically by `list` and `test`. |
| `--config FILE` | Use `FILE` instead. A missing file is an error. |
| `--no-config` | Ignore any config file, including a broken one. Cannot be combined with `--config`. |
| Neither exists | Nothing changes. |

Other subcommands never read the file.

## Schema (version 1)

```json
{
  "version": 1,
  "package": ["vault"],
  "operator": "AUTH-001",
  "exclude_path": ["generated/**"],
  "include_path": ["contracts/**"],
  "file": "lib.rs",
  "function": "withdraw",
  "runner": "nextest",
  "timeout": "120s",
  "jobs": 4
}
```

- `version` is required and must be `1`.
- Every other key is optional and means the same as the CLI option of the same
  name (`--package`, `--operator`, `--exclude-path`, `--include-path`, `--file`,
  `--function`, `--runner`, `--timeout`, `--jobs`).
- `runner`, `timeout`, and `jobs` apply to `test` only; `list` ignores them.
- **Unknown keys are an error**, as are an unknown `operator`, a `runner` other
  than `cargo-test` or `nextest`, and an unsupported `version`.

## Precedence

An option given on the command line replaces the config value for that option
(it is not merged). Options the command line does not set come from the config,
and anything left unset uses the built-in default.

## What the file cannot do

The file is data only. `test_command` is rejected with an error, so a
checked-in config can never make `cargo soro-mutants` run a command you did not
type. Pass `--test-command` explicitly.

## Notes and limitations

- Config values are expanded into ordinary command-line options before
  parsing, so they are validated exactly like typed options.
- Discovery order and mutant IDs are unaffected by where an option came from;
  `list` and `--count-only` stay read-only.
- Relative `--config` paths are resolved from the current directory.
