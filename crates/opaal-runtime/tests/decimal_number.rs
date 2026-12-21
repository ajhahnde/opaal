#![forbid(unsafe_code)]

#[path = "support/numeric.rs"]
mod support;

use opaal_runtime::eval::{RuntimeErrorKind, evaluate};
use opaal_runtime::{DecimalNumber, DecimalNumberError, ScopeStack, Value};
use opaal_syntax::{ParseOutcome, SourceFile, SourceId, parse_opaal};

fn assert_number(value: Value, expected: &str) {
    let Value::Number(number) = value else {
        panic!("expected Number, got {}", value.family_name());
    };
    assert_eq!(number, expected.parse::<DecimalNumber>().unwrap());
}

fn raw(source: &str) -> Value {
    let source = SourceFile::new(SourceId::new(1), "decimal", source);
    let ParseOutcome::Complete(script) = parse_opaal(&source) else {
        panic!("source did not parse");
    };
    evaluate(&script, &source, &mut ScopeStack::new()).unwrap()
}

#[test]
fn default_arithmetic_uses_exact_decimal_values() {
    for (source, expected) in [
        ("0.1 + 0.2", "0.3"),
        ("5 / 2", "2.5"),
        ("1 / 3", "0.3333333333333333333333333333333333"),
        ("-5 % 2", "1"),
        ("0x10 + 0.5", "16.5"),
    ] {
        assert_number(raw(source), expected);
        assert_number(support::value(source), expected);
        assert_number(support::session_run(source, Value::Null).unwrap(), expected);
    }
}

#[test]
fn literal_families_follow_static_destination_and_sibling_context() {
    for run in [raw as fn(&str) -> Value, support::value] {
        for (source, expected) in [
            ("let x: Int = 5 / 2\nx", 2),
            ("let i: Int = 5\ni / 2", 2),
            ("let i: Int = 5\n(1 + 2) / i", 0),
            (
                "let i: Int = 5\ndef same[T](a: T, b: T) -> T { return a }\nsame(2, i)",
                2,
            ),
            (
                "let i: Int = 5\ndef same[T](a: T, b: T) -> T { return a }\nsame(i, 2)",
                5,
            ),
        ] {
            assert!(
                matches!(run(source), Value::Int(actual) if actual == expected),
                "{source}"
            );
        }
        assert!(
            matches!(run("let f: Float = 5 / 2\nf"), Value::Float(value) if value.get() == 2.5)
        );
        assert_number(run("let i: Int = 5\ni + 1.5"), "6.5");
    }
}

#[test]
fn inferred_mutable_families_guide_compound_literals() {
    let text = "mut i = @int(5)\ni /= 2\ni";
    for run in [raw as fn(&str) -> Value, support::value] {
        assert!(matches!(run(text), Value::Int(2)));
        assert!(matches!(
            run("mut i = @float(5)\ni = @int(5)\ni /= 2\ni"),
            Value::Int(2)
        ));
        assert!(matches!(
            run("def result() -> Int { mut i = @float(5); i = @int(5); i /= 2; i }\nresult()"),
            Value::Int(2)
        ));
    }
    let mut scope = ScopeStack::new();
    for (id, text) in [(1, "mut i = @int(5)"), (2, "i /= 2\ni")] {
        let source = SourceFile::new(SourceId::new(id), "cell", text);
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("source did not parse");
        };
        let value = evaluate(&script, &source, &mut scope).unwrap();
        if id == 2 {
            assert!(matches!(value, Value::Int(2)));
        }
    }
    assert!(support::try_load("mut i = @int(5)\ni += 1.5").is_err());
}

#[test]
fn retained_any_binding_does_not_anchor_numeric_literals() {
    let mut scope = ScopeStack::new();
    for (id, text) in [
        (1, "let original: Any = @float(0.1)\nlet alias = original"),
        (2, "alias == 0.1"),
    ] {
        let source = SourceFile::new(SourceId::new(id), "cell", text);
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("source did not parse");
        };
        let value = evaluate(&script, &source, &mut scope).unwrap();
        if id == 2 {
            assert_eq!(value, Value::Bool(false));
        }
    }
}

