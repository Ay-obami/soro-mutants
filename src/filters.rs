//! Structured parsers and validators for CLI filters.
//!
//! Handles operator, glob exclusion, shard, file, and function filters with
//! deterministic error reporting and fuzz-safe panic-free guarantees.

use globset::{Glob, GlobBuilder};
use std::fmt;
use std::str::FromStr;

/// Built-in operator IDs, re-exported from the authoritative registry.
pub use crate::operators::BUILTIN_OPERATOR_IDS as KNOWN_OPERATOR_IDS;

/// Maximum edit distance treated as a close operator-ID match.
const OPERATOR_SUGGESTION_DISTANCE: usize = 2;
/// Inputs longer than this skip nearest-match scoring and fall back to the full ID list.
const OPERATOR_SUGGESTION_INPUT_LIMIT: usize = 64;

/// Structured error returned when CLI filter parsing fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterParseError {
    /// The specified operator ID is not recognized.
    UnknownOperator {
        requested: String,
        suggestions: Vec<&'static str>,
        valid: Vec<&'static str>,
    },
    /// The exclusion glob is malformed or invalid.
    InvalidExcludeGlob { glob: String, details: String },
    /// The shard specifier is malformed or out of bounds.
    InvalidShard { input: String, reason: String },
    /// The file filter path contains invalid or pathological characters.
    InvalidFileFilter { input: String, reason: String },
    /// The function filter identifier is malformed.
    InvalidFunctionFilter { input: String, reason: String },
}

impl fmt::Display for FilterParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOperator {
                requested,
                suggestions,
                valid,
            } => {
                if suggestions.is_empty() {
                    let list = valid.join(", ");
                    write!(
                        f,
                        "unknown operator ID {requested:?} is not recognized; valid IDs: {list}"
                    )
                } else {
                    write!(
                        f,
                        "unknown operator ID {requested:?} is not recognized; did you mean {}?",
                        suggestions.join(", ")
                    )
                }
            }
            Self::InvalidExcludeGlob { glob, details } => {
                write!(f, "invalid exclude-path glob {glob:?}: {details}")
            }
            Self::InvalidShard { input, reason } => {
                write!(
                    f,
                    "invalid shard {input:?}: {reason}; expected INDEX/TOTAL with 1 <= INDEX <= TOTAL (positive integers)"
                )
            }
            Self::InvalidFileFilter { input, reason } => {
                write!(f, "invalid file filter {input:?}: {reason}")
            }
            Self::InvalidFunctionFilter { input, reason } => {
                write!(f, "invalid function filter {input:?}: {reason}")
            }
        }
    }
}

impl std::error::Error for FilterParseError {}

/// Return registry IDs that are close to `requested`, in stable lexicographic order.
///
/// Matching is case-insensitive and uses Levenshtein distance against
/// [`KNOWN_OPERATOR_IDS`]. Only IDs within [`OPERATOR_SUGGESTION_DISTANCE`] of the
/// nearest match are returned. Distant or oversized input yields an empty list so
/// callers can fall back to the full registry.
pub fn nearest_operator_ids(requested: &str) -> Vec<&'static str> {
    if requested.chars().count() > OPERATOR_SUGGESTION_INPUT_LIMIT {
        return Vec::new();
    }

    let needle = requested.to_ascii_uppercase();
    let mut scored: Vec<(usize, &'static str)> = KNOWN_OPERATOR_IDS
        .iter()
        .copied()
        .map(|id| (edit_distance(&needle, id), id))
        .collect();
    scored.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(right.1)));

    let Some(&(best, _)) = scored.first() else {
        return Vec::new();
    };
    if best > OPERATOR_SUGGESTION_DISTANCE {
        return Vec::new();
    }

    let mut suggestions: Vec<&'static str> = scored
        .into_iter()
        .filter(|(distance, _)| *distance == best)
        .map(|(_, id)| id)
        .collect();
    suggestions.sort_unstable();
    suggestions
}

fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];

    for (i, left_ch) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, right_ch) in right.iter().enumerate() {
            let substitution = previous[j] + usize::from(left_ch != right_ch);
            current[j + 1] = (previous[j + 1] + 1).min(current[j] + 1).min(substitution);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// Parse and validate an operator ID against known built-in operators.
pub fn parse_operator(value: &str) -> Result<String, String> {
    if KNOWN_OPERATOR_IDS.contains(&value) {
        Ok(value.to_owned())
    } else {
        Err(FilterParseError::UnknownOperator {
            requested: value.to_owned(),
            suggestions: nearest_operator_ids(value),
            valid: KNOWN_OPERATOR_IDS.to_vec(),
        }
        .to_string())
    }
}

/// Parse and build an exclusion glob.
pub fn parse_exclude_glob(value: &str) -> Result<Glob, String> {
    if value.is_empty() {
        return Err(FilterParseError::InvalidExcludeGlob {
            glob: value.to_owned(),
            details: "exclude glob pattern cannot be empty".to_owned(),
        }
        .to_string());
    }
    if value.len() > 2048 {
        return Err(FilterParseError::InvalidExcludeGlob {
            glob: value.chars().take(32).collect::<String>() + "...",
            details: "exclude glob pattern exceeds maximum supported length (2048 bytes)"
                .to_owned(),
        }
        .to_string());
    }

    GlobBuilder::new(value)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|error| {
            FilterParseError::InvalidExcludeGlob {
                glob: value.to_owned(),
                details: error.to_string(),
            }
            .to_string()
        })
}

/// Parse and build an include-path glob (`--include-path`).
///
/// Uses the same syntax as `--exclude-path`: project-relative, `/`-separated,
/// `*` does not cross directories, `**` does.
pub fn parse_include_glob(value: &str) -> Result<Glob, String> {
    parse_exclude_glob(value).map_err(|message| {
        message
            .replacen("exclude-path glob", "include-path glob", 1)
            .replacen("exclude glob pattern", "include glob pattern", 1)
    })
}

/// Shard selection specifier (1-based index and total count).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shard {
    pub index: usize,
    pub total: usize,
}

impl FromStr for Shard {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid =
            || "expected INDEX/TOTAL with 1 <= INDEX <= TOTAL (positive integers)".to_owned();
        parse_shard(value).map_err(|_| invalid())
    }
}

/// Parse a shard specifier in the format `INDEX/TOTAL`.
pub fn parse_shard(value: &str) -> Result<Shard, FilterParseError> {
    let invalid = |reason: &str| FilterParseError::InvalidShard {
        input: value.to_owned(),
        reason: reason.to_owned(),
    };

    let (index_str, total_str) = value
        .split_once('/')
        .ok_or_else(|| invalid("missing '/' separator"))?;

    if index_str.is_empty() || total_str.is_empty() {
        return Err(invalid("index or total is empty"));
    }

    if !index_str.bytes().all(|b| b.is_ascii_digit())
        || !total_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid("index and total must be positive ASCII digits"));
    }

    let index = index_str
        .parse::<usize>()
        .map_err(|_| invalid("index overflow or invalid integer"))?;
    let total = total_str
        .parse::<usize>()
        .map_err(|_| invalid("total overflow or invalid integer"))?;

    if index == 0 {
        return Err(invalid("index must be >= 1 (1-based)"));
    }
    if total == 0 {
        return Err(invalid("total must be >= 1"));
    }
    if index > total {
        return Err(invalid("index cannot exceed total shard count"));
    }

    Ok(Shard { index, total })
}

/// Parse and validate a `--file` path filter.
pub fn parse_file_filter(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err(FilterParseError::InvalidFileFilter {
            input: value.to_owned(),
            reason: "file filter cannot be empty".to_owned(),
        }
        .to_string());
    }
    if value.contains('\0') {
        return Err(FilterParseError::InvalidFileFilter {
            input: value.to_owned(),
            reason: "file filter cannot contain null bytes".to_owned(),
        }
        .to_string());
    }
    if value.len() > 4096 {
        return Err(FilterParseError::InvalidFileFilter {
            input: value.chars().take(32).collect::<String>() + "...",
            reason: "file filter exceeds maximum length (4096 bytes)".to_owned(),
        }
        .to_string());
    }

    Ok(value.to_owned())
}

