//! Conversions between parser spans and UTF-8 byte ranges, and checked edits.
//!
//! Every mutation goes through this module, so an edit either replaces exactly
//! the intended bytes or fails without producing any output.

use proc_macro2::Span;
use serde::Serialize;
use std::fmt;

const BYTE_ORDER_MARK: char = '\u{feff}';

/// A source location with 1-based lines and 1-based **byte** columns.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceSpan {
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
}

/// Why a byte range cannot be edited.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RangeError {
    /// The range is empty, reversed, or extends past the end of the source.
    OutOfBounds { start: usize, end: usize },
    /// The range splits a multi-byte character.
    NotCharBoundary { start: usize, end: usize },
    /// The range no longer holds the text the edit was created for.
    UnexpectedText,
}

impl fmt::Display for RangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds { start, end } | Self::NotCharBoundary { start, end } => {
                write!(formatter, "invalid UTF-8 source span {start}..{end}")
            }
            Self::UnexpectedText => {
                formatter.write_str("source text does not match the selected mutation range")
            }
        }
    }
}

impl std::error::Error for RangeError {}

/// Checks that `start..end` is a non-empty range on character boundaries.
pub fn validate_range(source: &str, start: usize, end: usize) -> Result<(), RangeError> {
    if start >= end || end > source.len() {
        return Err(RangeError::OutOfBounds { start, end });
    }
    if !source.is_char_boundary(start) || !source.is_char_boundary(end) {
        return Err(RangeError::NotCharBoundary { start, end });
    }
    Ok(())
}

/// Replaces `start..end`, which must currently hold `expected`.
///
/// All bytes outside the range are copied unchanged.
pub fn replace_source_range(
    source: &str,
    start: usize,
    end: usize,
    expected: &str,
    replacement: &str,
) -> Result<String, RangeError> {
    validate_range(source, start, end)?;
    if &source[start..end] != expected {
        return Err(RangeError::UnexpectedText);
    }

    let mut edited = String::with_capacity(source.len() + replacement.len());
    edited.push_str(&source[..start]);
    edited.push_str(replacement);
    edited.push_str(&source[end..]);
    Ok(edited)
}

/// Returns the source text covered by `span`.
pub fn source_for_span(source: &str, span: Span) -> Option<&str> {
    let (start, end, _) = span_to_offsets(source, span)?;
    source.get(start..end)
}

/// Converts a parser span into byte offsets and a reportable location.
pub fn span_to_offsets(source: &str, span: Span) -> Option<(usize, usize, SourceSpan)> {
    let start = span.start();
    let end = span.end();
    let start_byte = line_column_to_offset(source, start.line, start.column)?;
    let end_byte = line_column_to_offset(source, end.line, end.column)?;

    // proc-macro2 line/column positions count Unicode scalar values. The
    // mutation engine uses UTF-8 byte offsets instead; report byte columns
    // explicitly so all consumers see one stable, documented convention.
    source.get(start_byte..end_byte)?;
    let first_on_start_line = line_column_to_offset(source, start.line, 0)?;
    let first_on_end_line = line_column_to_offset(source, end.line, 0)?;
    Some((
        start_byte,
        end_byte,
        SourceSpan {
            line: start.line,
            column: start_byte - first_on_start_line + 1,
            end_line: end.line,
            end_column: end_byte - first_on_end_line + 1,
        },
    ))
}