#[test]
fn exact_cross_family_comparisons_and_integral_positions() {
    assert_eq!(
        raw("let f: Float = 0.1\nlet n = 0.1\nf == n"),
        Value::Bool(false)
    );
    assert_eq!(raw("let f: Float = 0.1\nf == 0.1"), Value::Bool(true));
    assert_eq!(
        raw("let f: Float = 0.5\nlet n = 0.5\nf == n"),
        Value::Bool(true)
    );
    assert_number(raw("[10, 20][1.0]"), "20");
    assert_eq!(raw("1.0 in 0..2"), Value::Bool(true));
}

#[test]
fn fractional_positions_report_the_actual_operand() {
    for (text, operand) in [
        ("[1, 2][0.5]", "0.5"),
        ("0..2.5", "2.5"),
        ("1.5 in 0..2", "1.5"),
        ("[1, 2][0.5:2]", "0.5"),
    ] {
        let source = SourceFile::new(SourceId::new(1), "decimal", text);
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("source did not parse");
        };
        let error = evaluate(&script, &source, &mut ScopeStack::new()).unwrap_err();
        assert_eq!(source.slice(error.span()), Ok(operand), "{text}: {error:?}");
    }
}

#[test]
fn checked_decimal_input_has_the_same_reason_in_checker_and_runtime() {
    let lexeme = "12345678901234567890123456789012345";
    let error = support::try_load(lexeme).unwrap_err();
    assert!(
        error
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code() == "SIG035")
    );
    let source = SourceFile::new(SourceId::new(1), "decimal", lexeme);
    let ParseOutcome::Complete(script) = parse_opaal(&source) else {
        panic!("source did not parse");
    };
    let error = evaluate(&script, &source, &mut ScopeStack::new()).unwrap_err();
    assert!(matches!(
        error.kind(),
        RuntimeErrorKind::NumberLiteral {
            reason: DecimalNumberError::PrecisionExceeded
        }
    ));
    assert_eq!(error.span(), source.span(0..lexeme.len()).unwrap());
}

#[test]
fn explicit_conversions_preserve_the_selected_families() {
    assert_number(
        raw("@number(@float(0.1))"),
        "0.1000000000000000055511151231257827",
    );
    assert!(matches!(raw("@int(-2.5)"), Value::Int(-2)));
    assert!(matches!(raw("@float(2.5)"), Value::Float(value) if value.get() == 2.5));
    assert_number(raw("@number(@int(5))"), "5");
    assert!(support::try_load("let n: Number = @int(5)").is_err());
    assert!(support::try_load("def bad[T](a: T) -> T { return 1 }\nbad(1)").is_err());
}

#[test]
fn numeric_patterns_and_aggregate_equality_use_static_family_evidence() {
    assert_eq!(
        raw("let f: Float = 0.1\n(match f { 0.1 => { true }; _ => { false } })"),
        Value::Bool(true)
    );
    assert_eq!(
        raw("let f: Any = @float(0.1)\n(match f { 0.1 => { true }; _ => { false } })"),
        Value::Bool(false)
    );
    assert_eq!(raw("let f: Float = 0.1\n[f] == [0.1]"), Value::Bool(false));
    assert_eq!(raw("let f: Float = 0.5\n[f] == [0.5]"), Value::Bool(true));
    assert_eq!(raw("let f: Float = 0.1\n[f] > [0.1]"), Value::Bool(true));
}

#[test]
fn homogeneous_overloads_use_independent_argument_evidence() {
    assert!(matches!(
        support::value("let i: Int = 5\nmath::min(2, i)"),
        Value::Int(2)
    ));
    assert!(
        matches!(support::value("let f: Float = 5\nmath::min(f, 2)"), Value::Float(value) if value.get() == 2.0)
    );
    assert!(support::try_load("let i: Int = 5\nmath::min(i, 2.5)").is_err());
}

