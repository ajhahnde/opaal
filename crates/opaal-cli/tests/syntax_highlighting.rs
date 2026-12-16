#![forbid(unsafe_code)]
#![cfg(any(target_os = "macos", target_os = "linux"))]

use opaal_cli::highlight::{HighlightKind, SyntaxHighlighter};
use opaal_syntax::{ParseOutcome, SourceFile, SourceId, parse_opaal};

#[test]
fn record_shorthand_keeps_complete_and_continuing_source_lossless() {
    for text in [
        "let name = '界🙂'\nlet record = {name}\n",
        "type Item = {name: String}\nlet record = Item {name}\nlet Item {name: selected} = record\n",
        "let record = Item {\nname,\n",
    ] {
        let segments = SyntaxHighlighter::new().highlight(text);
        assert_lossless(text, &segments);
        assert!(
            segments
                .iter()
                .all(|segment| segment.kind() != HighlightKind::Invalid)
        );
    }
}

#[test]
fn contained_actions_keep_complete_and_incomplete_highlighting_lossless() {
    for text in [
        "action identity(value: String) -> String\n{\n    effects {}\n",
        "action identity(value: String) -> String { effects {} return value }\n",
    ] {
        let segments = SyntaxHighlighter::new().highlight(text);
        assert_lossless(text, &segments);
        assert!(segments.iter().all(|s| s.kind() != HighlightKind::Invalid));
        assert_segment(&segments, "action", HighlightKind::Keyword);
    }
    let text = "action old() -> Int effects {} {}";
    let segments = SyntaxHighlighter::new().highlight(text);
    assert_lossless(text, &segments);
    assert_segment(&segments, "effects", HighlightKind::Invalid);
}

#[test]
fn compound_assignment_operators_keep_their_complete_source_ranges() {
    for operator in ["+=", "-=", "*=", "/=", "%="] {
        for text in [
            format!("mut total = 7\ntotal {operator} 2"),
            format!("total {operator}\n"),
        ] {
            let segments = SyntaxHighlighter::new().highlight(&text);
            assert_lossless(&text, &segments);
            assert_segment(&segments, operator, HighlightKind::Operator);
            assert!(segments.iter().all(|s| s.kind() != HighlightKind::Invalid));
        }
    }
}

#[test]
fn complete_source_uses_stable_semantic_categories_without_changing_text() {
    let source = "## documented\nlet cafe = 42\n^echo \"hello 💡 {name}\" | check # note";
    let segments = SyntaxHighlighter::new().highlight(source);

    assert_lossless(source, &segments);
    assert_segment(&segments, "let", HighlightKind::Keyword);
    assert_segment(&segments, "## documented", HighlightKind::Comment);
    assert_segment(&segments, "42", HighlightKind::Literal);
    assert_segment(&segments, "^", HighlightKind::Operator);
    assert_segment(&segments, "\"", HighlightKind::String);
    assert_segment(&segments, "{", HighlightKind::Interpolation);
    assert_segment(&segments, "|", HighlightKind::Operator);
    assert_segment(&segments, "# note", HighlightKind::Comment);
    assert!(
        segments
            .iter()
            .all(|segment| segment.kind() != HighlightKind::Invalid)
    );
}

#[test]
fn builtin_atoms_are_highlighted_only_at_expression_sites() {
    let source =
        "let status = @status\n^@status @status '@status' \"@status {@status.code}\" > @status";
    let segments = SyntaxHighlighter::new().highlight(source);
    assert_lossless(source, &segments);
    assert_eq!(
        segments
            .iter()
            .filter(|segment| segment.text() == "@status")
            .map(|segment| segment.kind())
            .collect::<Vec<_>>(),
        [
            HighlightKind::Keyword,
            HighlightKind::Plain,
            HighlightKind::Plain,
            HighlightKind::Keyword,
            HighlightKind::Plain
        ],
    );
    let incomplete = SyntaxHighlighter::new().highlight("let value = [@status");
    assert_segment(&incomplete, "@status", HighlightKind::Keyword);
}

