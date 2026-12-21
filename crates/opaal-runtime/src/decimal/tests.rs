use super::*;
use std::cell::Cell;

fn number(text: &str) -> DecimalNumber {
    text.parse().unwrap()
}

fn expected(result: ResultOf<DecimalNumber, Infallible>, text: &str) {
    match (result, text) {
        (Err(KernelError::DivisionByZero), "DivisionByZero")
        | (Err(KernelError::Operation(DecimalOperationError::Overflow)), "Overflow")
        | (Err(KernelError::Operation(DecimalOperationError::Underflow)), "Underflow") => {}
        (Ok(actual), text) => assert_eq!(actual, number(text)),
        (actual, text) => panic!("expected {text}, got {actual:?}"),
    }
}

fn compare(order: Ordering, expected: &str) {
    let order = match order {
        Ordering::Less => "-1",
        Ordering::Equal => "0",
        Ordering::Greater => "1",
    };
    assert_eq!(order, expected);
}

fn binary(bits: &str) -> FiniteFloat {
    FiniteFloat::new(f64::from_bits(u64::from_str_radix(bits, 16).unwrap())).unwrap()
}

#[test]
fn rational_oracle() {
    for (index, line) in include_str!("../../tests/support/decimal_oracle.tsv")
        .lines()
        .skip(1)
        .enumerate()
    {
        let fields: Vec<_> = line.split('\t').collect();
        let [operation, a, b, answer] = fields.as_slice() else {
            panic!("line {}", index + 2)
        };
        let result = std::panic::catch_unwind(|| {
            let mut poll = || Ok::<_, Infallible>(());
            let mut kernel = Kernel::new(&mut poll);
            match *operation {
                "+" => expected(kernel.add(number(a), number(b)), answer),
                "-" => expected(kernel.add(number(a), number(b).negated()), answer),
                "*" => expected(kernel.multiply(number(a), number(b)), answer),
                "/" => expected(kernel.divide(number(a), number(b)), answer),
                "%" => expected(kernel.remainder(number(a), number(b)), answer),
                "cmp" => compare(number(a).cmp(&number(b)), answer),
                "radix" => expected(kernel.parse_source(a), answer),
                "floor" => expected(kernel.integral(number(a), IntegralRounding::Floor), answer),
                "ceil" => expected(kernel.integral(number(a), IntegralRounding::Ceil), answer),
                "round" => expected(kernel.integral(number(a), IntegralRounding::Round), answer),
                "sqrt" => expected(kernel.sqrt(number(a)), answer),
                "from_float" => expected(kernel.float_to_decimal(binary(a)), answer),
                "cmp_float" => compare(kernel.compare_float(number(a), binary(b)).unwrap(), answer),
                "to_float" => match (kernel.decimal_to_float(number(a)), *answer) {
                    (
                        Err(KernelError::Operation(DecimalOperationError::FloatConversionOverflow)),
                        "FloatConversionOverflow",
                    )
                    | (
                        Err(KernelError::Operation(
                            DecimalOperationError::FloatConversionUnderflow,
                        )),
                        "FloatConversionUnderflow",
                    ) => {}
                    (Ok(actual), bits) => assert_eq!(actual, binary(bits)),
                    (actual, expected) => panic!("expected {expected}, got {actual:?}"),
                },
                other => panic!("unknown vector operation {other}"),
            }
        });
        assert!(result.is_ok(), "oracle line {}: {line}", index + 2);
    }
}

