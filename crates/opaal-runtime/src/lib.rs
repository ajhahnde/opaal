#![forbid(unsafe_code)]

//! Platform-independent runtime contracts for OPAAL.

pub mod authority;
pub mod background;
pub mod builtin;
mod capsule;
pub mod carrier;
pub mod closure;
pub mod command;
pub mod context;
pub mod convert;
pub mod data;
mod decimal;
pub mod directory;
mod docker;
pub mod documentation;
mod environment;
pub mod eval;
pub mod execute;
pub mod file;
pub mod format;
pub mod glob;
pub mod help;
mod interactive_modules;
pub mod internal;
pub mod intrinsic;
pub mod job;
pub mod lifetime;
pub mod module;
mod numeric_literal;
pub mod operation;
pub mod operational;
pub mod outcome;
pub mod plan;
pub mod presentation;
pub mod project;
pub mod query;
pub mod resolve;
mod scope;
pub mod script;
pub mod seam;
pub mod security;
pub mod session;
pub mod stream;
pub mod structured;
mod value;
pub mod workflow;

pub use decimal::{DecimalNumber, DecimalNumberError, DecimalOperationError};
pub use environment::{
    Environment, EnvironmentSnapshotError, HostEnvironmentLimitKind, HostEnvironmentLimits,
    InvalidEnvironmentComponent, NativeSessionSnapshot, NativeSessionSnapshotError,
};
pub use scope::*;
pub use value::*;

/// Returns the OPAAL runtime version embedded at build time.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