/// Converts a 1-based line and 0-based character column into a byte offset.
///
/// The parser drops a leading byte order mark before counting columns, so
/// column 0 of line 1 is the first byte after the mark.
pub fn line_column_to_offset(
    source: &str,
    target_line: usize,
    target_column: usize,
) -> Option<usize> {
    if target_line == 0 {
        return None;
    }

    let text = source.strip_prefix(BYTE_ORDER_MARK).unwrap_or(source);
    let mut offset = source.len() - text.len();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index + 1 == target_line {
            // Span columns count Unicode characters. Convert the character
            // boundary to its byte index before slicing source.
            return line
                .char_indices()
                .map(|(byte, _)| byte)
                .chain(std::iter::once(line.len()))
                .nth(target_column)
                .map(|byte| offset + byte);
        }
        offset += line.len();
    }

    (target_line == text.lines().count() + 1 && target_column == 0).then_some(source.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::{spanned::Spanned, visit::Visit};

    const CALL: &str = "user.require_auth()";

    /// Parses `source`, replaces its only method call through the span API, and
    /// checks that nothing outside the call changed.
    fn replace_call(source: &str) -> SourceSpan {
        struct Calls(Vec<Span>);
        impl<'ast> Visit<'ast> for Calls {
            fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
                self.0.push(node.span());
            }
        }

        let mut calls = Calls(Vec::new());
        calls.visit_file(&syn::parse_file(source).unwrap());
        assert_eq!(calls.0.len(), 1);
        assert_eq!(source_for_span(source, calls.0[0]), Some(CALL));

        let (start, end, location) = span_to_offsets(source, calls.0[0]).unwrap();
        assert_eq!(start, source.find(CALL).unwrap());
        let edited = replace_source_range(source, start, end, CALL, "()").unwrap();
        assert_eq!(edited, source.replace(CALL, "()"));
        location
    }

    #[test]
    fn crlf_line_endings_are_preserved() {
        let location = replace_call("fn f() {\r\n    user.require_auth();\r\n}\r\n");
        assert_eq!((location.line, location.column), (2, 5));
        assert_eq!((location.end_line, location.end_column), (2, 24));
    }

    #[test]
    fn byte_order_mark_shifts_offsets_but_not_columns() {
        let location = replace_call("\u{feff}fn f() { user.require_auth(); }\n");
        assert_eq!((location.line, location.column), (1, 10));

        let location = replace_call("\u{feff}fn f() {\r\n    user.require_auth();\r\n}\r\n");
        assert_eq!((location.line, location.column), (2, 5));

        assert_eq!(line_column_to_offset("\u{feff}ab", 1, 0), Some(3));
        assert_eq!(line_column_to_offset("\u{feff}ab", 1, 2), Some(5));
        assert_eq!(line_column_to_offset("\u{feff}ab", 1, 3), None);
        assert_eq!(line_column_to_offset("\u{feff}a\n", 2, 0), Some(5));
    }

    #[test]
    fn emoji_before_a_call_count_as_bytes_in_columns() {
        let location = replace_call("fn f() { /* 🦀👩‍🚀 */ user.require_auth(); /* 🔥 */ }\n");
        let prefix = "fn f() { /* 🦀👩‍🚀 */ ";
        assert_eq!(location.column, prefix.len() + 1);
    }

    #[test]
    fn line_and_column_lookups_reject_positions_outside_the_source() {
        assert_eq!(line_column_to_offset("🦀x\n", 1, 1), Some(4));
        assert_eq!(line_column_to_offset("a\n", 2, 0), Some(2));
        for (line, column) in [(0, 0), (1, 9), (2, 1), (3, 0)] {
            assert_eq!(line_column_to_offset("a\n", line, column), None);
        }
    }

    #[test]
    fn invalid_edits_are_rejected_with_a_specific_reason() {
        let source = "a🦀b";
        for (start, end) in [(1, 1), (5, 1), (1, 7)] {
            assert_eq!(
                validate_range(source, start, end),
                Err(RangeError::OutOfBounds { start, end })
            );
        }
        for (start, end) in [(1, 3), (2, 5)] {
            assert_eq!(
                validate_range(source, start, end),
                Err(RangeError::NotCharBoundary { start, end })
            );
        }
        assert_eq!(
            replace_source_range(source, 1, 5, "🔥", "x"),
            Err(RangeError::UnexpectedText)
        );
        assert_eq!(
            replace_source_range(source, 1, 5, "🦀", "x").as_deref(),
            Ok("axb")
        );
    }
}