#[test]
fn exact_construction_and_canonical_text() {
    for (text, canonical) in [
        ("+000.0000e-999999999999", "0"),
        ("-0e+99999999999999", "0"),
        ("000002.3000", "2.3"),
        ("1e-6", "0.000001"),
        ("1e-7", "1e-7"),
        ("1e33", "1000000000000000000000000000000000"),
        ("1e34", "1e34"),
        ("-1.20e6144", "-1.2e6144"),
        ("1e-6143", "1e-6143"),
        (
            "9999999999999999999999999999999999e6111",
            "9.999999999999999999999999999999999e6144",
        ),
        (
            "-1.234567890123456789012345678901234e-6",
            "-0.000001234567890123456789012345678901234",
        ),
    ] {
        let value = number(text);
        assert_eq!(value.to_string(), canonical);
        assert_eq!(number(canonical), value);
        assert!(canonical.len() <= 43);
        assert_eq!(
            DecimalNumber::from_parts(value.negative(), value.coefficient(), value.exponent()),
            Ok(value)
        );
    }
    for text in [
        "", "+", ".1", "1.", "1e", "1e+", "1_0", " 1", "1 ", "NaN", "inf", "0x1", "0eX", "0.0.0",
        "١",
    ] {
        assert_eq!(
            text.parse::<DecimalNumber>(),
            Err(DecimalNumberError::InvalidSyntax),
            "{text}"
        );
    }
    for text in ["1e-6144", "1e6145", "1e999999999999", "1e-99999999999"] {
        assert_eq!(
            text.parse::<DecimalNumber>(),
            Err(DecimalNumberError::ExponentOutOfRange)
        );
    }
    assert_eq!(
        "12345678901234567890123456789012345".parse::<DecimalNumber>(),
        Err(DecimalNumberError::PrecisionExceeded)
    );
    assert_eq!(
        DecimalNumber::from_parts(true, 0, 0),
        Err(DecimalNumberError::NonCanonicalParts)
    );
    assert_eq!(
        DecimalNumber::from_parts(false, 0, 1),
        Err(DecimalNumberError::NonCanonicalParts)
    );
    assert_eq!(
        DecimalNumber::from_parts(false, 10, 0),
        Err(DecimalNumberError::NonCanonicalParts)
    );
    assert_eq!(
        DecimalNumber::from_parts(false, COEFFICIENT_LIMIT, 0),
        Err(DecimalNumberError::PrecisionExceeded)
    );
    let max = format!("0e{}", "9".repeat(TOKEN_LIMIT - 2));
    assert_eq!(number(&max), DecimalNumber::ZERO);
    assert_eq!(
        (max + "9").parse::<DecimalNumber>(),
        Err(DecimalNumberError::TokenTooLong)
    );
    let padded = format!("1{}e-4000", "0".repeat(4000));
    assert_eq!(number(&padded), number("1"));
}

#[test]
fn radix_and_integer_projection() {
    let mut poll = || Ok::<_, Infallible>(());
    let mut kernel = Kernel::new(&mut poll);
    for (text, expected) in [
        ("0x20000000000001", "9007199254740993"),
        ("0b1010", "10"),
        ("0o100", "64"),
        ("0X0", "0"),
        (
            "0x4ee2d6d415b85acef8100000000",
            "100000000000000000000000000000000",
        ),
    ] {
        assert_eq!(
            kernel.parse_source(text).unwrap(),
            number(expected),
            "{text}"
        );
    }
    for text in ["0x", "0b2", "0o8", "0x1_0"] {
        assert!(
            matches!(
                kernel.parse_source(text),
                Err(KernelError::Input(DecimalNumberError::InvalidSyntax))
            ),
            "{text}"
        );
    }
    let padded = format!("0x{}1", "0".repeat(TOKEN_LIMIT - 3));
    assert_eq!(kernel.parse_source(&padded).unwrap(), number("1"));
    let huge = format!("0x{}", "f".repeat(TOKEN_LIMIT - 2));
    assert!(matches!(
        kernel.parse_source(&huge),
        Err(KernelError::Input(DecimalNumberError::PrecisionExceeded))
    ));
    assert!(matches!(
        kernel.parse_source(&(huge + "f")),
        Err(KernelError::Input(DecimalNumberError::TokenTooLong))
    ));
    for value in [i64::MIN, i64::MAX, 0, 1, -1, 9007199254740993] {
        let decimal = kernel.int_to_decimal(value).unwrap();
        assert_eq!(kernel.decimal_to_int(decimal, true).unwrap(), value);
    }
    for (text, expected) in [
        ("-9223372036854775808.9", i64::MIN),
        ("9223372036854775807.9", i64::MAX),
        ("-2.9", -2),
        ("1e-6143", 0),
    ] {
        assert_eq!(
            kernel.decimal_to_int(number(text), false).unwrap(),
            expected
        );
        assert!(matches!(
            kernel.decimal_to_int(number(text), true),
            Err(KernelError::Operation(
                DecimalOperationError::FractionalPosition
            ))
        ));
    }
    for text in ["9223372036854775808", "-9223372036854775809", "2e6144"] {
        assert!(matches!(
            kernel.decimal_to_int(number(text), true),
            Err(KernelError::Operation(
                DecimalOperationError::PositionOutOfRange
            ))
        ));
        assert!(matches!(
            kernel.decimal_to_int(number(text), false),
            Err(KernelError::Operation(
                DecimalOperationError::IntConversionOutOfRange
            ))
        ));
    }
}

