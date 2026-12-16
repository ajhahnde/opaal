#![forbid(unsafe_code)]

use opaal_syntax::{
    CompletionContext, ExpressionKind, FormatOutcome, ParseOutcome, SourceFile, SourceId,
    StatementKind, SyntaxClassification, classify_opaal_tokens, completion_target,
    format_source_opaal, lex_opaal, parse_opaal,
};

fn source(text: impl Into<String>) -> SourceFile {
    SourceFile::new(SourceId::new(0), "match.opaal", text)
}

#[test]
fn match_is_a_primary_expression_with_original_arm_spans() {
    let selection = "match flag { true if ready => { [1] }; _ => { [2] } }";
    let input = source(format!("let result = 4 + {selection}[0]"));
    let ParseOutcome::Complete(script) = parse_opaal(&input) else {
        panic!("{:?}", parse_opaal(&input));
    };
    let StatementKind::Declaration(declaration) = script.statements()[0].kind() else {
        panic!("expected declaration");
    };
    let ExpressionKind::Binary(binary) = declaration.value.kind() else {
        panic!("expected addition");
    };
    let ExpressionKind::Index(index) = binary.right.kind() else {
        panic!("expected index");
    };
    let ExpressionKind::Match(branch) = index.target.kind() else {
        panic!("expected match expression");
    };
    assert_eq!(input.slice(index.target.span()).unwrap(), selection);
    assert_eq!(input.slice(branch.subject.span()).unwrap(), "flag");
    assert_eq!(branch.arms.len(), 2);
    let arm = &branch.arms[0];
    assert_eq!(input.slice(arm.span).unwrap(), "true if ready => { [1] }");
    assert_eq!(
        input.slice(arm.guard.as_ref().unwrap().span()).unwrap(),
        "ready"
    );
    assert_eq!(input.slice(arm.value.span()).unwrap(), "[1]");
}

#[test]
fn accepts_value_positions_and_preserves_leading_statements_and_words() {
    let selection = "match flag { true => { 1 }\nfalse => { 2 } }";
    for text in [
        format!("def choose() {{ return {selection} }}"),
        format!("def choose() {{ ({selection}) }}"),
        format!("let call = f({selection})"),
        format!("let record = {{value: {selection}}}"),
        format!("let items = [{selection}]"),
        format!("let pair = ({selection}, 3)"),
        format!("let pair = (3, {selection})"),
        format!("if {selection} == 1 {{ true }}"),
        format!("let guarded = match true {{ _ if {selection} == 1 => {{ 1 }}; _ => {{ 2 }} }}"),
        format!("let text = \"value {{{selection}}}\""),
        format!("let values = [{selection} for x in [true]]"),
        format!("echo flag | {selection}"),
        format!("true && {selection}"),
        "let x = match Box {value: true}.value { _ => { {key: 1} } }".to_owned(),
        "let x = match (Empty {}) { _ => { true } }".to_owned(),
        "let x = match (Box {value}) { _ => { true } }".to_owned(),
        "match Box {} { _ => { return 1 } }; match true {}; ^match match; echo match".to_owned(),
    ] {
        let parsed = parse_opaal(&source(text.clone()));
        assert!(
            matches!(parsed, ParseOutcome::Complete(_)),
            "{text}: {parsed:?}"
        );
    }

    let input = source("match true { _ => { return 1 } }; (match true { _ => { 1 } })");
    let ParseOutcome::Complete(script) = parse_opaal(&input) else {
        panic!("{:?}", parse_opaal(&input));
    };
    assert!(matches!(
        script.statements()[0].kind(),
        StatementKind::Match(_)
    ));
    assert!(matches!(
        script.statements()[1].kind(),
        StatementKind::Job(_)
    ));
}

