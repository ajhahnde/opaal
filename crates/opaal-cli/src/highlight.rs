//! ANSI-free semantic highlighting derived from the shared syntax pipeline.

use std::collections::HashSet;
use std::ops::Range;

use opaal_runtime::intrinsic::Builtin;
use opaal_syntax::{
    Keyword, LabelStyle, ParseOutcome, SourceFile, SourceId, Token, TokenKind,
    builtin_expression_spans, lex_opaal, parse_opaal,
};

/// Stable semantic role for one exact interactive source fragment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HighlightKind {
    Plain,
    Comment,
    Keyword,
    Literal,
    String,
    Escape,
    Interpolation,
    Operator,
    Delimiter,
    Invalid,
}

/// One nonempty source fragment and its semantic highlighting role.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HighlightSegment {
    kind: HighlightKind,
    text: String,
}

impl HighlightSegment {
    #[must_use]
    pub const fn kind(&self) -> HighlightKind {
        self.kind
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Pure parser-driven highlighter for one current interactive edit buffer.
#[derive(Clone, Copy, Debug, Default)]
pub struct SyntaxHighlighter;

impl SyntaxHighlighter {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Classifies the complete buffer without evaluating or consulting host state.
    #[must_use]
    pub fn highlight(&self, text: &str) -> Vec<HighlightSegment> {
        let source = SourceFile::new(SourceId::new(0), "<interactive>", text);
        let tokens = lex_opaal(&source);
        let invalid_ranges = parser_invalid_ranges(&source);
        let builtins: HashSet<_> = if tokens.iter().any(|token| token.kind() == TokenKind::AtWord) {
            builtin_expression_spans(&source)
                .into_iter()
                .filter(|span| {
                    source
                        .slice(*span)
                        .ok()
                        .and_then(|text| text.strip_prefix('@'))
                        .and_then(Builtin::from_name)
                        .is_some()
                })
                .collect()
        } else {
            HashSet::new()
        };
        let mut segments = Vec::with_capacity(tokens.len());

        for token in tokens {
            let kind = if builtins.contains(&token.span()) {
                HighlightKind::Keyword
            } else {
                token_highlight_kind(token.kind())
            };
            append_token_segments(&mut segments, &source, token, kind, &invalid_ranges);
        }
        segments
    }
}

fn parser_invalid_ranges(source: &SourceFile) -> Vec<Range<usize>> {
    let outcome = parse_opaal(source);
    let ParseOutcome::Invalid(diagnostics) = outcome else {
        return Vec::new();
    };
    diagnostics
        .iter()
        .flat_map(|diagnostic| diagnostic.labels())
        .filter(|label| label.style() == LabelStyle::Primary && !label.span().is_empty())
        .map(|label| label.span().start()..label.span().end())
        .collect()
}

fn append_token_segments(
    output: &mut Vec<HighlightSegment>,
    source: &SourceFile,
    token: Token,
    base_kind: HighlightKind,
    invalid_ranges: &[Range<usize>],
) {
    let token_span = token.span();
    let mut boundaries = vec![token_span.start(), token_span.end()];
    for range in invalid_ranges {
        if range.start < token_span.end() && range.end > token_span.start() {
            boundaries.push(range.start.max(token_span.start()));
            boundaries.push(range.end.min(token_span.end()));
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    for endpoints in boundaries.windows(2) {
        let range = endpoints[0]..endpoints[1];
        let invalid = base_kind == HighlightKind::Invalid
            || invalid_ranges
                .iter()
                .any(|candidate| candidate.start < range.end && candidate.end > range.start);
        output.push(HighlightSegment {
            kind: if invalid {
                HighlightKind::Invalid
            } else {
                base_kind
            },
            text: source.text()[range].to_owned(),
        });
    }
}

fn token_highlight_kind(kind: TokenKind) -> HighlightKind {
    match kind {
        TokenKind::Whitespace
        | TokenKind::Newline
        | TokenKind::Identifier
        | TokenKind::WordText
        | TokenKind::AtWord => HighlightKind::Plain,
        TokenKind::LineContinuation
        | TokenKind::BareEscape
        | TokenKind::DoubleEscape
        | TokenKind::EscapedBrace => HighlightKind::Escape,
        TokenKind::Comment | TokenKind::DocumentationComment => HighlightKind::Comment,
        TokenKind::Keyword(Keyword::True | Keyword::False | Keyword::Null)
        | TokenKind::Number(_) => HighlightKind::Literal,
        TokenKind::Keyword(_) => HighlightKind::Keyword,
        TokenKind::SingleQuoted
        | TokenKind::DoubleQuoteStart
        | TokenKind::DoubleText
        | TokenKind::DoubleQuoteEnd => HighlightKind::String,
        TokenKind::InterpolationStart => HighlightKind::Interpolation,
        TokenKind::Operator(_) => HighlightKind::Operator,
        TokenKind::Delimiter(_) => HighlightKind::Delimiter,
        TokenKind::Invalid(_) => HighlightKind::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_highlights_keep_operand_and_separator_byte_ranges() {
        let source = "\"é界🙂\"[1:2]";
        let segments = SyntaxHighlighter::new().highlight(source);
        assert_eq!(
            segments
                .iter()
                .map(HighlightSegment::text)
                .collect::<String>(),
            source
        );
        let selected: Vec<_> = segments
            .iter()
            .filter(|segment| {
                matches!(
                    segment.kind(),
                    HighlightKind::Literal | HighlightKind::Operator
                )
            })
            .map(|segment| (segment.kind(), segment.text()))
            .collect();
        assert_eq!(
            selected,
            [
                (HighlightKind::Literal, "1"),
                (HighlightKind::Operator, ":"),
                (HighlightKind::Literal, "2")
            ]
        );
    }
}
