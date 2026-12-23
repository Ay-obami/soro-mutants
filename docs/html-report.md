# Standalone HTML reporting

Use `cargo soro-mutants test PATH --html` to generate a single self-contained, offline HTML report with inline CSS, no `<script>` tags, and no external network assets. `--html` is mutually exclusive with `--json`, `--markdown`, `--sarif`, `--csv`, and `--junit`.

## Summary and outcome semantics

The report preserves the summary table (`Generated`, `Killed`, `Survived`, `Unviable`, `Timeout`), semantic mutation score (`killed / (killed + survived)`, or `0.0%` when no viable mutants exist), and per-operator breakdown table. `UNVIABLE` and `TIMEOUT` are never counted as `KILLED`.

## Accessible offline filters

When at least one mutant is present, the report renders native HTML filter controls inside `<form class="filters" aria-label="Filter mutants">`:

- **Outcome filter**: `<fieldset>` with `<legend>Filter by outcome</legend>` and radio buttons for `All outcomes`, `KILLED`, `SURVIVED`, `UNVIABLE`, and `TIMEOUT` (with static counts).
- **Operator filter**: `<fieldset>` with `<legend>Filter by operator</legend>` and radio buttons for `All operators` and each discovered operator (with static counts).
- **Keyboard and screen-reader support**: native radio groups support `Tab` navigation between groups and arrow keys within each group, with visible `:focus-visible` outlines.
- **Visible total and filtered counts**: a status line (`role="status" aria-live="polite"`) displays both the visible total mutant count and a filtered count rendered as accessible text that reflects the currently displayed mutants without JavaScript.
- **Selector safety**: CSS filtering matches numeric `data-op-idx` attributes so untrusted operator strings cannot inject CSS selectors or HTML markup.

## Expandable inline original-vs-mutant diff

Each mutant card includes a collapsed native `<details class="mutant-diff">` disclosure with `<summary>Original vs. mutant diff</summary>`:

- Supports keyboard expand/collapse (`Enter` / `Space`) and native screen-reader expansion state with zero JavaScript.
- Displays an inline diff that emphasizes the changed span using `<del class="diff-del">` (strikethrough) and `<ins class="diff-ins">` (underline), keeping unchanged UTF-8 prefix and suffix context in `<span class="diff-ctx">`.
- Also retains full escaped `Original` and `Replacement` `<pre><code>` blocks inside the disclosure.
- Every untrusted field (source snippets, operator IDs, locations, function names, and descriptions) is HTML-escaped so hostile source HTML renders strictly as text.

## Empty runs

Empty successful runs emit a valid HTML page containing zero counts, a `0.0%` semantic score, and `No matching mutants.`.