#[test]
fn distinguishes_incomplete_input_from_decisive_errors() {
    for text in [
        "let x = match",
        "let x = match flag",
        "(match flag {",
        "(match flag { Some::Item(",
        "(match flag { item if",
        "(match flag { item if (true &&",
        "(match flag { item =>",
        "(match flag { item => {",
        "(match flag { item => { 1 }",
        "(match flag { item => { 1 } }",
    ] {
        let input = source(text);
        assert!(
            matches!(parse_opaal(&input), ParseOutcome::Incomplete(_)),
            "{text}"
        );
        assert!(
            matches!(
                classify_opaal_tokens(&input, &lex_opaal(&input)).unwrap(),
                SyntaxClassification::Incomplete(_)
            ),
            "{text}"
        );
    }
    for (text, offending) in [
        ("(match flag {}", "}"),
        ("(match flag { _ => {}", "}"),
        ("(match flag { _ => { 1; 2 } }", ";"),
        ("(match flag { _ => { return 1 } }", "return"),
        ("(match flag { _ => { 1 } \\\nfalse => { 2 } }", "false"),
    ] {
        let input = source(text);
        let ParseOutcome::Invalid(diagnostics) = parse_opaal(&input) else {
            panic!("{text}: {:?}", parse_opaal(&input));
        };
        assert_eq!(diagnostics[0].code(), "OP1000");
        assert_eq!(
            input.slice(diagnostics[0].labels()[0].span()).unwrap(),
            offending
        );
        assert!(
            matches!(
                classify_opaal_tokens(&input, &lex_opaal(&input)).unwrap(),
                SyntaxClassification::Invalid(_)
            ),
            "{text}"
        );
    }
}

#[test]
fn arm_recovery_skips_nested_payloads_and_preserves_following_declarations() {
    for (arm, offending) in [
        ("true => { [1;\n2] }", ";"),
        (r#""{return}" => { 1 }"#, "return"),
    ] {
        let input = source(format!(
            "let a = (match flag {{\n{arm}\nfalse => {{}}\n_ => {{ 3 }} }})\nlet b = ;"
        ));
        let ParseOutcome::Invalid(diagnostics) = parse_opaal(&input) else {
            panic!("{:?}", parse_opaal(&input));
        };
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| input.slice(diagnostic.labels()[0].span()).unwrap())
                .collect::<Vec<_>>(),
            [offending, "}", ";"],
        );
    }
}

#[test]
fn formats_plain_gaps_and_keeps_commented_separators() {
    let input = source("let x=match flag { true=>{ [1] };;\n\nfalse => { [2] }; }");
    let expected = "let x = match flag {\n    true => {\n        [1]\n    }\n    false => {\n        [2]\n    }\n}\n";
    assert_eq!(
        format_source_opaal(&input),
        FormatOutcome::Complete(expected.to_owned())
    );
    assert_eq!(
        format_source_opaal(&source(expected)),
        FormatOutcome::Complete(expected.to_owned()),
    );

    let input = source("let x = match flag { true => { # open\n1 } ; # arm\n_ => { 2 } }");
    let FormatOutcome::Complete(first) = format_source_opaal(&input) else {
        panic!("source should format");
    };
    assert!(first.contains("=> { # open\n        1"), "{first}");
    assert!(first.contains("} ; # arm\n    _"), "{first}");
    assert_eq!(
        format_source_opaal(&source(first.clone())),
        FormatOutcome::Complete(first),
    );
}

#[test]
fn completion_uses_value_context_on_fresh_arm_lines() {
    for text in [
        "let x = match flag {\n",
        "let x = match flag {\n    _ => {\n",
        "let x = match flag {\n    _ => {\n        va",
    ] {
        assert_eq!(
            completion_target(text, text.len()).unwrap().context(),
            &CompletionContext::Expression,
            "{text}",
        );
    }
}

