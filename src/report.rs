//! Robust serialization entry points for structured reports (JSON, Markdown, HTML).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;

pub const REPORT_SCHEMA_VERSION: u32 = 1;
pub const REPORT_FORMAT_VERSION: u32 = 1;
const TOOL_NAME: &str = "soro-mutants";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportMeta {
    pub tool: String,
    pub tool_version: String,
    pub format_version: u32,
}

impl ReportMeta {
    pub fn current() -> Self {
        Self {
            tool: TOOL_NAME.into(),
            tool_version: env!("CARGO_PKG_VERSION").into(),
            format_version: REPORT_FORMAT_VERSION,
        }
    }

    pub fn text_line(&self) -> String {
        format!(
            "{} {} (report format {})",
            self.tool, self.tool_version, self.format_version
        )
    }

    pub fn markdown_line(&self) -> String {
        format!("_{}_", self.text_line())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReportOutcome {
    Killed,
    Survived,
    Unviable,
    Timeout,
}

impl ReportOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Killed => "KILLED",
            Self::Survived => "SURVIVED",
            Self::Unviable => "UNVIABLE",
            Self::Timeout => "TIMEOUT",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReportSpan {
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReportMutant {
    pub id: String,
    pub operator: String,
    pub file: String,
    pub function: Option<String>,
    pub span: ReportSpan,
    pub original: String,
    pub replacement: String,
    pub description: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReportTiming {
    pub total_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_ms: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReportResult {
    pub mutant: ReportMutant,
    pub outcome: ReportOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<ReportTiming>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReportRunTiming {
    pub discovery_ms: u64,
    pub baseline_ms: u64,
    pub mutant_wall_ms: u64,
    pub compile_ms: u64,
    pub test_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReportMetadata {
    pub rustc_version: Option<String>,
    pub cargo_version: Option<String>,
    pub test_command: String,
    pub compile_timeout_seconds: u64,
    pub test_timeout_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<ReportRunTiming>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutcomeCounts {
    pub generated: usize,
    pub killed: usize,
    pub survived: usize,
    pub unviable: usize,
    pub timeout: usize,
}

impl OutcomeCounts {
    pub fn record(&mut self, outcome: ReportOutcome) {
        self.generated += 1;
        match outcome {
            ReportOutcome::Killed => self.killed += 1,
            ReportOutcome::Survived => self.survived += 1,
            ReportOutcome::Unviable => self.unviable += 1,
            ReportOutcome::Timeout => self.timeout += 1,
        }
    }

    /// Counts every outcome in `results`.
    pub fn tally<R: ReportRecord>(results: &[R]) -> Self {
        let mut counts = Self::default();
        for result in results {
            counts.record(result.outcome());
        }
        counts
    }

    /// Mutants that contribute to the score: killed plus survived.
    pub fn viable(&self) -> usize {
        self.killed + self.survived
    }

    /// Unrounded semantic score in percent, or 0 without viable mutants.
    pub fn score(&self) -> f64 {
        if self.viable() == 0 {
            0.0
        } else {
            100.0 * self.killed as f64 / self.viable() as f64
        }
    }
}

/// Viable mutants are killed or survived; timeouts and unviable mutants
/// never contribute to the score denominator.
#[derive(Clone, Debug, Serialize)]
pub struct ScoreSummary {
    pub viable: usize,
    pub score: Option<f64>,
}

impl From<OutcomeCounts> for ScoreSummary {
    fn from(counts: OutcomeCounts) -> Self {
        let viable = counts.viable();
        Self {
            viable,
            score: (viable > 0).then(|| counts.score()),
        }
    }
}

pub fn operator_scores<R: ReportRecord>(results: &[R]) -> BTreeMap<String, ScoreSummary> {
    summary_by_operator(results)
        .into_iter()
        .map(|(operator, counts)| (operator, counts.into()))
        .collect()
}

/// The view of a result that report summaries need.
///
/// The CLI implements this for its internal result type, which carries byte
/// offsets that are never serialized, so both share one set of summaries.
pub trait ReportRecord {
    fn operator(&self) -> &str;
    /// Project-relative path, as it should appear in the report.
    fn file(&self) -> String;
    fn function(&self) -> Option<&str>;
    fn outcome(&self) -> ReportOutcome;
}

impl ReportRecord for ReportResult {
    fn operator(&self) -> &str {
        &self.mutant.operator
    }

    fn file(&self) -> String {
        self.mutant.file.clone()
    }

    fn function(&self) -> Option<&str> {
        self.mutant.function.as_deref()
    }

    fn outcome(&self) -> ReportOutcome {
        self.outcome
    }
}

pub fn summary_by_operator<R: ReportRecord>(results: &[R]) -> BTreeMap<String, OutcomeCounts> {
    let mut map: BTreeMap<String, OutcomeCounts> = BTreeMap::new();
    for r in results {
        map.entry(r.operator().to_owned())
            .or_default()
            .record(r.outcome());
    }
    map
}

pub fn summary_by_file<R: ReportRecord>(results: &[R]) -> BTreeMap<String, OutcomeCounts> {
    let mut map: BTreeMap<String, OutcomeCounts> = BTreeMap::new();
    for r in results {
        map.entry(r.file()).or_default().record(r.outcome());
    }
    map
}

pub fn summary_by_function<R: ReportRecord>(results: &[R]) -> BTreeMap<String, OutcomeCounts> {
    let mut map: BTreeMap<String, OutcomeCounts> = BTreeMap::new();
    for r in results {
        if let Some(func) = r.function() {
            map.entry(func.to_owned()).or_default().record(r.outcome());
        }
    }
    map
}

/// Equivalence-suppression block shared by the list and test envelopes.
#[derive(Serialize)]
pub struct JsonSuppression<'a, D> {
    pub count: usize,
    pub details: &'a [D],
}

/// The `list --json` envelope.
#[derive(Serialize)]
pub struct JsonListReport<'a, Mutant, Metadata, Suppressed> {
    pub schema_version: u32,
    pub mutants: &'a [Mutant],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Metadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suppression: Option<JsonSuppression<'a, Suppressed>>,
}

/// The `test --json` envelope. Field order is the serialized order.
#[derive(Serialize)]
pub struct JsonTestReport<'a, Record = ReportResult, Metadata = ReportMetadata, Suppressed = ()> {
    pub schema_version: u32,
    pub results: &'a [Record],
    pub score_summary: ScoreSummary,
    pub operator_scores: BTreeMap<String, ScoreSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<&'a Metadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suppression: Option<JsonSuppression<'a, Suppressed>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_operator: Option<BTreeMap<String, OutcomeCounts>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_file: Option<BTreeMap<String, OutcomeCounts>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_function: Option<BTreeMap<String, OutcomeCounts>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DeJsonTestReport {
    pub schema_version: u32,
    pub results: Vec<ReportResult>,
    pub metadata: Option<ReportMetadata>,
    #[serde(default)]
    pub by_operator: Option<BTreeMap<String, OutcomeCounts>>,
    #[serde(default)]
    pub by_file: Option<BTreeMap<String, OutcomeCounts>>,
    #[serde(default)]
    pub by_function: Option<BTreeMap<String, OutcomeCounts>>,
}

pub fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

pub fn escape_markdown_table_cell(input: &str) -> String {
    input
        .replace('|', "\\|")
        .replace('\n', " ")
        .replace('\r', "")
}

pub fn serialize_json(
    results: &[ReportResult],
    metadata: Option<&ReportMetadata>,
) -> Result<String, String> {
    let report: JsonTestReport<'_> = JsonTestReport {
        schema_version: REPORT_SCHEMA_VERSION,
        results,
        score_summary: OutcomeCounts::tally(results).into(),
        operator_scores: operator_scores(results),
        metadata,
        suppression: None,
        by_operator: None,
        by_file: None,
        by_function: None,
    };
    serde_json::to_string_pretty(&report).map_err(|e| format!("JSON serialization error: {e}"))
}

pub fn serialize_json_with_breakdowns(
    results: &[ReportResult],
    metadata: Option<&ReportMetadata>,
) -> Result<String, String> {
    let report: JsonTestReport<'_> = JsonTestReport {
        schema_version: REPORT_SCHEMA_VERSION,
        results,
        score_summary: OutcomeCounts::tally(results).into(),
        operator_scores: operator_scores(results),
        metadata,
        suppression: None,
        by_operator: Some(summary_by_operator(results)),
        by_file: Some(summary_by_file(results)),
        by_function: Some(summary_by_function(results)),
    };
    serde_json::to_string_pretty(&report).map_err(|e| format!("JSON serialization error: {e}"))
}

pub fn serialize_markdown(results: &[ReportResult]) -> Result<String, String> {
    let mut out = String::new();
    let counts = OutcomeCounts::tally(results);
    let (score, viable) = (counts.score(), counts.viable());
    let OutcomeCounts {
        killed,
        survived,
        unviable,
        timeout,
        ..
    } = counts;

    writeln!(out, "# Soro Mutants Report\n").map_err(|e| e.to_string())?;
    writeln!(out, "| Metric | Count |").map_err(|e| e.to_string())?;
    writeln!(out, "| --- | ---: |").map_err(|e| e.to_string())?;
    for (name, count) in [
        ("Generated", results.len()),
        ("Killed", killed),
        ("Survived", survived),
        ("Unviable", unviable),
        ("Timeout", timeout),
    ] {
        writeln!(out, "| {name} | {count} |").map_err(|e| e.to_string())?;
    }

    writeln!(
        out,
        "\n**Semantic score: {score:.1}%** ({killed}/{viable} viable mutants killed).\n"
    )
    .map_err(|e| e.to_string())?;

    for (heading, label, count) in [
        ("Survived", "SURVIVED", survived),
        ("Killed", "KILLED", killed),
        ("Unviable", "UNVIABLE", unviable),
        ("Timeout", "TIMEOUT", timeout),
    ] {
        writeln!(out, "## {heading} ({count})\n").map_err(|e| e.to_string())?;
        if count == 0 {
            writeln!(out, "_None._\n").map_err(|e| e.to_string())?;
            continue;
        }
        for result in results.iter().filter(|r| r.outcome.as_str() == label) {
            let m = &result.mutant;
            writeln!(
                out,
                "- **{}** `{}` ({}:{}) — `{}`",
                escape_markdown_table_cell(&m.id),
                escape_markdown_table_cell(&m.operator),
                escape_markdown_table_cell(&m.file),
                m.span.line,
                escape_markdown_table_cell(m.function.as_deref().unwrap_or("unknown"))
            )
            .map_err(|e| e.to_string())?;
            writeln!(
                out,
                "  - Description: {}",
                escape_markdown_table_cell(&m.description)
            )
            .map_err(|e| e.to_string())?;
        }
        writeln!(out).map_err(|e| e.to_string())?;
    }

    Ok(out)
}

pub fn serialize_html(results: &[ReportResult]) -> Result<String, String> {
    let mut out = String::new();
    let score = OutcomeCounts::tally(results).score();

    writeln!(
        out,
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Soro Mutants Report</title>
</head>
<body>
<h1>Soro Mutants Report</h1>
<section><h2>Summary</h2>
<p>Semantic score: {score:.1}%</p>
</section>
<section><h2>Mutant details</h2>"#
    )
    .map_err(|e| e.to_string())?;

    for r in results {
        let m = &r.mutant;
        writeln!(
            out,
            "<article><h3>{} &mdash; {} &mdash; {}</h3><small>{}:{} (function: {})</small><p>{}</p><pre><code>{}</code></pre></article>",
            escape_html(&m.id),
            escape_html(&m.operator),
            escape_html(r.outcome.as_str()),
            escape_html(&m.file),
            m.span.line,
            escape_html(m.function.as_deref().unwrap_or("unknown")),
            escape_html(&m.description),
            escape_html(&m.replacement)
        )
        .map_err(|e| e.to_string())?;
    }

    writeln!(out, "</section></body></html>").map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn fuzz_serialize_all_reports(results: &[ReportResult]) {
    let _ = serialize_json(results, None);
    let _ = serialize_json_with_breakdowns(results, None);
    let _ = serialize_markdown(results);
    let _ = serialize_html(results);
}

#[cfg(test)]
mod scalability_tests {
    use super::*;

    fn synthetic_results(count: usize) -> Vec<ReportResult> {
        (0..count)
            .map(|index| ReportResult {
                mutant: ReportMutant {
                    id: format!("AUTH-001-{index:05}"),
                    operator: "AUTH-001".into(),
                    file: format!("src/contract_{:03}.rs", index % 100),
                    function: Some(format!("function_{}", index % 250)),
                    span: ReportSpan {
                        line: index + 1,
                        column: 1,
                    },
                    original: "admin.require_auth()".into(),
                    replacement: "()".into(),
                    description: "synthetic scalability mutant".into(),
                },
                outcome: match index % 4 {
                    0 => ReportOutcome::Killed,
                    1 => ReportOutcome::Survived,
                    2 => ReportOutcome::Unviable,
                    _ => ReportOutcome::Timeout,
                },
                timing: None,
            })
            .collect()
    }

    #[test]
    fn tally_scores_viable_outcomes_only() {
        let counts = OutcomeCounts::tally(&synthetic_results(8));
        assert_eq!(counts.generated, 8);
        assert_eq!(counts.viable(), 4);
        assert_eq!(counts.score(), 50.0);
        assert_eq!(OutcomeCounts::default().score(), 0.0);
    }

    #[test]
    fn scores_exclude_nonviable_outcomes_and_are_null_for_empty_groups() {
        let records = synthetic_results(4);
        let scores = operator_scores(&records);
        assert_eq!(scores["AUTH-001"].viable, 2);
        assert_eq!(scores["AUTH-001"].score, Some(50.0));
        let empty: ScoreSummary = OutcomeCounts::default().into();
        assert_eq!(empty.viable, 0);
        assert_eq!(empty.score, None);
        let mut nonviable = OutcomeCounts::default();
        nonviable.record(ReportOutcome::Timeout);
        assert_eq!(ScoreSummary::from(nonviable).score, None);
    }

    #[test]
    fn human_report_metadata_is_deterministic() {
        let meta = ReportMeta::current();
        assert_eq!(meta.text_line(), ReportMeta::current().text_line());
        assert_eq!(
            meta.text_line(),
            format!(
                "soro-mutants {} (report format {})",
                env!("CARGO_PKG_VERSION"),
                REPORT_FORMAT_VERSION
            )
        );
        assert_eq!(meta.markdown_line(), format!("_{}_", meta.text_line()));
    }

    #[test]
    fn five_thousand_results_serialize_deterministically_across_report_formats() {
        let results = synthetic_results(5_000);
        let first_json = serialize_json_with_breakdowns(&results, None).unwrap();
        let second_json = serialize_json_with_breakdowns(&results, None).unwrap();
        assert_eq!(first_json, second_json);
        assert!(first_json.len() < 12 * 1024 * 1024);

        let first_markdown = serialize_markdown(&results).unwrap();
        let second_markdown = serialize_markdown(&results).unwrap();
        assert_eq!(first_markdown, second_markdown);
        assert!(first_markdown.len() < 8 * 1024 * 1024);

        let first_html = serialize_html(&results).unwrap();
        let second_html = serialize_html(&results).unwrap();
        assert_eq!(first_html, second_html);
        assert!(first_html.len() < 12 * 1024 * 1024);
    }
}