#[test]
fn incomplete_multiline_source_keeps_token_styles_without_error_coloring() {
    let source = "if true {\n    echo \"💡 {name";
    let parsed = SourceFile::new(SourceId::new(1), "<test>", source);
    assert!(matches!(parse_opaal(&parsed), ParseOutcome::Incomplete(_)));

    let segments = SyntaxHighlighter::new().highlight(source);
    assert_lossless(source, &segments);
    assert_segment(&segments, "if", HighlightKind::Keyword);
    assert_segment(&segments, "true", HighlightKind::Literal);
    assert_segment(&segments, "{", HighlightKind::Delimiter);
    assert_segment(&segments, "{", HighlightKind::Interpolation);
    assert!(
        segments
            .iter()
            .all(|segment| segment.kind() != HighlightKind::Invalid)
    );
}

#[test]
fn parser_and_lexer_errors_override_only_their_source_ranges() {
    let grammatical = "else echo still-visible";
    let parsed = SourceFile::new(SourceId::new(2), "<test>", grammatical);
    assert!(matches!(parse_opaal(&parsed), ParseOutcome::Invalid(_)));
    let grammatical_segments = SyntaxHighlighter::new().highlight(grammatical);
    assert_lossless(grammatical, &grammatical_segments);
    assert_segment(&grammatical_segments, "else", HighlightKind::Invalid);
    assert_segment(&grammatical_segments, "visible", HighlightKind::Plain);

    let lexical = "echo \"bad\\q but visible\"";
    let lexical_segments = SyntaxHighlighter::new().highlight(lexical);
    assert_lossless(lexical, &lexical_segments);
    assert_segment(&lexical_segments, "\\q", HighlightKind::Invalid);
    assert!(lexical_segments.iter().any(|segment| {
        segment.text().contains("but visible") && segment.kind() == HighlightKind::String
    }));
}

#[test]
fn empty_and_escape_heavy_unicode_buffers_are_ansi_free_and_exact() {
    let highlighter = SyntaxHighlighter::new();
    assert!(highlighter.highlight("").is_empty());

    let source = "echo 'λ' \\ space \"💡\\n{value}\"\n";
    let segments = highlighter.highlight(source);
    assert_lossless(source, &segments);
    assert_segment(&segments, "'λ'", HighlightKind::String);
    assert_segment(&segments, "\\ ", HighlightKind::Escape);
    assert_segment(&segments, "\\n", HighlightKind::Escape);
    assert_segment(&segments, "{", HighlightKind::Interpolation);
    assert!(
        segments
            .iter()
            .all(|segment| !segment.text().contains('\u{1b}'))
    );
}

fn assert_lossless(source: &str, segments: &[opaal_cli::highlight::HighlightSegment]) {
    assert_eq!(
        segments
            .iter()
            .map(opaal_cli::highlight::HighlightSegment::text)
            .collect::<String>(),
        source
    );
    assert!(segments.iter().all(|segment| !segment.text().is_empty()));
}

fn assert_segment(
    segments: &[opaal_cli::highlight::HighlightSegment],
    text: &str,
    kind: HighlightKind,
) {
    assert!(
        segments
            .iter()
            .any(|segment| segment.text() == text && segment.kind() == kind),
        "missing {kind:?} segment {text:?}: {segments:?}"
    );
}

#[test]
fn list_literal_spreads_keep_complete_and_incomplete_token_styles() {
    for text in ["let result = [...items, 3]", "let result = [\n..."] {
        let segments = SyntaxHighlighter::new().highlight(text);
        assert_lossless(text, &segments);
        assert_segment(&segments, "...", HighlightKind::Operator);
        assert!(
            segments
                .iter()
                .all(|segment| segment.kind() != HighlightKind::Invalid)
        );
    }
}