#[test]
fn nesting_is_bounded_on_a_two_mib_stack() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            for (prefix, suffix) in [
                ("match true { _ => { ", " } }"),
                ("match ", " { _ => { 1 } }"),
            ] {
                let selection = |depth| {
                    source(format!(
                        "let value = {}1{}",
                        prefix.repeat(depth),
                        suffix.repeat(depth),
                    ))
                };
                let at_limit = selection(32);
                assert!(matches!(parse_opaal(&at_limit), ParseOutcome::Complete(_)));
                assert!(matches!(
                    format_source_opaal(&at_limit),
                    FormatOutcome::Complete(_)
                ));
                let beyond = selection(33);
                let ParseOutcome::Invalid(diagnostics) = parse_opaal(&beyond) else {
                    panic!("expected structural depth diagnostic");
                };
                assert_eq!(
                    diagnostics[0].labels()[0].span().start(),
                    "let value = ".len() + prefix.len() * 32,
                );
            }
            for (head, inner, tail) in [
                ("let value = ", "match true { _ => { 1 } }", ""),
                (
                    "match [] { ",
                    "\"{match true { _ => { 1 } }}\"",
                    " => { true } }",
                ),
            ] {
                let (open, close) = if head.starts_with("let") {
                    ("(", ")")
                } else {
                    ("[", "]")
                };
                let selection = |depth: usize| {
                    source(format!(
                        "{head}{}{inner}{}{tail}",
                        open.repeat(depth),
                        close.repeat(depth),
                    ))
                };
                let at_limit = selection(31);
                assert!(matches!(parse_opaal(&at_limit), ParseOutcome::Complete(_)));
                let beyond = selection(32);
                let ParseOutcome::Invalid(diagnostics) = parse_opaal(&beyond) else {
                    panic!("expected structural depth diagnostic");
                };
                assert_eq!(
                    beyond.slice(diagnostics[0].labels()[0].span()).unwrap(),
                    "match",
                );
            }
            let hostile = source(format!(
                "let value = {}match true {{ _ => {{ 1 }} }}{}",
                "(".repeat(1024),
                ")".repeat(1024),
            ));
            let ParseOutcome::Invalid(diagnostics) = parse_opaal(&hostile) else {
                panic!("expected an early depth refusal");
            };
            assert_eq!(
                diagnostics[0].labels()[0].span().start(),
                "let value = ".len() + 32
            );

            let nested_blocks = |depth: usize, inner: &str| {
                source(format!(
                    "{}{inner}\n{}",
                    "if true {\n".repeat(depth),
                    "}\n".repeat(depth)
                ))
            };
            let selection = "let value = match true { _ => { 1 } }";
            assert!(matches!(
                parse_opaal(&nested_blocks(31, selection)),
                ParseOutcome::Complete(_)
            ));
            for depth in [32, 256] {
                let input = nested_blocks(depth, selection);
                let ParseOutcome::Invalid(diagnostics) = parse_opaal(&input) else {
                    panic!("nested statement blocks must be bounded before reaching the match");
                };
                let excess = if depth == 32 {
                    32 * "if true {\n".len() + "let value = ".len()
                } else {
                    32 * "if true {\n".len() + "if true ".len()
                };
                assert_eq!(diagnostics[0].labels()[0].span().start(), excess);
            }
            for selection in [
                "let value = if true { match true { _ => { 1 } } } else { 2 }",
                "let value = if false { 2 } else { match true { _ => { 1 } } }",
                "let value = if Box {field: true}.field { match true { _ => { 1 } } } else { 2 }",
                "let value = 1 +\n match true { _ => { 1 } }",
                "let value = choose(1,\n match true { _ => { 1 } })",
                "let value = {|| -> Int match true { _ => { 1 } }}",
                "let value = {field:\n match true { _ => { 1 } }}",
                "while match true { _ => { false } } {}",
                "let value = match true {}",
            ] {
                let input = nested_blocks(256, selection);
                let ParseOutcome::Invalid(diagnostics) = parse_opaal(&input) else {
                    panic!("a mixed path must be bounded before reaching the match");
                };
                assert_eq!(diagnostics[0].labels()[0].span().start(), 32 * "if true {\n".len() + "if true ".len());
            }
            for legacy in [
                "^echo key=match",
                "return\nmatch true { _ => { return } }",
                "^echo +\nmatch true { _ => { return } }",
                "let label = if false { 1 } else { 2 }\nwhile true { match true { _ => { return } } }",
            ] {
                assert!(matches!(parse_opaal(&nested_blocks(33, legacy)), ParseOutcome::Complete(_)), "{legacy}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
