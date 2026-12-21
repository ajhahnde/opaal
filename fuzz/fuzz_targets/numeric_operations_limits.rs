#![no_main]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use libfuzzer_sys::fuzz_target;
use opaal_platform::FakePlatform;
use opaal_runtime::eval::{CancellationToken, EvalLimits, FakeClock, ResourceBudget};
use opaal_runtime::module::{
    ModuleCanonicalizer, ModuleId, ModulePathError, ModuleSourceError, ModuleSourceLoader,
};
use opaal_runtime::outcome::PrimaryOutcome;
use opaal_runtime::plan::SessionOptions;
use opaal_runtime::resolve::ExecutableProbe;
use opaal_runtime::session::{Session, SubmitError, SubmitOutcome};
use opaal_runtime::{BindingMutability, DecimalNumber, Environment, ScopeStack, Value};

struct Source(String);

impl ModuleCanonicalizer for Source {
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, ModulePathError> {
        (path == Path::new("/fuzz/main.opaal"))
            .then(|| path.to_path_buf())
            .ok_or_else(|| ModulePathError::new("local imports are unavailable"))
    }
}

impl ModuleSourceLoader for Source {
    fn load(&self, module: &ModuleId) -> Result<Vec<u8>, ModuleSourceError> {
        (module.path() == Path::new("/fuzz/main.opaal"))
            .then(|| self.0.as_bytes().to_vec())
            .ok_or_else(|| ModuleSourceError::new("local imports are unavailable"))
    }
}

struct NoExecutables;

impl ExecutableProbe for NoExecutables {
    fn is_executable(&self, _: &OsStr) -> bool {
        panic!("pure numeric operations must not resolve executables")
    }
}

fn execute(source: &Source, input: Value, limits: EvalLimits) -> PrimaryOutcome<Value, String> {
    let mut scope = ScopeStack::new();
    scope
        .declare("input", BindingMutability::Immutable, &input)
        .unwrap();
    let mut session = Session::with_scope(
        scope,
        "/fuzz",
        Environment::new(),
        SessionOptions::default(),
    );
    match session.submit_with_source_loader_and_limits(
        "main.opaal",
        &source.0,
        source,
        source,
        &limits,
        &NoExecutables,
        &FakePlatform::full(),
        &FakeClock::new(),
        &mut Vec::new(),
    ) {
        Ok((SubmitOutcome::Continued, value)) => PrimaryOutcome::Completed(value),
        Ok((SubmitOutcome::Cancelled(reason), _)) => PrimaryOutcome::Cancelled(reason),
        Err(SubmitError::Runtime { rendered, .. } | SubmitError::Diagnostic(rendered)) => {
            PrimaryOutcome::Error(rendered)
        }
        other => panic!(
            "generated pure source must analyze without host effects: {other:?}\n{}",
            source.0
        ),
    }
}

