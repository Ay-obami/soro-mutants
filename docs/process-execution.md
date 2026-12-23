# Test-process execution

Soro Mutants runs the clean baseline and every mutant command with the same execution contract.

## Working directory

The baseline command runs from the canonical target project root, or from
`PATH/--test-dir` when `--test-dir` is supplied. Mutant commands run from
the equivalent path inside that mutant's copied scratch worktree. Relative
paths in the user command therefore resolve against the same project-relative
directory for the baseline and mutants.

This applies whether the CLI input `PATH` was absolute or relative. Soro
Mutants canonicalizes the project before execution.

Example:

```bash
cargo soro-mutants test ./contract \
  --test-dir integration \
  --test-command 'test "$(cat config.txt)" = staging'
```

Both the clean baseline and each mutant read
`integration/config.txt` from their respective project copies.

## Failure classification

A failed baseline is classified before any mutant executes:

- `compile_failure`: Cargo reported that the target could not compile.
- `test_failure`: the command ran but returned a non-zero test/command status.
- `command_not_found`: the shell could not find the requested command.
- `spawn_failure`: Soro Mutants could not start the command shell itself.
- `signal`: the process was terminated by a signal instead of exiting with a status code.
- `timeout`: the baseline exceeded the effective test timeout.

Baseline failures continue to use exit code **3**. The diagnostic includes the
effective command, execution directory, exit code when available, and bounded
stdout/stderr excerpts. Secret-shaped values are passed through the existing
diagnostic redaction before printing. No JSON or mutation results are created
for a failed baseline.

Launch failures during mutant execution are fatal runner errors rather than
being counted as `KILLED`, because no meaningful test result exists.

Signal deaths are infrastructure failures too: a test process killed by a
signal is recorded per mutant as `UNVIABLE` with the structured, non-secret
`failure_reason` `signal`, never as `KILLED`. Other non-kill outcomes record
their structured reason the same way (for example `compile_failure` on a
failed compile gate), and the label vocabulary is fixed — raw command output
and environment-derived secrets are never copied into result metadata.

## Output bounds

Soro Mutants drains child stdout and stderr continuously to avoid pipe
deadlocks, but retains at most 8 KiB from each stream for diagnostics. This
keeps baseline-failure messages bounded even when a command is very noisy.

## Failure log artifacts (opt-in)

`--failure-log-dir <dir>` writes bounded (8 KiB per stream), secret-redacted
stdout/stderr logs for failed or timed-out phases: `baseline-test.log` for a
failed baseline and `<mutant-id>-compile.log` / `<mutant-id>-test.log` for
mutant phases. Passed phases write nothing, and without the flag no directory
is created and behaviour is unchanged. Relative paths resolve against the
current directory. The directory must not be the project root or one of its
parents and must not be reached through a symbolic link; a
`.soro-mutants-failure-logs` marker identifies it as managed, and existing
contents are never deleted. Mutant IDs are reduced to a single safe file-name
component so a log can never escape the directory.

## Timeout cleanup

On Unix, each test shell is placed in its own process group. On timeout Soro
Mutants sends `TERM` to that group, waits for a short bounded grace period,
then sends `KILL` if the group is still running. This covers descendants that
remain in the spawned process group.

On Windows and other non-Unix platforms, the standard-library fallback
terminates the immediate spawned child. Descendants that detach into a
separate process tree may require operating-system-specific cleanup outside
Soro Mutants. Processes not started by Soro Mutants are never targeted.

## Threat model: untrusted repositories

The scratch copy is a mutation-worktree isolation mechanism, **not a security sandbox**.
The baseline runs in the original project; build scripts, proc macros, dependency
installation, configured test commands and tests can execute arbitrary code with
the invoking user's privileges. They may read or write other host files, access
environment credentials, reach the network, or create subprocesses beyond the
runner's cleanup boundary. No network, filesystem, process or credential isolation
is implied by the scratch copy or a separate Cargo target directory.

Only run trusted projects on a workstation. For an untrusted contract use a
disposable virtual machine or container with no host credentials, restricted
mounts and network access, a non-privileged user, and externally enforced resource
limits. Populate dependencies before disabling network access; destroy the
environment afterward. Review dependency/build scripts and test commands before
execution. Do not treat Cargo offline mode as a network sandbox.
