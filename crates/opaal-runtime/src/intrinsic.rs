//! Shared metadata and execution for expression intrinsics.

use opaal_syntax::{CallExpression, Expression, ExpressionKind, SourceFile, Span};

use crate::Value;
use crate::module::ValueType;
use crate::operation::{self, OperationError};

/// A built-in callable selected by a prefixed expression callee.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ExpressionIntrinsic {
    Env,
    Float,
    Glob,
    Int,
    Number,
}

impl ExpressionIntrinsic {
    /// Every expression intrinsic in deterministic name order.
    pub const ALL: [Self; 5] = [Self::Env, Self::Float, Self::Glob, Self::Int, Self::Number];

    /// Resolves one exact intrinsic registry name without a prefix.
    #[must_use]
    pub fn lookup(name: &str) -> Option<Self> {
        match name {
            "env" => Some(Self::Env),
            "float" => Some(Self::Float),
            "glob" => Some(Self::Glob),
            "int" => Some(Self::Int),
            "number" => Some(Self::Number),
            _ => None,
        }
    }

    pub(crate) fn legacy_lookup(name: &str) -> Option<Self> {
        Self::lookup(name).filter(|intrinsic| *intrinsic != Self::Number)
    }

    /// The exact intrinsic registry name without a prefix.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Float => "float",
            Self::Glob => "glob",
            Self::Int => "int",
            Self::Number => "number",
        }
    }

    /// The single parameter name used by query and protocol surfaces.
    #[must_use]
    pub const fn parameter_name(self) -> &'static str {
        match self {
            Self::Env => "name",
            Self::Glob => "pattern",
            Self::Int | Self::Float | Self::Number => "value",
        }
    }

    /// The number of arguments accepted by this intrinsic.
    #[must_use]
    pub const fn arity(self) -> usize {
        1
    }

    /// The statically known result family.
    #[must_use]
    pub fn result_type(self) -> ValueType {
        match self {
            Self::Env => ValueType::Any,
            Self::Float => ValueType::Float,
            Self::Glob => ValueType::List(Box::new(ValueType::Path)),
            Self::Int => ValueType::Int,
            Self::Number => ValueType::Number,
        }
    }

    /// Whether one statically known input family is accepted.
    #[must_use]
    pub const fn accepts_type(self, value_type: &ValueType) -> bool {
        match self {
            Self::Env => matches!(value_type, ValueType::Any | ValueType::String),
            Self::Glob => matches!(
                value_type,
                ValueType::Any | ValueType::String | ValueType::Path
            ),
            Self::Int | Self::Float | Self::Number => {
                matches!(value_type, ValueType::Any) || value_type.is_numeric()
            }
        }
    }

    /// The input-family text shared by static diagnostics and editor help.
    #[must_use]
    pub const fn parameter_type_label(self) -> &'static str {
        match self {
            Self::Env => "String",
            Self::Glob => "String | Path",
            Self::Int | Self::Float | Self::Number => "Number | Int | Float",
        }
    }

    /// Concise language documentation for hover surfaces.
    #[must_use]
    pub const fn documentation(self) -> &'static str {
        match self {
            Self::Env => {
                "Reads a child-environment entry by name, returning String or Null when absent."
            }
            Self::Glob => {
                "Matches an explicit filesystem pattern and returns sorted native Path values."
            }
            Self::Int => "Converts a numeric value to Int by truncating toward zero.",
            Self::Float => "Converts a numeric value to Float.",
            Self::Number => {
                "Converts a numeric value to Number, rounding a Float to 34 significant decimal digits."
            }
        }
    }

    /// Applies the intrinsic to one already evaluated argument. Host-backed
    /// intrinsics report that requirement for callers outside the evaluator.
    pub fn invoke(self, value: &Value) -> Result<Value, OperationError> {
        match self {
            Self::Env => Err(OperationError::HostContextRequired { operation: "env" }),
            Self::Glob => Err(OperationError::HostContextRequired { operation: "glob" }),
            Self::Int => operation::to_int(value),
            Self::Float => operation::to_float(value),
            Self::Number => operation::to_number(value),
        }
    }
}

/// A builtin value resolved dynamically from the active evaluation host.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum DynamicBinding {
    CurrentStatus,
}

impl DynamicBinding {
    /// Every dynamic binding in deterministic name order.
    pub const ALL: [Self; 1] = [Self::CurrentStatus];

    /// Resolves one exact dynamic-binding spelling.
    #[must_use]
    pub fn lookup(name: &str) -> Option<Self> {
        match name {
            "status" => Some(Self::CurrentStatus),
            _ => None,
        }
    }

    /// The exact dynamic-binding registry name without a prefix.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CurrentStatus => "status",
        }
    }

    /// The statically known family. Dynamic status is `Null | Status`, whose
    /// The conservative approximation is `Any` because the type language has no unions.
    #[must_use]
    pub const fn result_type(self) -> ValueType {
        match self {
            Self::CurrentStatus => ValueType::Any,
        }
    }

    /// Concise language documentation for hover surfaces.
    #[must_use]
    pub const fn documentation(self) -> &'static str {
        match self {
            Self::CurrentStatus => {
                "The live completed command status, or Null before any status exists."
            }
        }
    }
}