fuzz_target!(|data: &[u8]| {
    let mut bytes = [0_u8; 32];
    let count = data.len().min(bytes.len());
    bytes[..count].copy_from_slice(&data[..count]);
    // Keep the existing 32-byte scalar-math seed format. Longer inputs
    // exercise exact decimal construction and the five arithmetic operators.
    let arithmetic = data.get(32).map(|selector| usize::from(selector % 5));
    if let Some(text) = data
        .get(33..)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        && let Ok(number) = text.parse::<DecimalNumber>()
    {
        assert_eq!(number.to_string().parse::<DecimalNumber>().unwrap(), number);
    }
    let mut values = Vec::new();
    for index in 0..3 {
        let mut raw = [0_u8; 8];
        raw.copy_from_slice(&bytes[index * 8..index * 8 + 8]);
        let bits = u64::from_le_bytes(raw);
        let value = if arithmetic.is_some() {
            let coefficient = ((u128::from(bits) << 64)
                | u128::from(u64::from_le_bytes(bytes[8..16].try_into().unwrap())))
                % 10_u128.pow(34);
            let exponent = i32::from(bytes[30 + index % 2]) * 12_287 / 255 - 6176;
            let sign = if bytes[24 + index] & 1 == 0 { "" } else { "-" };
            let number = format!("{sign}{coefficient}e{exponent}").parse::<DecimalNumber>();
            match number {
                Ok(number) => {
                    assert_eq!(number.to_string().parse::<DecimalNumber>().unwrap(), number);
                    Value::Number(number)
                }
                Err(_) => Value::Null,
            }
        } else {
            match bytes[24 + index] % 4 {
                0 => Value::Int(bits as i64),
                1 => match opaal_runtime::FiniteFloat::new(f64::from_bits(bits)) {
                    Ok(value) => Value::Float(value),
                    Err(_) => {
                        assert!(!f64::from_bits(bits).is_finite());
                        Value::Null
                    }
                },
                3 => {
                    let exponent = i32::from(bytes[30 + index % 2]) * 48 - 6143;
                    let text = format!("{}e{exponent}", bits as i64);
                    match text.parse::<DecimalNumber>() {
                        Ok(value) => {
                            assert_eq!(value.to_string().parse::<DecimalNumber>().unwrap(), value);
                            Value::Number(value)
                        }
                        Err(_) => Value::Null,
                    }
                }
                _ => Value::string("wrong numeric family"),
            }
        };
        values.push(value);
    }
    let names = [
        "abs", "min", "max", "clamp", "floor", "ceil", "round", "sqrt",
    ];
    let operation = usize::from(bytes[27] % 8);
    let arity = if arithmetic.is_some() {
        2
    } else {
        match operation {
            1 | 2 => 2,
            3 => 3,
            _ => 1,
        }
    };
    let args = (0..arity)
        .map(|index| format!("input[{index}]"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = if let Some(index) = arithmetic {
        let operator = ["+", "-", "*", "/", "%"][index];
        Source(format!("input[0] {operator} input[1]"))
    } else {
        Source(format!(
            "import std::math as math\nmath::{}({args})",
            names[operation]
        ))
    };
    let input = Value::list(values.clone());
    let generous = execute(
        &source,
        input.clone(),
        EvalLimits::pure_opaal(CancellationToken::never(), ResourceBudget::default()),
    );
    if let PrimaryOutcome::Completed(Value::Float(value)) = &generous {
        assert!(value.get().is_finite());
        if value.get() == 0.0 {
            assert_eq!(value.get().to_bits(), 0);
        }
    }
    if let PrimaryOutcome::Completed(result) = &generous {
        let family = values[0].family_name();
        assert!(matches!(family, "int" | "float" | "number"));
        assert!(arithmetic.is_some() || operation < 4 || family != "int");
        assert_eq!(result.family_name(), family);
        assert!(
            values[..arity]
                .iter()
                .all(|value| value.family_name() == family)
        );
        if let Value::Number(number) = result {
            assert_eq!(
                number.to_string().parse::<DecimalNumber>().unwrap(),
                *number
            );
        }
    }
    let limited = execute(
        &source,
        input.clone(),
        EvalLimits::pure_opaal(
            CancellationToken::never(),
            ResourceBudget::steps(u64::from(bytes[28]))
                .with_collection_items(0)
                .with_collection_bytes(0),
        ),
    );
    if let PrimaryOutcome::Completed(value) = limited {
        let PrimaryOutcome::Completed(expected) = generous else {
            panic!("limited budget fabricated success")
        };
        assert_eq!(value, expected);
    }
    let polls = Arc::new(AtomicUsize::new(0));
    let seen = polls.clone();
    let stop = usize::from(bytes[29] % 16);
    let cancel = CancellationToken::from_fn(move || seen.fetch_add(1, Ordering::SeqCst) >= stop);
    let _ = execute(
        &source,
        input,
        EvalLimits::pure_opaal(cancel, ResourceBudget::default()),
    );
});
