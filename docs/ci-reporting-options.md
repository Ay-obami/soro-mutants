# CI reporting options

Use `--markdown-survivor-limit COUNT` with `--markdown` or `--github-summary` to cap listed survivors. Totals remain exact and the report states how many rows were omitted.

Use `--github-annotations --annotation-level notice|warning|error` and optionally `--annotation-limit COUNT` to control annotations. Duplicate semantic mutations are emitted once; distinct edits are preserved. The cap does not change the main report.

Use `--source-link-base https://github.com/OWNER/REPO/blob/FULL_COMMIT_SHA` with Markdown or a GitHub summary to link to immutable source. The commit must be a full 40-character hexadecimal SHA. Source paths are percent-encoded; default links remain local.
