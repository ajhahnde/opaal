#![forbid(unsafe_code)]

use opaal_runtime::ScopeError;
use opaal_runtime::eval::{ControlKind, RuntimeError, RuntimeErrorKind, evaluate};
use opaal_runtime::operation::OperationError;
use opaal_runtime::{ScopeStack, Value};
use opaal_syntax::{ParseOutcome, SourceFile, SourceId, parse_opaal};

fn run(source: &str) -> Result<Value, RuntimeError> {
    let file = SourceFile::new(SourceId::new(1), "test.opaal", source);
    let script = match parse_opaal(&file) {
        ParseOutcome::Complete(script) => script,
        other => panic!("source did not parse: {other:?}\n{source}"),
    };
    let mut scope = ScopeStack::new();
    evaluate(&script, &file, &mut scope)
}

fn ok(source: &str) -> Value {
    run(source).unwrap_or_else(|error| panic!("evaluation failed: {error:?}\n{source}"))
}

fn err(source: &str) -> RuntimeErrorKind {
    run(source).expect_err(source).kind().clone()
}

fn int(value: i64) -> Value {
    Value::Int(value)
}

#[test]
fn literals_and_operators_produce_the_last_expression_value() {
    assert_eq!(ok("1 + 2 * 3"), int(7));
    assert!(matches!(ok("7 / 2"), Value::Number(n) if n.to_string() == "3.5"));
    assert!(matches!(ok("let whole: Int = 7 / 2\nwhole"), Value::Int(3)));
    assert_eq!(ok("-5"), int(-5));
    assert_eq!(ok("0x10"), int(16));
    assert_eq!(ok("0o17"), int(15));
    assert_eq!(ok("0b101"), int(5));
    assert_eq!(
        ok("let binary: Float = 1.0 / 4.0\nbinary"),
        Value::from(opaal_runtime::FiniteFloat::new(0.25).unwrap())
    );
    assert_eq!(ok("true"), Value::Bool(true));
    assert_eq!(ok("null"), Value::Null);
    assert_eq!(ok("'exact'"), Value::string("exact"));
    assert_eq!(ok("\"decoded\\ntext\""), Value::string("decoded\ntext"));
    assert_eq!(ok("2 in [1, 2, 3]"), Value::Bool(true));
    assert_eq!(
        ok("[10, 20, 30]"),
        Value::list(vec![int(10), int(20), int(30)])
    );
    // An empty program evaluates to null.
    assert_eq!(ok(""), Value::Null);
}

#[test]
fn double_quoted_values_interpolate_scalars_and_record_keys() {
    assert_eq!(
        ok("let project = \"OPAAL\"\nlet major = 1\n\"{project} {major}.0\""),
        Value::string("OPAAL 1.0")
    );
    assert_eq!(
        ok("let record = {\"display name\": \"OPAAL\"}\nrecord[\"display name\"]"),
        Value::string("OPAAL")
    );
}

#[test]
fn ratified_numeric_conversions_are_callable_expressions() {
    assert_eq!(ok("@int(3.9)"), int(3));
    assert_eq!(
        ok("@float(7)"),
        Value::from(opaal_runtime::FiniteFloat::new(7.0).unwrap())
    );
}

#[test]
fn explicit_builtins_have_distinct_lexical_and_runtime_identity() {
    assert_eq!(
        ok("mut status = 1\nstatus += 1\n[status, @status]"),
        Value::list(vec![int(2), Value::Null])
    );
    assert_eq!(
        ok("def int(value) { 81 }\n[int(3.9), @int(3.9)]"),
        Value::list(vec![int(81), int(3)])
    );
    assert_eq!(ok("let args = ['local']\nargs[0]"), Value::string("local"));
    for (source, expected) in [
        ("@unknown", "unknown builtin"),
        ("@status()", "cannot be called"),
        ("@int", "requires a direct call"),
        ("@int[Float](3.9)", "do not accept explicit type arguments"),
        ("(@int)(3.9)", "requires a direct call"),
        ("int[Float](3.9)", "remove the type arguments"),
        ("@args", "invoked script root"),
        ("status", "former implicit builtin"),
        ("status += 1", "read-only"),
        ("let snapshot = {status}", "status: @status"),
    ] {
        assert!(
            matches!(err(source), RuntimeErrorKind::Builtin { message } if message.contains(expected)),
            "{source}"
        );
    }
}

#[test]
fn bindings_and_assignment_follow_scope_rules() {
    assert_eq!(
        ok("let base = 10\nmut total = base\ntotal = total + 5\ntotal"),
        int(15)
    );

    assert!(matches!(
        err("let x = 1\nx = 2"),
        RuntimeErrorKind::Scope(ScopeError::ImmutableBinding(_))
    ));
    assert!(matches!(
        err("missing = 1"),
        RuntimeErrorKind::Scope(ScopeError::UnknownBinding(_))
    ));
    assert!(matches!(
        err("missing"),
        RuntimeErrorKind::Scope(ScopeError::UnknownBinding(_))
    ));
}