#[test]
fn each_scalar_math_operation_has_a_decimal_overload() {
    for (source, expected) in [
        ("math::abs(-2.5)", "2.5"),
        ("math::min(1, 2.0)", "1"),
        ("math::max(1.0, 2)", "2"),
        ("math::clamp(2.5, 0, 2)", "2"),
        ("math::floor(-1.1)", "-2"),
        ("math::ceil(-1.1)", "-1"),
        ("math::round(-1.5)", "-2"),
        ("math::sqrt(2)", "1.414213562373095048801688724209698"),
        (
            "math::sqrt(1e-6143)",
            "3.162277660168379331998893544432719e-3072",
        ),
    ] {
        assert_number(support::value(source), expected);
        assert_number(support::session_run(source, Value::Null).unwrap(), expected);
    }
    assert!(
        matches!(support::value("let f: Float = 81\nmath::sqrt(f)"), Value::Float(value) if value.get() == 9.0)
    );
    assert!(support::try_load("let i: Int = 81\nmath::sqrt(i)").is_err());
    assert!(support::session_run("math::sqrt(-1)", Value::Null).is_err());
    assert!(support::session_run("math::clamp(1, 2, 0)", Value::Null).is_err());
    let erased = "let hidden: Any = input\nmath::min(hidden, 2)";
    assert!(support::session_run(erased, Value::Int(1)).is_err());
    assert_number(
        support::session_run(erased, Value::Number("1".parse().unwrap())).unwrap(),
        "1",
    );
}

#[test]
fn list_count_overloads_share_generic_element_inference() {
    let source = "import std::list as list\nlist::take[Float]([1, 2], 1.0)";
    let Value::List(items) = support::value(source) else {
        panic!("expected list")
    };
    assert!(matches!(items.as_ref(), [Value::Float(value)] if value.get() == 1.0));
    let source = "import std::list as list\nlist::drop([1, 2, 3], @int(1))";
    let Value::List(items) = support::session_run(source, Value::Null).unwrap() else {
        panic!("expected list")
    };
    assert!(
        matches!(items.as_ref(), [Value::Number(a), Value::Number(b)] if a.to_string() == "2" && b.to_string() == "3")
    );
    for count in ["1.1", "-1", "9223372036854775808"] {
        assert!(
            support::session_run(
                &format!("import std::list as list\nlist::take([1, 2], {count})"),
                Value::Null
            )
            .is_err()
        );
    }
    assert!(support::try_load("import std::list as list\nlist::take([1, 2], @float(1))").is_err());
}

#[test]
fn concrete_callback_context_selects_literals_before_invocation() {
    let source = "import std::list as list\nlet values: List[Float] = [0.1]\nlist::filter[Float](values, {|x| x == 0.1})";
    for run in [support::value as fn(&str) -> Value, |text| {
        support::session_run(text, Value::Null).unwrap()
    }] {
        let Value::List(items) = run(source) else {
            panic!("expected list")
        };
        assert!(matches!(items.as_ref(), [Value::Float(value)] if value.get() == 0.1));
    }
}

#[test]
fn generic_collections_records_and_payloads_use_later_static_evidence() {
    let value = support::value(
        "def same[T](a: T, b: T) -> T { a }\nlet ints: List[Int] = [3]\nsame([1, 2], ints)",
    );
    assert!(
        matches!(value, Value::List(items) if matches!(items.as_ref(), [Value::Int(1), Value::Int(2)]))
    );
    let value = support::value(
        "type Pair[T] = { first: T, second: T }\nlet i: Int = 2\nlet pair = Pair { first: 1, second: i }\npair",
    );
    assert!(
        matches!(value, Value::NominalRecord(pair) if matches!(pair.get("first"), Some(Value::Int(1))))
    );
    let value = support::value("enum Pair[T] { Both(T, T) }\nlet i: Int = 2\nPair::Both(1, i)");
    assert!(
        matches!(value, Value::Variant(pair) if matches!(pair.payload(), [Value::Int(1), Value::Int(2)]))
    );
    let value =
        support::value("import std::list as list\nlist::map([1, 2], {|x: Int| -> Int x + 1})");
    assert!(
        matches!(value, Value::List(items) if matches!(items.as_ref(), [Value::Int(2), Value::Int(3)]))
    );
}