/// An expression builtin selected by a source `@` prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Builtin {
    Status,
    Args,
    Intrinsic(ExpressionIntrinsic),
}

impl Builtin {
    pub(crate) const TYPE_ARGUMENT_ERROR: &'static str =
        "builtin intrinsic calls do not accept explicit type arguments";

    /// Builtins in deterministic source spelling order.
    pub const ALL: [Self; 7] = [
        Self::Args,
        Self::Intrinsic(ExpressionIntrinsic::Env),
        Self::Intrinsic(ExpressionIntrinsic::Float),
        Self::Intrinsic(ExpressionIntrinsic::Glob),
        Self::Intrinsic(ExpressionIntrinsic::Int),
        Self::Intrinsic(ExpressionIntrinsic::Number),
        Self::Status,
    ];

    /// Resolves an exact builtin identifier without the prefix.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "args" => Some(Self::Args),
            "status" => Some(Self::Status),
            _ => ExpressionIntrinsic::lookup(name).map(Self::Intrinsic),
        }
    }

    /// The source spelling, including the prefix.
    #[must_use]
    pub const fn spelling(self) -> &'static str {
        match self {
            Self::Args => "@args",
            Self::Status => "@status",
            Self::Intrinsic(ExpressionIntrinsic::Env) => "@env",
            Self::Intrinsic(ExpressionIntrinsic::Float) => "@float",
            Self::Intrinsic(ExpressionIntrinsic::Glob) => "@glob",
            Self::Intrinsic(ExpressionIntrinsic::Int) => "@int",
            Self::Intrinsic(ExpressionIntrinsic::Number) => "@number",
        }
    }

    pub(crate) fn at(source: &SourceFile, expression: &Expression) -> Option<Self> {
        let ExpressionKind::Builtin(name) = expression.kind() else {
            return None;
        };
        Self::from_name(source.slice(name.span()).ok()?)
    }

    pub(crate) fn unknown_stage_message(
        source: &SourceFile,
        expression: &Expression,
    ) -> Option<String> {
        // The parser admits only an adjacent ASCII identifier in a builtin
        // atom, so the complete stage also forms a literal forced head.
        if matches!(expression.kind(), ExpressionKind::Builtin(_))
            && Self::at(source, expression).is_none()
        {
            let spelling = source.slice(expression.span()).ok()?;
            return Some(format!(
                "unknown builtin `{spelling}`. Use `^{spelling}` to run an external command"
            ));
        }
        None
    }

    pub(crate) fn intrinsic_type_arguments(
        source: &SourceFile,
        call: &CallExpression,
    ) -> Option<Span> {
        let target = match call.callee.kind() {
            ExpressionKind::Index(index) => &index.target,
            ExpressionKind::Builtin(_) if !call.type_arguments.is_empty() => &call.callee,
            _ => return None,
        };
        matches!(Self::at(source, target), Some(Self::Intrinsic(_))).then(|| target.span())
    }

    pub(crate) fn resolve_use(
        source: &SourceFile,
        expression: &Expression,
        called: bool,
        has_args: bool,
    ) -> Result<Self, String> {
        let Some(builtin) = Self::at(source, expression) else {
            let spelling = source
                .slice(expression.span())
                .expect("builtin span is valid");
            return Err(format!("unknown builtin `{spelling}`"));
        };
        let spelling = builtin.spelling();
        match (builtin, called) {
            (Self::Intrinsic(_), false) => Err(format!("`{spelling}` requires a direct call such as `{spelling}(...)`")),
            (Self::Status | Self::Args, true) => Err(format!("builtin value `{spelling}` cannot be called")),
            (Self::Args, false) if !has_args => Err("`@args` is available only in the invoked script root. Use typed inputs for project tasks".to_owned()),
            _ => Ok(builtin),
        }
    }

    pub(crate) fn value_type(self) -> Option<ValueType> {
        match self {
            Self::Status => Some(DynamicBinding::CurrentStatus.result_type()),
            Self::Args => Some(ValueType::List(Box::new(ValueType::String))),
            Self::Intrinsic(_) => None,
        }
    }

    pub(crate) fn legacy_value(name: &str, root: bool) -> Option<Self> {
        match Self::from_name(name)? {
            Self::Status => Some(Self::Status),
            Self::Args if root => Some(Self::Args),
            _ => None,
        }
    }

    pub(crate) fn legacy_message(
        self,
        name: &str,
        type_arguments: bool,
        shorthand: bool,
    ) -> String {
        let spelling = self.spelling();
        if shorthand {
            return format!("replace the shorthand `{name}` with `{name}: {spelling}`");
        }
        if type_arguments {
            return format!(
                "use `{spelling}(...)` in place of `{name}` and remove the type arguments"
            );
        }
        format!("use `{spelling}` in place of the former implicit builtin `{name}`")
    }

    pub(crate) fn legacy_assignment_message(self) -> String {
        format!(
            "`{}` is read-only. Declare a lexical binding for writable data",
            self.spelling()
        )
    }
}