#[test]
fn bounded_scratch_and_interruptions() {
    let a = number("9999999999999999999999999999999999e6111");
    let b = number("1000000000000000000000000000000001e-6176");
    let polls = Cell::new(0);
    let mut charge = || {
        polls.set(polls.get() + 1);
        Ok::<_, ()>(())
    };
    let mut kernel = Kernel::new(&mut charge);
    assert_eq!(kernel.add(a, b).unwrap(), a);
    assert_eq!(kernel.peak_scratch, 12_322);
    let work = kernel.work_units;
    assert_eq!(polls.get(), work.div_ceil(WORK_CHUNK));
    let total = polls.get();
    assert!(total > 48);
    for stop in 0..total {
        let attempts = Cell::new(0);
        let mut charge = || {
            let seen = attempts.get();
            attempts.set(seen + 1);
            if seen == stop { Err(stop) } else { Ok(()) }
        };
        let mut kernel = Kernel::new(&mut charge);
        assert!(matches!(kernel.add(a, b), Err(KernelError::Interrupted(at)) if at == stop));
        assert_eq!(kernel.work_units, stop * WORK_CHUNK);
    }
    let mut charge = || Ok::<_, ()>(());
    let mut kernel = Kernel::new(&mut charge);
    let huge = format!("0x{}", "f".repeat(TOKEN_LIMIT - 2));
    assert!(matches!(
        kernel.parse_source(&huge),
        Err(KernelError::Input(DecimalNumberError::PrecisionExceeded))
    ));
    assert!(kernel.peak_scratch < 10_000);
    assert!(kernel.work_units < 200_000);
    let extreme_radix_work = kernel.work_units;
    let extreme_radix_scratch = kernel.peak_scratch;
    let long_zero = format!("0e{}", "9".repeat(TOKEN_LIMIT - 2));
    for stop in [0, 1, 8, 15] {
        let attempts = Cell::new(0);
        let mut charge = || {
            let seen = attempts.get();
            attempts.set(seen + 1);
            if seen == stop { Err(stop) } else { Ok(()) }
        };
        let mut kernel = Kernel::new(&mut charge);
        assert!(
            matches!(kernel.parse(&long_zero), Err(KernelError::Interrupted(at)) if at == stop)
        );
        assert_eq!(kernel.work_units, stop * WORK_CHUNK);
    }
    for stop in [0, 1, 8] {
        let attempts = Cell::new(0);
        let mut charge = || {
            let seen = attempts.get();
            attempts.set(seen + 1);
            if seen == stop { Err(stop) } else { Ok(()) }
        };
        let mut kernel = Kernel::new(&mut charge);
        assert!(matches!(
            kernel.compare_float(number("0.1"), binary("0000000000000001")),
            Err(KernelError::Interrupted(at)) if at == stop
        ));
        assert_eq!(kernel.work_units, stop * WORK_CHUNK);
    }
    let mut charge = || Ok::<_, ()>(());
    let mut kernel = Kernel::new(&mut charge);
    assert_eq!(
        kernel
            .remainder(number("-1e-6143"), number("1e6144"))
            .unwrap(),
        number("1e6144")
    );
    assert!(kernel.peak_scratch <= 12_322);
    println!(
        "aligned addition: {work} work units, {total} polls, 12322 scratch bytes; maximal radix token: {extreme_radix_work} work units, {extreme_radix_scratch} scratch bytes; opposite-sign extreme remainder: {} work units, {} scratch bytes",
        kernel.work_units, kernel.peak_scratch
    );
}

#[test]
fn square_root_work_is_bounded_and_interruptible() {
    let value = number("1e6144");
    let polls = Cell::new(0);
    let mut poll = || {
        polls.set(polls.get() + 1);
        Ok::<_, usize>(())
    };
    let mut kernel = Kernel::new(&mut poll);
    assert_eq!(kernel.sqrt(value).unwrap(), number("1e3072"));
    assert_eq!(kernel.peak_scratch, 68);
    assert!(kernel.work_units < 500);
    assert_eq!(polls.get(), kernel.work_units.div_ceil(WORK_CHUNK));
    assert!(polls.get() >= 2);
    for stop in 0..polls.get() {
        let mut attempts = 0;
        let mut charge = || {
            let seen = attempts;
            attempts += 1;
            if seen == stop { Err(stop) } else { Ok(()) }
        };
        let mut kernel = Kernel::new(&mut charge);
        assert!(matches!(kernel.sqrt(value), Err(KernelError::Interrupted(at)) if at == stop));
        assert_eq!(kernel.work_units, stop * WORK_CHUNK);
    }
}
