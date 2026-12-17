#![forbid(unsafe_code)]
#[path = "support/numeric.rs"]
mod support;
use opaal_runtime::Value;
use support::{float, session_run, try_load, value};

#[test]
fn every_known_tuple_position_rejects_mixed_families_and_wrong_arity() {
    for source in [
        "math::min(1, 2.0)",
        "math::min(1.0, 2)",
        "math::max(1, 2.0)",
        "math::clamp(1.0, 0, 2)",
        "math::clamp(1, 0.0, 2)",
        "math::clamp(1, 0, 2.0)",
        "math::floor(1)",
        "math::ceil(1)",
        "math::round(1)",
        "math::sqrt(1)",
        "math::abs('x')",
        "math::min(1)",
        "math::abs(1, 2)",
        "math::min[Int](1, 2)",
        "math::sqrt[Float](1.0)",
    ] {
        assert!(try_load(source).is_err(), "accepted {source}");
    }
}

#[test]
fn dynamic_and_unresolved_inputs_keep_candidates_until_concrete_dispatch() {
    for (input, expected) in [("1", Value::Int(1)), ("1.0", float(1.0))] {
        assert_eq!(
            value(&format!("let x: Any = {input}\nmath::abs(x)")),
            expected
        );
    }
    for source in [
        "let x: Any = 'x'\nmath::abs(x)",
        "let x: Any = 2.0\nmath::min(1, x)",
        "let x: Any = 1.0\nmath::clamp(x, 0, 2)",
    ] {
        assert!(
            try_load(source).is_ok(),
            "dynamic input must defer: {source}"
        );
        assert!(
            session_run(source, Value::Null).is_err(),
            "concrete mismatch: {source}"
        );
    }
    for source in [
        "let x: Any = 1\nmath::min(x, 'x')",
        "let x: Any = 1\nmath::clamp(x, 0, 2.0)",
        "let x: Any = 1\nmath::clamp(1, x, 2.0)",
    ] {
        assert!(try_load(source).is_err(), "known contradiction: {source}");
    }
    for source in [
        "def forward[T](x: T) { return math::abs(x) }\nforward(3)",
        "def forward[T](x: T) { return math::min(x, x) }\nforward(3)",
    ] {
        assert_eq!(value(source), Value::Int(3));
    }
    assert_eq!(
        value("def forward[T](x: T) -> Float { return math::sqrt(x) }\nforward(81.0)"),
        float(9.0)
    );
    assert!(
        session_run(
            "let x: Any = 2\nlet result: Float = math::abs(x)",
            Value::Null
        )
        .is_err()
    );
    assert!(try_load("let result: Float = math::abs(2)").is_err());
    for source in [
        "let x: Any = 1.0\nlet result: Float = math::min(x, 2.0)\nresult",
        "let x: Any = 2.0\nlet result: Float = math::min(1.0, x)\nresult",
        "let x: Any = 1.0\nmath::clamp(x, 0.0, 2.0)",
        "let x: Any = 0.0\nmath::clamp(1.0, x, 2.0)",
        "let x: Any = 2.0\nmath::clamp(1.0, 0.0, x)",
        "def forward[T](x: T) -> T { return math::abs(x) }\nforward(-1.0)",
    ] {
        assert_eq!(value(source), float(1.0), "{source}");
    }
    assert_eq!(
        value("let a: Any = -1\nlet b: Any = 2\nmath::min(a, b)"),
        Value::Int(-1)
    );
}

#[test]
fn aliases_callbacks_length_and_argument_order_preserve_released_contracts() {
    assert_eq!(
        value("import './api.opaal' as api\napi::math::max(2.0, 3.0)"),
        float(3.0)
    );
    assert_eq!(
        value("import std::list as list\nlist::map([-2, 3], {|x: Int| -> Int math::abs(x)})"),
        Value::list(vec![Value::Int(2), Value::Int(3)])
    );
    assert_eq!(
        value("import std::value as values\nvalues::length[Int]([1, 2])"),
        Value::Int(2)
    );
    let error = session_run("def left() -> Int { throw 'left argument' }\ndef right() -> Int { throw 'right argument' }\nmath::min(left(), right())", Value::Null).unwrap_err().render().to_owned();
    assert!(error.contains("left argument"));
    assert!(!error.contains("right argument"));
    assert!(try_load("math::mean(1.0)").is_err());
    assert!(try_load("[1] | math::abs").is_err());
}