#[test]
fn generic_composite_slots_collect_fixed_leaves_before_selecting_literals() {
    let source = "def combine[T, U](a: (T, U), b: (T, U)) -> (T, U) { a }\n\
                  let i: Int = 2\nlet f: Float = 3\ncombine((1, f), (i, 4))";
    for run in [raw as fn(&str) -> Value, support::value] {
        for source in [
            source,
            "def same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame((1, f), (i, 4))",
            "type Pair[T] = { first: T, second: T }\nlet i: Int = 2\nlet f: Float = 3\nlet pair = Pair { first: (1, f), second: (i, 4) }\npair.first",
            "type Box[T] = { value: T }\ndef same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nlet box = same(Box { value: (1, f) }, Box { value: (i, 4) })\nbox.value",
            "def same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame(if true { (1, f) } else { (i, 4) }, (i, f))",
            "def same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame(if true { (1, f) } else { (i, 4) }, (1, 2))",
            "def same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame((1, 3), match (i, f) { (x, y) => { (x, y) }; _ => { (1, 2) } })",
        ] {
            let Value::Tuple(items) = run(source) else {
                panic!("expected tuple: {source}");
            };
            assert!(
                matches!(items.as_ref(), [Value::Int(1), Value::Float(value)] if value.get() == 3.0),
                "{source}"
            );
        }
        let Value::Tuple(items) = run(
            "def same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame([(1, f)], [(i, 4)])[0]",
        ) else {
            panic!("expected list element tuple");
        };
        assert!(
            matches!(items.as_ref(), [Value::Int(1), Value::Float(value)] if value.get() == 3.0)
        );
        let Value::Variant(pair) = run(
            "enum Pair[T, U] { Both(T, U) }\ndef same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame(Pair::Both(1, f), Pair::Both(i, 4))",
        ) else {
            panic!("expected variant");
        };
        assert!(
            matches!(pair.payload(), [Value::Int(1), Value::Float(value)] if value.get() == 3.0)
        );
    }
    assert!(support::try_load("def same[T](a: T, b: T) -> T { a }\nlet i: Int = 2\nlet f: Float = 3\nsame((i, 1), (f, 4))").is_err());
}

#[test]
fn standalone_word_spread_and_closure_keep_static_numeric_context() {
    use opaal_runtime::eval::{
        Completion, EvalLimits, apply_callable, evaluate_closure_argument, expand_spread,
        expand_word,
    };
    use opaal_runtime::{BindingMutability, Environment};
    use opaal_syntax::{CommandItemKind, StageKind, StatementKind};

    let source = SourceFile::new(
        SourceId::new(1),
        "decimal",
        "show {i / 2} ...{[i / 2]} {|x: Int| -> Int x / 2}",
    );
    let ParseOutcome::Complete(script) = parse_opaal(&source) else {
        panic!("source did not parse");
    };
    let StatementKind::Job(job) = script.statements()[0].kind() else {
        panic!("expected job");
    };
    let StageKind::Command(command) = job.chain.or_terms()[0].and_terms()[0].stages()[0].kind()
    else {
        panic!("expected command");
    };
    let mut scope = ScopeStack::new();
    scope
        .declare("i", BindingMutability::Immutable, &Value::Int(5))
        .unwrap();
    let CommandItemKind::Word(word) = command.items[0].kind() else {
        panic!("expected word");
    };
    assert_eq!(expand_word(word, &source, &mut scope).unwrap().value(), "2");
    let CommandItemKind::Spread(expression) = command.items[1].kind() else {
        panic!("expected spread");
    };
    let words = expand_spread(expression, command.items[1].span(), &source, &mut scope).unwrap();
    assert_eq!(words[0].value(), "2");
    let CommandItemKind::Closure(closure) = command.items[2].kind() else {
        panic!("expected closure");
    };
    let callable = evaluate_closure_argument(closure, &source, &scope).unwrap();
    let result = apply_callable(
        &callable,
        &[Value::Int(5)],
        &source,
        closure.span,
        &mut Environment::new(),
        &EvalLimits::default(),
    )
    .unwrap();
    assert!(matches!(result, Completion::Value(Value::Int(2))));
}

#[test]
fn imported_inferred_numeric_values_keep_their_family() {
    assert!(support::try_load("import './decimal-policy.opaal'::{limit}\ndef typed(value: Int) -> Int { value }\ntyped(limit)").is_err());
    assert_number(
        support::value("import './decimal-policy.opaal'::{limit}\nlimit / 2"),
        "2.5",
    );
    assert!(matches!(
        support::value("import './decimal-policy.opaal'::{count}\ncount / 2"),
        Value::Int(2)
    ));
}