/// Parse and validate a `--function` identifier filter.
pub fn parse_function_filter(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err(FilterParseError::InvalidFunctionFilter {
            input: value.to_owned(),
            reason: "function filter cannot be empty".to_owned(),
        }
        .to_string());
    }
    if value.contains('\0') {
        return Err(FilterParseError::InvalidFunctionFilter {
            input: value.to_owned(),
            reason: "function filter cannot contain null bytes".to_owned(),
        }
        .to_string());
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(FilterParseError::InvalidFunctionFilter {
            input: value.to_owned(),
            reason: "function filter cannot contain control characters".to_owned(),
        }
        .to_string());
    }
    if value.len() > 1024 {
        return Err(FilterParseError::InvalidFunctionFilter {
            input: value.chars().take(32).collect::<String>() + "...",
            reason: "function filter exceeds maximum length (1024 bytes)".to_owned(),
        }
        .to_string());
    }

    Ok(value.to_owned())
}

/// Normalize repeatable `--file` / `--function` selectors (#369).
///
/// Repeats are a union, so their order and duplicates carry no meaning:
/// sort and deduplicate them so reports, cache identities and diagnostics
/// are identical however the flags were ordered on the command line.
pub fn normalize_selectors(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values.dedup();
    values
}

/// Fuzz entry point: executes all filter parsers against arbitrary input.
/// Never panics, regardless of the input.
#[allow(dead_code)]
pub fn fuzz_parse_all_filters(input: &str) {
    let _ = parse_operator(input);
    let _ = parse_exclude_glob(input);
    let _ = parse_shard(input);
    let _ = parse_file_filter(input);
    let _ = parse_function_filter(input);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_typo_suggests_registry_ids_in_stable_order() {
        let suggestions = nearest_operator_ids("AUTH-009");
        assert_eq!(
            suggestions,
            vec![
                "AUTH-001", "AUTH-002", "AUTH-003", "AUTH-004", "AUTH-005", "AUTH-006", "AUTH-007"
            ]
        );
        let error = parse_operator("AUTH-009").unwrap_err();
        assert!(error.contains("unknown operator ID \"AUTH-009\" is not recognized"));
        assert!(error.contains(
            "did you mean AUTH-001, AUTH-002, AUTH-003, AUTH-004, AUTH-005, AUTH-006, AUTH-007?"
        ));
        assert!(!error.contains("CALL-001"));
    }

    #[test]
    fn distant_unknown_id_lists_valid_ids_without_inventing_matches() {
        assert!(nearest_operator_ids("NOT-A-REAL-OP").is_empty());
        let error = parse_operator("NOT-A-REAL-OP").unwrap_err();
        assert!(error.contains("unknown operator ID \"NOT-A-REAL-OP\" is not recognized"));
        assert!(error.contains("valid IDs: AUTH-001"));
        assert!(error.contains("TTL-003"));
        assert!(!error.contains("did you mean"));
        for id in KNOWN_OPERATOR_IDS {
            assert!(error.contains(id), "missing registry id {id} in {error}");
        }
    }

    #[test]
    fn suggestion_order_is_stable_across_repeated_calls() {
        assert_eq!(
            nearest_operator_ids("AUTH-009"),
            nearest_operator_ids("AUTH-009")
        );
        assert_eq!(
            parse_operator("AUTH-009").unwrap_err(),
            parse_operator("AUTH-009").unwrap_err()
        );
    }

    #[test]
    fn valid_operator_ids_are_accepted_unchanged() {
        for id in KNOWN_OPERATOR_IDS {
            assert_eq!(parse_operator(id).unwrap(), *id);
        }
    }
}