#[test]
fn compound_assignment_matches_expanded_arithmetic_results_and_errors() {
    for operator in ["+", "-", "*", "/", "%"] {
        for (left, right) in [
            ("7", "3"),
            ("-7", "3"),
            ("7", "-3"),
            ("7.0", "3"),
            ("7", "3.0"),
            ("-0.0", "3.0"),
            ("7", "0"),
            ("7.0", "-0.0"),
            ("9223372036854775807", "2"),
            ("1e308", "1e308"),
            ("'private-sentinel'", "2"),
            ("[1]", "[2]"),
            ("null", "2"),
        ] {
            let compound = format!("mut x = {left}\nx {operator}= {right}\nx");
            let expanded = format!("mut x = {left}\nx = x {operator} {right}\nx");
            match (run(&compound), run(&expanded)) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{compound}"),
                (Err(actual), Err(expected)) => {
                    assert_eq!(actual.kind(), expected.kind(), "{compound}")
                }
                results => panic!("compound/expanded differ: {compound}: {results:?}"),
            }
        }
    }
    assert_eq!(
        ok("mut x: Int = -7\nx /= 3\nlet divided = x\nx = -7\nx %= 3\n[divided, x]"),
        Value::list(vec![int(-3), int(2)])
    );
    assert!(matches!(ok("mut x = 3\nx += 0.5\nx"), Value::Number(n) if n.to_string() == "3.5"));
}

#[test]
fn compound_assignment_keeps_shadowing_and_stores_only_successful_results() {
    assert_eq!(ok("mut x = 7\nif true { mut x = 1; x += 2 }\nx"), int(7));
    assert_eq!(
        ok("mut x = 7\ntry { x /= 0 } catch failure { null }\nx"),
        int(7)
    );
    assert_eq!(
        ok(
            "def fail() { throw 'failure' }\nmut x = 7\ntry { x += fail() } catch failure { null }\nx"
        ),
        int(7)
    );
    for (source, expected) in [
        (
            "missing += 1 / 0",
            ScopeError::UnknownBinding("missing".to_owned()),
        ),
        (
            "let x = 1\nx += 2",
            ScopeError::ImmutableBinding("x".to_owned()),
        ),
        ("argv += 1", ScopeError::UnknownBinding("argv".to_owned())),
    ] {
        assert_eq!(err(source), RuntimeErrorKind::Scope(expected));
    }
}

#[test]
fn if_else_selects_the_matching_block() {
    assert_eq!(
        ok("mut r = 0\nif 1 < 2 { r = 1 } else { r = 2 }\nr"),
        int(1)
    );
    assert_eq!(
        ok("mut r = 0\nif 5 < 2 { r = 1 } else { r = 2 }\nr"),
        int(2)
    );
    assert_eq!(
        ok("mut r = 0\nif false { r = 1 } else if 3 > 1 { r = 2 } else { r = 3 }\nr"),
        int(2)
    );

    assert!(matches!(
        err("if 3 { }"),
        RuntimeErrorKind::ConditionNotBool { .. }
    ));
}

#[test]
fn while_loops_honor_break_and_continue() {
    let program = "\
mut i = 0
mut sum = 0
while i < 100 {
    i = i + 1
    if i == 3 { continue }
    if i == 5 { break }
    sum = sum + i
}
sum";
    // i = 1,2,(3 skip),4,(5 break) -> 1 + 2 + 4
    assert_eq!(ok(program), int(7));
}

#[test]
fn for_loops_iterate_lists_and_ranges() {
    assert_eq!(
        ok("mut acc = 0\nfor n in [1, 2, 3, 4] {\n    acc = acc + n\n}\nacc"),
        int(10)
    );
    assert_eq!(
        ok("mut acc = 0\nfor i in 0..4 {\n    acc = acc + i\n}\nacc"),
        int(6)
    );
    assert_eq!(
        ok("mut acc = 0\nfor i in 0..=4 {\n    acc = acc + i\n}\nacc"),
        int(10)
    );

    assert!(matches!(
        err("for x in 5 { }"),
        RuntimeErrorKind::NotIterable { .. }
    ));
}

#[test]
fn blocks_open_child_scopes() {
    // Inner shadow does not leak out of the block.
    assert_eq!(ok("let x = 1\nif true { let x = 99 }\nx"), int(1));
    // Assignment from inside a block reaches the outer mutable binding.
    assert_eq!(ok("mut x = 1\nif true { x = 42 }\nx"), int(42));
}

#[test]
fn collections_support_indexing_and_member_access() {
    assert_eq!(ok("let xs = [10, 20, 30]\nxs[1]"), int(20));
    assert_eq!(ok("let r = {name: 'opaal', count: 2}\nr.count"), int(2));
    assert_eq!(
        ok("let r = {name: 'opaal', count: 2}\nr['name']"),
        Value::string("opaal")
    );

    assert!(matches!(
        err("let xs = [10, 20]\nxs[5]"),
        RuntimeErrorKind::Operation(OperationError::IndexOutOfRange { .. })
    ));
    assert!(matches!(
        err("1 + true"),
        RuntimeErrorKind::Operation(OperationError::UnsupportedOperands { .. })
    ));
}

#[test]
fn deferred_forms_report_precise_errors_with_spans() {
    assert!(matches!(
        err("echo hi"),
        RuntimeErrorKind::ExecutionUnsupported
    ));
    assert!(matches!(
        err("break"),
        RuntimeErrorKind::ControlOutsideLoop {
            control: ControlKind::Break
        }
    ));
    assert!(matches!(
        err("continue"),
        RuntimeErrorKind::ControlOutsideLoop {
            control: ControlKind::Continue
        }
    ));
    assert!(matches!(
        err("return 1"),
        RuntimeErrorKind::ReturnOutsideFunction
    ));

    // The failing node's span is attached: the non-bool condition `3`.
    let file = SourceFile::new(SourceId::new(7), "span.opaal", "if 3 { }");
    let ParseOutcome::Complete(script) = parse_opaal(&file) else {
        panic!("parse");
    };
    let mut scope = ScopeStack::new();
    let error = evaluate(&script, &file, &mut scope).unwrap_err();
    assert_eq!(file.slice(error.span()).unwrap(), "3");
}
