//! Checked numeric source literals shared by analysis and evaluation.

use opaal_syntax::LiteralKind;

use crate::decimal::{Kernel, KernelError};
use crate::module::ValueType;
use crate::{DecimalNumber, DecimalNumberError, FiniteFloat};

/// The selected family and its checked representation, including deferred
/// concrete-family literal errors. Equality preserves the selection itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NumericLiteral {
    Int(Option<i64>),
    Float(Option<FiniteFloat>),
    Number(Result<DecimalNumber, DecimalNumberError>),
}

impl NumericLiteral {
    /// A concrete numeric context can construct a compatible source spelling.
    /// A nonnumeric or incompatible context leaves the literal decimal.
    pub(crate) fn selected_type(
        kind: &LiteralKind,
        text: &str,
        expected: Option<&ValueType>,
    ) -> Option<ValueType> {
        if !matches!(kind, LiteralKind::Integer | LiteralKind::Float) {
            return None;
        }
        Some(match expected {
            Some(ValueType::Int) if matches!(kind, LiteralKind::Integer) => ValueType::Int,
            Some(ValueType::Float) if radix(text).is_none() => ValueType::Float,
            _ => ValueType::Number,
        })
    }

    pub(crate) fn construct<E>(
        text: &str,
        family: &ValueType,
        poll: &mut dyn FnMut() -> Result<(), E>,
    ) -> Result<Self, E> {
        Ok(match family {
            ValueType::Int => Self::Int(match radix(text) {
                Some((base, digits)) => i64::from_str_radix(digits, base).ok(),
                None => text.parse().ok(),
            }),
            ValueType::Float => Self::Float(
                text.parse::<f64>()
                    .ok()
                    .and_then(|value| FiniteFloat::new(value).ok()),
            ),
            ValueType::Number => Self::Number(match Kernel::new(poll).parse_source(text) {
                Ok(value) => Ok(value),
                Err(KernelError::Input(reason)) => Err(reason),
                Err(KernelError::Interrupted(error)) => return Err(error),
                _ => unreachable!("exact literal parsing only returns input errors"),
            }),
            _ => unreachable!("numeric construction requires a concrete family"),
        })
    }

    pub(crate) fn value_type(self) -> ValueType {
        match self {
            Self::Int(_) => ValueType::Int,
            Self::Float(_) => ValueType::Float,
            Self::Number(_) => ValueType::Number,
        }
    }
}

fn radix(text: &str) -> Option<(u32, &str)> {
    let (base, digits) = text.split_at_checked(2)?;
    Some((
        match base {
            "0x" | "0X" => 16,
            "0o" | "0O" => 8,
            "0b" | "0B" => 2,
            _ => return None,
        },
        digits,
    ))
}
