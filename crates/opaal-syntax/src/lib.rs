#![forbid(unsafe_code)]

//! Source, syntax, and diagnostic types for OPAAL.

mod ast;
mod classification;
mod completion;
mod diagnostic;
mod formatter;
mod lexer;
mod parser;
mod source;
mod tuple_depth;

pub use ast::*;
pub use classification::{
    IncompleteInput, IncompleteReason, SyntaxClassification, classify_opaal_tokens,
};
pub use completion::{CompletionContext, CompletionTarget, PathCompletionStyle, completion_target};
pub use diagnostic::{
    Diagnostic, Label, LabelStyle, RenderError, Severity, render_diagnostic,
    render_diagnostic_sources,
};
pub use formatter::{FormatOutcome, format_source_opaal};
pub use lexer::{
    Delimiter, InvalidTokenKind, Keyword, NumberKind, Operator, Token, TokenKind, lex_opaal,
};
pub use parser::{
    ControlledParseOutcome, ParseOutcome, builtin_expression_spans, parse_opaal,
    parse_opaal_with_control,
};
pub use source::{
    LineColumn, LineIndex, PositionEncoding, PositionError, SourceFile, SourceId, Span, SpanError,
    TextPosition, TextRange,
};
pub use tuple_depth::{
    MAX_COMPREHENSION_DEPTH, MAX_TUPLE_DEPTH, TupleDepthError, check_tuple_depth,
    value_matches_in_pattern,
};

/// Stable package identifier for the syntax crate.
pub const CRATE_NAME: &str = "opaal-syntax";