#[test]
fn number_arithmetic_and_absolute_value_keep_the_concrete_family() {
    let values = value(
        "let whole: Number = -5\nlet fraction: Number = -2.5\n\
         let a: Number = math::abs(whole)\nlet b: Number = math::abs(fraction)\n\
         (a, b, whole / 2, fraction / 2, 2 / whole, 2.0 / whole, @int(fraction), @float(whole))",
    );
    let Value::Tuple(values) = values else {
        panic!("expected numeric results");
    };
    assert!(matches!(
        values.as_ref(),
        [
            Value::Int(5),
            Value::Float(_),
            Value::Int(-3),
            Value::Float(_),
            Value::Int(-1),
            Value::Float(_),
            Value::Int(-2),
            Value::Float(_)
        ]
    ));
    assert_eq!(values[1], float(2.5));
    assert_eq!(values[3], float(-1.25));
    assert_eq!(values[5], float(-0.4));
    assert_eq!(values[7], float(-5.0));

    assert_eq!(
        value("let n: Number = 1\nlet opaque: Any = n\nmath::min((opaque), 2)"),
        Value::Int(1)
    );

    for (header, call) in [
        ("import std::math::{abs as magnitude}", "magnitude(n)"),
        ("import './api.opaal' as api", "api::math::abs(n)"),
    ] {
        assert_eq!(
            value(&format!("{header}\nlet n: Number = -2.5\n{call}")),
            float(2.5)
        );
    }
    let error = session_run(
        "let n: Number = -9223372036854775807 - 1\nmath::abs(n)",
        Value::Null,
    )
    .unwrap_err();
    assert!(error.render().contains("overflow"));
}

#[test]
fn number_is_refused_at_fixed_numeric_operands_and_overloads() {
    for (expression, code) in [
        ("math::min(n, 2)", "SIG004"),
        ("math::min(2, n)", "SIG004"),
        ("math::max(n, 2)", "SIG004"),
        ("math::max(2, n)", "SIG004"),
        ("math::clamp(n, 1, 2)", "SIG004"),
        ("math::clamp(2, n, 3)", "SIG004"),
        ("math::clamp(2, 1, n)", "SIG004"),
        ("math::min(n, n)", "SIG004"),
        ("math::floor(n)", "SIG004"),
        ("math::ceil(n)", "SIG004"),
        ("math::round(n)", "SIG004"),
        ("math::sqrt(n)", "SIG004"),
        ("[1][n]", "SIG004"),
        ("[1][n:1]", "SIG032"),
        ("[1][0:n]", "SIG032"),
        ("n..2", "SIG004"),
        ("1..=n", "SIG004"),
        ("n in 1..2", "SIG004"),
    ] {
        let error = try_load(&format!("let n: Number = 1\nlet result = {expression}"))
            .expect_err("Number must not fit a concrete numeric operand");
        assert!(
            error
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code() == code),
            "{expression}: {error:?}"
        );
    }
    for types in ["Int", "Float"] {
        assert!(
            try_load(&format!(
                "let n: Number = 1\nlet result: {types} = math::abs(n)"
            ))
            .is_err()
        );
    }
    assert!(try_load("mut n: Int = 1\nlet value: Number = 2\nn += value").is_err());
    assert!(
        try_load("import std::list as list\nlet n: Number = 1\nlist::take([1, 2], n)").is_err()
    );
    assert_eq!(value("mut n: Number = 1\nn += 2.5\nn"), float(3.5));
}

#[test]
fn number_arithmetic_infers_the_result_for_each_operand_order() {
    for operator in ["+", "-", "*", "/", "%"] {
        for (left, right, result) in [
            ("Int", "Int", "Int"),
            ("Int", "Number", "Number"),
            ("Number", "Int", "Number"),
            ("Number", "Number", "Number"),
            ("Float", "Number", "Float"),
            ("Number", "Float", "Float"),
        ] {
            let source = |kind| {
                format!(
                    "def combine(left: {left}, right: {right}) -> {kind} {{ return left {operator} right }}"
                )
            };
            assert!(
                try_load(&source(result)).is_ok(),
                "{left} {operator} {right}"
            );
            for other in ["Int", "Float"] {
                if other != result {
                    let error = try_load(&source(other))
                        .expect_err("a different concrete result type must be refused");
                    assert!(
                        error
                            .diagnostics()
                            .iter()
                            .any(|diagnostic| diagnostic.code() == "SIG005"),
                        "{left} {operator} {right} as {other}: {error:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn number_list_callbacks_check_variance_and_sort_concrete_values() {
    let prefix = "import std::list as list";
    assert_eq!(
        value(&format!(
            "{prefix}\nlist::map([1, 2], {{|x: Number| -> Int @int(x)}})"
        )),
        Value::list(vec![Value::Int(1), Value::Int(2)])
    );
    assert_eq!(
        value(&format!(
            "{prefix}\nlet items: List[Number] = []\nlist::map(items, {{|x: Number| -> Int @int(x)}})"
        )),
        Value::list(vec![])
    );
    assert_eq!(
        value(&format!(
            "{prefix}\nlet items: List[Number] = list::map([1, 2], {{|x: Int| -> Int x}})\nitems"
        )),
        Value::list(vec![Value::Int(1), Value::Int(2)])
    );
    assert!(
        try_load(&format!(
            "{prefix}\nlet items: List[Number] = []\nlist::map(items, {{|x: Int| -> Int x}})"
        ))
        .is_err()
    );
    let sorted = value(&format!(
        "{prefix}\nlet items: List[Number] = [9007199254740993, 9007199254740992.0, 0]\nlist::sort(items)"
    ));
    let Value::List(items) = sorted else {
        panic!("sort must return a list");
    };
    assert!(matches!(
        items.as_ref(),
        [Value::Int(0), Value::Float(_), Value::Int(9007199254740993)]
    ));
    assert_eq!(items[1], float(9007199254740992.0));
}
