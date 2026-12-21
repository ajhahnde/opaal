//! Host-injected tree-walking evaluation of a parsed script.
//!
//! The evaluator owns OPAAL expression, statement, callable, and control-flow
//! semantics while an injected host owns environment mutation and reached
//! command effects. Public pure-evaluation entry points use a host that rejects
//! process execution with the established structured diagnostics.

use std::any::Any;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Instant as SystemInstant;

use opaal_platform::{
    DescriptorReadError, DescriptorWriteError, DirectoryEntry, DirectoryReadError, DirectoryStream,
    FileActionError, PipeError, PlatformError, ProcessGroupError, SignalError, SpawnError,
    WaitError, WorkingDirectoryError,
};
use opaal_syntax::{
    AndChain, Assignment, BinaryOperator, Block, CallExpression, Closure, CommandItemKind,
    ConditionalChain, ControlTransfer, Declaration, ElseBranch, EnvironmentStatement, Expression,
    ExpressionKind, ForStatement, FunctionDefinition, IfStatement, ListItem, Literal, LiteralKind,
    MatchArm, MatchExpression, MatchStatement, Parameter, Pattern, Pipeline, RecordKey,
    RedirectionKind, Script, SourceFile, Span, StageKind, Statement, StatementKind, TryStatement,
    UnaryOperator, WhileStatement, Word, WordPart, WordPartKind,
};

mod data_operations;
mod list_operations;
mod record_operations;
pub(crate) mod shape;
mod string_operations;

use crate::glob::{DEFAULT_GLOB_ENTRY_LIMIT, GlobPattern};
use crate::intrinsic::{Builtin, ExpressionIntrinsic};
use crate::module::{
    ActionId, MatchDomain, ModuleId, ResolvedTypeParameter, RuntimeBindingTypes, ValueType,
};
use crate::operation::{self, OperationError};
use crate::operational::ModuleError as OperationalModuleError;
use crate::operational::source::{
    SourceActionOutcome, SourceOperationalHost, contains_control_carrier,
};
use crate::outcome::{Refusal, RefusalReason};
use crate::resolve::PathSearchLimitKind;
use crate::{
    BindingMutability, Callable, Environment, NativePath, NominalRecordValue, Record, ScopeError,
    ScopeStack, Status, Value, VariantValue,
};

/// Successful automatic continuations allowed for one member in one blocking operation.
pub(crate) const AUTOMATIC_RESUME_LIMIT: usize = 16;

/// A source-anchored runtime evaluation failure.
///
/// The `kind` and primary `span` identify the failing node. `frames` records the
/// chain of function and closure calls the error unwound out of, ordered from the
/// call nearest the failure outward; a top-level failure has no frames.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeError {
    kind: Box<RuntimeErrorKind>,
    span: Span,
    labels: Vec<ErrorLabel>,
    frames: Vec<CallFrame>,
    source: Option<Arc<SourceFile>>,
    cause: Option<Arc<Self>>,
}

impl RuntimeError {
    #[must_use]
    pub fn new(kind: RuntimeErrorKind, span: Span) -> Self {
        Self {
            kind: Box::new(kind),
            span,
            labels: Vec::new(),
            frames: Vec::new(),
            source: None,
            cause: None,
        }
    }

    #[must_use]
    pub fn kind(&self) -> &RuntimeErrorKind {
        self.kind.as_ref()
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// Stable language-facing category for this failure.
    #[must_use]
    pub fn category(&self) -> ErrorCategory {
        self.kind().category()
    }

    /// Ordered secondary labels attached to the failure.
    #[must_use]
    pub fn labels(&self) -> &[ErrorLabel] {
        &self.labels
    }

    /// The innermost-first call frames the error unwound through.
    #[must_use]
    pub fn frames(&self) -> &[CallFrame] {
        &self.frames
    }

    /// The source retained by the evaluator that raised this error, when the
    /// error originated inside pure evaluation.
    #[must_use]
    pub fn source(&self) -> Option<&SourceFile> {
        self.source.as_deref()
    }

    /// An underlying structured failure, when this error wraps another one.
    #[must_use]
    pub fn cause(&self) -> Option<&Self> {
        self.cause.as_deref()
    }

    /// The completed status carried by this failure, when applicable.
    #[must_use]
    pub fn status(&self) -> Option<&Status> {
        match self.kind() {
            RuntimeErrorKind::UnsuccessfulStatus { status } => Some(status),
            RuntimeErrorKind::Transported { status, .. } => status.as_deref(),
            _ => None,
        }
    }

    /// Appends one ordered secondary label.
    #[must_use]
    pub fn with_label(mut self, label: ErrorLabel) -> Self {
        self.labels.push(label);
        self
    }

    /// Attaches one nested structured cause.
    #[must_use]
    pub fn with_cause(mut self, cause: Arc<Self>) -> Self {
        self.cause = Some(cause);
        self
    }

    pub(crate) fn with_source(mut self, source: Arc<SourceFile>) -> Self {
        self.source = Some(source);
        self
    }

    /// Appends an enclosing call frame as the error unwinds outward.
    #[must_use]
    fn with_frame(mut self, frame: CallFrame) -> Self {
        self.frames.push(frame);
        self
    }
}

/// Stable, language-facing families for structured runtime errors.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ErrorCategory {
    User,
    Type,
    Name,
    Control,
    Operation,
    Command,
    Io,
    Process,
    Job,
    Resource,
    Platform,
    Internal,
}

impl ErrorCategory {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Type => "type",
            Self::Name => "name",
            Self::Control => "control",
            Self::Operation => "operation",
            Self::Command => "command",
            Self::Io => "io",
            Self::Process => "process",
            Self::Job => "job",
            Self::Resource => "resource",
            Self::Platform => "platform",
            Self::Internal => "internal",
        }
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// One ordered secondary label retained by a structured runtime error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ErrorLabel {
    source: Arc<SourceFile>,
    span: Span,
    message: Arc<str>,
}

impl ErrorLabel {
    #[must_use]
    pub fn new(source: Arc<SourceFile>, span: Span, message: impl Into<Arc<str>>) -> Self {
        Self {
            source,
            span,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn source(&self) -> &SourceFile {
        &self.source
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// One function or closure call a [`RuntimeError`] unwound out of.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallFrame {
    callee: FrameCallee,
    call_site: Span,
    source: Arc<SourceFile>,
}

impl CallFrame {
    fn new(name: Option<&str>, call_site: Span, source: Arc<SourceFile>) -> Self {
        let callee = match name {
            Some(name) => FrameCallee::Function(name.to_owned()),
            None => FrameCallee::Closure,
        };
        Self {
            callee,
            call_site,
            source,
        }
    }

    pub(crate) fn restored(callee: FrameCallee, call_site: Span, source: Arc<SourceFile>) -> Self {
        Self {
            callee,
            call_site,
            source,
        }
    }

    /// The identity of the called function or closure.
    #[must_use]
    pub const fn callee(&self) -> &FrameCallee {
        &self.callee
    }

    /// The span of the call expression that entered the body.
    #[must_use]
    pub const fn call_site(&self) -> Span {
        self.call_site
    }

    /// The source containing this call expression.
    #[must_use]
    pub fn source(&self) -> &SourceFile {
        &self.source
    }
}

/// The identity of a called function or closure recorded in a [`CallFrame`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FrameCallee {
    /// A named `def` function.
    Function(String),
    /// An anonymous closure.
    Closure,
}

/// A capability deliberately unavailable while automatic startup config runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestrictedCapability {
    /// Starting or composing commands and pipelines.
    ProcessExecution,
    /// Reading directories for explicit filesystem matching.
    FilesystemRead,
    /// Loading or exporting a source module during automatic configuration.
    ModuleLoad,
}

impl RestrictedCapability {
    /// Stable diagnostic spelling for the unavailable capability.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ProcessExecution => "process execution",
            Self::FilesystemRead => "filesystem reads",
            Self::ModuleLoad => "module loading",
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(formatter)
    }
}

impl Error for RuntimeError {}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuntimeErrorSnapshot {
    pub(crate) category: ErrorCategory,
    pub(crate) message: String,
    pub(crate) span: Span,
    pub(crate) labels: Vec<ErrorLabel>,
    pub(crate) frames: Vec<CallFrame>,
    pub(crate) source: Option<SourceFile>,
    pub(crate) cause: Option<Box<RuntimeErrorSnapshot>>,
    pub(crate) status: Option<Status>,
}

pub(crate) fn snapshot_runtime_error(error: &RuntimeError) -> RuntimeErrorSnapshot {
    RuntimeErrorSnapshot {
        category: error.category(),
        message: error.to_string(),
        span: error.span,
        labels: error.labels.clone(),
        frames: error.frames.clone(),
        source: error.source.as_deref().cloned(),
        cause: error
            .cause
            .as_deref()
            .map(snapshot_runtime_error)
            .map(Box::new),
        status: error.status().cloned(),
    }
}

pub(crate) fn restore_runtime_error(snapshot: RuntimeErrorSnapshot) -> RuntimeError {
    RuntimeError {
        kind: Box::new(RuntimeErrorKind::Transported {
            category: snapshot.category,
            message: snapshot.message,
            status: snapshot.status.map(Box::new),
        }),
        span: snapshot.span,
        labels: snapshot.labels,
        frames: snapshot.frames,
        source: snapshot.source.map(Arc::new),
        cause: snapshot
            .cause
            .map(|cause| Arc::new(restore_runtime_error(*cause))),
    }
}

pub use crate::carrier::{CarrierBridge, CarrierMismatch};

/// A source-independent runtime failure kind.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum RuntimeErrorKind {
    /// A script explicitly raised a string as a user error.
    UserThrown { message: String },
    /// A `throw` operand was neither `String` nor `Error`.
    ThrowValueNotErrorOrString { actual: &'static str },
    /// A pure-operation failure raised while evaluating an operator.
    Operation(OperationError),
    /// A lexical-scope failure raised by a binding, read, or assignment.
    Scope(ScopeError),
    /// A builtin reference or obsolete builtin spelling is invalid here.
    Builtin { message: String },
    /// An `if`/`while` condition that did not evaluate to `Bool` or `Status`.
    ConditionNotBool { actual: &'static str },
    /// An operand of unary `!` that did not evaluate to `Bool`.
    LogicOperandNotBool { actual: &'static str },
    /// An operand of `&&` or `||` that did not evaluate to `Bool` or `Status`.
    ConditionalOperandNotBoolOrStatus { actual: &'static str },
    /// A `for` iterable that is neither a `List` nor a `Range`.
    NotIterable { actual: &'static str },
    /// An indexed loop position outside the Int range.
    LoopIndexOverflow,
    /// `break` or `continue` used outside any loop.
    ControlOutsideLoop { control: ControlKind },
    /// `return` used outside any function.
    ReturnOutsideFunction,
    /// A `match` whose scrutinee matched no arm.
    NoMatchingArm,
    /// A finite match proof did not describe the evaluated subject.
    MatchSubjectTypeMismatch { message: String },
    /// A declaration, parameter, or loop destructuring pattern that did not match.
    PatternMismatch,
    /// A nominal constructor did not match its declared record or variant schema.
    NominalConstruction { message: String },
    /// Runtime generic inference or an explicit dynamic instantiation failed.
    GenericInstantiation { message: String },
    /// A call whose callee is not a function or closure.
    NotCallable { actual: &'static str },
    /// A call whose argument count does not match the parameter count.
    ArityMismatch { expected: usize, actual: usize },
    /// A declaration or assignment whose value does not match its binding type.
    BindingTypeMismatch {
        expected: ValueType,
        actual: &'static str,
    },
    /// A call argument whose value does not match its resolved parameter type.
    ParameterTypeMismatch {
        parameter: String,
        expected: ValueType,
        actual: &'static str,
    },
    /// A named function whose returned value does not match its resolved result type.
    FunctionResultTypeMismatch {
        expected: ValueType,
        actual: &'static str,
    },
    /// A function or closure declaring the same parameter name twice.
    DuplicateParameter { name: String },
    /// A construct requiring the execution engine that does not exist yet.
    ExecutionUnsupported,
    /// An effect refused by the selected evaluation policy before host access.
    PolicyRefused {
        reason: RefusalReason,
        operation: &'static str,
    },
    /// Automatic startup config reached an operation outside its capability set.
    RestrictedStartup { capability: RestrictedCapability },
    /// Evaluation charged more steps than its resource budget allowed.
    ResourceBudgetExceeded,
    /// A standalone run or interactive submission reserved more external child
    /// starts than its deterministic ceiling.
    ChildStartLimitExceeded { limit: usize },
    /// An operation deliberately unavailable through the selected boundary.
    Unsupported { feature: &'static str },
    /// An integer literal outside the signed 64-bit range.
    IntegerLiteralOverflow,
    /// A float literal that is not a finite binary64 value.
    FloatLiteralOverflow,
    /// A Number source literal outside the exact decimal input domain.
    NumberLiteral { reason: crate::DecimalNumberError },
    /// A record literal repeating a key.
    DuplicateRecordKey { key: String },
    /// A double-quoted value interpolation produced native units that cannot
    /// be represented by the UTF-8 `String` value family.
    StringInterpolationNotUtf8,
    /// A present native environment entry cannot be represented by `String`.
    EnvironmentValueNotUtf8 { name: String },
    /// An explicit glob pattern is malformed.
    GlobPattern { message: String },
    /// An explicit glob inspected more entries than its finite traversal limit.
    GlobLimitExceeded { limit: usize },
    /// An ordinary word interpolation produced a value that cannot become an
    /// argument. `actual` names the offending value family.
    WordValueNotWordEligible { actual: &'static str },
    /// A command or list-literal spread whose value did not hold a `List`.
    SpreadValueNotList { actual: &'static str },
    /// A `...{expression}` spread element that cannot become an argument. `index` is the
    /// zero-based list position and `actual` names the offending value family.
    SpreadElementNotWordEligible { index: usize, actual: &'static str },
    /// An `export` whose value cannot become a native environment string.
    /// `actual` names the offending value family.
    ExportValueNotEligible { actual: &'static str },
    /// An `export` produced a native environment value containing NUL, which
    /// no child-process environment can represent.
    EnvironmentValueContainsNul { name: String },
    /// An embedding-supplied native environment contains a NUL value. The
    /// inherited name is deliberately not retained in the diagnostic.
    EnvironmentSnapshotContainsNul,
    /// A command name that resolved to neither an internal command nor an
    /// executable on `PATH`. `name` is the searched native command name.
    CommandNotFound { name: OsString },
    /// Native `PATH` exceeded a deterministic executable-search ceiling.
    PathSearchLimitExceeded {
        /// The exhausted resource dimension.
        kind: PathSearchLimitKind,
        /// The exact inclusive ceiling.
        limit: usize,
    },
    /// A bare command spelling is reserved against implicit external fallback.
    ReservedCommand(Box<ReservedCommandDetails>),
    /// A redirection descriptor number whose decimal spelling does not fit in a
    /// `u32`.
    RedirectionDescriptorOverflow,
    /// An argv argument or redirection target containing a NUL byte, which no
    /// external argv or platform path can represent.
    ArgumentContainsNul,
    /// A pipeline edge whose producer carrier the consumer cannot accept. The
    /// boxed [`CarrierMismatch`] names both stages, the accepted carrier set, and
    /// the explicit boundary that would repair a structured-to-byte crossing.
    CarrierMismatch(Box<CarrierMismatch>),
    /// A merged stdout+stderr edge (`|&`) whose producer is not a byte stream.
    /// `producer_command` is the producing head word and `produced` its carrier.
    MergedEdgeNotByteStream {
        producer_command: String,
        produced: crate::command::Carrier,
    },
    /// A pipeline head stage whose command does not accept an empty input: it
    /// requires an upstream stage to consume. `command` is the head word and
    /// `accepted` the carrier set it consumes.
    PipelineHeadInput {
        command: String,
        accepted: Vec<crate::command::Carrier>,
    },
    /// A descriptor duplication (`n>&m`) whose source `m` is not open in the
    /// stage's descriptor map at that point.
    DescriptorNotOpen { descriptor: u32 },
    /// A standard built-in received the wrong number of arguments.
    BuiltinArity {
        command: &'static str,
        minimum: usize,
        maximum: Option<usize>,
        actual: usize,
    },
    /// A standard built-in received a pipeline carrier it does not accept.
    BuiltinInputCarrier {
        command: &'static str,
        input: crate::command::Carrier,
    },
    /// A standard internal command received an argument it could not interpret.
    BuiltinArgument {
        command: &'static str,
        message: String,
    },
    /// A structured command refused or could not transform its input.
    StructuredCommand {
        command: &'static str,
        message: String,
    },
    /// A platform directory walk failed while a structured `ls` was being pulled.
    DirectoryRead(DirectoryReadError),
    /// A lazy structured stream observed cooperative cancellation.
    StreamCancelled { reason: CancelReason },
    /// `cd` without an argument could not find a HOME environment entry.
    MissingHome,
    /// Resolving or validating a requested logical working directory failed.
    WorkingDirectory(WorkingDirectoryError),
    /// An explicit `exit` code was not ASCII decimal in the range 0 through 255.
    InvalidExitCode,
    /// `check` appeared without an upstream stage and status.
    CheckRequiresUpstream,
    /// `check` explicitly converted an unsuccessful completed status.
    UnsuccessfulStatus { status: Box<crate::Status> },
    /// A structured final carrier was aimed at a destination that requires
    /// explicit serialization rather than terminal presentation.
    Presentation(crate::presentation::PresentationError),
    /// The platform could not supply the terminal information needed to select
    /// width-aware presentation.
    TerminalPresentation(PlatformError),
    /// The platform could not identify the running shell executable needed for
    /// an isolated background chain.
    ShellExecutable(PlatformError),
    /// The private typed supervisor snapshot could not be encoded or decoded.
    ExecutionCapsule { message: String },
    /// A structured error restored from a private execution capsule.
    Transported {
        category: ErrorCategory,
        message: String,
        status: Option<Box<Status>>,
    },
    /// The platform rejected or failed creation of an anonymous pipeline edge.
    PipeCreate(PipeError),
    /// The platform rejected or failed creation of the stdout capture pipe.
    CapturePipe(PipeError),
    /// Reading the captured stdout pipe failed while draining it.
    CaptureRead(DescriptorReadError),
    /// Reading an external stage's bytes into an internal pipeline failed.
    PipelineRead(DescriptorReadError),
    /// Writing an internal byte stream into an external stage failed.
    PipelineWrite(DescriptorWriteError),
    /// Captured stdout exceeded the plan's configured raw-byte limit.
    CaptureLimitExceeded { limit: usize },
    /// Text capture encountered invalid UTF-8.
    CaptureInvalidUtf8 {
        valid_up_to: usize,
        error_len: Option<usize>,
    },
    /// A source-ordered redirection file action could not be prepared.
    RedirectionSetup(FileActionError),
    /// The platform rejected or failed a direct external-process spawn.
    ProcessSpawn(SpawnError),
    /// Waiting for a successfully spawned external process failed.
    ProcessWait(WaitError),
    /// One member stopped again after the operation exhausted its automatic resumes.
    RepeatedStop { signal: i32 },
    /// The terminal could not be handed to a foreground job that must own it.
    ///
    /// Distinct from a spawn failure: the job's processes exist, and running
    /// them without the terminal would send every keyboard interrupt to the
    /// shell instead of to the job.
    ForegroundTerminal(PlatformError),
    /// The host could not prepare, activate, or restore scoped foreground
    /// signal forwarding.
    ForegroundSignal(PlatformError),
    /// Foreground startup could not verify the exact process group owned by
    /// the new pipeline leader and every later member.
    ForegroundProcessGroupUnavailable,
    /// The host could not create or release stable foreground process-group
    /// ownership.
    ForegroundProcessGroup(ProcessGroupError),
    /// Forced cleanup after foreground startup or observation did not complete
    /// without an additional host failure.
    ProcessCleanup { message: String },
    /// Background startup could not establish and verify one process group for
    /// every pipeline member.
    BackgroundProcessGroupUnavailable,
    /// A started child reported the reserved zero process identity.
    InvalidProcessIdentity,
    /// The session exhausted its monotonic background job or notice identity
    /// space.
    BackgroundIdentityExhausted,
    /// Idle background observer preparation failed before process creation.
    BackgroundObserverUnavailable { message: String },
    /// A ready observer unexpectedly refused its owned child assignment.
    BackgroundAssignmentUnavailable,
    /// Observation of a coordinator-owned foreground job was abandoned.
    ForegroundObservation { message: String },
    /// The background coordinator reached an invalid pure job transition.
    BackgroundJobState { message: String },
    /// A job-control command ran in a session that has no job coordinator.
    ///
    /// Distinct from an unimplemented feature: the command exists, and the
    /// session it was typed into simply owns no job table.
    JobControlUnavailable { command: &'static str },
    /// A job-control command shared a pipeline with an external stage.
    ///
    /// Job commands run against the session-owned coordinator, which the mixed
    /// process executor deliberately cannot reach.
    JobControlNotInternal { command: &'static str },
    /// A job-control command with process or terminal effects was not alone.
    ///
    /// Ordinary internal stages run against a clone of the session state that a
    /// failure rolls back. A delivered signal cannot be rolled back, so these
    /// commands may not be a member of a longer pipeline.
    JobControlNotSoleStage { command: &'static str },
    /// A job-control command failed against an addressable record.
    JobOperation {
        command: &'static str,
        message: String,
    },
    /// A stopped job could not be resumed, so waiting on it could not continue.
    ///
    /// Distinct from a wait failure: the job exists and is merely stopped. A
    /// stop is reported to the observer once, so waiting again without resuming
    /// the job would block until something else resumed it, and in a session
    /// with no way to address a stopped job nothing ever would.
    JobSignal(SignalError),
    /// A job reported a stop without belonging to a process group.
    ///
    /// Resuming addresses the group, so there is nothing to send the resume to.
    /// Every member stays in the shell's own group when process groups are
    /// unavailable, which means a terminal stop would have stopped the shell as
    /// well; observing one anyway is a state the executor reports rather than
    /// one it can act on.
    UngroupedStop,
}

impl RuntimeErrorKind {
    fn category(&self) -> ErrorCategory {
        match self {
            Self::Transported { category, .. } => *category,
            Self::UserThrown { .. } => ErrorCategory::User,
            Self::Scope(_) | Self::Builtin { .. } => ErrorCategory::Name,
            Self::Operation(_) => ErrorCategory::Operation,
            Self::ThrowValueNotErrorOrString { .. }
            | Self::ConditionNotBool { .. }
            | Self::LogicOperandNotBool { .. }
            | Self::ConditionalOperandNotBoolOrStatus { .. }
            | Self::NotIterable { .. }
            | Self::LoopIndexOverflow
            | Self::PatternMismatch
            | Self::MatchSubjectTypeMismatch { .. }
            | Self::NominalConstruction { .. }
            | Self::GenericInstantiation { .. }
            | Self::NotCallable { .. }
            | Self::ArityMismatch { .. }
            | Self::BindingTypeMismatch { .. }
            | Self::ParameterTypeMismatch { .. }
            | Self::FunctionResultTypeMismatch { .. }
            | Self::IntegerLiteralOverflow
            | Self::FloatLiteralOverflow
            | Self::NumberLiteral { .. }
            | Self::DuplicateRecordKey { .. }
            | Self::StringInterpolationNotUtf8
            | Self::EnvironmentValueNotUtf8 { .. }
            | Self::WordValueNotWordEligible { .. }
            | Self::SpreadValueNotList { .. }
            | Self::SpreadElementNotWordEligible { .. }
            | Self::ExportValueNotEligible { .. }
            | Self::EnvironmentValueContainsNul { .. }
            | Self::EnvironmentSnapshotContainsNul
            | Self::ArgumentContainsNul
            | Self::CarrierMismatch(_)
            | Self::MergedEdgeNotByteStream { .. }
            | Self::PipelineHeadInput { .. }
            | Self::BuiltinInputCarrier { .. } => ErrorCategory::Type,
            Self::ControlOutsideLoop { .. }
            | Self::ReturnOutsideFunction
            | Self::NoMatchingArm
            | Self::CheckRequiresUpstream
            | Self::UnsuccessfulStatus { .. } => ErrorCategory::Control,
            Self::CommandNotFound { .. }
            | Self::ReservedCommand(_)
            | Self::BuiltinArity { .. }
            | Self::BuiltinArgument { .. }
            | Self::StructuredCommand { .. }
            | Self::MissingHome
            | Self::InvalidExitCode => ErrorCategory::Command,
            Self::ResourceBudgetExceeded
            | Self::ChildStartLimitExceeded { .. }
            | Self::GlobLimitExceeded { .. }
            | Self::PathSearchLimitExceeded { .. }
            | Self::CaptureLimitExceeded { .. }
            | Self::BackgroundIdentityExhausted => ErrorCategory::Resource,
            Self::DirectoryRead(_)
            | Self::WorkingDirectory(_)
            | Self::DescriptorNotOpen { .. }
            | Self::PipeCreate(_)
            | Self::CapturePipe(_)
            | Self::CaptureRead(_)
            | Self::PipelineRead(_)
            | Self::PipelineWrite(_)
            | Self::RedirectionSetup(_) => ErrorCategory::Io,
            Self::ProcessSpawn(_)
            | Self::ProcessWait(_)
            | Self::ProcessCleanup { .. }
            | Self::RepeatedStop { .. }
            | Self::ForegroundProcessGroupUnavailable
            | Self::ForegroundProcessGroup(_)
            | Self::BackgroundProcessGroupUnavailable
            | Self::InvalidProcessIdentity => ErrorCategory::Process,
            Self::JobControlUnavailable { .. }
            | Self::JobControlNotInternal { .. }
            | Self::JobControlNotSoleStage { .. }
            | Self::JobOperation { .. }
            | Self::JobSignal(_)
            | Self::UngroupedStop
            | Self::BackgroundObserverUnavailable { .. }
            | Self::BackgroundAssignmentUnavailable
            | Self::ForegroundObservation { .. }
            | Self::BackgroundJobState { .. } => ErrorCategory::Job,
            Self::Presentation(_)
            | Self::TerminalPresentation(_)
            | Self::ShellExecutable(_)
            | Self::ForegroundSignal(_)
            | Self::ForegroundTerminal(_) => ErrorCategory::Platform,
            Self::GlobPattern { .. }
            | Self::CaptureInvalidUtf8 { .. }
            | Self::StreamCancelled { .. }
            | Self::RestrictedStartup { .. }
            | Self::ExecutionUnsupported
            | Self::PolicyRefused { .. }
            | Self::Unsupported { .. }
            | Self::ExecutionCapsule { .. }
            | Self::DuplicateParameter { .. }
            | Self::RedirectionDescriptorOverflow => ErrorCategory::Internal,
        }
    }
}

/// Renders a carrier set as a human list: `A`, `A or B`, or `A, B, or C`.
fn render_carrier_set(carriers: &[crate::command::Carrier]) -> String {
    match carriers {
        [] => "nothing".to_owned(),
        [only] => format!("{only:?}"),
        [first, second] => format!("{first:?} or {second:?}"),
        [rest @ .., last] => {
            let mut out = String::new();
            for carrier in rest {
                out.push_str(&format!("{carrier:?}, "));
            }
            out.push_str(&format!("or {last:?}"));
            out
        }
    }
}

impl fmt::Display for RuntimeErrorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserThrown { message } => formatter.write_str(message),
            Self::ThrowValueNotErrorOrString { actual } => {
                write!(
                    formatter,
                    "throw requires a string or error, found {actual}"
                )
            }
            Self::Operation(error) => error.fmt(formatter),
            Self::Scope(error) => error.fmt(formatter),
            Self::Builtin { message } => formatter.write_str(message),
            Self::ConditionNotBool { actual } => {
                write!(
                    formatter,
                    "condition must be a bool or status, found {actual}"
                )
            }
            Self::LogicOperandNotBool { actual } => {
                write!(formatter, "logical operand must be a bool, found {actual}")
            }
            Self::ConditionalOperandNotBoolOrStatus { actual } => {
                write!(
                    formatter,
                    "conditional operand must be a bool or status, found {actual}"
                )
            }
            Self::NotIterable { actual } => {
                write!(formatter, "cannot iterate a {actual}")
            }
            Self::LoopIndexOverflow => formatter.write_str("loop index is out of range for Int"),
            Self::ControlOutsideLoop { control } => {
                write!(formatter, "`{}` used outside a loop", control.keyword())
            }
            Self::ReturnOutsideFunction => formatter.write_str("`return` used outside a function"),
            Self::NoMatchingArm => formatter.write_str("no match arm matched the value"),
            Self::MatchSubjectTypeMismatch { message } => formatter.write_str(message),
            Self::PatternMismatch => formatter.write_str("value does not match the pattern"),
            Self::NominalConstruction { message } => formatter.write_str(message),
            Self::GenericInstantiation { message } => formatter.write_str(message),
            Self::NotCallable { actual } => {
                write!(formatter, "cannot call a {actual}")
            }
            Self::ArityMismatch { expected, actual } => {
                write!(formatter, "expected {expected} argument(s), found {actual}")
            }
            Self::BindingTypeMismatch { expected, actual } => {
                write!(formatter, "binding expects {expected}, found {actual}")
            }
            Self::ParameterTypeMismatch {
                parameter,
                expected,
                actual,
            } => write!(
                formatter,
                "parameter {parameter:?} expects {expected}, found {actual}"
            ),
            Self::FunctionResultTypeMismatch { expected, actual } => {
                write!(
                    formatter,
                    "function result expects {expected}, found {actual}"
                )
            }
            Self::DuplicateParameter { name } => {
                write!(formatter, "duplicate parameter {name:?}")
            }
            Self::ExecutionUnsupported => {
                formatter.write_str("command execution is not available in pure evaluation")
            }
            Self::PolicyRefused { reason, operation } => {
                write!(
                    formatter,
                    "{reason} operation `{operation}` was refused before execution"
                )
            }
            Self::RestrictedStartup { capability } => write!(
                formatter,
                "{} is not available during automatic startup",
                capability.name()
            ),
            Self::ResourceBudgetExceeded => {
                formatter.write_str("evaluation exceeded its resource budget")
            }
            Self::ChildStartLimitExceeded { limit } => write!(
                formatter,
                "external child starts exceeded the per-submission limit of {limit}"
            ),
            Self::Unsupported { feature } => {
                write!(formatter, "{feature} is not supported by this boundary")
            }
            Self::IntegerLiteralOverflow => formatter.write_str("integer literal is out of range"),
            Self::FloatLiteralOverflow => formatter.write_str("float literal is not finite"),
            Self::NumberLiteral { reason } => write!(formatter, "invalid Number literal: {reason}"),
            Self::DuplicateRecordKey { key } => {
                write!(formatter, "duplicate record key {key:?}")
            }
            Self::StringInterpolationNotUtf8 => {
                formatter.write_str("double-quoted value interpolation is not valid UTF-8")
            }
            Self::EnvironmentValueNotUtf8 { name } => {
                write!(formatter, "environment entry {name:?} is not valid UTF-8")
            }
            Self::GlobPattern { message } => write!(formatter, "invalid glob pattern: {message}"),
            Self::GlobLimitExceeded { limit } => {
                write!(formatter, "glob exceeded its {limit}-entry traversal limit")
            }
            Self::WordValueNotWordEligible { actual } => write!(
                formatter,
                "cannot use a {actual} as a command word; expected bool, int, float, \
                 string, path, duration, or byte size"
            ),
            Self::SpreadValueNotList { actual } => {
                write!(formatter, "cannot spread a {actual}; `...` requires a list")
            }
            Self::SpreadElementNotWordEligible { index, actual } => write!(
                formatter,
                "cannot use the {actual} at spread index {index} as a command word; expected \
                 bool, int, float, string, path, duration, or byte size"
            ),
            Self::ExportValueNotEligible { actual } => write!(
                formatter,
                "cannot export a {actual}; expected bool, int, float, string, path, \
                 duration, or byte size"
            ),
            Self::EnvironmentValueContainsNul { name } => {
                write!(formatter, "environment entry {name:?} contains a NUL byte")
            }
            Self::EnvironmentSnapshotContainsNul => {
                formatter.write_str("native environment snapshot contains a NUL byte")
            }
            Self::CommandNotFound { name } => {
                write!(
                    formatter,
                    "command not found: {}",
                    NativePath::new(name.clone())
                )
            }
            Self::PathSearchLimitExceeded { kind, limit } => write!(
                formatter,
                "PATH exceeded the {} limit of {limit}",
                kind.name()
            ),
            Self::ReservedCommand(details) => {
                write!(
                    formatter,
                    "command `{}` is reserved: {}",
                    details.name, details.purpose
                )?;
                if let Some(replacement) = &details.replacement {
                    write!(formatter, "; use `{replacement}` instead")?;
                }
                write!(
                    formatter,
                    "; use `^{0}` for intentional external execution",
                    details.name
                )
            }
            Self::RedirectionDescriptorOverflow => {
                formatter.write_str("redirection descriptor number is out of range")
            }
            Self::ArgumentContainsNul => {
                formatter.write_str("argument or redirection target contains a NUL byte")
            }
            Self::CarrierMismatch(mismatch) => {
                let CarrierMismatch {
                    producer_command,
                    produced,
                    consumer_command,
                    accepted,
                    bridge,
                } = mismatch.as_ref();
                write!(
                    formatter,
                    "incompatible pipeline edge: `{producer_command}` emits a {produced:?} but \
                     `{consumer_command}` accepts {}",
                    render_carrier_set(accepted)
                )?;
                match bridge {
                    Some(CarrierBridge::StructuredToByte) => formatter.write_str(
                        "; add an explicit `encode`/`to` boundary to serialize the \
                         structured stream to bytes",
                    ),
                    Some(CarrierBridge::ByteToStructured) => formatter.write_str(
                        "; add an explicit `decode`/`from` boundary to parse the bytes \
                         into structured values",
                    ),
                    None => Ok(()),
                }
            }
            Self::MergedEdgeNotByteStream {
                producer_command,
                produced,
            } => write!(
                formatter,
                "a `|&` edge merges stderr and requires a byte-stream producer, but \
                 `{producer_command}` emits a {produced:?}"
            ),
            Self::PipelineHeadInput { command, accepted } => write!(
                formatter,
                "`{command}` needs an upstream pipeline stage: it accepts {} input, not an \
                 empty pipeline head",
                render_carrier_set(accepted)
            ),
            Self::DescriptorNotOpen { descriptor } => write!(
                formatter,
                "cannot duplicate descriptor {descriptor}: it is not open in this stage"
            ),
            Self::BuiltinArity {
                command,
                minimum,
                maximum,
                actual,
            } => match maximum {
                Some(maximum) if minimum == maximum => write!(
                    formatter,
                    "{command} expects {minimum} argument(s), found {actual}"
                ),
                Some(maximum) => write!(
                    formatter,
                    "{command} expects {minimum}..={maximum} arguments, found {actual}"
                ),
                None => write!(
                    formatter,
                    "{command} expects at least {minimum} argument(s), found {actual}"
                ),
            },
            Self::BuiltinInputCarrier { command, input } => {
                write!(formatter, "{command} does not accept {input:?} input")
            }
            Self::BuiltinArgument { command, message } => {
                write!(formatter, "{command}: {message}")
            }
            Self::StructuredCommand { command, message } => {
                write!(formatter, "{command}: {message}")
            }
            Self::DirectoryRead(error) => error.fmt(formatter),
            Self::StreamCancelled { reason } => {
                write!(formatter, "structured stream cancelled: {reason:?}")
            }
            Self::MissingHome => formatter.write_str("cd requires a HOME environment entry"),
            Self::WorkingDirectory(error) => error.fmt(formatter),
            Self::InvalidExitCode => {
                formatter.write_str("exit code must be ASCII decimal from 0 through 255")
            }
            Self::CheckRequiresUpstream => {
                formatter.write_str("check requires an upstream pipeline stage")
            }
            Self::UnsuccessfulStatus { status } => {
                write!(formatter, "checked command was unsuccessful: {status}")
            }
            Self::Presentation(error) => error.fmt(formatter),
            Self::TerminalPresentation(error) => {
                write!(formatter, "terminal presentation is unavailable: {error}")
            }
            Self::ShellExecutable(error) => {
                write!(formatter, "shell re-execution is unavailable: {error}")
            }
            Self::ExecutionCapsule { message } => {
                write!(formatter, "execution capsule is unavailable: {message}")
            }
            Self::Transported { message, .. } => formatter.write_str(message),
            Self::PipeCreate(error) => error.fmt(formatter),
            Self::CapturePipe(error) => error.fmt(formatter),
            Self::CaptureRead(error) => error.fmt(formatter),
            Self::PipelineRead(error) => error.fmt(formatter),
            Self::PipelineWrite(error) => error.fmt(formatter),
            Self::CaptureLimitExceeded { limit } => {
                write!(
                    formatter,
                    "command output exceeds the {limit}-byte capture limit"
                )
            }
            Self::CaptureInvalidUtf8 {
                valid_up_to,
                error_len,
            } => {
                write!(
                    formatter,
                    "command output is not valid UTF-8 at byte {valid_up_to}"
                )?;
                if let Some(length) = error_len {
                    write!(formatter, " (invalid sequence length {length})")?;
                }
                formatter.write_str("; request bytes from the typed process operation instead")
            }
            Self::RedirectionSetup(error) => error.fmt(formatter),
            Self::ProcessSpawn(error) => error.fmt(formatter),
            Self::ProcessWait(error) => error.fmt(formatter),
            Self::RepeatedStop { signal } => {
                write!(
                    formatter,
                    "the job stopped repeatedly (latest signal {signal})"
                )
            }
            Self::ForegroundTerminal(error) => {
                write!(formatter, "terminal handover to the job failed: {error}")
            }
            Self::ForegroundSignal(error) => {
                write!(formatter, "foreground signal forwarding failed: {error}")
            }
            Self::ForegroundProcessGroupUnavailable => {
                formatter.write_str("foreground execution requires one verified process group")
            }
            Self::ForegroundProcessGroup(error) => {
                write!(
                    formatter,
                    "foreground process-group ownership failed: {error}"
                )
            }
            Self::ProcessCleanup { message } => {
                write!(formatter, "foreground process cleanup failed: {message}")
            }
            Self::BackgroundProcessGroupUnavailable => {
                formatter.write_str("background execution requires one established process group")
            }
            Self::InvalidProcessIdentity => {
                formatter.write_str("the platform reported the reserved zero process identity")
            }
            Self::BackgroundIdentityExhausted => {
                formatter.write_str("background job identity space is exhausted")
            }
            Self::BackgroundObserverUnavailable { message } => {
                write!(
                    formatter,
                    "background child observation is unavailable: {message}"
                )
            }
            Self::BackgroundAssignmentUnavailable => {
                formatter.write_str("a ready background observer refused its child")
            }
            Self::ForegroundObservation { message } => {
                write!(formatter, "foreground child observation failed: {message}")
            }
            Self::BackgroundJobState { message } => {
                write!(formatter, "invalid background job state: {message}")
            }
            Self::JobControlUnavailable { command } => {
                write!(formatter, "`{command}` requires a session with job control")
            }
            Self::JobControlNotInternal { command } => {
                write!(
                    formatter,
                    "`{command}` cannot share a pipeline with an external command"
                )
            }
            Self::JobControlNotSoleStage { command } => {
                write!(
                    formatter,
                    "`{command}` must be the only stage of its pipeline"
                )
            }
            Self::JobOperation { command, message } => {
                write!(formatter, "{command}: {message}")
            }
            Self::JobSignal(error) => {
                write!(formatter, "resuming the stopped job failed: {error}")
            }
            Self::UngroupedStop => {
                formatter.write_str("the stopped job has no process group to resume")
            }
        }
    }
}

/// Structured runtime data for a reserved bare command spelling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReservedCommandDetails {
    name: String,
    purpose: String,
    replacement: Option<String>,
}

impl ReservedCommandDetails {
    /// Build one reserved-command refusal from validated namespace metadata.
    #[must_use]
    pub const fn new(name: String, purpose: String, replacement: Option<String>) -> Self {
        Self {
            name,
            purpose,
            replacement,
        }
    }

    /// The reserved source spelling.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Stable reason the spelling is unavailable.
    #[must_use]
    pub fn purpose(&self) -> &str {
        &self.purpose
    }

    /// Optional canonical replacement target.
    #[must_use]
    pub fn replacement(&self) -> Option<&str> {
        self.replacement.as_deref()
    }
}

/// Which loop-transfer keyword produced a control-flow signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlKind {
    Break,
    Continue,
}

impl ControlKind {
    #[must_use]
    const fn keyword(self) -> &'static str {
        match self {
            Self::Break => "break",
            Self::Continue => "continue",
        }
    }
}

/// A structured cancellation outcome, distinct from both a `Value` and a
/// [`RuntimeError`]. Cancellation stops evaluation cooperatively at loop and call
/// boundaries; it never selects `else`/`||` and is never a script value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cancellation {
    reason: CancelReason,
    span: Span,
}

impl Cancellation {
    #[must_use]
    pub const fn new(reason: CancelReason, span: Span) -> Self {
        Self { reason, span }
    }

    /// Why evaluation was cancelled.
    #[must_use]
    pub const fn reason(&self) -> CancelReason {
        self.reason
    }

    /// The boundary at which cancellation was observed.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// The reason a [`Cancellation`] was raised. Timeout, shutdown, and parent-driven
/// reasons are added by the slices that own their triggers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CancelReason {
    /// Cancellation requested through the cooperative token.
    Requested,
    /// A deadline elapsed on the token's clock.
    Timeout,
}

/// A monotonic point in time, measured in nanoseconds from a clock's origin.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Instant {
    nanos: u64,
}

impl Instant {
    #[must_use]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self { nanos }
    }

    /// Nanoseconds from the originating clock's base.
    #[must_use]
    pub const fn as_nanos(self) -> u64 {
        self.nanos
    }
}

/// A monotonic time source. Implementors must never move time backwards.
pub trait Clock: Send + Sync {
    /// The current monotonic instant.
    fn now(&self) -> Instant;
}

/// A real monotonic clock reading nanoseconds elapsed from its construction.
#[derive(Clone)]
pub struct SystemClock {
    origin: SystemInstant,
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: SystemInstant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        // Saturating cast keeps the reading monotonic well past any test horizon.
        let nanos = self.origin.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        Instant::from_nanos(nanos)
    }
}

/// A deterministic clock whose time only advances when a test advances it.
///
/// Cloning shares one underlying time, so a token built from a clone observes
/// advances made through any handle.
#[derive(Clone, Debug, Default)]
pub struct FakeClock {
    now: Arc<AtomicU64>,
}

impl FakeClock {
    /// A clock starting at time zero.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A clock starting at `nanos`.
    #[must_use]
    pub fn at(nanos: u64) -> Self {
        Self {
            now: Arc::new(AtomicU64::new(nanos)),
        }
    }

    /// Advances the shared time by `nanos`.
    pub fn advance(&self, nanos: u64) {
        self.now.fetch_add(nanos, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        Instant::from_nanos(self.now.load(Ordering::SeqCst))
    }
}

/// A cooperative cancellation signal polled at loop and call boundaries.
///
/// The token wraps a predicate so a caller can back it with an atomic flag, a
/// deadline, or a test-controlled counter without the evaluator depending on any
/// platform or clock. It also carries the reason it reports when it trips.
/// Cloning shares one underlying signal.
#[derive(Clone)]
pub struct CancellationToken {
    is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    reason: Arc<AtomicU8>,
}

impl CancellationToken {
    /// A token that never reports cancellation.
    #[must_use]
    pub fn never() -> Self {
        Self {
            is_cancelled: Arc::new(|| false),
            reason: Arc::new(AtomicU8::new(0)),
        }
    }

    /// A token whose cancellation state is decided by `predicate` on each poll.
    #[must_use]
    pub fn from_fn(predicate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            is_cancelled: Arc::new(predicate),
            reason: Arc::new(AtomicU8::new(0)),
        }
    }

    /// A token that trips with reason `Timeout` once `clock` reaches `deadline`.
    #[must_use]
    pub fn deadline<C: Clock + 'static>(clock: C, deadline: Instant) -> Self {
        Self {
            is_cancelled: Arc::new(move || clock.now() >= deadline),
            reason: Arc::new(AtomicU8::new(1)),
        }
    }

    /// Adds a requested-cancellation signal and retains the first observed reason.
    #[must_use]
    pub fn with_requested_cancellation(
        self,
        predicate: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let reason = Arc::new(AtomicU8::new(2));
        let observed = reason.clone();
        Self {
            is_cancelled: Arc::new(move || {
                if observed.load(Ordering::SeqCst) != 2 {
                    return true;
                }
                let next = if predicate() {
                    0
                } else if self.is_cancelled() {
                    u8::from(self.reason() == CancelReason::Timeout)
                } else {
                    return false;
                };
                let _ = observed.compare_exchange(2, next, Ordering::SeqCst, Ordering::SeqCst);
                true
            }),
            reason,
        }
    }

    pub(crate) fn with_deadline(self, clock: Arc<dyn Clock>, deadline: Instant) -> Self {
        let reason = Arc::new(AtomicU8::new(2));
        let observed = reason.clone();
        Self {
            is_cancelled: Arc::new(move || {
                if observed.load(Ordering::SeqCst) != 2 {
                    return true;
                }
                let next = if self.is_cancelled() {
                    u8::from(self.reason() == CancelReason::Timeout)
                } else if clock.now() >= deadline {
                    1
                } else {
                    return false;
                };
                let _ = observed.compare_exchange(2, next, Ordering::SeqCst, Ordering::SeqCst);
                true
            }),
            reason,
        }
    }

    /// Polls the underlying signal.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        (self.is_cancelled)()
    }

    /// The reason this token reports when it trips.
    #[must_use]
    pub fn reason(&self) -> CancelReason {
        if self.reason.load(Ordering::SeqCst) == 1 {
            CancelReason::Timeout
        } else {
            CancelReason::Requested
        }
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancellationToken")
            .field("reason", &self.reason())
            .finish_non_exhaustive()
    }
}

/// Default statement/expression charges permitted for one OPAAL evaluation.
pub const DEFAULT_OPAAL_EVALUATION_STEPS: u64 = 1_000_000;
/// Default nested callable depth permitted for one OPAAL evaluation.
pub const DEFAULT_OPAAL_CALL_DEPTH: u64 = 256;
/// Default retained collection elements permitted for one OPAAL evaluation.
pub const DEFAULT_OPAAL_COLLECTION_ITEMS: u64 = 1_000_000;
/// Default newly retained string/collection bytes permitted for one OPAAL evaluation.
pub const DEFAULT_OPAAL_COLLECTION_BYTES: u64 = 16 * 1024 * 1024;

/// Deterministic resource limits and counters for one evaluation boundary.
///
/// The evaluator charges one step at each statement and each expression.
/// Exhausting any ceiling is a [`RuntimeErrorKind::ResourceBudgetExceeded`]
/// runtime error, not a cancellation. The value remains `Copy` so existing
/// Embedding code retains its value semantics; an execution owner passes
/// one mutable copy across all statements and modules in a logical evaluation.
#[derive(Clone, Copy, Debug)]
pub struct ResourceBudget {
    step_limit: Option<u64>,
    used_steps: u64,
    call_depth_limit: Option<u64>,
    call_depth: u64,
    peak_call_depth: u64,
    collection_item_limit: Option<u64>,
    collection_items: u64,
    collection_byte_limit: Option<u64>,
    collection_bytes: u64,
}

impl ResourceBudget {
    /// A budget that never runs out.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            step_limit: None,
            used_steps: 0,
            call_depth_limit: None,
            call_depth: 0,
            peak_call_depth: 0,
            collection_item_limit: None,
            collection_items: 0,
            collection_byte_limit: None,
            collection_bytes: 0,
        }
    }

    /// A budget of exactly `steps` charges.
    #[must_use]
    pub const fn steps(steps: u64) -> Self {
        Self {
            step_limit: Some(steps),
            used_steps: 0,
            call_depth_limit: None,
            call_depth: 0,
            peak_call_depth: 0,
            collection_item_limit: None,
            collection_items: 0,
            collection_byte_limit: None,
            collection_bytes: 0,
        }
    }

    /// The complete default OPAAL evaluator contract.
    #[must_use]
    pub const fn opaal() -> Self {
        Self {
            step_limit: Some(DEFAULT_OPAAL_EVALUATION_STEPS),
            used_steps: 0,
            call_depth_limit: Some(DEFAULT_OPAAL_CALL_DEPTH),
            call_depth: 0,
            peak_call_depth: 0,
            collection_item_limit: Some(DEFAULT_OPAAL_COLLECTION_ITEMS),
            collection_items: 0,
            collection_byte_limit: Some(DEFAULT_OPAAL_COLLECTION_BYTES),
            collection_bytes: 0,
        }
    }

    /// Tightens the step ceiling without resetting consumed counters.
    #[must_use]
    pub const fn with_step_ceiling(mut self, limit: u64) -> Self {
        self.step_limit = Some(match self.step_limit {
            Some(existing) if existing < limit => existing,
            _ => limit,
        });
        self
    }

    /// Adds an exact nested-call ceiling to this budget.
    #[must_use]
    pub const fn with_call_depth(mut self, limit: u64) -> Self {
        self.call_depth_limit = Some(limit);
        self
    }

    /// Adds an exact cumulative retained-collection-item ceiling.
    #[must_use]
    pub const fn with_collection_items(mut self, limit: u64) -> Self {
        self.collection_item_limit = Some(limit);
        self
    }

    /// Adds an exact cumulative newly retained string/collection-byte ceiling.
    #[must_use]
    pub const fn with_collection_bytes(mut self, limit: u64) -> Self {
        self.collection_byte_limit = Some(limit);
        self
    }

    /// Charges one step, returning `false` when the budget is exhausted.
    pub(crate) fn charge(&mut self) -> bool {
        self.charge_steps(1)
    }

    fn charge_steps(&mut self, steps: u64) -> bool {
        if let Some(limit) = self.step_limit {
            if self.used_steps >= limit {
                return steps == 0;
            }
            let requested = self.used_steps.saturating_add(steps);
            let accepted = steps <= limit - self.used_steps;
            self.used_steps = requested.min(limit);
            return accepted;
        }
        true
    }

    pub(crate) fn charge_collection_items(&mut self, amount: usize) -> bool {
        let Ok(amount) = u64::try_from(amount) else {
            return false;
        };
        let Some(next) = self.collection_items.checked_add(amount) else {
            return false;
        };
        if self.collection_item_limit.is_some_and(|limit| next > limit) {
            return false;
        }
        self.collection_items = next;
        true
    }

    pub(crate) fn charge_collection_bytes(&mut self, amount: usize) -> bool {
        let Ok(amount) = u64::try_from(amount) else {
            return false;
        };
        let Some(next) = self.collection_bytes.checked_add(amount) else {
            return false;
        };
        if self.collection_byte_limit.is_some_and(|limit| next > limit) {
            return false;
        }
        self.collection_bytes = next;
        true
    }

    fn enter_call(&mut self) -> bool {
        let Some(next) = self.call_depth.checked_add(1) else {
            return false;
        };
        if self.call_depth_limit.is_some_and(|limit| next > limit) {
            return false;
        }
        self.call_depth = next;
        self.peak_call_depth = self.peak_call_depth.max(next);
        true
    }

    fn leave_call(&mut self) {
        self.call_depth = self
            .call_depth
            .checked_sub(1)
            .expect("every entered runtime call leaves exactly once");
    }

    /// Charges already consumed by this shared evaluation budget.
    #[must_use]
    pub const fn used(&self) -> u64 {
        self.used_steps
    }

    /// Peak nested callable depth observed by this shared budget.
    #[must_use]
    pub const fn peak_call_depth(&self) -> u64 {
        self.peak_call_depth
    }

    /// Cumulative retained collection elements charged by this budget.
    #[must_use]
    pub const fn collection_items(&self) -> u64 {
        self.collection_items
    }

    /// Cumulative newly retained string/collection bytes charged by this budget.
    #[must_use]
    pub const fn collection_bytes(&self) -> u64 {
        self.collection_bytes
    }
}

impl Default for ResourceBudget {
    fn default() -> Self {
        Self::unlimited()
    }
}

/// The cancellation and resource limits applied to one evaluation.
#[derive(Clone, Debug)]
pub struct EvalLimits {
    cancel: CancellationToken,
    budget: ResourceBudget,
    policy: EvaluationPolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EvaluationPolicy {
    General,
    Startup,
    PureOpaal,
    AmbientProcess,
    ControlledAction,
}

impl EvaluationPolicy {
    pub(crate) const fn permits_environment_mutation(self) -> bool {
        !matches!(self, Self::PureOpaal)
    }

    pub(crate) const fn permits_environment_read(self) -> bool {
        !matches!(self, Self::PureOpaal | Self::AmbientProcess)
    }

    pub(crate) const fn permits_filesystem_read(self) -> bool {
        !matches!(self, Self::PureOpaal | Self::AmbientProcess)
    }

    pub(crate) const fn permits_background_processes(self) -> bool {
        !matches!(self, Self::PureOpaal | Self::AmbientProcess)
    }
}

impl EvalLimits {
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
    /// Limits pairing a cancellation token with a resource budget.
    #[must_use]
    pub const fn new(cancel: CancellationToken, budget: ResourceBudget) -> Self {
        Self {
            cancel,
            budget,
            policy: EvaluationPolicy::General,
        }
    }

    /// Limits for automatic startup config with process capabilities disabled.
    #[must_use]
    pub const fn startup(cancel: CancellationToken, budget: ResourceBudget) -> Self {
        Self {
            cancel,
            budget,
            policy: EvaluationPolicy::Startup,
        }
    }

    /// Limits for pure OPAAL evaluation under the configured resource owner.
    #[must_use]
    pub const fn pure_opaal(cancel: CancellationToken, budget: ResourceBudget) -> Self {
        Self {
            cancel,
            budget,
            policy: EvaluationPolicy::PureOpaal,
        }
    }

    /// Limits for the crate-private foreground ambient-process policy seam.
    ///
    /// Only the runtime's explicit native snapshot entry points select it;
    /// callers cannot request it through the public limits constructors.
    #[must_use]
    pub(crate) const fn ambient_process(cancel: CancellationToken, budget: ResourceBudget) -> Self {
        Self {
            cancel,
            budget,
            policy: EvaluationPolicy::AmbientProcess,
        }
    }

    /// Limits for invoking one already checked action through the accepted-plan
    /// boundary. Project initialization still uses [`Self::pure_opaal`].
    #[must_use]
    pub const fn controlled_action(cancel: CancellationToken, budget: ResourceBudget) -> Self {
        Self {
            cancel,
            budget,
            policy: EvaluationPolicy::ControlledAction,
        }
    }

    pub(crate) const fn resource_budget(&self) -> ResourceBudget {
        self.budget
    }

    pub(crate) const fn evaluation_policy(&self) -> EvaluationPolicy {
        self.policy
    }
}

impl Default for EvalLimits {
    fn default() -> Self {
        Self::new(CancellationToken::never(), ResourceBudget::unlimited())
    }
}

/// The top-level outcome of evaluating a script: either a value or cancellation.
#[derive(Clone, Debug)]
pub enum Completion {
    /// The script produced its final value.
    Value(Value),
    /// Evaluation was cancelled cooperatively before completing.
    Cancelled(Cancellation),
}

/// Rich completion returned to an evaluator host such as an interactive session.
#[allow(dead_code)] // Session-only variants are connected in the next seam phase.
pub(crate) enum HostedEvaluationOutcome {
    Value(Value),
    Cancelled(Cancellation),
    Refused(Refusal),
    Exit(u8),
    Stopped(crate::job::JobId),
}

/// Failures that remain distinct from evaluator control outcomes.
#[allow(dead_code)] // Fatal session output is connected in the next seam phase.
pub(crate) enum HostedEvaluationFailure {
    Runtime(RuntimeError),
    Output(io::Error),
}

/// An in-flight evaluation abort, including session control and fatal effects.
///
/// This is the internal short-circuit channel. A `RuntimeError` converts into the
/// `Error` arm through `?`, while cancellation rides the separate `Cancelled` arm
/// so it never becomes a `RuntimeError` at the public boundary.
#[allow(dead_code)] // Session-only outcomes are connected in the next seam phase.
pub(crate) enum Abort {
    Error(RuntimeError),
    Cancelled(Cancellation),
    Refused(Refusal),
    Exit(u8),
    Stopped(crate::job::JobId),
    Output(io::Error),
}

impl Abort {
    /// Appends a call frame to an error as it unwinds; cancellation is unchanged.
    fn with_frame(self, frame: CallFrame) -> Self {
        match self {
            Self::Error(error) => Self::Error(error.with_frame(frame)),
            other => other,
        }
    }
}

impl From<RuntimeError> for Abort {
    fn from(error: RuntimeError) -> Self {
        Self::Error(error)
    }
}

/// The internal evaluation result type, short-circuiting on error or cancel.
type Eval<T> = Result<T, Abort>;

/// Source and analysis identity supplied to an evaluation host invocation.
pub(crate) struct EvaluationContext {
    pub(crate) source: Arc<SourceFile>,
    pub(crate) binding_types: Arc<RuntimeBindingTypes>,
    pub(crate) cancel: CancellationToken,
    /// Whether this pipeline is the complete submitted conditional chain and
    /// may therefore publish a managed foreground job.
    pub(crate) manage_foreground: bool,
}

/// The effect boundary used by recursive language evaluation.
pub(crate) trait EvaluationHost {
    fn environment(&mut self) -> &mut Environment;
    fn current_status(&self) -> Option<&Status>;
    fn policy(&self) -> EvaluationPolicy;
    fn resolves_bare_commands(&self) -> bool {
        false
    }

    fn has_bare_command(&self, _name: &str) -> bool {
        false
    }

    fn permits_controlled_action(&self) -> bool {
        false
    }

    fn permits_standard_action(&self) -> bool {
        false
    }

    fn metadata_only(&self) -> bool {
        false
    }

    fn invoke_operational(
        &mut self,
        _module: &ModuleId,
        _operation: &str,
        _arguments: Vec<Value>,
        _budget: &mut ResourceBudget,
        _cancel: CancellationToken,
    ) -> Option<Result<Value, OperationalModuleError>> {
        None
    }

    fn action_start(&mut self, _action: &ActionId) -> Option<Result<(), OperationalModuleError>> {
        None
    }

    fn action_end(
        &mut self,
        _action: &ActionId,
        _outcome: SourceActionOutcome,
    ) -> Option<Result<(), OperationalModuleError>> {
        None
    }

    /// Whether this host can retain a complete submitted job as one managed
    /// foreground process group. Other hosts keep evaluating conditional
    /// chains operand by operand through the ordinary recursive evaluator.
    fn manages_foreground_jobs(&self) -> bool {
        false
    }

    /// Snapshots language-owned host state before a catchable transaction.
    fn language_state_checkpoint(&mut self) -> Box<dyn Any> {
        Box::new(self.environment().clone())
    }

    /// Restores a checkpoint produced by [`Self::language_state_checkpoint`].
    fn restore_language_state(&mut self, checkpoint: Box<dyn Any>) {
        *self.environment() = *checkpoint
            .downcast::<Environment>()
            .expect("the default evaluation checkpoint is an environment");
    }

    fn read_directory(&mut self, path: &Path)
    -> Result<Box<dyn DirectoryStream>, RuntimeErrorKind>;

    fn execute_chain(
        &mut self,
        chain: &ConditionalChain,
        scope: &mut ScopeStack,
        context: EvaluationContext,
    ) -> Result<Status, Abort>;
}

/// Host used by the public evaluator APIs that deliberately cannot run jobs.
struct PureEvaluationHost<'environment> {
    environment: &'environment mut Environment,
    policy: EvaluationPolicy,
}

struct ControlledEvaluationHost<'environment, 'operations> {
    environment: &'environment mut Environment,
    operations: &'operations mut dyn SourceOperationalHost,
}

impl EvaluationHost for ControlledEvaluationHost<'_, '_> {
    fn metadata_only(&self) -> bool {
        self.operations.metadata_only()
    }
    fn environment(&mut self) -> &mut Environment {
        self.environment
    }

    fn current_status(&self) -> Option<&Status> {
        None
    }

    fn policy(&self) -> EvaluationPolicy {
        EvaluationPolicy::ControlledAction
    }

    fn permits_controlled_action(&self) -> bool {
        true
    }

    fn invoke_operational(
        &mut self,
        module: &ModuleId,
        operation: &str,
        arguments: Vec<Value>,
        budget: &mut ResourceBudget,
        cancel: CancellationToken,
    ) -> Option<Result<Value, OperationalModuleError>> {
        Some(
            self.operations
                .invoke(module, operation, arguments, budget, cancel),
        )
    }

    fn action_start(&mut self, action: &ActionId) -> Option<Result<(), OperationalModuleError>> {
        Some(self.operations.action_start(action))
    }

    fn action_end(
        &mut self,
        action: &ActionId,
        outcome: SourceActionOutcome,
    ) -> Option<Result<(), OperationalModuleError>> {
        Some(self.operations.action_end(action, outcome))
    }

    fn read_directory(
        &mut self,
        _path: &Path,
    ) -> Result<Box<dyn DirectoryStream>, RuntimeErrorKind> {
        Err(RuntimeErrorKind::ExecutionUnsupported)
    }

    fn execute_chain(
        &mut self,
        chain: &ConditionalChain,
        _scope: &mut ScopeStack,
        _context: EvaluationContext,
    ) -> Result<Status, Abort> {
        Err(Abort::Refused(Refusal::new(
            RefusalReason::Unsupported,
            "process execution outside std::process",
            chain.span(),
        )))
    }
}

impl EvaluationHost for PureEvaluationHost<'_> {
    fn environment(&mut self) -> &mut Environment {
        self.environment
    }

    fn current_status(&self) -> Option<&Status> {
        None
    }

    fn policy(&self) -> EvaluationPolicy {
        self.policy
    }

    fn read_directory(
        &mut self,
        _path: &Path,
    ) -> Result<Box<dyn DirectoryStream>, RuntimeErrorKind> {
        // opaal-foundation-boundary(embedding-refusal): Pure evaluator entry points have no filesystem host.
        Err(RuntimeErrorKind::ExecutionUnsupported)
    }

    fn execute_chain(
        &mut self,
        chain: &ConditionalChain,
        _scope: &mut ScopeStack,
        context: EvaluationContext,
    ) -> Result<Status, Abort> {
        let _ = (&context.binding_types, &context.cancel);
        if self.policy == EvaluationPolicy::AmbientProcess {
            return Err(Abort::Refused(Refusal::new(
                RefusalReason::Unsupported,
                "process execution",
                chain.span(),
            )));
        }
        Err(Abort::Error(
            // opaal-foundation-boundary(embedding-refusal): Pure evaluator entry points cannot execute jobs.
            RuntimeError::new(RuntimeErrorKind::ExecutionUnsupported, chain.span())
                .with_source(context.source),
        ))
    }
}

/// Evaluates a parsed script against a scope stack, returning its final value.
///
/// The script value is the value of the last expression statement, otherwise
/// `Null`. The scope stack is mutated in place so a REPL can reuse it. This entry
/// point cannot be cancelled; use [`evaluate_with_cancellation`] for a token.
pub fn evaluate(
    script: &opaal_syntax::Script,
    source: &SourceFile,
    scope: &mut ScopeStack,
) -> Result<Value, RuntimeError> {
    match evaluate_with_limits(script, source, scope, &EvalLimits::default())? {
        Completion::Value(value) => Ok(value),
        Completion::Cancelled(_) => {
            unreachable!("a never-cancelling token cannot produce a cancellation")
        }
    }
}

/// Evaluates a parsed script, polling `cancel` at loop and call boundaries.
///
/// Returns [`Completion::Cancelled`] when the token trips at a boundary before the
/// script finishes; otherwise returns the final value. A cancellation is never a
/// [`RuntimeError`] and never a script value. The resource budget is unlimited.
pub fn evaluate_with_cancellation(
    script: &opaal_syntax::Script,
    source: &SourceFile,
    scope: &mut ScopeStack,
    cancel: &CancellationToken,
) -> Result<Completion, RuntimeError> {
    let limits = EvalLimits::new(cancel.clone(), ResourceBudget::unlimited());
    evaluate_with_limits(script, source, scope, &limits)
}

/// Evaluates a parsed script under cancellation and resource limits.
///
/// Cancellation surfaces as [`Completion::Cancelled`]; exhausting the resource
/// budget is a [`RuntimeErrorKind::ResourceBudgetExceeded`] runtime error. This
/// entry runs against a private empty environment; use
/// [`evaluate_in_environment`] to observe `export`/`unset` mutations.
pub fn evaluate_with_limits(
    script: &opaal_syntax::Script,
    source: &SourceFile,
    scope: &mut ScopeStack,
    limits: &EvalLimits,
) -> Result<Completion, RuntimeError> {
    let mut env = Environment::new();
    evaluate_in_environment(script, source, scope, &mut env, limits)
}

/// Evaluates a parsed script against a scope stack and a mutable environment.
///
/// `export` and `unset` mutate `env` in place, so a caller observes the child
/// environment after evaluation and a REPL reuses it across calls. Cancellation
/// and resource limits behave as in [`evaluate_with_limits`].
pub fn evaluate_in_environment(
    script: &opaal_syntax::Script,
    source: &SourceFile,
    scope: &mut ScopeStack,
    env: &mut Environment,
    limits: &EvalLimits,
) -> Result<Completion, RuntimeError> {
    match opaal_syntax::check_tuple_depth(script, &|| limits.cancel.is_cancelled()) {
        Ok(()) => {}
        Err(opaal_syntax::TupleDepthError::Cancelled) => {
            return Ok(Completion::Cancelled(Cancellation::new(
                limits.cancel.reason(),
                script.span(),
            )));
        }
        Err(
            opaal_syntax::TupleDepthError::Exceeded(span)
            | opaal_syntax::TupleDepthError::ComprehensionExceeded(span)
            | opaal_syntax::TupleDepthError::SliceExceeded(span)
            | opaal_syntax::TupleDepthError::MatchExceeded(span),
        ) => {
            return Err(RuntimeError::new(
                RuntimeErrorKind::ResourceBudgetExceeded,
                span,
            ));
        }
    }
    evaluate_in_environment_owned(script, Arc::new(source.clone()), scope, env, limits)
}

pub(crate) fn evaluate_in_environment_owned(
    script: &opaal_syntax::Script,
    source: Arc<SourceFile>,
    scope: &mut ScopeStack,
    env: &mut Environment,
    limits: &EvalLimits,
) -> Result<Completion, RuntimeError> {
    if !crate::module::raw_script_requires_type_analysis(script) {
        return evaluate_in_environment_owned_with_binding_types(
            script,
            source,
            scope,
            env,
            limits,
            Arc::new(RuntimeBindingTypes::default()),
        );
    }
    let cancel = limits.cancel.clone();
    let control = crate::module::AnalysisControl::cooperative(move || cancel.is_cancelled())
        .for_run(crate::module::AnalysisLimits::OPAAL);
    let binding_types = RuntimeBindingTypes::analyze_interactive_with_control(
        &source,
        script,
        &crate::module::ModuleAliasRegistry::default(),
        &[],
        &BTreeMap::new(),
        (None, Some(crate::module::InteractiveScope::Runtime(scope))),
        &control,
    );
    if limits.cancel.is_cancelled() {
        return Ok(Completion::Cancelled(Cancellation::new(
            limits.cancel.reason(),
            script.span(),
        )));
    }
    let binding_types = binding_types
        .map_err(|diagnostic| raw_analysis_error(diagnostic, &source, script.span()))?;
    evaluate_in_environment_owned_with_binding_types(
        script,
        source,
        scope,
        env,
        limits,
        Arc::new(binding_types),
    )
}

fn raw_analysis_error(
    diagnostic: opaal_syntax::Diagnostic,
    source: &SourceFile,
    fallback: Span,
) -> RuntimeError {
    let span = diagnostic
        .labels()
        .iter()
        .find(|label| label.style() == opaal_syntax::LabelStyle::Primary)
        .map_or(fallback, |label| label.span());
    let kind = if diagnostic.code() == "RUN001" {
        RuntimeErrorKind::ResourceBudgetExceeded
    } else {
        RuntimeErrorKind::NominalConstruction {
            message: diagnostic.message().to_owned(),
        }
    };
    RuntimeError::new(kind, span).with_source(Arc::new(source.clone()))
}

/// Analyze a standalone pipeline with its existing syntax and source spans.
/// The public planner and expansion APIs have no enclosing checked module.
pub(crate) fn analyze_raw_pipeline(
    pipeline: &Pipeline,
    source: &SourceFile,
    scope: &ScopeStack,
) -> Result<Arc<RuntimeBindingTypes>, RuntimeError> {
    let span = pipeline.span();
    let script = Script::new(
        vec![Statement::new(
            StatementKind::Job(opaal_syntax::JobStatement {
                chain: ConditionalChain::from_pipeline(pipeline.clone()),
                background_span: None,
            }),
            span,
        )],
        span,
    );
    let control =
        crate::module::AnalysisControl::never().for_run(crate::module::AnalysisLimits::OPAAL);
    RuntimeBindingTypes::analyze_interactive_with_control(
        source,
        &script,
        &crate::module::ModuleAliasRegistry::default(),
        &[],
        &BTreeMap::new(),
        (None, Some(crate::module::InteractiveScope::Runtime(scope))),
        &control,
    )
    .map(Arc::new)
    .map_err(|diagnostic| raw_analysis_error(diagnostic, source, span))
}

fn analyze_raw_expression(
    expression: Expression,
    source: &SourceFile,
    scope: &ScopeStack,
) -> Result<Arc<RuntimeBindingTypes>, RuntimeError> {
    let span = expression.span();
    let pipeline = Pipeline::from_stage(opaal_syntax::Stage::new(
        StageKind::Expression(expression),
        span,
    ));
    analyze_raw_pipeline(&pipeline, source, scope)
}

pub(crate) fn evaluate_in_environment_owned_with_binding_types(
    script: &opaal_syntax::Script,
    source: Arc<SourceFile>,
    scope: &mut ScopeStack,
    env: &mut Environment,
    limits: &EvalLimits,
    binding_types: Arc<RuntimeBindingTypes>,
) -> Result<Completion, RuntimeError> {
    let mut host = PureEvaluationHost {
        environment: env,
        policy: limits.policy,
    };
    match evaluate_with_host(script, source, scope, limits, binding_types, &mut host) {
        Ok(HostedEvaluationOutcome::Value(value)) => Ok(Completion::Value(value)),
        Ok(HostedEvaluationOutcome::Cancelled(cancellation)) => {
            Ok(Completion::Cancelled(cancellation))
        }
        Err(HostedEvaluationFailure::Runtime(error)) => Err(error),
        Ok(HostedEvaluationOutcome::Refused(refusal)) => Err(policy_refusal_error(refusal)),
        Ok(HostedEvaluationOutcome::Exit(_) | HostedEvaluationOutcome::Stopped(_))
        | Err(HostedEvaluationFailure::Output(_)) => {
            unreachable!("the pure evaluation host cannot produce session outcomes")
        }
    }
}

pub(crate) fn evaluate_with_host(
    script: &opaal_syntax::Script,
    source: Arc<SourceFile>,
    scope: &mut ScopeStack,
    limits: &EvalLimits,
    binding_types: Arc<RuntimeBindingTypes>,
    host: &mut dyn EvaluationHost,
) -> Result<HostedEvaluationOutcome, HostedEvaluationFailure> {
    let mut budget = limits.budget;
    evaluate_with_host_and_budget(
        script,
        source,
        scope,
        limits,
        &mut budget,
        binding_types,
        host,
    )
}

/// Initializes a checked module through the host-free policy and caller budget.
pub(crate) fn evaluate_module_initializer(
    script: &Script,
    source: Arc<SourceFile>,
    scope: &mut ScopeStack,
    limits: &EvalLimits,
    budget: &mut ResourceBudget,
    binding_types: Arc<RuntimeBindingTypes>,
) -> Result<HostedEvaluationOutcome, HostedEvaluationFailure> {
    let statements = script
        .statements()
        .iter()
        .filter(|statement| {
            !matches!(
                statement.kind(),
                StatementKind::ModuleImport(_)
                    | StatementKind::ModuleMemberImport(_)
                    | StatementKind::ModuleImportGroup(_)
                    | StatementKind::ModuleExport(_)
            )
        })
        .cloned()
        .collect();
    let script = Script::new(statements, script.span());
    let mut environment = Environment::new();
    let mut host = PureEvaluationHost {
        environment: &mut environment,
        policy: EvaluationPolicy::PureOpaal,
    };
    evaluate_with_host_and_budget(
        &script,
        source,
        scope,
        limits,
        budget,
        binding_types,
        &mut host,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_with_host_and_budget(
    script: &opaal_syntax::Script,
    source: Arc<SourceFile>,
    scope: &mut ScopeStack,
    limits: &EvalLimits,
    budget: &mut ResourceBudget,
    binding_types: Arc<RuntimeBindingTypes>,
    host: &mut dyn EvaluationHost,
) -> Result<HostedEvaluationOutcome, HostedEvaluationFailure> {
    let mut evaluator = Evaluator {
        source,
        binding_types,
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel: limits.cancel.clone(),
        budget,
        host,
    };
    match evaluator.admit_shape(|| shape::scope(scope), script.span()) {
        Ok(()) => {}
        Err(Abort::Cancelled(cancellation)) => {
            return Ok(HostedEvaluationOutcome::Cancelled(cancellation));
        }
        Err(Abort::Error(error)) => return Err(HostedEvaluationFailure::Runtime(error)),
        Err(_) => unreachable!("shape admission only produces runtime errors or cancellation"),
    }
    let mut last = Value::Null;
    for statement in script.statements() {
        let flow = match evaluator.statement(statement, scope) {
            Ok(flow) => flow,
            Err(Abort::Cancelled(cancellation)) => {
                return Ok(HostedEvaluationOutcome::Cancelled(cancellation));
            }
            Err(Abort::Refused(refusal)) => {
                return Ok(HostedEvaluationOutcome::Refused(refusal));
            }
            Err(Abort::Error(error)) => {
                return Err(HostedEvaluationFailure::Runtime(error));
            }
            Err(Abort::Exit(code)) => return Ok(HostedEvaluationOutcome::Exit(code)),
            Err(Abort::Stopped(job)) => return Ok(HostedEvaluationOutcome::Stopped(job)),
            Err(Abort::Output(error)) => return Err(HostedEvaluationFailure::Output(error)),
        };
        match flow {
            Flow::Fallthrough(Some(result)) if !evaluator.statement_is_terminated(statement) => {
                last = result.value;
            }
            Flow::Fallthrough(Some(_) | None) => last = Value::Null,
            Flow::Break(span) => {
                return Err(HostedEvaluationFailure::Runtime(RuntimeError::new(
                    RuntimeErrorKind::ControlOutsideLoop {
                        control: ControlKind::Break,
                    },
                    span,
                )));
            }
            Flow::Continue(span) => {
                return Err(HostedEvaluationFailure::Runtime(RuntimeError::new(
                    RuntimeErrorKind::ControlOutsideLoop {
                        control: ControlKind::Continue,
                    },
                    span,
                )));
            }
            Flow::Return(_, span) => {
                return Err(HostedEvaluationFailure::Runtime(RuntimeError::new(
                    RuntimeErrorKind::ReturnOutsideFunction,
                    span,
                )));
            }
        }
    }
    Ok(HostedEvaluationOutcome::Value(last))
}

/// Evaluates one parsed closure command argument into its captured callable
/// value.
///
/// Command planning uses this seam after resolving an internal stage. Creating
/// the callable captures the current lexical scope by value but does not execute
/// the body, mutate the environment, or consume any pipeline input.
pub fn evaluate_closure_argument(
    closure: &Closure,
    source: &SourceFile,
    scope: &ScopeStack,
) -> Result<Value, RuntimeError> {
    let binding_types = analyze_raw_expression(
        Expression::new(ExpressionKind::Closure(closure.clone()), closure.span),
        source,
        scope,
    )?;
    evaluate_closure_argument_with_binding_types(closure, source, scope, binding_types)
}

pub(crate) fn evaluate_closure_argument_with_binding_types(
    closure: &Closure,
    source: &SourceFile,
    scope: &ScopeStack,
    binding_types: Arc<RuntimeBindingTypes>,
) -> Result<Value, RuntimeError> {
    let limits = EvalLimits::default();
    let mut env = Environment::new();
    let mut host = PureEvaluationHost {
        environment: &mut env,
        policy: limits.policy,
    };
    let mut budget = limits.budget;
    let mut evaluator = Evaluator {
        source: Arc::new(source.clone()),
        binding_types,
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel: limits.cancel,
        budget: &mut budget,
        host: &mut host,
    };
    match evaluator.make_closure(closure, scope) {
        Ok(value) => Ok(value),
        Err(Abort::Error(error)) => Err(error),
        Err(Abort::Cancelled(_)) => {
            unreachable!("creating a closure does not poll cancellation")
        }
        Err(Abort::Refused(_) | Abort::Exit(_) | Abort::Stopped(_) | Abort::Output(_)) => {
            unreachable!("the pure evaluation host cannot produce session outcomes")
        }
    }
}

/// Applies a runtime callable to already-evaluated argument values.
///
/// The caller retains the arguments while the runtime checks their shape.
/// Only admitted values are cloned into the call frame.
/// `span` attributes the synthetic call site
/// — the driving command's span — to a cancellation and to an arity or
/// not-callable diagnostic; errors raised inside the body keep their own body
/// spans. `env` is shared so a closure observes and mutates the same environment,
/// and `limits` supplies the cancellation token and a fresh resource budget per
/// application.
///
/// A tripped cancellation token yields [`Completion::Cancelled`] rather than a
/// [`RuntimeError`], mirroring [`evaluate_with_limits`]. A non-callable value or an
/// arity mismatch is a [`RuntimeError`] at `span`.
pub fn apply_callable(
    callable: &Value,
    arguments: &[Value],
    source: &SourceFile,
    span: Span,
    env: &mut Environment,
    limits: &EvalLimits,
) -> Result<Completion, RuntimeError> {
    let mut budget = limits.budget;
    apply_callable_with_budget(
        callable,
        arguments.into(),
        source,
        span,
        env,
        limits,
        &mut budget,
    )
}

pub(crate) fn apply_admitted_callable(
    callable: &Value,
    arguments: Vec<Value>,
    source: &SourceFile,
    span: Span,
    env: &mut Environment,
    limits: &EvalLimits,
) -> Result<Completion, RuntimeError> {
    let mut budget = limits.budget;
    apply_callable_with_budget(
        callable,
        arguments.into(),
        source,
        span,
        env,
        limits,
        &mut budget,
    )
}

pub(crate) fn apply_callable_with_budget(
    callable: &Value,
    arguments: std::borrow::Cow<'_, [Value]>,
    source: &SourceFile,
    span: Span,
    env: &mut Environment,
    limits: &EvalLimits,
    budget: &mut ResourceBudget,
) -> Result<Completion, RuntimeError> {
    let callable_value = callable;
    let Value::Callable(callable) = callable_value else {
        return Err(RuntimeError::new(
            RuntimeErrorKind::NotCallable {
                actual: callable.family_name(),
            },
            span,
        ));
    };
    let Some(function) = (callable.as_ref() as &dyn std::any::Any).downcast_ref::<CallableValue>()
    else {
        return Err(RuntimeError::new(
            RuntimeErrorKind::NotCallable {
                actual: "opaque callable",
            },
            span,
        ));
    };
    if arguments.len() != function.parameters.len() {
        return Err(RuntimeError::new(
            RuntimeErrorKind::ArityMismatch {
                expected: function.parameters.len(),
                actual: arguments.len(),
            },
            span,
        ));
    }
    let mut host = PureEvaluationHost {
        environment: env,
        policy: limits.policy,
    };
    let mut evaluator = Evaluator {
        source: Arc::new(source.clone()),
        binding_types: Arc::clone(&function.binding_types),
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel: limits.cancel.clone(),
        budget,
        host: &mut host,
    };
    let admitted = evaluator.check_cancel(span).and_then(|()| {
        if matches!(arguments, std::borrow::Cow::Borrowed(_)) {
            evaluator.admit_rust_shape(
                std::iter::once(shape::Node::Value(callable_value))
                    .chain(arguments.iter().map(shape::Node::Value)),
                span,
            )
        } else {
            evaluator.admit_shape(|| arguments.iter().map(shape::Node::Value), span)
        }
    });
    if let Err(abort) = admitted {
        return match abort {
            Abort::Cancelled(cancellation) => Ok(Completion::Cancelled(cancellation)),
            Abort::Error(error) => Err(error),
            Abort::Refused(refusal) => Err(policy_refusal_error(refusal)),
            Abort::Exit(_) | Abort::Stopped(_) | Abort::Output(_) => {
                unreachable!("callable evaluation cannot produce session control outcomes")
            }
        };
    }
    let arguments = arguments
        .into_owned()
        .into_iter()
        .map(|value| RuntimeArgument {
            value,
            span,
            value_type: None,
        })
        .collect();
    match evaluator.run_call(callable, function, arguments, span, None, None) {
        Ok(value) => Ok(Completion::Value(value)),
        Err(Abort::Cancelled(cancellation)) => Ok(Completion::Cancelled(cancellation)),
        Err(Abort::Error(error)) => Err(error),
        Err(Abort::Refused(refusal)) => Err(policy_refusal_error(refusal)),
        Err(Abort::Exit(_) | Abort::Stopped(_) | Abort::Output(_)) => {
            unreachable!("callable evaluation cannot produce session control outcomes")
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_callable_with_controlled_host_and_budget(
    callable: &Value,
    arguments: Vec<Value>,
    source: &SourceFile,
    span: Span,
    env: &mut Environment,
    limits: &EvalLimits,
    budget: &mut ResourceBudget,
    operations: &mut dyn SourceOperationalHost,
) -> Result<HostedEvaluationOutcome, HostedEvaluationFailure> {
    let Value::Callable(callable) = callable else {
        return Err(HostedEvaluationFailure::Runtime(RuntimeError::new(
            RuntimeErrorKind::NotCallable {
                actual: callable.family_name(),
            },
            span,
        )));
    };
    let Some(function) = (callable.as_ref() as &dyn Any).downcast_ref::<CallableValue>() else {
        return Err(HostedEvaluationFailure::Runtime(RuntimeError::new(
            RuntimeErrorKind::NotCallable {
                actual: "opaque callable",
            },
            span,
        )));
    };
    if arguments.len() != function.parameters.len() {
        return Err(HostedEvaluationFailure::Runtime(RuntimeError::new(
            RuntimeErrorKind::ArityMismatch {
                expected: function.parameters.len(),
                actual: arguments.len(),
            },
            span,
        )));
    }
    let mut host = ControlledEvaluationHost {
        environment: env,
        operations,
    };
    let mut evaluator = Evaluator {
        source: Arc::new(source.clone()),
        binding_types: Arc::clone(&function.binding_types),
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel: limits.cancel.clone(),
        budget,
        host: &mut host,
    };
    let admitted = evaluator
        .check_cancel(span)
        .and_then(|()| evaluator.admit_shape(|| arguments.iter().map(shape::Node::Value), span));
    if let Err(abort) = admitted {
        return match abort {
            Abort::Cancelled(cancellation) => Ok(HostedEvaluationOutcome::Cancelled(cancellation)),
            Abort::Refused(refusal) => Ok(HostedEvaluationOutcome::Refused(refusal)),
            Abort::Exit(status) => Ok(HostedEvaluationOutcome::Exit(status)),
            Abort::Stopped(status) => Ok(HostedEvaluationOutcome::Stopped(status)),
            Abort::Error(error) => Err(HostedEvaluationFailure::Runtime(error)),
            Abort::Output(error) => Err(HostedEvaluationFailure::Output(error)),
        };
    }
    let arguments = arguments
        .into_iter()
        .map(|value| RuntimeArgument {
            value,
            span,
            value_type: None,
        })
        .collect();
    match evaluator.run_call(callable, function, arguments, span, None, None) {
        Ok(value) => Ok(HostedEvaluationOutcome::Value(value)),
        Err(Abort::Cancelled(value)) => Ok(HostedEvaluationOutcome::Cancelled(value)),
        Err(Abort::Refused(value)) => Ok(HostedEvaluationOutcome::Refused(value)),
        Err(Abort::Exit(value)) => Ok(HostedEvaluationOutcome::Exit(value)),
        Err(Abort::Stopped(value)) => Ok(HostedEvaluationOutcome::Stopped(value)),
        Err(Abort::Error(value)) => Err(HostedEvaluationFailure::Runtime(value)),
        Err(Abort::Output(value)) => Err(HostedEvaluationFailure::Output(value)),
    }
}

/// One ordinary command word expanded to a single platform-native argument.
///
/// `value` is the concatenation of every part's native units in source order; on
/// Unix, text parts contribute their UTF-8 bytes and path parts their exact
/// native bytes. `span` is the whole word and `parts` records the span of every
/// source part that contributed at least one native unit, so a later
/// platform-conversion error can point at the offending part rather than the
/// entire word. An empty quoted part still forms a word but contributes no unit
/// and therefore no provenance entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpandedWord {
    value: OsString,
    span: Span,
    parts: Vec<Span>,
}

impl ExpandedWord {
    /// Build one runtime-supplied argument with source provenance.
    pub(crate) fn synthetic(value: OsString, span: Span) -> Self {
        Self {
            value,
            span,
            parts: vec![span],
        }
    }

    /// The concatenated native argument.
    #[must_use]
    pub fn value(&self) -> &OsStr {
        &self.value
    }

    /// The whole-word source span.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// The spans of the parts that contributed native units, in source order.
    #[must_use]
    pub fn parts(&self) -> &[Span] {
        &self.parts
    }
}

/// Expands one ordinary command word into a single native argument.
///
/// Bare, single-quoted, and double-quoted parts contribute their decoded text;
/// each `{expression}` part is evaluated once and must produce a
/// word-eligible scalar encoded with its canonical word encoding. An ineligible
/// value, an unknown binding, or a deferred part is a [`RuntimeError`]. Spread,
/// NUL rejection and argv planning belong to later layers.
pub fn expand_word(
    word: &Word,
    source: &SourceFile,
    scope: &mut ScopeStack,
) -> Result<ExpandedWord, RuntimeError> {
    expand_word_with_environment(word, source, scope, &Environment::new())
}

pub(crate) fn expand_word_with_environment(
    word: &Word,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
) -> Result<ExpandedWord, RuntimeError> {
    fn interpolates(parts: &[WordPart]) -> bool {
        parts.iter().any(|part| match part.kind() {
            WordPartKind::Interpolation(_) => true,
            WordPartKind::DoubleQuoted(parts) => interpolates(parts),
            _ => false,
        })
    }
    if !interpolates(word.parts()) {
        return expand_word_with_context(
            word,
            source,
            scope,
            environment,
            Arc::new(RuntimeBindingTypes::default()),
        );
    }
    let binding_types = analyze_raw_expression(
        Expression::new(
            ExpressionKind::Literal(Literal::new(
                LiteralKind::DoubleQuoted(word.parts().to_vec()),
                word.span(),
            )),
            word.span(),
        ),
        source,
        scope,
    )?;
    expand_word_with_context(word, source, scope, environment, binding_types)
}

pub(crate) fn expand_word_with_context(
    word: &Word,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
    binding_types: Arc<RuntimeBindingTypes>,
) -> Result<ExpandedWord, RuntimeError> {
    expand_word_with_context_and_policy(
        word,
        source,
        scope,
        environment,
        binding_types,
        EvalLimits::default().evaluation_policy(),
    )
}

pub(crate) fn expand_word_with_context_and_policy(
    word: &Word,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
    binding_types: Arc<RuntimeBindingTypes>,
    policy: EvaluationPolicy,
) -> Result<ExpandedWord, RuntimeError> {
    let limits = EvalLimits {
        cancel: CancellationToken::never(),
        budget: ResourceBudget::unlimited(),
        policy,
    };
    let mut env = environment.clone();
    let mut host = PureEvaluationHost {
        environment: &mut env,
        policy: limits.policy,
    };
    let mut budget = limits.budget;
    let mut evaluator = Evaluator {
        source: Arc::new(source.clone()),
        binding_types,
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel: limits.cancel.clone(),
        budget: &mut budget,
        host: &mut host,
    };
    match evaluator.expand_word(word, scope) {
        Ok(expanded) => Ok(expanded),
        Err(Abort::Error(error)) => Err(error),
        Err(Abort::Cancelled(_)) => {
            unreachable!("a never-cancelling token cannot produce a cancellation")
        }
        Err(Abort::Refused(refusal)) => Err(policy_refusal_error(refusal)),
        Err(Abort::Exit(_) | Abort::Stopped(_) | Abort::Output(_)) => {
            unreachable!("word expansion cannot produce session control outcomes")
        }
    }
}

/// Expands a standalone `...{expression}` spread item into command arguments.
///
/// The expression is evaluated once and `item_span` is the whole spread source
/// item, used to anchor diagnostics. The result must
/// hold a finite `List`; each element is validated in list order against the
/// word-eligible scalar families and encoded with its canonical word encoding.
/// A non-list value, an ineligible element, or an unknown binding is a
/// [`RuntimeError`]. Spread never recursively flattens a nested list.
pub fn expand_spread(
    expression: &Expression,
    item_span: Span,
    source: &SourceFile,
    scope: &mut ScopeStack,
) -> Result<Vec<ExpandedWord>, RuntimeError> {
    let binding_types = analyze_raw_expression(expression.clone(), source, scope)?;
    expand_spread_with_context(
        expression,
        item_span,
        source,
        scope,
        &Environment::new(),
        binding_types,
    )
}

pub(crate) fn expand_spread_with_context(
    expression: &Expression,
    item_span: Span,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
    binding_types: Arc<RuntimeBindingTypes>,
) -> Result<Vec<ExpandedWord>, RuntimeError> {
    expand_spread_with_context_and_policy(
        expression,
        item_span,
        source,
        scope,
        environment,
        binding_types,
        EvalLimits::default().evaluation_policy(),
    )
}

pub(crate) fn expand_spread_with_context_and_policy(
    expression: &Expression,
    item_span: Span,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
    binding_types: Arc<RuntimeBindingTypes>,
    policy: EvaluationPolicy,
) -> Result<Vec<ExpandedWord>, RuntimeError> {
    let limits = EvalLimits {
        cancel: CancellationToken::never(),
        budget: ResourceBudget::unlimited(),
        policy,
    };
    let mut env = environment.clone();
    let mut host = PureEvaluationHost {
        environment: &mut env,
        policy: limits.policy,
    };
    let mut budget = limits.budget;
    let mut evaluator = Evaluator {
        source: Arc::new(source.clone()),
        binding_types,
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel: limits.cancel.clone(),
        budget: &mut budget,
        host: &mut host,
    };
    match evaluator.expand_spread(expression, item_span, scope) {
        Ok(expanded) => Ok(expanded),
        Err(Abort::Error(error)) => Err(error),
        Err(Abort::Cancelled(_)) => {
            unreachable!("a never-cancelling token cannot produce a cancellation")
        }
        Err(Abort::Refused(refusal)) => Err(policy_refusal_error(refusal)),
        Err(Abort::Exit(_) | Abort::Stopped(_) | Abort::Output(_)) => {
            unreachable!("spread expansion cannot produce session control outcomes")
        }
    }
}

fn policy_refusal_error(refusal: Refusal) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorKind::PolicyRefused {
            reason: refusal.reason(),
            operation: refusal.operation(),
        },
        refusal.span(),
    )
}

/// Encodes a word-eligible scalar with its canonical word encoding, or returns
/// `None` for an ineligible value family. Callers attach the span-appropriate
/// diagnostic for their position (ordinary word versus spread element).
fn word_encoding(value: &Value) -> Option<OsString> {
    match value {
        Value::Bool(flag) => Some(OsString::from(if *flag { "true" } else { "false" })),
        Value::Int(integer) => Some(OsString::from(integer.to_string())),
        Value::Float(float) => Some(OsString::from(float.to_string())),
        Value::Number(number) => Some(OsString::from(number.to_string())),
        Value::String(text) => Some(OsString::from(text.as_ref())),
        Value::Path(path) => Some(path.as_os_str().to_os_string()),
        Value::Duration(duration) => Some(OsString::from(duration.to_string())),
        Value::ByteSize(size) => Some(OsString::from(size.to_string())),
        _ => None,
    }
}

/// The control-flow result of evaluating a statement or statement sequence.
enum Flow {
    /// Continue with the current frame; the value is present for expressions.
    Fallthrough(Option<FlowValue>),
    /// A `break` originating at the given span is propagating outward.
    Break(Span),
    /// A `continue` originating at the given span is propagating outward.
    Continue(Span),
    /// A `return` carrying its value is propagating outward to the function.
    Return(FlowValue, Span),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PatternAdmission {
    Ordinary,
    ValidateBinding,
    ValueMatch,
}

struct FlowValue {
    value: Value,
    span: Span,
}

struct Evaluator<'budget, 'host> {
    source: Arc<SourceFile>,
    binding_types: Arc<RuntimeBindingTypes>,
    current_result_type: Option<ValueType>,
    current_type_arguments: BTreeMap<String, ValueType>,
    budgeted_callback: bool,
    standard_effects: Option<crate::authority::EffectSet>,
    cancel: CancellationToken,
    budget: &'budget mut ResourceBudget,
    host: &'host mut dyn EvaluationHost,
}

/// Decode acquired data with the same parser and live counters as source calls.
pub(crate) fn decode_json_controlled(
    input: &[u8],
    budget: &mut ResourceBudget,
    cancel: CancellationToken,
) -> Result<Value, OperationalModuleError> {
    let source = Arc::new(SourceFile::new(
        opaal_syntax::SourceId::new(1),
        "Docker response",
        "data",
    ));
    let span = source.span(0..4).expect("synthetic source span");
    let mut environment = Environment::new();
    let mut host = PureEvaluationHost {
        environment: &mut environment,
        policy: EvaluationPolicy::PureOpaal,
    };
    let mut evaluator = Evaluator {
        source,
        binding_types: Arc::new(RuntimeBindingTypes::default()),
        current_result_type: None,
        current_type_arguments: BTreeMap::new(),
        budgeted_callback: false,
        standard_effects: None,
        cancel,
        budget,
        host: &mut host,
    };
    evaluator
        .json_decode(&[Value::bytes(input.to_vec())], span)
        .map_err(|abort| match abort {
            Abort::Cancelled(cancel) => OperationalModuleError::Cancelled(cancel.reason()),
            Abort::Error(error)
                if matches!(error.kind(), RuntimeErrorKind::ResourceBudgetExceeded) =>
            {
                OperationalModuleError::invalid(
                    "RESOURCE_LIMIT",
                    "evaluation resource budget exhausted",
                )
            }
            _ => OperationalModuleError::invalid(
                "DOCKER001",
                "Docker response is not valid bounded JSON data",
            ),
        })
}

impl Evaluator<'_, '_> {
    fn admit_shape<'a, I: Iterator<Item = shape::Node<'a>> + 'a>(
        &mut self,
        roots: impl Fn() -> I,
        span: Span,
    ) -> Eval<()> {
        let result = shape::check(roots, |metered| self.shape_step(u64::from(metered), span));
        self.shape_result(result, span)
    }

    fn admit_rust_shape<'a>(
        &mut self,
        roots: impl Iterator<Item = shape::Node<'a>> + 'a,
        span: Span,
    ) -> Eval<()> {
        let mut uncharged = 0_u64;
        let result = shape::check_rust(roots, |seen_tuple| {
            uncharged += 1;
            if seen_tuple {
                self.shape_step(std::mem::take(&mut uncharged), span)?;
            } else if uncharged.is_multiple_of(256) {
                self.check_cancel(span)?;
            }
            Ok(())
        });
        self.shape_result(result, span)
    }

    fn shape_step(&mut self, steps: u64, span: Span) -> Eval<()> {
        self.check_cancel(span)?;
        if steps != 0 && !self.budget.charge_steps(steps) {
            return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
        }
        Ok(())
    }

    fn shape_result(&self, result: Result<bool, shape::ShapeError<Abort>>, span: Span) -> Eval<()> {
        match result {
            Ok(true) => self.check_cancel(span),
            Ok(false) => Ok(()),
            Err(shape::ShapeError::Limit) => {
                Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))
            }
            Err(shape::ShapeError::Interrupted(abort)) => Err(abort),
        }
    }

    fn admit_value(&mut self, value: &Value, span: Span) -> Eval<()> {
        match value {
            Value::List(_)
            | Value::Tuple(_)
            | Value::Record(_)
            | Value::NominalRecord(_)
            | Value::Variant(_)
            | Value::Table(_)
            | Value::Callable(_) => {
                self.admit_shape(|| std::iter::once(shape::Node::Value(value)), span)
            }
            _ => Ok(()),
        }
    }

    /// Aborts with a cancellation when the token trips at a boundary.
    fn check_cancel(&self, span: Span) -> Eval<()> {
        if self.cancel.is_cancelled() {
            Err(Abort::Cancelled(Cancellation::new(
                self.cancel.reason(),
                span,
            )))
        } else {
            Ok(())
        }
    }

    /// Charges one evaluation step, aborting when the resource budget is spent.
    fn charge(&mut self, span: Span) -> Eval<()> {
        if self.budget.charge() {
            Ok(())
        } else {
            Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))
        }
    }

    fn statement(&mut self, statement: &Statement, scope: &mut ScopeStack) -> Eval<Flow> {
        let span = statement.span();
        self.charge(span)?;
        match statement.kind() {
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_) => Ok(Flow::Fallthrough(None)),
            StatementKind::NominalType(_) | StatementKind::VariantType(_) => {
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::Declaration(declaration) => {
                self.declaration(declaration, scope)?;
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.indexed_assignment(assignment, scope)?;
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::Assignment(assignment) => {
                self.assignment(assignment, scope)?;
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::Environment(environment) => {
                self.environment(environment, scope)?;
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::Function(definition) => {
                self.function_definition(definition, scope)?;
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::Action(definition) => {
                self.function_definition(&definition.as_function(), scope)?;
                Ok(Flow::Fallthrough(None))
            }
            StatementKind::Task(_) => Ok(Flow::Fallthrough(None)),
            StatementKind::If(if_statement) => self.if_statement(if_statement, scope),
            StatementKind::While(while_statement) => self.while_statement(while_statement, scope),
            StatementKind::For(for_statement) => self.for_statement(for_statement, scope),
            StatementKind::Match(match_statement) => self.match_statement(match_statement, scope),
            StatementKind::Try(try_statement) => self.try_statement(try_statement, scope),
            StatementKind::Throw(expression) => self.throw(expression, scope),
            StatementKind::Control(control) => self.control(control, scope, span),
            StatementKind::Job(job) => self.job(job, scope, span, None),
        }
    }

    fn job(
        &mut self,
        job: &opaal_syntax::JobStatement,
        scope: &mut ScopeStack,
        span: Span,
        expected: Option<&ValueType>,
    ) -> Eval<Flow> {
        if job.background_span.is_none()
            && let Some((name, name_span)) = self.standalone_name_read(&job.chain, scope)
        {
            let value = self.binding_value(&name, scope, name_span)?;
            return Ok(Flow::Fallthrough(Some(FlowValue {
                value,
                span: name_span,
            })));
        }
        if self.host.policy() == EvaluationPolicy::Startup {
            return Err(self.error(
                RuntimeErrorKind::RestrictedStartup {
                    capability: RestrictedCapability::ProcessExecution,
                },
                span,
            ));
        }
        if job.background_span.is_some() {
            // opaal-foundation-boundary(embedding-refusal): The session job coordinator owns background launch.
            return Err(self.error(RuntimeErrorKind::ExecutionUnsupported, span));
        }
        let value =
            if self.host.manages_foreground_jobs() && chain_contains_command_stage(&job.chain) {
                Value::Status(self.execute_chain(&job.chain, scope, true)?)
            } else {
                self.eval_chain_with_expected(&job.chain, scope, expected)?
            };
        Ok(Flow::Fallthrough(Some(FlowValue {
            value,
            span: job.chain.span(),
        })))
    }

    fn standalone_name_read(
        &self,
        chain: &ConditionalChain,
        scope: &ScopeStack,
    ) -> Option<(String, Span)> {
        let [and_chain] = chain.or_terms() else {
            return None;
        };
        let [pipeline] = and_chain.and_terms() else {
            return None;
        };
        self.standalone_pipeline_name(pipeline)
            .and_then(|(name, span)| self.is_bare_value(&name, scope).then_some((name, span)))
    }

    fn is_bare_value(&self, name: &str, scope: &ScopeStack) -> bool {
        scope.get(name).is_some()
            || (Builtin::legacy_value(name, scope.script_arguments().is_some()).is_some()
                && !self.host.has_bare_command(name))
    }

    fn standalone_pipeline_name(&self, pipeline: &Pipeline) -> Option<(String, Span)> {
        let [stage] = pipeline.stages() else {
            return None;
        };
        let StageKind::Command(command) = stage.kind() else {
            return None;
        };
        if command.head.kind() != opaal_syntax::CommandHeadKind::Bare || !command.items.is_empty() {
            return None;
        }
        let [part] = command.head.word().parts() else {
            return None;
        };
        if !matches!(part.kind(), WordPartKind::Bare) {
            return None;
        }
        let name = self.text(part.span());
        Some((name.to_owned(), part.span()))
    }

    fn declaration(&mut self, declaration: &Declaration, scope: &mut ScopeStack) -> Eval<()> {
        let value_type = declaration
            .type_annotation
            .as_ref()
            .and_then(|annotation| {
                self.binding_types
                    .annotation_type(self.source.id(), annotation.span)
                    .cloned()
            })
            .or_else(|| {
                matches!(declaration.pattern, Pattern::Binding(_))
                    .then(|| {
                        self.binding_types
                            .binding_type(self.source.id(), declaration.name.span())
                            .cloned()
                    })
                    .flatten()
            });
        let value =
            self.expression_with_expected(&declaration.value, scope, value_type.as_ref())?;
        let mutability = if declaration.mutable {
            BindingMutability::Mutable
        } else {
            BindingMutability::Immutable
        };
        if let Some(expected) = &value_type
            && !expected.accepts(&value)
        {
            return Err(self.error(
                RuntimeErrorKind::BindingTypeMismatch {
                    expected: expected.clone(),
                    actual: value.family_name(),
                },
                declaration.value.span(),
            ));
        }
        if !matches!(declaration.pattern, Pattern::Binding(_)) {
            let mut staged = scope.clone();
            let pattern_type = match value_type.as_ref() {
                Some(value_type) => Some(value_type.clone()),
                None => self.complete_value_type(&value, declaration.value.span())?,
            };
            if !self.pattern_matches(
                &declaration.pattern,
                &value,
                &mut staged,
                mutability,
                pattern_type.as_ref(),
                PatternAdmission::Ordinary,
            )? {
                return Err(self.error(RuntimeErrorKind::PatternMismatch, declaration.name.span()));
            }
            *scope = staged;
            return Ok(());
        }
        let name = self.text(declaration.name.span()).to_owned();
        let hint = value_type
            .is_none()
            .then(|| self.binding_value_type(&declaration.value, &value, scope))
            .flatten();
        scope
            .declare_typed(name.as_str(), mutability, value, value_type)
            .map_err(|error| {
                let span = if matches!(error, ScopeError::TypeMismatch { .. }) {
                    declaration.value.span()
                } else {
                    declaration.name.span()
                };
                self.binding_error(error, span)
            })?;
        if let Some(hint) = hint {
            scope.retain_inferred_type(&name, hint);
        }
        Ok(())
    }

    fn assignment(&mut self, assignment: &Assignment, scope: &mut ScopeStack) -> Eval<()> {
        let name = self.text(assignment.target.name.span()).to_owned();
        self.check_legacy_assignment(&name, scope, assignment.target.span)?;
        let compound = crate::module::is_compound_assignment(assignment);
        let inferred_numeric = if compound && scope.declared_type(&name).is_none() {
            scope
                .get(&name)
                .filter(|value| matches!(value, Value::Int(_) | Value::Float(_) | Value::Number(_)))
                .and_then(runtime_value_type)
        } else {
            None
        };
        let expected = scope
            .declared_type(&name)
            .filter(|ty| ty.contains_numeric())
            .cloned();
        let value = self.expression_with_expected(&assignment.value, scope, expected.as_ref())?;
        if let Some(expected) = inferred_numeric
            && !expected.accepts(&value)
        {
            return Err(self.error(
                RuntimeErrorKind::BindingTypeMismatch {
                    expected,
                    actual: value.family_name(),
                },
                assignment.value.span(),
            ));
        }
        let hint = self.binding_value_type(&assignment.value, &value, scope);
        scope.assign_admitted(&name, value).map_err(|error| {
            let span = if matches!(error, ScopeError::TypeMismatch { .. }) {
                assignment.value.span()
            } else {
                assignment.target.span
            };
            self.binding_error(error, span)
        })?;
        if let Some(hint) = hint {
            scope.retain_inferred_type(&name, hint);
        }
        Ok(())
    }

    fn indexed_assignment(
        &mut self,
        assignment: &opaal_syntax::IndexedAssignment,
        scope: &mut ScopeStack,
    ) -> Eval<()> {
        let root_span = assignment.target.span;
        self.check_cancel(root_span)?;
        let name = self.text(assignment.target.name.span()).to_owned();
        self.check_legacy_assignment(&name, scope, root_span)?;
        match scope.mutability(&name) {
            None => return Err(self.binding_error(ScopeError::UnknownBinding(name), root_span)),
            Some(BindingMutability::Immutable) => {
                return Err(self.binding_error(ScopeError::ImmutableBinding(name), root_span));
            }
            Some(BindingMutability::Mutable) => {}
        }
        let original = scope.get(&name).expect("validated binding").clone();
        let Value::List(items) = &original else {
            return Err(self.operation(
                OperationError::UnsupportedOperands {
                    operator: "indexed assignment",
                    operands: vec![original.family_name()],
                },
                root_span,
            ));
        };
        let expected = match scope.declared_type(&name) {
            Some(ValueType::List(element)) => Some(crate::module::substitute_type(
                element,
                &self.current_type_arguments,
            )),
            _ => None,
        };
        let index = self.expression(&assignment.index, scope)?;
        let position = match index {
            Value::Int(position) => position,
            Value::Number(position) => {
                self.check_cancel(assignment.index.span())?;
                self.charge(assignment.index.span())?;
                operation::decimal_position(position, "[]")
                    .map_err(|error| self.operation(error, assignment.index.span()))?
            }
            _ => {
                return Err(self.operation(
                    OperationError::UnsupportedOperands {
                        operator: "[]",
                        operands: vec![original.family_name(), index.family_name()],
                    },
                    assignment.index.span(),
                ));
            }
        };
        let position = crate::operation::checked_position(position, items.len())
            .map_err(|error| self.operation(error, assignment.index.span()))?;
        let value = self.expression_with_expected(&assignment.value, scope, expected.as_ref())?;
        if let Some(expected) = expected
            && !self.validate_operation_value(&expected, &value, assignment.value.span())?
        {
            return Err(self.error(
                RuntimeErrorKind::BindingTypeMismatch {
                    expected,
                    actual: value.family_name(),
                },
                assignment.value.span(),
            ));
        }
        let mut replacement = Some(value);
        let mut output = Vec::new();
        for (slot, item) in items.iter().enumerate() {
            self.check_cancel(root_span)?;
            self.charge(root_span)?;
            self.reserve_list_item(&mut output, items.len(), root_span)?;
            output.push(if slot == position {
                replacement.take().expect("one replacement slot")
            } else {
                self.copy_indexed_item(item, root_span)?
            });
        }
        let bytes = output
            .len()
            .checked_mul(size_of::<Value>())
            .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
            .ok_or_else(|| self.error(RuntimeErrorKind::ResourceBudgetExceeded, root_span))?;
        self.retain_collection_bytes(bytes, root_span)?;
        let output = Value::list(output);
        self.admit_value(&output, root_span)?;
        let Value::List(output) = output else {
            unreachable!("list construction")
        };
        scope
            .assign_prevalidated_list(&name, output)
            .map_err(|error| self.binding_error(error, root_span))
    }

    fn copy_indexed_item(&mut self, value: &Value, span: Span) -> Eval<Value> {
        let (id, mut bytes) = match value {
            Value::NominalRecord(record) => (record.id(), size_of::<crate::NominalRecordValue>()),
            Value::Variant(variant) => (variant.id(), size_of::<crate::VariantValue>()),
            _ => return Ok(value.clone()),
        };
        // Nominal boxes clone their identity storage; fields/payload/type arguments share Arcs.
        let (namespace, module) = match id.module().origin() {
            crate::module::ModuleOrigin::Local => (0, 0),
            crate::module::ModuleOrigin::Standard { namespace, module } => {
                (namespace.len(), module.len())
            }
        };
        for length in [
            id.name().len(),
            id.module().path().as_os_str().as_encoded_bytes().len(),
            namespace,
            module,
        ] {
            bytes = bytes
                .checked_add(length)
                .ok_or_else(|| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        }
        self.retain_collection_bytes(bytes, span)?;
        Ok(value.clone())
    }

    /// Applies an `export` or `unset` to the environment. `export` encodes its
    /// value with the canonical word encoding; `unset` removes the name and is a
    /// no-op when absent. Neither creates or removes a lexical binding.
    fn environment(
        &mut self,
        environment: &EnvironmentStatement,
        scope: &mut ScopeStack,
    ) -> Eval<()> {
        if !self.host.policy().permits_environment_mutation() {
            let span = match environment {
                EnvironmentStatement::Export { name, value: _ }
                | EnvironmentStatement::Unset { name } => name.span(),
            };
            return Err(Abort::Refused(Refusal::new(
                RefusalReason::Unsupported,
                "environment mutation",
                span,
            )));
        }
        match environment {
            EnvironmentStatement::Export { name, value } => {
                let resolved = self.expression(value, scope)?;
                let encoded = word_encoding(&resolved).ok_or_else(|| {
                    self.error(
                        RuntimeErrorKind::ExportValueNotEligible {
                            actual: resolved.family_name(),
                        },
                        value.span(),
                    )
                })?;
                let name = self.text(name.span()).to_owned();
                if encoded.as_encoded_bytes().contains(&0) {
                    return Err(self.error(
                        RuntimeErrorKind::EnvironmentValueContainsNul { name },
                        value.span(),
                    ));
                }
                self.host.environment().set(name, encoded);
            }
            EnvironmentStatement::Unset { name } => {
                let name = self.text(name.span()).to_owned();
                self.host.environment().remove(&name);
            }
        }
        Ok(())
    }

    fn if_statement(&mut self, statement: &IfStatement, scope: &mut ScopeStack) -> Eval<Flow> {
        if self.condition(&statement.condition, scope)? {
            return self.block(&statement.then_block, scope);
        }
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.block(block, scope),
            Some(ElseBranch::If(nested)) => self.if_statement(nested.kind(), scope),
            None => Ok(Flow::Fallthrough(None)),
        }
    }

    fn while_statement(
        &mut self,
        statement: &WhileStatement,
        scope: &mut ScopeStack,
    ) -> Eval<Flow> {
        // Cancellation is polled before each loop condition, so an otherwise
        // unbounded loop stops cooperatively at its next boundary.
        loop {
            self.check_cancel(statement.condition.span())?;
            if !self.condition(&statement.condition, scope)? {
                break;
            }
            match self.block(&statement.body, scope)? {
                Flow::Break(_) => break,
                Flow::Continue(_) | Flow::Fallthrough(_) => {}
                transfer @ Flow::Return(..) => return Ok(transfer),
            }
        }
        Ok(Flow::Fallthrough(None))
    }

    fn for_statement(&mut self, statement: &ForStatement, scope: &mut ScopeStack) -> Eval<Flow> {
        let binding_span = crate::module::pattern_span(&statement.binding);
        if matches!(statement.binding, Pattern::Wildcard(_))
            || !loop_pattern_is_supported(&statement.binding)
        {
            return Err(self.unsupported("for loop item pattern", binding_span));
        }
        let iterable = self.expression(&statement.iterable, scope)?;
        let boundary = statement.iterable.span();
        let legacy = statement.index.is_none() && matches!(statement.binding, Pattern::Binding(_));
        let element_type = (!legacy)
            .then(|| self.iteration_element_type(&statement.iterable, &iterable, scope))
            .flatten();
        let items = self.iteration_items(&iterable, boundary)?;
        let mut position = 0_u64;
        for item in items {
            self.check_cancel(boundary)?;
            if !legacy {
                self.charge(boundary)?;
            }
            scope.push();
            let outcome = (|| {
                self.bind_iteration(
                    statement.index,
                    &statement.binding,
                    position,
                    &item,
                    element_type.as_ref(),
                    scope,
                )?;
                position += u64::from(statement.index.is_some());
                self.statements(&statement.body.statements, scope)
            })();
            scope.pop().expect("iteration pushes exactly one frame");
            match outcome? {
                Flow::Break(_) => break,
                Flow::Continue(_) | Flow::Fallthrough(_) => {}
                transfer @ Flow::Return(..) => return Ok(transfer),
            }
        }
        Ok(Flow::Fallthrough(None))
    }

    fn iteration_element_type(
        &self,
        expression: &Expression,
        iterable: &Value,
        scope: &ScopeStack,
    ) -> Option<ValueType> {
        if let Value::List(_) = iterable {
            let iterable_type = crate::module::value_name_span(expression)
                .and_then(|span| scope.value_type(self.text(span)))
                .or_else(|| self.binding_types.expression_type(expression.span()));
            if let Some(ValueType::List(element)) = iterable_type {
                return Some(crate::module::substitute_type(
                    element,
                    &self.current_type_arguments,
                ));
            }
        }
        None
    }

    fn iteration_items<'a>(
        &self,
        iterable: &'a Value,
        span: Span,
    ) -> Eval<impl Iterator<Item = Cow<'a, Value>> + use<'a>> {
        let (list, range) = match iterable {
            Value::List(items) => (Some(items), None),
            Value::Range(range) => {
                let end = if range.includes_end() {
                    Some(range.end())
                } else {
                    range.end().checked_sub(1)
                };
                (None, end.map(|end| range.start()..=end))
            }
            other => {
                return Err(self.error(
                    RuntimeErrorKind::NotIterable {
                        actual: other.family_name(),
                    },
                    span,
                ));
            }
        };
        Ok(list
            .into_iter()
            .flat_map(|items| items.iter())
            .map(Cow::Borrowed)
            .chain(
                range
                    .into_iter()
                    .flatten()
                    .map(|item| Cow::Owned(Value::Int(item))),
            ))
    }

    fn bind_iteration(
        &mut self,
        index: Option<opaal_syntax::Identifier>,
        binding: &Pattern,
        position: u64,
        item: &Value,
        element_type: Option<&ValueType>,
        scope: &mut ScopeStack,
    ) -> Eval<()> {
        if let Some(index) = index {
            let index_value =
                loop_index(position).map_err(|error| self.error(error, index.span()))?;
            scope
                .declare_admitted(
                    self.text(index.span()),
                    BindingMutability::Immutable,
                    Value::Int(index_value),
                )
                .map_err(|error| self.error(RuntimeErrorKind::Scope(error), index.span()))?;
        }
        if !self.pattern_matches(
            binding,
            item,
            scope,
            BindingMutability::Immutable,
            element_type,
            PatternAdmission::ValidateBinding,
        )? {
            return Err(self.error(
                RuntimeErrorKind::PatternMismatch,
                crate::module::pattern_span(binding),
            ));
        }
        Ok(())
    }

    /// Evaluates a `match`: the scrutinee is evaluated once, then arms are tried
    /// in source order. The first arm whose pattern matches and whose guard (if
    /// any) is `true` runs its block; no later arm is tried. A `match` that
    /// matches no arm is a runtime error, keeping non-exhaustive matches loud.
    fn match_statement(
        &mut self,
        statement: &MatchStatement,
        scope: &mut ScopeStack,
    ) -> Eval<Flow> {
        let subject = self.expression(&statement.value, scope)?;
        for arm in &statement.arms {
            scope.push();
            let outcome = self.arm(arm, &subject, scope);
            scope.pop().expect("an arm pushes exactly one frame");
            if let Some(flow) = outcome? {
                return Ok(flow);
            }
        }
        Err(self.error(RuntimeErrorKind::NoMatchingArm, statement.value.span()))
    }

    fn match_expression(
        &mut self,
        selection: &MatchExpression,
        span: Span,
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
    ) -> Eval<Value> {
        let subject_span = selection.subject.span();
        let subject = self.expression(&selection.subject, scope)?;
        self.check_cancel(subject_span)?;
        self.check_match_domain(span, &subject, subject_span)?;
        let mut subject_type = None;
        for arm in &selection.arms {
            self.check_cancel(arm.span)?;
            self.charge(arm.span)?;
            if subject_type.is_none()
                && matches!(
                    arm.pattern,
                    Pattern::Binding(_) | Pattern::List(_) | Pattern::Tuple(_)
                )
            {
                subject_type = Some(self.complete_value_type(&subject, subject_span)?);
            }
            scope.push();
            let outcome = (|| {
                if !self.pattern_matches(
                    &arm.pattern,
                    &subject,
                    scope,
                    BindingMutability::Immutable,
                    subject_type.as_ref().and_then(Option::as_ref),
                    PatternAdmission::ValueMatch,
                )? {
                    return Ok(None);
                }
                if let Some(guard) = &arm.guard {
                    self.check_cancel(guard.span())?;
                    let value = self.expression(guard, scope)?;
                    if !self.expect_condition(&value, guard.span())? {
                        return Ok(None);
                    }
                }
                self.check_cancel(arm.value.span())?;
                self.expression_with_expected(&arm.value, scope, expected)
                    .map(Some)
            })();
            scope.pop().expect("an arm pushes exactly one frame");
            if let Some(value) = outcome? {
                return Ok(value);
            }
        }
        Err(self.error(RuntimeErrorKind::NoMatchingArm, subject_span))
    }

    fn check_match_domain(&self, span: Span, subject: &Value, subject_span: Span) -> Eval<()> {
        let expected = match self.binding_types.match_domain(span) {
            None => return Ok(()),
            Some(MatchDomain::Bool) if matches!(subject, Value::Bool(_)) => return Ok(()),
            Some(MatchDomain::Bool) => "Bool".to_owned(),
            Some(MatchDomain::Variant(id)) => {
                if let Value::Variant(variant) = subject
                    && variant.id() == id
                    && self
                        .binding_types
                        .nominal_by_id(id)
                        .is_some_and(|nominal| nominal.variant(variant.constructor()).is_some())
                {
                    return Ok(());
                }
                format!("a constructor of {}", id.name())
            }
        };
        let actual = match subject {
            Value::Variant(variant) => {
                format!("{}::{}", variant.id().name(), variant.constructor())
            }
            value => value.family_name().to_owned(),
        };
        Err(self.error(
            RuntimeErrorKind::MatchSubjectTypeMismatch {
                message: format!("match subject is {actual}, expected {expected}"),
            },
            subject_span,
        ))
    }

    fn try_statement(&mut self, statement: &TryStatement, scope: &mut ScopeStack) -> Eval<Flow> {
        let scope_checkpoint = scope.clone();
        let host_checkpoint = self.host.language_state_checkpoint();
        match self.block(&statement.try_block, scope) {
            Ok(flow) => Ok(flow),
            Err(Abort::Error(error)) => {
                *scope = scope_checkpoint;
                self.host.restore_language_state(host_checkpoint);

                let name = self.text(statement.catch_binding.span()).to_owned();
                scope.push();
                let outcome = (|| {
                    scope
                        .declare_admitted(
                            name,
                            BindingMutability::Immutable,
                            Value::Error(Arc::new(error)),
                        )
                        .map_err(|error| {
                            self.error(
                                RuntimeErrorKind::Scope(error),
                                statement.catch_binding.span(),
                            )
                        })?;
                    self.body_statements(&statement.catch_block.statements, scope)
                })();
                scope.pop().expect("a catch block pushes exactly one frame");
                outcome
            }
            Err(other) => Err(other),
        }
    }

    fn throw(&mut self, expression: &Expression, scope: &mut ScopeStack) -> Eval<Flow> {
        match self.expression(expression, scope)? {
            Value::String(message) => Err(self.error(
                RuntimeErrorKind::UserThrown {
                    message: message.to_string(),
                },
                expression.span(),
            )),
            Value::Error(error) => Err(Abort::Error((*error).clone())),
            value => Err(self.error(
                RuntimeErrorKind::ThrowValueNotErrorOrString {
                    actual: value.family_name(),
                },
                expression.span(),
            )),
        }
    }

    /// Tries one arm against the subject in the already-pushed arm frame.
    ///
    /// Returns `Ok(Some(flow))` when the arm is selected and its block runs,
    /// `Ok(None)` when the pattern or guard rejects the subject, or an error.
    fn arm(
        &mut self,
        arm: &MatchArm,
        subject: &Value,
        scope: &mut ScopeStack,
    ) -> Eval<Option<Flow>> {
        let subject_type = self.complete_value_type(subject, arm.span)?;
        if !self.pattern_matches(
            &arm.pattern,
            subject,
            scope,
            BindingMutability::Immutable,
            subject_type.as_ref(),
            PatternAdmission::Ordinary,
        )? {
            return Ok(None);
        }
        if let Some(guard) = &arm.guard {
            let value = self.expression(guard, scope)?;
            if !self.expect_condition(&value, guard.span())? {
                return Ok(None);
            }
        }
        self.body_statements(&arm.body.statements, scope).map(Some)
    }

    /// Decides whether a pattern matches the subject, binding an identifier
    /// pattern as a fresh immutable cell in the current arm frame.
    fn pattern_matches(
        &mut self,
        pattern: &Pattern,
        subject: &Value,
        scope: &mut ScopeStack,
        mutability: BindingMutability,
        expected_type: Option<&ValueType>,
        admission: PatternAdmission,
    ) -> Eval<bool> {
        if admission == PatternAdmission::ValueMatch {
            let span = crate::module::pattern_span(pattern);
            self.check_cancel(span)?;
            self.charge(span)?;
        }
        match pattern {
            Pattern::Wildcard(_) => Ok(true),
            Pattern::Literal(literal) => {
                let expected = self.literal(literal, scope)?;
                self.values_equal(&expected, subject, literal.span())
            }
            Pattern::Binding(identifier) => {
                let span = identifier.span();
                // A loop binds the item even when an inferred type no longer describes it.
                let expected_type = if admission == PatternAdmission::ValidateBinding
                    && let Some(expected) = expected_type
                    && !self.validate_operation_value(expected, subject, span)?
                {
                    None
                } else {
                    expected_type.cloned()
                };
                scope
                    .declare_typed(self.text(span), mutability, subject.clone(), expected_type)
                    .map_err(|error| self.error(RuntimeErrorKind::Scope(error), span))?;
                Ok(true)
            }
            Pattern::Tuple(pattern) => {
                let Value::Tuple(values) = subject else {
                    return Ok(false);
                };
                if values.len() != pattern.elements.len() {
                    return Ok(false);
                }
                let types = match expected_type {
                    Some(ValueType::Tuple(types)) => types.as_slice(),
                    _ => &[],
                };
                for (index, (element, value)) in
                    pattern.elements.iter().zip(values.iter()).enumerate()
                {
                    if admission != PatternAdmission::ValueMatch {
                        self.charge(pattern.span)?;
                    }
                    if !self.pattern_matches(
                        element,
                        value,
                        scope,
                        mutability,
                        types.get(index),
                        admission,
                    )? {
                        return Ok(false);
                    }
                }
                self.check_cancel(pattern.span)?;
                Ok(true)
            }
            Pattern::List(pattern) => {
                let Value::List(values) = subject else {
                    return Ok(false);
                };
                if values.len() < pattern.elements.len()
                    || (pattern.rest.is_none() && values.len() != pattern.elements.len())
                {
                    return Ok(false);
                }
                for (element, value) in pattern.elements.iter().zip(values.iter()) {
                    let element_type = match expected_type {
                        Some(ValueType::List(element)) => Some(element.as_ref()),
                        _ => None,
                    };
                    if !self.pattern_matches(
                        element,
                        value,
                        scope,
                        mutability,
                        element_type,
                        admission,
                    )? {
                        return Ok(false);
                    }
                }
                if let Some(rest) = pattern.rest {
                    let retained = values.len() - pattern.elements.len();
                    if !self.budget.charge_collection_items(retained) {
                        return Err(
                            self.error(RuntimeErrorKind::ResourceBudgetExceeded, rest.span())
                        );
                    }
                    let name = self.text(rest.span());
                    let rest_type = match expected_type {
                        Some(ValueType::List(element)) => Some(ValueType::List(element.clone())),
                        _ => None,
                    };
                    scope
                        .declare_typed(
                            name,
                            mutability,
                            Value::list(values[pattern.elements.len()..].to_vec()),
                            rest_type,
                        )
                        .map_err(|error| self.error(RuntimeErrorKind::Scope(error), rest.span()))?;
                }
                Ok(true)
            }
            Pattern::NominalRecord(pattern) => {
                let Value::NominalRecord(value) = subject else {
                    return Ok(false);
                };
                let segments = pattern
                    .name
                    .segments
                    .iter()
                    .map(|segment| self.text(segment.span()))
                    .collect::<Vec<_>>();
                let Some(nominal) = self
                    .binding_types
                    .qualified_nominal(self.source.id(), &segments)
                    .cloned()
                else {
                    return Ok(false);
                };
                if nominal.id() != value.id() {
                    return Ok(false);
                }
                let substitutions = nominal
                    .type_parameters()
                    .iter()
                    .zip(value.type_arguments())
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone()))
                    .collect::<BTreeMap<_, _>>();
                for field in &pattern.fields {
                    let name = self.text(field.name.span());
                    let Some(subject) = value.get(name) else {
                        return Ok(false);
                    };
                    let expected = nominal
                        .fields()
                        .iter()
                        .find(|schema| schema.name() == name)
                        .map(|schema| {
                            crate::module::substitute_type(schema.value_type(), &substitutions)
                        });
                    if !self.pattern_matches(
                        &field.pattern,
                        subject,
                        scope,
                        mutability,
                        expected.as_ref(),
                        admission,
                    )? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Pattern::Variant(pattern) => {
                let Value::Variant(value) = subject else {
                    return Ok(false);
                };
                if pattern.constructor.segments.len() < 2 {
                    return Ok(false);
                }
                let segments = pattern
                    .constructor
                    .segments
                    .iter()
                    .map(|segment| self.text(segment.span()))
                    .collect::<Vec<_>>();
                let Some((nominal, constructor)) = self
                    .binding_types
                    .qualified_variant(self.source.id(), &segments)
                else {
                    return Ok(false);
                };
                if nominal.id() != value.id()
                    || constructor != value.constructor()
                    || pattern.payload.len() != value.payload().len()
                {
                    return Ok(false);
                }
                let substitutions = nominal
                    .type_parameters()
                    .iter()
                    .zip(value.type_arguments())
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone()))
                    .collect::<BTreeMap<_, _>>();
                let payload_types = nominal
                    .variant(constructor)
                    .map(|variant| variant.shared_payload());
                for (index, (pattern, subject)) in
                    pattern.payload.iter().zip(value.payload()).enumerate()
                {
                    let expected = payload_types
                        .as_deref()
                        .and_then(|types| types.get(index))
                        .map(|value_type| {
                            crate::module::substitute_type(value_type, &substitutions)
                        });
                    if !self.pattern_matches(
                        pattern,
                        subject,
                        scope,
                        mutability,
                        expected.as_ref(),
                        admission,
                    )? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    fn block(&mut self, block: &Block, scope: &mut ScopeStack) -> Eval<Flow> {
        scope.push();
        let outcome = self.body_statements(&block.statements, scope);
        scope.pop().expect("a block pushes exactly one frame");
        outcome
    }

    /// Evaluates statements in the current frame, stopping at a loop transfer.
    fn statements(&mut self, statements: &[Statement], scope: &mut ScopeStack) -> Eval<Flow> {
        for statement in statements {
            match self.statement(statement, scope)? {
                Flow::Fallthrough(_) => {}
                transfer => return Ok(transfer),
            }
        }
        Ok(Flow::Fallthrough(None))
    }

    fn control(
        &mut self,
        control: &ControlTransfer,
        scope: &mut ScopeStack,
        span: Span,
    ) -> Eval<Flow> {
        match control {
            ControlTransfer::Break => Ok(Flow::Break(span)),
            ControlTransfer::Continue => Ok(Flow::Continue(span)),
            ControlTransfer::Return(expression) => {
                let result = match expression {
                    Some(expression) => {
                        let expected = self.current_result_type.clone();
                        FlowValue {
                            value: self.expression_with_expected(
                                expression,
                                scope,
                                expected.as_ref(),
                            )?,
                            span: expression.span(),
                        }
                    }
                    None => FlowValue {
                        value: Value::Null,
                        span,
                    },
                };
                Ok(Flow::Return(result, span))
            }
        }
    }

    fn condition(&mut self, chain: &ConditionalChain, scope: &mut ScopeStack) -> Eval<bool> {
        let value = self.eval_chain(chain, scope)?;
        self.expect_condition(&value, chain.span())
    }

    fn context(&self, manage_foreground: bool) -> EvaluationContext {
        EvaluationContext {
            source: Arc::clone(&self.source),
            binding_types: Arc::clone(&self.binding_types),
            cancel: self.cancel.clone(),
            manage_foreground,
        }
    }

    fn execute_chain(
        &mut self,
        chain: &ConditionalChain,
        scope: &mut ScopeStack,
        manage_foreground: bool,
    ) -> Eval<Status> {
        let context = self.context(manage_foreground);
        self.host.execute_chain(chain, scope, context)
    }

    /// Evaluates a conditional chain to a value.
    ///
    /// A single-term chain is transparent. Multiple `||` terms return the last
    /// evaluated operand and branch over either `Bool` or `Status`.
    fn eval_chain(&mut self, chain: &ConditionalChain, scope: &mut ScopeStack) -> Eval<Value> {
        self.eval_chain_with_expected(chain, scope, None)
    }

    fn eval_chain_with_expected(
        &mut self,
        chain: &ConditionalChain,
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
    ) -> Eval<Value> {
        let manage_foreground =
            chain.or_terms().len() == 1 && chain.or_terms()[0].and_terms().len() == 1;
        let transparent = chain.or_terms().len() == 1;
        let mut terms = chain.or_terms().iter();
        let first = terms
            .next()
            .expect("a parsed conditional chain contains an operand");
        let mut value = self.eval_and_chain(
            first,
            scope,
            manage_foreground,
            transparent.then_some(expected).flatten(),
        )?;
        let mut value_span = first.span();
        for and_chain in terms {
            if self.expect_logic_condition(&value, value_span)? {
                return Ok(value);
            }
            value = self.eval_and_chain(and_chain, scope, false, None)?;
            value_span = and_chain.span();
        }
        if chain.or_terms().len() > 1 {
            self.expect_logic_condition(&value, value_span)?;
        }
        Ok(value)
    }

    /// Evaluates one `&&` chain and returns its last evaluated operand.
    fn eval_and_chain(
        &mut self,
        and_chain: &AndChain,
        scope: &mut ScopeStack,
        manage_foreground: bool,
        expected: Option<&ValueType>,
    ) -> Eval<Value> {
        let transparent = and_chain.and_terms().len() == 1;
        let mut terms = and_chain.and_terms().iter();
        let first = terms
            .next()
            .expect("a parsed and-chain contains an operand");
        let mut value = self.eval_pipeline(
            first,
            scope,
            manage_foreground,
            transparent.then_some(expected).flatten(),
        )?;
        let mut value_span = first.span();
        for pipeline in terms {
            if !self.expect_logic_condition(&value, value_span)? {
                return Ok(value);
            }
            value = self.eval_pipeline(pipeline, scope, false, None)?;
            value_span = pipeline.span();
        }
        if and_chain.and_terms().len() > 1 {
            self.expect_logic_condition(&value, value_span)?;
        }
        Ok(value)
    }

    /// Evaluates a pure single-stage expression or delegates one reached
    /// effectful pipeline through the active host.
    fn eval_pipeline(
        &mut self,
        pipeline: &Pipeline,
        scope: &mut ScopeStack,
        manage_foreground: bool,
        expected: Option<&ValueType>,
    ) -> Eval<Value> {
        if let Some((name, name_span)) = self.standalone_pipeline_name(pipeline)
            && (self.is_bare_value(&name, scope) || !self.host.resolves_bare_commands())
        {
            return self.binding_value(&name, scope, name_span);
        }
        for stage in pipeline.stages() {
            if let StageKind::Expression(expression) = stage.kind()
                && let Some(message) = Builtin::unknown_stage_message(&self.source, expression)
            {
                return Err(self.error(RuntimeErrorKind::Builtin { message }, expression.span()));
            }
        }
        if let [stage] = pipeline.stages()
            && let StageKind::Expression(expression) = stage.kind()
        {
            return self.expression_with_expected(expression, scope, expected);
        }
        if pipeline.stages().iter().all(|stage| {
            matches!(stage.kind(), StageKind::Expression(_))
                || self
                    .binding_types
                    .pipeline_operation(&self.source, stage, scope)
                    .is_some()
        }) {
            let mut stages = pipeline.stages().iter();
            let first = stages
                .next()
                .expect("a parsed pipeline contains at least one stage");
            let StageKind::Expression(expression) = first.kind() else {
                unreachable!("the pure pipeline predicate accepts only expressions")
            };
            let mut value = self.expression(expression, scope)?;
            for stage in stages {
                self.check_cancel(stage.span())?;
                let Some(operation) =
                    self.binding_types
                        .pipeline_operation(&self.source, stage, scope)
                else {
                    return Err(
                        self.unsupported("non-operation value pipeline stage", stage.span())
                    );
                };
                if !operation.supports_value_pipeline() {
                    return Err(
                        self.unsupported("parameterized value pipeline operation", stage.span())
                    );
                }
                value = operation
                    .execute_admitted_value(&value, &[])
                    .map_err(|error| self.operation(error, stage.span()))?;
                self.admit_value(&value, stage.span())?;
            }
            return Ok(value);
        }
        if self.host.policy() == EvaluationPolicy::Startup {
            return Err(self.error(
                RuntimeErrorKind::RestrictedStartup {
                    capability: RestrictedCapability::ProcessExecution,
                },
                pipeline.span(),
            ));
        }
        let chain = ConditionalChain::from_pipeline(pipeline.clone());
        self.execute_chain(&chain, scope, manage_foreground)
            .map(Value::Status)
    }

    /// Requires a value to be `Bool` or `Status` at a conditional-chain edge.
    fn expect_logic_condition(&self, value: &Value, span: Span) -> Eval<bool> {
        match value {
            Value::Bool(boolean) => Ok(*boolean),
            Value::Status(status) => Ok(status.is_ok()),
            other => Err(self.error(
                RuntimeErrorKind::ConditionalOperandNotBoolOrStatus {
                    actual: other.family_name(),
                },
                span,
            )),
        }
    }

    /// Requires a `Bool` for unary logical negation.
    fn expect_logic_bool(&self, value: &Value, span: Span) -> Eval<bool> {
        match value {
            Value::Bool(boolean) => Ok(*boolean),
            other => Err(self.error(
                RuntimeErrorKind::LogicOperandNotBool {
                    actual: other.family_name(),
                },
                span,
            )),
        }
    }

    /// Requires a value to be `Bool` or `Status` at a language condition.
    fn expect_condition(&self, value: &Value, span: Span) -> Eval<bool> {
        match value {
            Value::Bool(boolean) => Ok(*boolean),
            Value::Status(status) => Ok(status.is_ok()),
            other => Err(self.error(
                RuntimeErrorKind::ConditionNotBool {
                    actual: other.family_name(),
                },
                span,
            )),
        }
    }

    fn expression(&mut self, expression: &Expression, scope: &mut ScopeStack) -> Eval<Value> {
        self.expression_with_expected(expression, scope, None)
    }

    fn expression_with_expected(
        &mut self,
        expression: &Expression,
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
    ) -> Eval<Value> {
        let span = expression.span();
        self.charge(span)?;
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal, scope),
            ExpressionKind::Name(reference) => {
                let name = self.text(reference.name.span());
                if scope.get(name).is_none()
                    && self
                        .binding_types
                        .selected_entity_at(self.source.id(), name, span.start())
                        .is_some()
                {
                    return self.qualified_value(
                        &opaal_syntax::QualifiedName {
                            segments: vec![reference.name],
                            span,
                        },
                        span,
                        expected,
                    );
                }
                self.binding_value(name, scope, span)
            }
            ExpressionKind::Builtin(_) => match self.resolve_builtin(expression, scope, false)? {
                Builtin::Status => Ok(self
                    .host
                    .current_status()
                    .cloned()
                    .map(Value::Status)
                    .unwrap_or(Value::Null)),
                Builtin::Args => Ok(scope
                    .script_arguments()
                    .expect("script input is available")
                    .clone()),
                Builtin::Intrinsic(_) => unreachable!("intrinsic reads are rejected"),
            },
            ExpressionKind::Qualified(name) => {
                let binding = name
                    .segments
                    .iter()
                    .map(|segment| self.text(segment.span()))
                    .collect::<Vec<_>>()
                    .join("::");
                if let Some(value) = scope.get(&binding) {
                    Ok(value.clone())
                } else {
                    self.qualified_value(name, span, expected)
                }
            }
            ExpressionKind::Tuple(tuple) => self
                .tuple_literal(&tuple.elements, scope, expected, span, false)
                .map(|(value, _)| value),
            ExpressionKind::List(elements) => self
                .list_literal(elements, scope, expected, span, false)
                .map(|(value, _)| value),
            ExpressionKind::ListComprehension(comprehension) => self
                .list_comprehension(comprehension, scope, expected, span)
                .map(|(value, _)| value),
            ExpressionKind::Record(entries) => {
                if !self.budget.charge_collection_items(entries.len()) {
                    return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
                }
                let mut pairs = Vec::with_capacity(entries.len());
                for entry in entries {
                    let key = self.record_key(&entry.key, scope)?;
                    if let RecordKey::Identifier(field) = &entry.key {
                        self.check_legacy_shorthand(field.span(), &entry.value, scope)?;
                    }
                    let value = self.expression(&entry.value, scope)?;
                    pairs.push((key, value));
                }
                let value = Record::new(pairs).map(Value::from).map_err(|error| {
                    self.error(
                        RuntimeErrorKind::DuplicateRecordKey {
                            key: error.key().to_owned(),
                        },
                        span,
                    )
                })?;
                self.admit_value(&value, span)?;
                Ok(value)
            }
            ExpressionKind::NominalRecord(record) => {
                self.nominal_record(record, scope, span, expected)
            }
            ExpressionKind::Closure(closure) => self.make_closure(closure, scope),
            ExpressionKind::GroupedJob(chain) => {
                self.eval_chain_with_expected(chain, scope, expected)
            }
            ExpressionKind::If(branch) => {
                let selected = self.select_if_arm(branch, scope)?;
                self.expression_with_expected(selected, scope, expected)
            }
            ExpressionKind::Match(selection) => {
                self.match_expression(selection, span, scope, expected)
            }
            ExpressionKind::Call(call) => self.call(call, scope, span, expected),
            ExpressionKind::Index(index) => {
                let target = self.expression(&index.target, scope)?;
                let position = self.expression(&index.index, scope)?;
                self.index_value(&target, position, index.index.span(), span)
            }
            ExpressionKind::Slice(slice) => self
                .slice_expression(slice, scope, expected, span, false)
                .map(|(value, _)| value),
            ExpressionKind::Member(member) => {
                let target = self.expression(&member.target, scope)?;
                let name = self.text(member.member.span());
                operation::field(&target, name).map_err(|error| self.operation(error, span))
            }
            ExpressionKind::Unary(unary) => {
                let operand = self.expression(&unary.operand, scope)?;
                let result = match unary.operator.kind() {
                    UnaryOperator::Not => {
                        return Ok(Value::Bool(!self.expect_logic_bool(&operand, span)?));
                    }
                    UnaryOperator::Positive => operation::plus(&operand),
                    UnaryOperator::Negative => operation::negate(&operand),
                };
                result.map_err(|error| self.operation(error, span))
            }
            ExpressionKind::Binary(binary) => {
                let mut left = self.expression(&binary.left, scope)?;
                let mut right = self.expression(&binary.right, scope)?;
                let operator = *binary.operator.kind();
                if matches!(
                    operator,
                    BinaryOperator::Range | BinaryOperator::RangeInclusive
                ) && matches!(left, Value::Int(_) | Value::Number(_))
                    && matches!(right, Value::Int(_) | Value::Number(_))
                {
                    left = self.project_number_position(left, "..", binary.left.span())?;
                    right = self.project_number_position(right, "..", binary.right.span())?;
                } else if operator == BinaryOperator::In && matches!(right, Value::Range(_)) {
                    left = self.project_number_position(left, "in", binary.left.span())?;
                }
                self.binary(operator, &left, &right, span)
            }
        }
    }

    fn select_if_arm<'a>(
        &mut self,
        branch: &'a opaal_syntax::IfExpression,
        scope: &mut ScopeStack,
    ) -> Eval<&'a Expression> {
        for arm in &branch.arms {
            self.check_cancel(arm.condition.span())?;
            self.charge(arm.condition.span())?;
            if self.condition(&arm.condition, scope)? {
                return Ok(&arm.value);
            }
        }
        Ok(&branch.fallback)
    }

    fn retained_expression_type(&self, mut expression: &Expression) -> Option<ValueType> {
        while let ExpressionKind::GroupedJob(chain) = expression.kind() {
            expression = crate::module::single_value_expression(chain)?;
        }
        let value_type = crate::module::substitute_type(
            self.binding_types.expression_type(expression.span())?,
            &self.current_type_arguments,
        );
        if !value_type.contains_numeric()
            && !matches!(
                expression.kind(),
                ExpressionKind::If(_)
                    | ExpressionKind::Match(_)
                    | ExpressionKind::ListComprehension(_)
                    | ExpressionKind::Slice(_)
            )
        {
            return None;
        }
        Some(value_type)
    }

    fn binding_value_type(
        &self,
        expression: &Expression,
        value: &Value,
        scope: &ScopeStack,
    ) -> Option<ValueType> {
        crate::module::value_name_span(expression)
            .and_then(|span| {
                let name = self.text(span);
                scope.inferred_type(name).or_else(|| {
                    scope
                        .declared_type(name)
                        .filter(|ty| ty.contains_numeric() || **ty == ValueType::Any)
                })
            })
            .cloned()
            .or_else(|| {
                let mut expression = expression;
                while let ExpressionKind::GroupedJob(chain) = expression.kind() {
                    expression = crate::module::single_value_expression(chain)?;
                }
                if self.binding_types.expression_type(expression.span()) == Some(&ValueType::Any) {
                    return Some(ValueType::Any);
                }
                self.binding_types
                    .inferred_map_type(expression.span())
                    .cloned()
            })
            .or_else(|| self.argument_type(expression, value, scope))
    }

    fn argument_type(
        &self,
        expression: &Expression,
        value: &Value,
        scope: &ScopeStack,
    ) -> Option<ValueType> {
        if let Some(value_type) = self.retained_expression_type(expression) {
            return Some(value_type);
        }
        if Builtin::at(&self.source, expression) == Some(Builtin::Args) {
            return Builtin::Args.value_type();
        }
        let name = crate::module::value_name_span(expression).map(|span| self.text(span));
        if let Some(value_type) = name.and_then(|name| scope.value_type(name)) {
            let value_type =
                crate::module::substitute_type(value_type, &self.current_type_arguments);
            if value_type.contains_numeric() {
                return Some(value_type);
            }
        }
        if matches!(value, Value::List(_) | Value::Tuple(_)) {
            let retained = self
                .binding_types
                .expression_type(expression.span())
                .or_else(|| name.and_then(|name| scope.value_type(name)));
            if let Some(value_type @ (ValueType::List(_) | ValueType::Tuple(_))) = retained
                && (matches!(value_type, ValueType::Tuple(_))
                    || runtime_value_type(value).is_none())
            {
                return Some(crate::module::substitute_type(
                    value_type,
                    &self.current_type_arguments,
                ));
            }
        }
        None
    }

    fn qualified_value(
        &mut self,
        name: &opaal_syntax::QualifiedName,
        span: Span,
        expected: Option<&ValueType>,
    ) -> Eval<Value> {
        if !name.segments.is_empty() {
            let segments = name
                .segments
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            if let Some(operation) = self
                .binding_types
                .qualified_operation(self.source.id(), &segments)
                && operation.purity()
                    == crate::operation::OperationPurity::RequiresAuthorityContract
            {
                return Err(
                    self.unsupported("operational function alias without host identity", span)
                );
            }
            if let Some((nominal, constructor)) = self
                .binding_types
                .qualified_variant(self.source.id(), &segments)
                && nominal.kind() == crate::module::NominalTypeKind::Variant
                && let Some(variant) = nominal
                    .variants()
                    .iter()
                    .find(|variant| variant.name() == constructor)
                && variant.payload().is_empty()
            {
                let type_arguments = if nominal.type_parameters().is_empty() {
                    Vec::new()
                } else if let Some(ValueType::Nominal { id, arguments }) = expected
                    && id.as_ref() == nominal.id()
                    && arguments.len() == nominal.type_parameters().len()
                {
                    arguments.clone()
                } else {
                    return Err(self.error(
                        RuntimeErrorKind::GenericInstantiation {
                            message: format!(
                                "cannot infer type argument `{}`; provide it explicitly",
                                nominal.type_parameters()[0].name()
                            ),
                        },
                        span,
                    ));
                };
                self.validate_runtime_nominal_constraints(nominal, &type_arguments, span)?;
                let value = Value::Variant(Box::new(VariantValue::new(
                    nominal.id().clone(),
                    type_arguments,
                    constructor.to_owned(),
                    Vec::new(),
                )));
                self.admit_value(&value, span)?;
                return Ok(value);
            }
        }
        // opaal-foundation-boundary(carrier-refusal): Unresolved OPAAL qualified names are not runtime values.
        Err(self.unsupported("qualified value", span))
    }

    fn nominal_record(
        &mut self,
        record: &opaal_syntax::NominalRecordExpression,
        scope: &mut ScopeStack,
        span: Span,
        expected_result: Option<&ValueType>,
    ) -> Eval<Value> {
        let Some(type_segment) = record.name.segments.last() else {
            // opaal-foundation-boundary(carrier-refusal): A malformed nominal constructor cannot produce a runtime value.
            return Err(self.unsupported("nominal record construction", span));
        };
        let type_name = self.text(type_segment.span()).to_owned();
        let segments = record
            .name
            .segments
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let Some(nominal) = self
            .binding_types
            .qualified_nominal(self.source.id(), &segments)
            .cloned()
        else {
            return Err(self.error(
                RuntimeErrorKind::NominalConstruction {
                    message: format!("unknown nominal record `{type_name}`"),
                },
                span,
            ));
        };
        if nominal.kind() != crate::module::NominalTypeKind::Record {
            return Err(self.error(
                RuntimeErrorKind::NominalConstruction {
                    message: format!("`{type_name}` is not a nominal record"),
                },
                span,
            ));
        }
        if !self.budget.charge_collection_items(record.fields.len()) {
            return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
        }
        let mut substitutions = BTreeMap::new();
        if let Some(ValueType::Nominal { id, arguments }) = expected_result
            && id.as_ref() == nominal.id()
            && arguments.len() == nominal.type_parameters().len()
        {
            substitutions.extend(
                nominal
                    .type_parameters()
                    .iter()
                    .zip(arguments)
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone())),
            );
        }
        let mut evaluated = BTreeMap::new();
        for field in &record.fields {
            self.check_legacy_shorthand(field.name.span(), &field.value, scope)?;
            let name = self.text(field.name.span()).to_owned();
            let expected = nominal
                .fields()
                .iter()
                .find(|schema| schema.name() == name)
                .map(|schema| crate::module::substitute_type(schema.value_type(), &substitutions));
            let value = self.expression_with_expected(&field.value, scope, expected.as_ref())?;
            let value_type = self.argument_type(&field.value, &value, scope);
            if evaluated
                .insert(name.clone(), (value, value_type))
                .is_some()
            {
                return Err(self.error(
                    RuntimeErrorKind::NominalConstruction {
                        message: format!("nominal record field `{name}` is repeated"),
                    },
                    field.span,
                ));
            }
        }
        if let Some(unknown) = evaluated.keys().find(|name| {
            !nominal
                .fields()
                .iter()
                .any(|field| field.name() == name.as_str())
        }) {
            return Err(self.error(
                RuntimeErrorKind::NominalConstruction {
                    message: format!("nominal record `{type_name}` has no field `{unknown}`"),
                },
                span,
            ));
        }
        let mut fields = Vec::with_capacity(nominal.fields().len());
        for schema in nominal.fields() {
            let Some((value, value_type)) = evaluated.remove(schema.name()) else {
                return Err(self.error(
                    RuntimeErrorKind::NominalConstruction {
                        message: format!(
                            "nominal record `{type_name}` requires field `{}`",
                            schema.name()
                        ),
                    },
                    span,
                ));
            };
            infer_argument_type(
                schema.value_type(),
                &value,
                value_type.as_ref(),
                &mut substitutions,
            );
            fields.push((Arc::from(schema.name()), value));
        }
        let mut type_arguments = Vec::with_capacity(nominal.type_parameters().len());
        for parameter in nominal.type_parameters() {
            let Some(value_type) = substitutions.get(parameter.name()).cloned() else {
                return Err(self.error(
                    RuntimeErrorKind::GenericInstantiation {
                        message: format!(
                            "cannot infer type argument `{}`; provide it explicitly",
                            parameter.name()
                        ),
                    },
                    span,
                ));
            };
            type_arguments.push(value_type);
        }
        for (schema, (_, value)) in nominal.fields().iter().zip(&fields) {
            let expected = crate::module::substitute_type(schema.value_type(), &substitutions);
            if !expected.accepts(value) {
                return Err(self.error(
                    RuntimeErrorKind::NominalConstruction {
                        message: format!(
                            "nominal record field `{}` expects `{expected}`, found {}",
                            schema.name(),
                            value.family_name()
                        ),
                    },
                    span,
                ));
            }
        }
        self.validate_runtime_nominal_constraints(&nominal, &type_arguments, span)?;
        let value = Value::NominalRecord(Box::new(NominalRecordValue::new(
            nominal.id().clone(),
            type_arguments,
            fields,
        )));
        self.admit_value(&value, span)?;
        Ok(value)
    }

    fn validate_runtime_nominal_constraints(
        &self,
        nominal: &crate::module::NominalType,
        arguments: &[ValueType],
        span: Span,
    ) -> Eval<()> {
        for (parameter, value_type) in nominal.type_parameters().iter().zip(arguments) {
            for constraint in parameter.constraints() {
                if !self
                    .binding_types
                    .type_satisfies_constraint(value_type, *constraint)
                {
                    return Err(self.error(
                        RuntimeErrorKind::GenericInstantiation {
                            message: format!(
                                "type `{value_type}` does not satisfy `{constraint:?}` for `{}`",
                                parameter.name()
                            ),
                        },
                        span,
                    ));
                }
            }
        }
        Ok(())
    }

    fn binary(
        &mut self,
        operator: BinaryOperator,
        left: &Value,
        right: &Value,
        span: Span,
    ) -> Eval<Value> {
        if matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual | BinaryOperator::In)
            && [left, right].iter().any(|value| {
                crate::operational::source::contains_nominal_identity(value, |id| {
                    matches!(id.module().origin(), crate::module::ModuleOrigin::Standard { namespace, module }
                        if namespace == "std" && module == "docker" && id.name() == "TargetIdentity")
                })
            })
        {
            return Err(self.error(RuntimeErrorKind::UserThrown {
                message: "Docker target identities have no equality operation".to_owned(),
            }, span));
        }
        if matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual) {
            let equal = self.values_equal(left, right, span)?;
            return Ok(Value::Bool(if operator == BinaryOperator::Equal {
                equal
            } else {
                !equal
            }));
        }
        if operator == BinaryOperator::In
            && let Value::List(items) = right
        {
            for item in items.iter() {
                self.check_cancel(span)?;
                self.charge(span)?;
                if self.values_equal(left, item, span)? {
                    return Ok(Value::Bool(true));
                }
            }
            return Ok(Value::Bool(false));
        }
        if let Some(result) = operation::decimal_binary(operator, left, right, &mut || {
            self.check_cancel(span)?;
            self.charge(span)
        }) {
            use crate::decimal::KernelError;
            let name = match operator {
                BinaryOperator::Add => "+",
                BinaryOperator::Subtract => "-",
                BinaryOperator::Multiply => "*",
                BinaryOperator::Divide => "/",
                BinaryOperator::Remainder => "%",
                _ => unreachable!("checked decimal arithmetic operator"),
            };
            return result.map_err(|error| match error {
                KernelError::Operation(reason) => self.operation(
                    OperationError::Decimal {
                        operator: name,
                        reason,
                    },
                    span,
                ),
                KernelError::DivisionByZero => {
                    self.operation(OperationError::DivisionByZero { operator: name }, span)
                }
                KernelError::Interrupted(abort) => abort,
                KernelError::Input(_) => unreachable!("arithmetic does not parse source literals"),
            });
        }
        if matches!(
            operator,
            BinaryOperator::Less
                | BinaryOperator::LessEqual
                | BinaryOperator::Greater
                | BinaryOperator::GreaterEqual
        ) && matches!(
            (left, right),
            (Value::Number(_), _) | (_, Value::Number(_)) | (Value::List(_), Value::List(_))
        ) {
            let ordering = self.compare_list_keys(left, right, span)?;
            return Ok(Value::Bool(match operator {
                BinaryOperator::Less => ordering.is_lt(),
                BinaryOperator::LessEqual => ordering.is_le(),
                BinaryOperator::Greater => ordering.is_gt(),
                BinaryOperator::GreaterEqual => ordering.is_ge(),
                _ => unreachable!("checked comparison operator"),
            }));
        }
        let map = |result: Result<Value, OperationError>| {
            result.map_err(|error| self.operation(error, span))
        };
        match operator {
            BinaryOperator::Add => map(operation::add(left, right)),
            BinaryOperator::Subtract => map(operation::subtract(left, right)),
            BinaryOperator::Multiply => map(operation::multiply(left, right)),
            BinaryOperator::Divide => map(operation::divide(left, right)),
            BinaryOperator::Remainder => map(operation::remainder(left, right)),
            BinaryOperator::Less => map(operation::less(left, right)),
            BinaryOperator::LessEqual => map(operation::less_equal(left, right)),
            BinaryOperator::Greater => map(operation::greater(left, right)),
            BinaryOperator::GreaterEqual => map(operation::greater_equal(left, right)),
            BinaryOperator::Equal | BinaryOperator::NotEqual => {
                unreachable!("equality handled above")
            }
            BinaryOperator::In => map(operation::member(left, right)),
            BinaryOperator::Range => map(operation::range(left, right, false)),
            BinaryOperator::RangeInclusive => map(operation::range(left, right, true)),
        }
    }

    fn literal(&mut self, literal: &Literal, scope: &mut ScopeStack) -> Eval<Value> {
        let span = literal.span();
        match literal.kind() {
            LiteralKind::Null => Ok(Value::Null),
            LiteralKind::Boolean(value) => Ok(Value::Bool(*value)),
            LiteralKind::Integer | LiteralKind::Float => self.numeric_literal(span),
            LiteralKind::SingleQuoted => {
                let retained = span.end().saturating_sub(span.start()).saturating_sub(2);
                self.retain_collection_bytes(retained, span)?;
                let raw = self.text(span);
                // The span includes both surrounding single quotes; content is exact.
                let inner = &raw[1..raw.len() - 1];
                Ok(Value::string(inner))
            }
            LiteralKind::DoubleQuoted(parts) => self.double_quoted_value(parts, scope, span),
        }
    }

    fn numeric_literal(&mut self, span: Span) -> Eval<Value> {
        use crate::numeric_literal::NumericLiteral;
        let checked = if let Some(checked) = self.binding_types.numeric_literal(span) {
            checked
        } else {
            if self.binding_types.has_expression_analysis(span.source_id()) {
                return Err(self.error(
                    RuntimeErrorKind::Unsupported {
                        feature: "numeric literal without resolved source type",
                    },
                    span,
                ));
            }
            let source = Arc::clone(&self.source);
            let raw = source
                .slice(span)
                .expect("parsed literal belongs to its source");
            NumericLiteral::construct(raw, &ValueType::Number, &mut || {
                self.check_cancel(span)?;
                self.charge(span)
            })?
        };
        match checked {
            NumericLiteral::Int(value) => value
                .map(Value::Int)
                .ok_or_else(|| self.error(RuntimeErrorKind::IntegerLiteralOverflow, span)),
            NumericLiteral::Float(value) => value
                .map(Value::Float)
                .ok_or_else(|| self.error(RuntimeErrorKind::FloatLiteralOverflow, span)),
            NumericLiteral::Number(value) => value
                .map(Value::Number)
                .map_err(|reason| self.error(RuntimeErrorKind::NumberLiteral { reason }, span)),
        }
    }

    fn record_key(&mut self, key: &RecordKey, scope: &mut ScopeStack) -> Eval<String> {
        match key {
            RecordKey::Identifier(identifier) => Ok(self.text(identifier.span()).to_owned()),
            RecordKey::SingleQuoted(span) => {
                let raw = self.text(*span);
                Ok(raw[1..raw.len() - 1].to_owned())
            }
            RecordKey::DoubleQuoted(part) => self
                .double_quoted_value(std::slice::from_ref(part), scope, part.span())
                .map(|value| match value {
                    Value::String(key) => key.to_string(),
                    _ => unreachable!("double-quoted values always produce strings"),
                }),
        }
    }

    fn double_quoted_value(
        &mut self,
        parts: &[WordPart],
        scope: &mut ScopeStack,
        span: Span,
    ) -> Eval<Value> {
        let mut value = OsString::new();
        let mut provenance = Vec::new();
        for part in parts {
            self.expand_part(part, scope, &mut value, &mut provenance)?;
        }
        value
            .into_string()
            .map(Value::string)
            .map_err(|_| self.error(RuntimeErrorKind::StringInterpolationNotUtf8, span))
    }

    /// Expands one ordinary word into a single native argument.
    fn expand_word(&mut self, word: &Word, scope: &mut ScopeStack) -> Eval<ExpandedWord> {
        let mut value = OsString::new();
        let mut parts = Vec::new();
        for part in word.parts() {
            self.expand_part(part, scope, &mut value, &mut parts)?;
        }
        Ok(ExpandedWord {
            value,
            span: word.span(),
            parts,
        })
    }

    /// Appends one part's native units to `value`, recording its span in `parts`
    /// when it contributed at least one unit.
    fn expand_part(
        &mut self,
        part: &WordPart,
        scope: &mut ScopeStack,
        value: &mut OsString,
        parts: &mut Vec<Span>,
    ) -> Eval<()> {
        let span = part.span();
        self.charge(span)?;

        // A double-quoted part is a container; its inner parts record their own
        // provenance, so it never contributes a wrapper span of its own.
        if let WordPartKind::DoubleQuoted(inner) = part.kind() {
            for inner_part in inner {
                self.expand_part(inner_part, scope, value, parts)?;
            }
            return Ok(());
        }

        let before = value.len();
        match part.kind() {
            WordPartKind::Bare | WordPartKind::DoubleText => {
                let retained = self.text(span).len();
                self.retain_collection_bytes(retained, span)?;
                value.push(self.text(span));
            }
            WordPartKind::SingleQuoted => {
                // The span includes both single quotes; the content is exact.
                let retained = self.text(span).len().saturating_sub(2);
                self.retain_collection_bytes(retained, span)?;
                let raw = self.text(span);
                value.push(&raw[1..raw.len() - 1]);
            }
            WordPartKind::BareEscape => {
                // A bare backslash quotes exactly the next scalar literally.
                let retained = self.text(span).len().saturating_sub(1);
                self.retain_collection_bytes(retained, span)?;
                let raw = self.text(span);
                value.push(&raw[1..]);
            }
            WordPartKind::DoubleEscape => {
                let retained = decode_double_escape(self.text(span)).len();
                self.retain_collection_bytes(retained, span)?;
                value.push(decode_double_escape(self.text(span)));
            }
            WordPartKind::EscapedBrace => {
                self.retain_collection_bytes(1, span)?;
                value.push(&self.text(span)[..1]);
            }
            WordPartKind::Interpolation(expression) => {
                let resolved = self.expression(expression, scope)?;
                value.push(self.encode_scalar(&resolved, span)?);
            }
            WordPartKind::DoubleQuoted(_) => unreachable!("handled before provenance tracking"),
        }

        if value.len() != before {
            parts.push(span);
        }
        Ok(())
    }

    /// Encodes a word-eligible scalar with its canonical word encoding. Ineligible
    /// families are a [`RuntimeErrorKind::WordValueNotWordEligible`] error at `span`.
    fn encode_scalar(&mut self, value: &Value, span: Span) -> Eval<OsString> {
        let existing_bytes = match value {
            Value::String(text) => Some(text.len()),
            Value::Path(path) => Some(path.as_os_str().as_encoded_bytes().len()),
            _ => None,
        };
        if let Some(bytes) = existing_bytes {
            self.retain_collection_bytes(bytes, span)?;
        }
        let encoded = word_encoding(value).ok_or_else(|| {
            self.error(
                RuntimeErrorKind::WordValueNotWordEligible {
                    actual: value.family_name(),
                },
                span,
            )
        })?;
        if existing_bytes.is_none() {
            self.retain_collection_bytes(encoded.len(), span)?;
        }
        Ok(encoded)
    }

    fn retain_collection_bytes(&mut self, amount: usize, span: Span) -> Eval<()> {
        if self.budget.charge_collection_bytes(amount) {
            Ok(())
        } else {
            Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))
        }
    }

    /// Expands a `...{expression}` spread into zero or more native arguments.
    /// The expression is evaluated once and must hold a `List`; each element is encoded with its
    /// canonical word encoding in list order. Diagnostics anchor on `item_span`.
    fn expand_spread(
        &mut self,
        expression: &Expression,
        item_span: Span,
        scope: &mut ScopeStack,
    ) -> Eval<Vec<ExpandedWord>> {
        self.charge(item_span)?;
        let resolved = self.expression(expression, scope)?;
        let elements = match resolved {
            Value::List(elements) => elements,
            other => {
                return Err(self.error(
                    RuntimeErrorKind::SpreadValueNotList {
                        actual: other.family_name(),
                    },
                    item_span,
                ));
            }
        };
        let mut words = Vec::with_capacity(elements.len());
        for (index, element) in elements.iter().enumerate() {
            self.charge(item_span)?;
            let value = word_encoding(element).ok_or_else(|| {
                self.error(
                    RuntimeErrorKind::SpreadElementNotWordEligible {
                        index,
                        actual: element.family_name(),
                    },
                    item_span,
                )
            })?;
            // An empty element still forms an argument, but like an empty word
            // part it contributes no native units and therefore no provenance.
            let parts = if value.is_empty() {
                Vec::new()
            } else {
                vec![item_span]
            };
            words.push(ExpandedWord {
                value,
                span: item_span,
                parts,
            });
        }
        Ok(words)
    }

    fn text(&self, span: Span) -> &str {
        self.source
            .slice(span)
            .expect("ast spans always address their own source")
    }

    /// Builds a runtime-error abort anchored at `span`.
    fn error(&self, kind: RuntimeErrorKind, span: Span) -> Abort {
        Abort::Error(RuntimeError::new(kind, span).with_source(Arc::clone(&self.source)))
    }

    fn operational_abort(&self, error: OperationalModuleError, span: Span) -> Abort {
        match error {
            OperationalModuleError::Authority { verdict } => {
                let reason = match verdict {
                    crate::authority::AuthorityVerdict::Denied => RefusalReason::Denied,
                    crate::authority::AuthorityVerdict::Unsupported => RefusalReason::Unsupported,
                    crate::authority::AuthorityVerdict::Unknown => RefusalReason::Unknown,
                    crate::authority::AuthorityVerdict::GrantedEnforced
                    | crate::authority::AuthorityVerdict::GrantedUnenforced => {
                        unreachable!("an executable verdict is not an authority error")
                    }
                };
                Abort::Refused(Refusal::new(reason, "operational standard module", span))
            }
            OperationalModuleError::Cancelled(reason) => {
                Abort::Cancelled(Cancellation::new(reason, span))
            }
            OperationalModuleError::Invalid {
                code: "RESOURCE_LIMIT",
                ..
            } => self.error(RuntimeErrorKind::ResourceBudgetExceeded, span),
            OperationalModuleError::Invalid {
                code: "EXECUTE_STALE",
                ..
            } => Abort::Refused(Refusal::new(
                RefusalReason::Unknown,
                "stale accepted-plan input",
                span,
            )),
            OperationalModuleError::Invalid {
                code: "EXECUTE008" | "EXECUTE_UNUSED_SECRET",
                ..
            } => Abort::Refused(Refusal::new(
                RefusalReason::Denied,
                "invalid injected secret lifecycle",
                span,
            )),
            error @ OperationalModuleError::Invalid { code, .. } if code.starts_with("JOURNAL") => {
                Abort::Output(io::Error::other(error.to_string()))
            }
            error @ (OperationalModuleError::Invalid { .. }
            | OperationalModuleError::Adapter(_)) => self.error(
                RuntimeErrorKind::UserThrown {
                    message: error.to_string(),
                },
                span,
            ),
        }
    }

    fn binding_error(&self, error: ScopeError, span: Span) -> Abort {
        let kind = match error {
            ScopeError::TypeMismatch { expected, actual } => {
                RuntimeErrorKind::BindingTypeMismatch { expected, actual }
            }
            error => RuntimeErrorKind::Scope(error),
        };
        self.error(kind, span)
    }

    fn unsupported(&self, feature: &'static str, span: Span) -> Abort {
        // opaal-foundation-boundary(carrier-refusal): Callers use this for explicit value and carrier refusals.
        self.error(RuntimeErrorKind::Unsupported { feature }, span)
    }

    fn operation(&self, error: OperationError, span: Span) -> Abort {
        self.error(RuntimeErrorKind::Operation(error), span)
    }

    fn resolve_builtin(
        &self,
        expression: &Expression,
        scope: &ScopeStack,
        called: bool,
    ) -> Eval<Builtin> {
        Builtin::resolve_use(
            &self.source,
            expression,
            called,
            scope.script_arguments().is_some(),
        )
        .map_err(|message| self.error(RuntimeErrorKind::Builtin { message }, expression.span()))
    }

    fn binding_value(&self, name: &str, scope: &ScopeStack, span: Span) -> Eval<Value> {
        if let Some(value) = scope.get(name) {
            return Ok(value.clone());
        }
        if let Some(builtin) = Builtin::legacy_value(name, scope.script_arguments().is_some()) {
            return Err(self.error(
                RuntimeErrorKind::Builtin {
                    message: builtin.legacy_message(name, false, false),
                },
                span,
            ));
        }
        Err(self.binding_error(ScopeError::UnknownBinding(name.to_owned()), span))
    }

    fn check_legacy_shorthand(
        &self,
        field: Span,
        value: &Expression,
        scope: &ScopeStack,
    ) -> Eval<()> {
        let name = self.text(field);
        if field == value.span()
            && matches!(value.kind(), ExpressionKind::Name(_))
            && scope.get(name).is_none()
            && self
                .binding_types
                .selected_entity_at(self.source.id(), name, field.start())
                .is_none()
            && let Some(builtin) = Builtin::legacy_value(name, scope.script_arguments().is_some())
        {
            return Err(self.error(
                RuntimeErrorKind::Builtin {
                    message: builtin.legacy_message(name, false, true),
                },
                field,
            ));
        }
        Ok(())
    }

    fn values_equal(&mut self, left: &Value, right: &Value, span: Span) -> Eval<bool> {
        left.equals_with(right, &mut || {
            self.check_cancel(span)?;
            self.charge(span)
        })
    }

    fn check_legacy_assignment(&self, name: &str, scope: &ScopeStack, span: Span) -> Eval<()> {
        if scope.get(name).is_none()
            && let Some(builtin) = Builtin::legacy_value(name, scope.script_arguments().is_some())
        {
            return Err(self.error(
                RuntimeErrorKind::Builtin {
                    message: builtin.legacy_assignment_message(),
                },
                span,
            ));
        }
        Ok(())
    }

    fn function_definition(
        &mut self,
        definition: &FunctionDefinition,
        scope: &mut ScopeStack,
    ) -> Eval<()> {
        let name: Arc<str> = Arc::from(self.text(definition.name.span()));
        let signature = self
            .binding_types
            .function_signature(self.source.id(), definition.name.span())
            .cloned();
        let parameters = self.parameters(
            &definition.parameters,
            signature.as_ref().map(|signature| signature.parameters()),
        )?;
        let inspection = signature
            .clone()
            .map(|signature| crate::help::FunctionInspection::new(signature, &self.source));
        let callable = CallableValue {
            name: Some(Arc::clone(&name)),
            parameters,
            family: Arc::new(CallableFamily {
                source: Arc::clone(&self.source),
                origin_span: definition.name.span(),
                type_parameters: signature
                    .as_ref()
                    .map_or_else(Vec::new, |signature| signature.type_parameters().to_vec()),
                classification: AtomicU8::new(0),
            }),
            body: CallableBody::Block(definition.body.clone()),
            captured: scope.captured_snapshot(),
            binding_types: Arc::clone(&self.binding_types),
            result_type: Some(
                self.binding_types
                    .function_result_type(self.source.id(), definition.name.span())
                    .cloned()
                    .unwrap_or(ValueType::Any),
            ),
            location: self.location(definition.name.span()),
            inspection,
            captured_type_arguments: self.current_type_arguments.clone(),
        };
        let value = Value::Callable(Arc::new(callable));
        self.admit_value(&value, definition.name.span())?;
        scope
            .declare_admitted(name.as_ref(), BindingMutability::Immutable, value)
            .map_err(|error| self.error(RuntimeErrorKind::Scope(error), definition.name.span()))
    }

    fn make_closure(&mut self, closure: &Closure, scope: &ScopeStack) -> Eval<Value> {
        let parameters = self.parameters(&closure.parameters, None)?;
        let callable = CallableValue {
            name: None,
            parameters,
            family: Arc::new(CallableFamily {
                source: Arc::clone(&self.source),
                origin_span: closure.span,
                type_parameters: Vec::new(),
                classification: AtomicU8::new(0),
            }),
            body: CallableBody::Expression(closure.body.clone()),
            captured: scope.captured_snapshot(),
            binding_types: Arc::clone(&self.binding_types),
            result_type: closure.result_type.as_ref().and_then(|annotation| {
                self.binding_types
                    .annotation_type(self.source.id(), annotation.span)
                    .cloned()
            }),
            location: self.location(closure.span),
            inspection: None,
            captured_type_arguments: self.current_type_arguments.clone(),
        };
        let value = Value::Callable(Arc::new(callable));
        self.admit_value(&value, closure.span)?;
        Ok(value)
    }

    /// Collects parameter names, rejecting a repeated name at creation time.
    fn parameters(
        &self,
        parameters: &[Parameter],
        signatures: Option<&[crate::module::FunctionParameterSignature]>,
    ) -> Eval<Vec<CallableParameter>> {
        let mut resolved = Vec::with_capacity(parameters.len());
        for parameter in parameters {
            let name = self.text(parameter.name.span());
            if resolved
                .iter()
                .any(|existing: &CallableParameter| existing.name.as_ref() == name)
            {
                return Err(self.error(
                    RuntimeErrorKind::DuplicateParameter {
                        name: name.to_owned(),
                    },
                    parameter.span,
                ));
            }
            let value_type = signatures
                .and_then(|signatures| signatures.get(resolved.len()))
                .map(|signature| signature.value_type().clone())
                .or_else(|| {
                    parameter.type_annotation.as_ref().and_then(|annotation| {
                        self.binding_types
                            .annotation_type(self.source.id(), annotation.span)
                            .cloned()
                    })
                })
                .unwrap_or(ValueType::Any);
            resolved.push(CallableParameter {
                name: Arc::from(name),
                value_type,
                pattern: Some(parameter.pattern.clone()),
            });
        }
        Ok(resolved)
    }

    fn call(
        &mut self,
        call: &CallExpression,
        scope: &mut ScopeStack,
        span: Span,
        expected_result: Option<&ValueType>,
    ) -> Eval<Value> {
        self.call_with_result_type(call, scope, span, expected_result)
            .map(|(value, _)| value)
    }

    fn tuple_literal(
        &mut self,
        elements: &[Expression],
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
        span: Span,
        infer: bool,
    ) -> Eval<(Value, Option<ValueType>)> {
        let arity = elements.len();
        if arity < 2 || !self.budget.charge_collection_items(arity) {
            return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
        }
        let bytes = arity
            .checked_mul(2 * size_of::<Value>() + usize::from(infer) * size_of::<ValueType>())
            .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
            .ok_or_else(|| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        self.retain_collection_bytes(bytes, span)?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(arity)
            .map_err(|_| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        let mut types = Vec::new();
        if infer {
            types
                .try_reserve_exact(arity)
                .map_err(|_| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        }
        let expected = match expected {
            Some(ValueType::Tuple(types)) if types.len() == arity => types.as_slice(),
            _ => &[],
        };
        let tuple_nodes = 1 + u64::from(infer);
        let mut remaining = DEFAULT_OPAAL_EVALUATION_STEPS - tuple_nodes;
        self.shape_step(tuple_nodes, span)?;
        for (index, slot) in elements.iter().enumerate() {
            let expected = expected.get(index);
            let (value, declared) = if infer {
                self.operation_argument(slot, scope, expected)?
            } else {
                (self.expression_with_expected(slot, scope, expected)?, None)
            };
            let result =
                shape::check_tuple_slot(shape::Node::Value(&value), &mut remaining, || {
                    self.shape_step(1, slot.span())
                });
            self.shape_result(result, slot.span())?;
            if infer {
                let ty = match declared {
                    Some(ty) => ty,
                    None => self
                        .complete_value_type(&value, slot.span())?
                        .unwrap_or_else(|| unproven_tuple_slot(&value)),
                };
                let result =
                    shape::check_tuple_slot(shape::Node::Type(&ty), &mut remaining, || {
                        self.shape_step(1, slot.span())
                    });
                self.shape_result(result, slot.span())?;
                types.push(ty);
            }
            values.push(value);
        }
        let value = Value::Tuple(Arc::from(values));
        let value_type = infer.then_some(ValueType::Tuple(types));
        Ok((value, value_type))
    }

    fn list_comprehension(
        &mut self,
        comprehension: &opaal_syntax::ListComprehension,
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
        span: Span,
    ) -> Eval<(Value, Option<ValueType>)> {
        if matches!(comprehension.binding, Pattern::Wildcard(_))
            || !loop_pattern_is_supported(&comprehension.binding)
        {
            return Err(self.unsupported(
                "for loop item pattern",
                crate::module::pattern_span(&comprehension.binding),
            ));
        }
        let retained = self
            .binding_types
            .expression_type(span)
            .map(|ty| crate::module::substitute_type(ty, &self.current_type_arguments));
        let result_type = match expected {
            Some(ty @ ValueType::List(_))
                if !crate::module::has_unbound_type_parameters(ty, &BTreeMap::new()) =>
            {
                Some(ty.clone())
            }
            _ => retained,
        };
        let expected_element = match &result_type {
            Some(ValueType::List(element)) => Some(element.as_ref()),
            _ => None,
        };
        let boundary = comprehension.iterable.span();
        self.check_cancel(boundary)?;
        let iterable = self.expression(&comprehension.iterable, scope)?;
        let element_type = self.iteration_element_type(&comprehension.iterable, &iterable, scope);
        let items = self.iteration_items(&iterable, boundary)?;
        let mut values = Vec::new();
        let mut position = 0_u64;
        for item in items {
            self.check_cancel(boundary)?;
            self.charge(boundary)?;
            scope.push();
            let outcome = (|| {
                self.bind_iteration(
                    comprehension.index,
                    &comprehension.binding,
                    position,
                    &item,
                    element_type.as_ref(),
                    scope,
                )?;
                position += u64::from(comprehension.index.is_some());
                if let Some((_, guard)) = &comprehension.filter {
                    self.check_cancel(guard.span())?;
                    let value =
                        self.expression_with_expected(guard, scope, Some(&ValueType::Bool))?;
                    if !self.expect_logic_bool(&value, guard.span())? {
                        return Ok(None);
                    }
                }
                self.check_cancel(comprehension.projection.span())?;
                self.expression_with_expected(&comprehension.projection, scope, expected_element)
                    .map(Some)
            })();
            scope.pop().expect("iteration pushes exactly one frame");
            if let Some(value) = outcome? {
                let projection = comprehension.projection.span();
                if let Some(expected) = expected_element
                    && !self.validate_operation_value(expected, &value, projection)?
                {
                    return Err(self.error(
                        RuntimeErrorKind::BindingTypeMismatch {
                            expected: expected.clone(),
                            actual: value.family_name(),
                        },
                        projection,
                    ));
                }
                self.reserve_list_item(&mut values, usize::MAX, projection)?;
                values.push(value);
            }
        }
        self.charge_expanding_list_storage(values.len(), span)?;
        let value = Value::list(values);
        self.admit_shape(
            || {
                std::iter::once(shape::Node::Value(&value))
                    .chain(result_type.as_ref().map(shape::Node::Type))
            },
            span,
        )?;
        self.check_cancel(span)?;
        Ok((value, result_type))
    }

    fn charge_expanding_list_storage(&mut self, len: usize, span: Span) -> Eval<()> {
        let bytes = len
            .checked_mul(size_of::<Value>())
            .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
            .ok_or_else(|| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        self.retain_collection_bytes(bytes, span)?;
        self.check_cancel(span)
    }

    fn list_literal(
        &mut self,
        items: &[ListItem],
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
        span: Span,
        infer: bool,
    ) -> Eval<(Value, Option<ValueType>)> {
        let expected_element = match expected {
            Some(ValueType::List(element)) => Some(element.as_ref()),
            _ => None,
        };
        let expands = items
            .iter()
            .any(|item| matches!(item, ListItem::Spread { .. }));
        let mut values = if expands {
            Vec::new()
        } else {
            if !self.budget.charge_collection_items(items.len()) {
                return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
            }
            Vec::with_capacity(items.len())
        };
        let mut element_type = None;
        let mut homogeneous = true;
        for item in items {
            let operand = item.expression();
            let spreading = matches!(item, ListItem::Spread { .. });
            let operand_expected = if spreading {
                expected
            } else {
                expected_element
            };
            let (value, declared) = if infer {
                self.operation_argument(operand, scope, operand_expected)?
            } else {
                (
                    self.expression_with_expected(operand, scope, operand_expected)?,
                    None,
                )
            };
            let dynamic_spread = spreading && declared == Some(ValueType::Any);
            let current = if infer {
                match declared {
                    Some(ValueType::Any) if spreading => None,
                    Some(ValueType::List(element)) if spreading => Some(*element),
                    Some(declared) => Some(declared),
                    None if spreading => match &value {
                        Value::List(elements) if elements.is_empty() => None,
                        _ => self
                            .complete_value_type(&value, operand.span())?
                            .and_then(|actual| {
                                if let ValueType::List(element) = actual {
                                    Some(*element)
                                } else {
                                    None
                                }
                            }),
                    },
                    None => self.complete_value_type(&value, operand.span())?,
                }
            } else {
                None
            };
            if spreading {
                let Value::List(elements) = &value else {
                    return Err(self.error(
                        RuntimeErrorKind::SpreadValueNotList {
                            actual: value.family_name(),
                        },
                        operand.span(),
                    ));
                };
                for element in elements.iter() {
                    self.check_cancel(operand.span())?;
                    self.charge(operand.span())?;
                    self.reserve_list_item(&mut values, usize::MAX, operand.span())?;
                    values.push(element.clone());
                }
                if elements.is_empty() && current.is_none() && !dynamic_spread {
                    continue;
                }
            } else {
                if expands {
                    self.reserve_list_item(&mut values, usize::MAX, operand.span())?;
                }
                values.push(value);
            }
            if current.is_none()
                || element_type
                    .as_ref()
                    .is_some_and(|previous| Some(previous) != current.as_ref())
            {
                homogeneous = false;
            }
            if current.is_some() {
                element_type = current;
            }
        }
        if expands {
            // Charge Arc result storage separately; ordinary literals keep their existing budget.
            self.charge_expanding_list_storage(values.len(), span)?;
        }
        let result_type = if homogeneous {
            element_type.map(|element| ValueType::List(Box::new(element)))
        } else {
            Some(ValueType::Any)
        };
        let value = Value::list(values);
        self.admit_shape(
            || {
                std::iter::once(shape::Node::Value(&value))
                    .chain(result_type.as_ref().map(shape::Node::Type))
            },
            span,
        )?;
        Ok((value, result_type))
    }

    fn operation_argument(
        &mut self,
        expression: &Expression,
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
    ) -> Eval<(Value, Option<ValueType>)> {
        match expression.kind() {
            ExpressionKind::If(_) | ExpressionKind::Match(_) => {
                let result_type = self
                    .retained_expression_type(expression)
                    .or_else(|| expected.cloned());
                let value = self.expression_with_expected(expression, scope, expected)?;
                Ok((value, result_type))
            }
            ExpressionKind::Call(call) => {
                self.charge(expression.span())?;
                self.call_with_result_type(call, scope, expression.span(), expected)
                    .map(|(value, result_type)| (value, Some(result_type)))
            }
            ExpressionKind::GroupedJob(chain) => {
                if let Some(inner) = crate::module::single_value_expression(chain) {
                    self.charge(expression.span())?;
                    return self.operation_argument(inner, scope, expected);
                }
                if let Some(name) = crate::module::value_name_span(expression)
                    && let Some(retained) = scope.value_type(self.text(name))
                {
                    let retained =
                        crate::module::substitute_type(retained, &self.current_type_arguments);
                    return self
                        .expression_with_expected(expression, scope, expected)
                        .map(|value| (value, Some(retained)));
                }
                // A general job group has no declared concrete result family.
                self.expression_with_expected(expression, scope, expected)
                    .map(|value| (value, Some(ValueType::Any)))
            }
            ExpressionKind::Name(name) => {
                let result_type = scope
                    .value_type(self.text(name.name.span()))
                    .map(|value_type| {
                        crate::module::substitute_type(value_type, &self.current_type_arguments)
                    });
                self.expression_with_expected(expression, scope, expected)
                    .map(|value| (value, result_type))
            }
            ExpressionKind::Tuple(tuple) => {
                self.charge(expression.span())?;
                self.tuple_literal(&tuple.elements, scope, expected, expression.span(), true)
            }
            ExpressionKind::ListComprehension(comprehension) => {
                self.charge(expression.span())?;
                self.list_comprehension(comprehension, scope, expected, expression.span())
            }
            ExpressionKind::List(elements) => {
                self.charge(expression.span())?;
                if !self.budget.enter_call() {
                    return Err(
                        self.error(RuntimeErrorKind::ResourceBudgetExceeded, expression.span())
                    );
                }
                let result = self.list_literal(elements, scope, expected, expression.span(), true);
                self.budget.leave_call();
                result
            }
            ExpressionKind::Index(index) => {
                self.charge(expression.span())?;
                let (target, declared) = self.operation_argument(&index.target, scope, None)?;
                let target_type = match declared {
                    Some(declared) => Some(declared),
                    None => self.complete_value_type(&target, index.target.span())?,
                };
                let position = self.expression(&index.index, scope)?;
                let result_type = match (target_type, &position) {
                    (Some(ValueType::List(element)), Value::Int(_) | Value::Number(_)) => *element,
                    (Some(ValueType::String), Value::Int(_) | Value::Number(_)) => {
                        ValueType::String
                    }
                    _ => ValueType::Any,
                };
                self.index_value(&target, position, index.index.span(), expression.span())
                    .map(|value| (value, Some(result_type)))
            }
            ExpressionKind::Slice(slice) => {
                self.charge(expression.span())?;
                self.slice_expression(slice, scope, expected, expression.span(), true)
            }
            ExpressionKind::Member(member) => {
                self.charge(expression.span())?;
                let (target, declared) = self.operation_argument(&member.target, scope, None)?;
                let target_type = match declared {
                    Some(declared) => Some(declared),
                    None => self.complete_value_type(&target, member.target.span())?,
                };
                let name = self.text(member.member.span());
                let result_type = match (target_type, name) {
                    (Some(ValueType::Status), "ok") => ValueType::Bool,
                    (Some(ValueType::Status), "stages") => {
                        ValueType::List(Box::new(ValueType::Status))
                    }
                    (Some(ValueType::Status), "duration") => ValueType::Duration,
                    (Some(ValueType::Error), "category" | "message") => ValueType::String,
                    (Some(ValueType::Error), "labels" | "frames") => {
                        ValueType::List(Box::new(ValueType::Record))
                    }
                    _ => ValueType::Any,
                };
                operation::field(&target, name)
                    .map(|value| (value, Some(result_type)))
                    .map_err(|error| self.operation(error, expression.span()))
            }
            _ => self
                .expression_with_expected(expression, scope, expected)
                .map(|value| (value, None)),
        }
    }

    fn slice_expression(
        &mut self,
        slice: &opaal_syntax::SliceExpression,
        scope: &mut ScopeStack,
        expected: Option<&ValueType>,
        span: Span,
        retain_type: bool,
    ) -> Eval<(Value, Option<ValueType>)> {
        self.check_cancel(span)?;
        let contextual = crate::module::slice_target_expectation(&slice.target, expected);
        let checked = self.binding_types.expression_type(span);
        let (target, inferred) = if retain_type && checked.is_none() {
            self.operation_argument(&slice.target, scope, contextual)?
        } else {
            (
                self.expression_with_expected(&slice.target, scope, contextual)?,
                None,
            )
        };
        self.check_cancel(slice.start.span())?;
        let start_value = self.expression(&slice.start, scope)?;
        self.check_cancel(slice.end.span())?;
        let end_value = self.expression(&slice.end, scope)?;
        self.check_cancel(span)?;

        if !matches!(target, Value::List(_) | Value::String(_)) {
            return Err(self.slice_argument_error(
                format!(
                    "expected a List or String receiver, found {}",
                    target.family_name()
                ),
                slice.target.span(),
            ));
        }
        let start = self.slice_endpoint(start_value, slice.start.span())?;
        let end = self.slice_endpoint(end_value, slice.end.span())?;
        for (endpoint, endpoint_span) in [(start, slice.start.span()), (end, slice.end.span())] {
            if endpoint < 0 {
                return Err(self.slice_argument_error(
                    format!("endpoint {endpoint} is negative"),
                    endpoint_span,
                ));
            }
        }
        if end < start {
            let error = RuntimeError::new(
                RuntimeErrorKind::Operation(OperationError::InvalidArgument {
                    operation: "slice".into(),
                    message: format!("end endpoint {end} precedes start endpoint {start}"),
                }),
                slice.end.span(),
            )
            .with_source(Arc::clone(&self.source))
            .with_label(ErrorLabel::new(
                Arc::clone(&self.source),
                slice.start.span(),
                "start endpoint",
            ));
            return Err(error.into());
        }

        let value = match target {
            Value::List(items) => {
                let bounds = self.slice_bounds(start, end, items.len(), slice)?;
                self.copy_list_slice(&items[bounds], span)?
            }
            Value::String(text) => {
                let bounds = self.string_slice_bytes(&text, start, end, slice, span)?;
                let bytes = bounds
                    .len()
                    .checked_add(2 * size_of::<usize>())
                    .ok_or_else(|| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
                self.retain_collection_bytes(bytes, span)?;
                self.check_cancel(span)?;
                Value::String(Arc::from(&text[bounds]))
            }
            _ => unreachable!("slice receiver was validated"),
        };
        self.check_cancel(span)?;
        let result_type = self
            .binding_types
            .expression_type(span)
            .map(|ty| crate::module::substitute_type(ty, &self.current_type_arguments))
            .or(inferred)
            .or_else(|| contextual.cloned());
        self.admit_shape(
            || {
                std::iter::once(shape::Node::Value(&value))
                    .chain(result_type.as_ref().map(shape::Node::Type))
            },
            span,
        )?;
        self.check_cancel(span)?;
        Ok((value, result_type))
    }

    fn slice_argument_error(&self, message: String, span: Span) -> Abort {
        self.operation(
            OperationError::InvalidArgument {
                operation: "slice".into(),
                message,
            },
            span,
        )
    }

    fn slice_endpoint(&mut self, value: Value, span: Span) -> Eval<i64> {
        match value {
            Value::Int(endpoint) => Ok(endpoint),
            Value::Number(endpoint) => {
                self.check_cancel(span)?;
                self.charge(span)?;
                operation::decimal_position(endpoint, "slice")
                    .map_err(|error| self.operation(error, span))
            }
            _ => Err(self.slice_argument_error(
                format!(
                    "expected an Int or integral Number endpoint, found {}",
                    value.family_name()
                ),
                span,
            )),
        }
    }

    fn project_number_position(
        &mut self,
        value: Value,
        operator: &'static str,
        span: Span,
    ) -> Eval<Value> {
        if let Value::Number(number) = value {
            self.check_cancel(span)?;
            self.charge(span)?;
            operation::decimal_position(number, operator)
                .map(Value::Int)
                .map_err(|error| self.operation(error, span))
        } else {
            Ok(value)
        }
    }

    fn index_value(
        &mut self,
        target: &Value,
        position: Value,
        position_span: Span,
        expression_span: Span,
    ) -> Eval<Value> {
        let position = if matches!(target, Value::List(_) | Value::String(_)) {
            self.project_number_position(position, "[]", position_span)?
        } else {
            position
        };
        operation::index(target, &position).map_err(|error| self.operation(error, expression_span))
    }

    fn slice_bounds(
        &self,
        start: i64,
        end: i64,
        length: usize,
        slice: &opaal_syntax::SliceExpression,
    ) -> Eval<std::ops::Range<usize>> {
        let position = |endpoint, span| {
            usize::try_from(endpoint)
                .ok()
                .filter(|position| *position <= length)
                .ok_or_else(|| {
                    self.slice_argument_error(
                        format!("endpoint {endpoint} is outside length {length}"),
                        span,
                    )
                })
        };
        Ok(position(start, slice.start.span())?..position(end, slice.end.span())?)
    }

    fn copy_list_slice(&mut self, items: &[Value], span: Span) -> Eval<Value> {
        if !self.budget.charge_collection_items(items.len()) {
            return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
        }
        let bytes = items
            .len()
            .checked_mul(2 * size_of::<Value>())
            .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
            .ok_or_else(|| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        self.retain_collection_bytes(bytes, span)?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(items.len())
            .map_err(|_| self.error(RuntimeErrorKind::ResourceBudgetExceeded, span))?;
        for item in items {
            self.shape_step(1, span)?;
            values.push(self.copy_indexed_item(item, span)?);
        }
        self.check_cancel(span)?;
        Ok(Value::list(values))
    }

    fn string_slice_bytes(
        &mut self,
        text: &str,
        start: i64,
        end: i64,
        slice: &opaal_syntax::SliceExpression,
        span: Span,
    ) -> Eval<std::ops::Range<usize>> {
        let mut chars = text.chars();
        let mut offset = 0;
        let mut start_byte = 0;
        for position in 0..end {
            self.check_cancel(span)?;
            if position == start {
                start_byte = offset;
            }
            let Some(character) = chars.next() else {
                let length = usize::try_from(position).expect("scalar count fits the byte length");
                return self.slice_bounds(start, end, length, slice);
            };
            self.charge(span)?;
            offset += character.len_utf8();
        }
        if start == end {
            start_byte = offset;
        }
        Ok(start_byte..offset)
    }

    /// Keep instantiated call evidence alongside the value without evaluating
    /// the call again or inferring a concrete type from an Any result.
    fn call_with_result_type(
        &mut self,
        call: &CallExpression,
        scope: &mut ScopeStack,
        span: Span,
        expected_result: Option<&ValueType>,
    ) -> Eval<(Value, ValueType)> {
        // Cancellation is polled before entering any call.
        self.check_cancel(span)?;

        if let Some(span) = Builtin::intrinsic_type_arguments(&self.source, call) {
            return Err(self.error(
                RuntimeErrorKind::Builtin {
                    message: Builtin::TYPE_ARGUMENT_ERROR.to_owned(),
                },
                span,
            ));
        }

        if let ExpressionKind::Qualified(name) = call.callee.kind()
            && let Some(value) = self.variant_value(name, call, scope, span, expected_result)?
        {
            let result_type = runtime_value_type(&value).unwrap_or(ValueType::Any);
            return Ok((value, result_type));
        }

        let selected_name;
        let operation_name = match call.callee.kind() {
            ExpressionKind::Qualified(name) => Some(name),
            ExpressionKind::Name(reference)
                if scope.get(self.text(reference.name.span())).is_none()
                    && self
                        .binding_types
                        .selected_entity_at(
                            self.source.id(),
                            self.text(reference.name.span()),
                            call.callee.span().start(),
                        )
                        .is_some() =>
            {
                selected_name = opaal_syntax::QualifiedName {
                    segments: vec![reference.name],
                    span: call.callee.span(),
                };
                Some(&selected_name)
            }
            _ => None,
        };
        if let Some(name) = operation_name {
            let segments = name
                .segments
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            if let Some((module, operation)) = self
                .binding_types
                .qualified_operational_call(self.source.id(), &segments)
            {
                if self.host.policy() == EvaluationPolicy::AmbientProcess {
                    return Err(Abort::Refused(Refusal::new(
                        RefusalReason::Unsupported,
                        "operational standard module",
                        span,
                    )));
                }
                let arguments = call
                    .arguments
                    .iter()
                    .map(|argument| self.expression(argument, scope))
                    .collect::<Eval<Vec<_>>>()?;
                let Some(result) = self.host.invoke_operational(
                    &module,
                    &operation,
                    arguments,
                    self.budget,
                    self.cancel.clone(),
                ) else {
                    return Err(Abort::Refused(Refusal::new(
                        RefusalReason::Unsupported,
                        "operational standard module",
                        span,
                    )));
                };
                let value = result.map_err(|error| self.operational_abort(error, span))?;
                self.admit_value(&value, span)?;
                return Ok((value, ValueType::Any));
            }
            if let Some(operation) = self
                .binding_types
                .qualified_operation(self.source.id(), &segments)
            {
                let overload = operation.inference_overload();
                if call.arguments.len() != operation.call_arity() {
                    return Err(self.error(
                        RuntimeErrorKind::ArityMismatch {
                            expected: operation.call_arity(),
                            actual: call.arguments.len(),
                        },
                        span,
                    ));
                }
                if !call.type_arguments.is_empty()
                    && call.type_arguments.len() != operation.type_parameters().len()
                {
                    return Err(self.error(
                        RuntimeErrorKind::GenericInstantiation {
                            message: format!(
                                "expected {} type arguments, found {}",
                                operation.type_parameters().len(),
                                call.type_arguments.len()
                            ),
                        },
                        span,
                    ));
                }
                let mut type_arguments = self
                    .binding_types
                    .operation_type_arguments(self.source.id(), span)
                    .map(|arguments| {
                        arguments
                            .iter()
                            .map(|argument| {
                                crate::module::substitute_type(
                                    argument,
                                    &self.current_type_arguments,
                                )
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_else(|| {
                        call.type_arguments
                            .iter()
                            .map(|argument| {
                                let annotation = self
                                    .binding_types
                                    .annotation_type(self.source.id(), argument.span)
                                    .cloned()
                                    .unwrap_or(ValueType::Any);
                                crate::module::substitute_type(
                                    &annotation,
                                    &self.current_type_arguments,
                                )
                            })
                            .collect()
                    });
                let mut substitutions = operation
                    .type_parameters()
                    .iter()
                    .cloned()
                    .zip(type_arguments.iter().cloned())
                    .collect();
                if type_arguments.is_empty()
                    && let Some(expected) = expected_result
                    && let Some(overload) = overload
                {
                    crate::module::unify_type(overload.result(), expected, &mut substitutions);
                }
                let mut arguments = Vec::with_capacity(call.arguments.len());
                let mut result_types = Vec::with_capacity(call.arguments.len());
                let infer_types = type_arguments.is_empty()
                    && !operation.type_parameters().is_empty()
                    && operation.implementation() != crate::operation::StandardOperation::Length;
                for (index, argument) in call.arguments.iter().enumerate() {
                    let input = overload.map(|_| operation.inference_input(index));
                    let expected =
                        input.map(|input| crate::module::substitute_type(input, &substitutions));
                    // Unbound descriptor parameters are not concrete evidence
                    // for a nested call's independently named generics.
                    let expected = input
                        .filter(|input| {
                            !crate::module::has_unbound_type_parameters(input, &substitutions)
                        })
                        .and(expected.as_ref());
                    let (value, result_type) = if infer_types {
                        self.operation_argument(argument, scope, expected)?
                    } else {
                        (
                            self.expression_with_expected(argument, scope, expected)?,
                            None,
                        )
                    };
                    arguments.push(value);
                    result_types.push(result_type);
                }
                if infer_types {
                    type_arguments = self.infer_operation_arguments(
                        &operation,
                        &arguments,
                        &result_types,
                        expected_result,
                        span,
                    )?;
                }
                let substitutions = operation
                    .type_parameters()
                    .iter()
                    .cloned()
                    .zip(type_arguments.iter().cloned())
                    .collect();
                let result_type = overload.map_or(ValueType::Any, |overload| {
                    crate::module::substitute_type(overload.result(), &substitutions)
                });
                self.admit_shape(|| type_arguments.iter().map(shape::Node::Type), span)?;
                let value = self.execute_operation(&operation, arguments, &type_arguments, span)?;
                self.admit_value(&value, span)?;
                let result_type = if operation.implementation().is_math() {
                    runtime_value_type(&value).expect("numeric result")
                } else {
                    result_type
                };
                return Ok((value, result_type));
            }
        }

        if matches!(call.callee.kind(), ExpressionKind::Builtin(_)) {
            let Builtin::Intrinsic(intrinsic) = self.resolve_builtin(&call.callee, scope, true)?
            else {
                unreachable!("only intrinsics can be called directly");
            };
            return self.call_intrinsic(intrinsic, call, scope, span);
        }
        if let ExpressionKind::Name(reference) = call.callee.kind() {
            let name = self.text(reference.name.span());
            if let Some(intrinsic) = ExpressionIntrinsic::legacy_lookup(name)
                && scope.get(name).is_none()
            {
                return Err(self.error(
                    RuntimeErrorKind::Builtin {
                        message: Builtin::Intrinsic(intrinsic).legacy_message(
                            name,
                            !call.type_arguments.is_empty(),
                            false,
                        ),
                    },
                    reference.name.span(),
                ));
            }
        }

        let callee = self.callee_value(&call.callee, scope)?;
        let Value::Callable(callable) = callee else {
            return Err(self.error(
                RuntimeErrorKind::NotCallable {
                    actual: callee.family_name(),
                },
                call.callee.span(),
            ));
        };
        let Some(function) = (callable.as_ref() as &dyn Any).downcast_ref::<CallableValue>() else {
            return Err(self.error(
                RuntimeErrorKind::NotCallable {
                    actual: "opaque callable",
                },
                call.callee.span(),
            ));
        };

        if call.arguments.len() != function.parameters.len() {
            return Err(self.error(
                RuntimeErrorKind::ArityMismatch {
                    expected: function.parameters.len(),
                    actual: call.arguments.len(),
                },
                span,
            ));
        }

        let explicit_type_arguments: Option<Vec<ValueType>> = if call.type_arguments.is_empty() {
            self.binding_types
                .callable_type_arguments(span)
                .map(|arguments| {
                    arguments
                        .iter()
                        .map(|ty| crate::module::substitute_type(ty, &self.current_type_arguments))
                        .collect()
                })
        } else {
            Some(
                call.type_arguments
                    .iter()
                    .map(|argument| {
                        let annotation = self
                            .binding_types
                            .annotation_type(self.source.id(), argument.span)
                            .cloned()
                            .unwrap_or(ValueType::Any);
                        crate::module::substitute_type(&annotation, &self.current_type_arguments)
                    })
                    .collect(),
            )
        };
        let mut expected_substitutions = BTreeMap::new();
        if let Some(explicit) = &explicit_type_arguments {
            for (parameter, value_type) in function.family.type_parameters.iter().zip(explicit) {
                expected_substitutions.insert(parameter.name().to_owned(), value_type.clone());
            }
        } else if let (Some(result_type), Some(expected_result)) =
            (&function.result_type, expected_result)
        {
            infer_runtime_type_value(result_type, expected_result, &mut expected_substitutions);
        }
        let mut arguments = Vec::with_capacity(call.arguments.len());
        for (argument, parameter) in call.arguments.iter().zip(&function.parameters) {
            let expected = (!crate::module::has_unbound_type_parameters(
                &parameter.value_type,
                &expected_substitutions,
            ))
            .then(|| {
                crate::module::substitute_type(&parameter.value_type, &expected_substitutions)
            });
            let value = self.expression_with_expected(argument, scope, expected.as_ref())?;
            let value_type = self.argument_type(argument, &value, scope);
            if explicit_type_arguments.is_none() {
                infer_argument_type(
                    &parameter.value_type,
                    &value,
                    value_type.as_ref(),
                    &mut expected_substitutions,
                );
            }
            arguments.push(RuntimeArgument {
                value,
                span: argument.span(),
                value_type,
            });
        }
        self.run_call_with_result_type(
            &callable,
            function,
            arguments,
            span,
            explicit_type_arguments,
            expected_result,
        )
    }

    fn variant_value(
        &mut self,
        name: &opaal_syntax::QualifiedName,
        call: &CallExpression,
        scope: &mut ScopeStack,
        span: Span,
        expected_result: Option<&ValueType>,
    ) -> Eval<Option<Value>> {
        if name.segments.len() < 2 {
            return Ok(None);
        }
        let segments = name
            .segments
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let Some((nominal, constructor)) = self
            .binding_types
            .qualified_variant(self.source.id(), &segments)
            .map(|(nominal, constructor)| (nominal.clone(), constructor.to_owned()))
        else {
            return Ok(None);
        };
        let type_name = nominal.id().name().to_owned();
        if nominal.kind() != crate::module::NominalTypeKind::Variant {
            return Ok(None);
        }
        let Some(variant) = nominal
            .variants()
            .iter()
            .find(|variant| variant.name() == constructor)
            .cloned()
        else {
            return Err(self.error(
                RuntimeErrorKind::NominalConstruction {
                    message: format!(
                        "variant type `{type_name}` has no `{constructor}` constructor"
                    ),
                },
                span,
            ));
        };
        if call.arguments.len() != variant.payload().len() {
            return Err(self.error(
                RuntimeErrorKind::ArityMismatch {
                    expected: variant.payload().len(),
                    actual: call.arguments.len(),
                },
                span,
            ));
        }
        if !self.budget.charge_collection_items(call.arguments.len()) {
            return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
        }
        let mut substitutions = BTreeMap::new();
        if !call.type_arguments.is_empty() {
            if call.type_arguments.len() != nominal.type_parameters().len() {
                return Err(self.error(
                    RuntimeErrorKind::GenericInstantiation {
                        message: format!(
                            "expected {} type arguments, found {}",
                            nominal.type_parameters().len(),
                            call.type_arguments.len()
                        ),
                    },
                    span,
                ));
            }
            for (parameter, argument) in nominal.type_parameters().iter().zip(&call.type_arguments)
            {
                let value_type = self
                    .binding_types
                    .annotation_type(self.source.id(), argument.span)
                    .cloned()
                    .unwrap_or(ValueType::Any);
                substitutions.insert(parameter.name().to_owned(), value_type);
            }
        } else if let Some(ValueType::Nominal { id, arguments }) = expected_result
            && id.as_ref() == nominal.id()
            && arguments.len() == nominal.type_parameters().len()
        {
            substitutions.extend(
                nominal
                    .type_parameters()
                    .iter()
                    .zip(arguments)
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone())),
            );
        }
        let mut payload = Vec::with_capacity(call.arguments.len());
        for (argument, expected) in call.arguments.iter().zip(variant.payload()) {
            let expected_value = crate::module::substitute_type(expected, &substitutions);
            let value = self.expression_with_expected(argument, scope, Some(&expected_value))?;
            let value_type = self.argument_type(argument, &value, scope);
            infer_argument_type(expected, &value, value_type.as_ref(), &mut substitutions);
            payload.push(value);
        }
        let mut type_arguments = Vec::with_capacity(nominal.type_parameters().len());
        for parameter in nominal.type_parameters() {
            let Some(value_type) = substitutions.get(parameter.name()).cloned() else {
                return Err(self.error(
                    RuntimeErrorKind::GenericInstantiation {
                        message: format!(
                            "cannot infer type argument `{}`; provide it explicitly",
                            parameter.name()
                        ),
                    },
                    span,
                ));
            };
            type_arguments.push(value_type);
        }
        for (expected, value) in variant.payload().iter().zip(&payload) {
            let expected = crate::module::substitute_type(expected, &substitutions);
            if !expected.accepts(value) {
                return Err(self.error(
                    RuntimeErrorKind::NominalConstruction {
                        message: format!(
                            "variant payload expects `{expected}`, found {}",
                            value.family_name()
                        ),
                    },
                    span,
                ));
            }
        }
        self.validate_runtime_nominal_constraints(&nominal, &type_arguments, span)?;
        let value = Value::Variant(Box::new(VariantValue::new(
            nominal.id().clone(),
            type_arguments,
            constructor,
            payload,
        )));
        self.admit_value(&value, span)?;
        Ok(Some(value))
    }

    fn glob(&mut self, value: &Value, span: Span) -> Eval<Value> {
        if !self.host.policy().permits_filesystem_read() {
            return Err(Abort::Refused(Refusal::new(
                RefusalReason::Unsupported,
                "filesystem read",
                span,
            )));
        }
        if self.host.policy() == EvaluationPolicy::Startup {
            return Err(self.error(
                RuntimeErrorKind::RestrictedStartup {
                    capability: RestrictedCapability::FilesystemRead,
                },
                span,
            ));
        }
        let pattern = match value {
            Value::String(pattern) => OsString::from(pattern.as_ref()),
            Value::Path(pattern) => pattern.as_os_str().to_os_string(),
            other => {
                return Err(self.operation(
                    OperationError::UnsupportedOperands {
                        operator: "glob",
                        operands: vec![other.family_name()],
                    },
                    span,
                ));
            }
        };
        let pattern = GlobPattern::parse(&pattern).map_err(|error| {
            self.error(
                RuntimeErrorKind::GlobPattern {
                    message: error.message().to_owned(),
                },
                span,
            )
        })?;
        let mut remaining = DEFAULT_GLOB_ENTRY_LIMIT;
        let paths = pattern.expand(|directory| {
            let entries = self.glob_directory(directory, span, remaining)?;
            remaining -= entries.len();
            Ok::<_, Abort>(entries)
        })?;
        Ok(Value::list(
            paths
                .into_iter()
                .map(|path| Value::Path(NativePath::new(path.into_os_string())))
                .collect(),
        ))
    }

    fn glob_directory(
        &mut self,
        path: &Path,
        span: Span,
        remaining: usize,
    ) -> Eval<Vec<DirectoryEntry>> {
        self.check_cancel(span)?;
        self.charge(span)?;
        let mut stream = self
            .host
            .read_directory(path)
            .map_err(|kind| self.error(kind, span))?;
        let mut entries = Vec::new();
        loop {
            self.check_cancel(span)?;
            self.charge(span)?;
            match stream.next_entry() {
                Ok(Some(_)) if entries.len() == remaining => {
                    return Err(self.error(
                        RuntimeErrorKind::GlobLimitExceeded {
                            limit: DEFAULT_GLOB_ENTRY_LIMIT,
                        },
                        span,
                    ));
                }
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => return Ok(entries),
                Err(error) => {
                    return Err(self.error(RuntimeErrorKind::DirectoryRead(error), span));
                }
            }
        }
    }

    /// Binds already-evaluated `arguments` to a callable's parameters and runs its
    /// body, recording a call frame at `span` on any unwinding error.
    ///
    /// The caller has already resolved the callee, checked it is callable, and
    /// matched its arity; this is the shared body used by an ordinary call
    /// expression and by [`apply_callable`], which applies a callable to runtime
    /// values with no call-expression AST.
    fn runtime_type_substitutions(
        &self,
        function: &CallableValue,
        arguments: &[RuntimeArgument],
        explicit: Option<&[ValueType]>,
        expected_result: Option<&ValueType>,
        span: Span,
    ) -> Eval<BTreeMap<String, ValueType>> {
        let mut substitutions = BTreeMap::new();
        if let Some(explicit) = explicit {
            if explicit.len() != function.family.type_parameters.len() {
                return Err(self.error(
                    RuntimeErrorKind::GenericInstantiation {
                        message: format!(
                            "expected {} type arguments, found {}",
                            function.family.type_parameters.len(),
                            explicit.len()
                        ),
                    },
                    span,
                ));
            }
            for (parameter, value_type) in function.family.type_parameters.iter().zip(explicit) {
                substitutions.insert(parameter.name().to_owned(), value_type.clone());
            }
        } else {
            if let (Some(result_type), Some(expected_result)) = (
                &function.result_type,
                expected_result.filter(|ty| ty.contains_numeric()),
            ) {
                infer_runtime_type_value(result_type, expected_result, &mut substitutions);
            }
            for (parameter, argument) in function.parameters.iter().zip(arguments) {
                infer_argument_type(
                    &parameter.value_type,
                    &argument.value,
                    argument.value_type.as_ref(),
                    &mut substitutions,
                );
            }
            if let (Some(result_type), Some(expected_result)) =
                (&function.result_type, expected_result)
            {
                infer_runtime_type_value(result_type, expected_result, &mut substitutions);
            }
        }

        for parameter in &function.family.type_parameters {
            let Some(value_type) = substitutions.get(parameter.name()) else {
                return Err(self.error(
                    RuntimeErrorKind::GenericInstantiation {
                        message: format!(
                            "cannot infer type argument `{}`; provide it explicitly",
                            parameter.name()
                        ),
                    },
                    span,
                ));
            };
            for constraint in parameter.constraints() {
                if !self
                    .binding_types
                    .type_satisfies_constraint(value_type, *constraint)
                {
                    return Err(self.error(
                        RuntimeErrorKind::GenericInstantiation {
                            message: format!(
                                "type `{value_type}` does not satisfy `{constraint:?}` for `{}`",
                                parameter.name()
                            ),
                        },
                        span,
                    ));
                }
            }
        }
        Ok(substitutions)
    }

    fn run_call(
        &mut self,
        callable: &Arc<dyn Callable>,
        function: &CallableValue,
        arguments: Vec<RuntimeArgument>,
        span: Span,
        explicit_type_arguments: Option<Vec<ValueType>>,
        expected_result: Option<&ValueType>,
    ) -> Eval<Value> {
        self.run_call_with_result_type(
            callable,
            function,
            arguments,
            span,
            explicit_type_arguments,
            expected_result,
        )
        .map(|(value, _)| value)
    }

    fn run_call_with_result_type(
        &mut self,
        callable: &Arc<dyn Callable>,
        function: &CallableValue,
        arguments: Vec<RuntimeArgument>,
        span: Span,
        explicit_type_arguments: Option<Vec<ValueType>>,
        expected_result: Option<&ValueType>,
    ) -> Eval<(Value, ValueType)> {
        let standard_action = self.host.permits_standard_action()
            && function
                .binding_types
                .function_signature(function.family.source.id(), function.family.origin_span)
                .is_some_and(|signature| {
                    !signature.declared_effects().is_empty()
                        && signature.declared_effects().iter().all(|effect| {
                            matches!(
                                effect.capability(),
                                "entropy.system" | "stdin.read" | "stdout.write" | "stderr.write"
                            )
                        })
                });
        if function.effect_requirement()
            && !self.host.permits_controlled_action()
            && !standard_action
        {
            return Err(Abort::Refused(Refusal::new(
                RefusalReason::Unsupported,
                "effectful action execution",
                span,
            )));
        }
        let substitutions = self.runtime_type_substitutions(
            function,
            &arguments,
            explicit_type_arguments.as_deref(),
            expected_result,
            span,
        )?;
        for (parameter, argument) in function.parameters.iter().zip(&arguments) {
            let expected = crate::module::substitute_type(&parameter.value_type, &substitutions);
            let accepted = if self.budgeted_callback {
                self.validate_operation_value(&expected, &argument.value, argument.span)?
            } else {
                expected.accepts(&argument.value)
            };
            if !accepted {
                return Err(self.error(
                    RuntimeErrorKind::ParameterTypeMismatch {
                        parameter: parameter.name.to_string(),
                        expected,
                        actual: argument.value.family_name(),
                    },
                    argument.span,
                ));
            }
        }
        if !self.budget.enter_call() {
            return Err(self.error(RuntimeErrorKind::ResourceBudgetExceeded, span));
        }
        let action = function
            .binding_types
            .function_signature(function.family.source.id(), function.family.origin_span)
            .and_then(|signature| signature.downstream().action())
            .cloned();
        if let Some(action) = action.as_ref()
            && let Some(Err(error)) = self.host.action_start(action)
        {
            self.budget.leave_call();
            return Err(self.operational_abort(error, span));
        }

        // The captured snapshot underlies a fresh self frame (recursion) and a
        // fresh parameter frame, so parameters shadow captured names by ordinary
        // nearest-lexical lookup.
        let mut call_scope = function.captured.clone();
        call_scope.push();
        if let Some(name) = &function.name {
            call_scope
                .declare_admitted(
                    name.as_ref(),
                    BindingMutability::Immutable,
                    Value::Callable(Arc::clone(callable)),
                )
                .expect("a fresh frame cannot already hold the function name");
        }
        call_scope.push();
        let caller_source =
            std::mem::replace(&mut self.source, Arc::clone(&function.family.source));
        let caller_binding_types =
            std::mem::replace(&mut self.binding_types, Arc::clone(&function.binding_types));
        let mut defining_types = function.captured_type_arguments.clone();
        defining_types.extend(substitutions.clone());
        let result_type = function
            .result_type
            .as_ref()
            .map_or(ValueType::Any, |result| {
                crate::module::substitute_type(result, &defining_types)
            });
        let caller_type_arguments =
            std::mem::replace(&mut self.current_type_arguments, defining_types);
        let caller_standard_effects = self.standard_effects.take();
        let declared = function
            .binding_types
            .function_signature(function.family.source.id(), function.family.origin_span)
            .filter(|_| action.is_some())
            .into_iter()
            .flat_map(|signature| signature.declared_effects())
            .filter_map(|effect| {
                crate::authority::CapabilityRequest::standard_host(effect.capability())
            })
            .filter(|request| {
                caller_standard_effects
                    .as_ref()
                    .is_none_or(|effects| effects.contains(request))
            });
        self.standard_effects = Some(crate::authority::EffectSet::new(declared));
        let mut result = (|| {
            for (parameter, argument) in function.parameters.iter().zip(arguments) {
                let expected =
                    crate::module::substitute_type(&parameter.value_type, &substitutions);
                let matched = if let Some(pattern) = &parameter.pattern {
                    self.pattern_matches(
                        pattern,
                        &argument.value,
                        &mut call_scope,
                        BindingMutability::Mutable,
                        Some(&expected),
                        PatternAdmission::Ordinary,
                    )?
                } else {
                    call_scope
                        .declare_typed(
                            parameter.name.as_ref(),
                            BindingMutability::Mutable,
                            argument.value,
                            Some(expected),
                        )
                        .expect("parameter names are unique by construction");
                    true
                };
                if !matched {
                    return Err(self.error(RuntimeErrorKind::PatternMismatch, argument.span));
                }
            }

            // The body is entered here, so any error unwinding out of it records a
            // call frame naming this callee and its call site. Everything above
            // (cancellation, argument, arity, not-callable resolution) ran in the
            // caller's context and is deliberately left unframed.
            let frame = CallFrame::new(function.name.as_deref(), span, Arc::clone(&caller_source));
            let result_type = function
                .result_type
                .as_ref()
                .map(|result_type| crate::module::substitute_type(result_type, &substitutions));
            self.run_body_in_defining_source(function, result_type.as_ref(), &mut call_scope)
                .and_then(|value| {
                    self.admit_value(&value, function.family.origin_span)?;
                    if self.budgeted_callback
                        && let Some(expected) = expected_result
                        && !self.validate_operation_value(
                            expected,
                            &value,
                            function.family.origin_span,
                        )?
                    {
                        return Err(self.error(
                            RuntimeErrorKind::FunctionResultTypeMismatch {
                                expected: expected.clone(),
                                actual: value.family_name(),
                            },
                            function.family.origin_span,
                        ));
                    }
                    Ok(value)
                })
                .map_err(|abort| abort.with_frame(frame))
        })();
        if action.is_some() && result.as_ref().is_ok_and(contains_control_carrier) {
            result = Err(self.error(
                RuntimeErrorKind::Unsupported {
                    feature: "control-only value escaping an action",
                },
                span,
            ));
        }
        if let Some(action) = action.as_ref() {
            let outcome = match &result {
                Ok(value) => SourceActionOutcome::new(
                    "success",
                    "ACTION000",
                    "action completed",
                    if self.host.metadata_only() {
                        None
                    } else {
                        crate::data::json_encode(value)
                            .ok()
                            .map(|bytes| crate::workflow::digest_bytes(&bytes))
                    },
                    false,
                ),
                Err(Abort::Error(error)) => SourceActionOutcome::new(
                    "error",
                    "ACTION_ERROR",
                    error.to_string(),
                    None,
                    false,
                ),
                Err(Abort::Cancelled(cancellation)) => SourceActionOutcome::new(
                    "cancelled",
                    "ACTION_CANCELLED",
                    format!("action was cancelled: {:?}", cancellation.reason()),
                    None,
                    false,
                ),
                Err(Abort::Refused(refusal)) => SourceActionOutcome::new(
                    "refused",
                    "ACTION_REFUSED",
                    refusal.to_string(),
                    None,
                    false,
                ),
                Err(Abort::Exit(code)) => SourceActionOutcome::new(
                    "status",
                    "ACTION_EXIT",
                    format!("action requested exit {code}"),
                    None,
                    false,
                ),
                Err(Abort::Stopped(_)) => SourceActionOutcome::new(
                    "refused",
                    "ACTION_STOPPED",
                    "action attempted to create a managed job",
                    None,
                    false,
                ),
                Err(Abort::Output(error)) => SourceActionOutcome::new(
                    "error",
                    "ACTION_OUTPUT",
                    error.to_string(),
                    None,
                    false,
                ),
            };
            if let Some(Err(error)) = self.host.action_end(action, outcome)
                && result.is_ok()
            {
                result = Err(self.operational_abort(error, span));
            }
        }
        self.source = caller_source;
        self.binding_types = caller_binding_types;
        self.current_type_arguments = caller_type_arguments;
        self.standard_effects = caller_standard_effects;
        self.budget.leave_call();
        result.map(|value| (value, result_type))
    }

    fn run_body_in_defining_source(
        &mut self,
        function: &CallableValue,
        result_type: Option<&ValueType>,
        scope: &mut ScopeStack,
    ) -> Eval<Value> {
        let caller_result_type =
            std::mem::replace(&mut self.current_result_type, result_type.cloned());
        let outcome: Eval<Flow> = (|| {
            Ok(match &function.body {
                CallableBody::Block(block) => {
                    scope.push();
                    let flow = self.body_statements(&block.statements, scope);
                    scope.pop().expect("the body pushes exactly one frame");
                    flow?
                }
                CallableBody::Expression(chain) => Flow::Fallthrough(Some(FlowValue {
                    value: self.eval_chain_with_expected(chain, scope, result_type)?,
                    span: chain.span(),
                })),
            })
        })();
        self.current_result_type = caller_result_type;
        let outcome = outcome?;

        let result = match outcome {
            Flow::Return(result, _) | Flow::Fallthrough(Some(result)) => result,
            Flow::Fallthrough(None) => FlowValue {
                value: Value::Null,
                span: match &function.body {
                    CallableBody::Block(block) => block.span,
                    CallableBody::Expression(chain) => chain.span(),
                },
            },
            Flow::Break(span) => Err(self.error(
                RuntimeErrorKind::ControlOutsideLoop {
                    control: ControlKind::Break,
                },
                span,
            ))?,
            Flow::Continue(span) => Err(self.error(
                RuntimeErrorKind::ControlOutsideLoop {
                    control: ControlKind::Continue,
                },
                span,
            ))?,
        };

        if let Some(expected) = result_type {
            let accepted = if self.budgeted_callback {
                self.validate_operation_value(expected, &result.value, result.span)?
            } else {
                expected.accepts(&result.value)
            };
            if !accepted {
                return Err(self.error(
                    RuntimeErrorKind::FunctionResultTypeMismatch {
                        expected: expected.clone(),
                        actual: result.value.family_name(),
                    },
                    result.span,
                ));
            }
        }
        Ok(result.value)
    }

    fn call_intrinsic(
        &mut self,
        intrinsic: ExpressionIntrinsic,
        call: &CallExpression,
        scope: &mut ScopeStack,
        span: Span,
    ) -> Eval<(Value, ValueType)> {
        if call.arguments.len() != intrinsic.arity() {
            return Err(self.error(
                RuntimeErrorKind::ArityMismatch {
                    expected: intrinsic.arity(),
                    actual: call.arguments.len(),
                },
                span,
            ));
        }
        let argument = self.expression(&call.arguments[0], scope)?;
        match intrinsic {
            ExpressionIntrinsic::Env => {
                if !self.host.policy().permits_environment_read() {
                    return Err(Abort::Refused(Refusal::new(
                        RefusalReason::Unsupported,
                        "environment read",
                        span,
                    )));
                }
                let Value::String(name) = argument else {
                    return Err(self.operation(
                        OperationError::UnsupportedOperands {
                            operator: "env",
                            operands: vec![argument.family_name()],
                        },
                        call.arguments[0].span(),
                    ));
                };
                let value = self
                    .host
                    .environment()
                    .get(name.as_ref())
                    .map(OsStr::to_os_string);
                return value
                    .map_or(Ok(Value::Null), |value| {
                        value.into_string().map(Value::string).map_err(|_| {
                            self.error(
                                RuntimeErrorKind::EnvironmentValueNotUtf8 {
                                    name: name.to_string(),
                                },
                                span,
                            )
                        })
                    })
                    .map(|value| (value, intrinsic.result_type()));
            }
            ExpressionIntrinsic::Glob => {
                return self
                    .glob(&argument, span)
                    .map(|value| (value, intrinsic.result_type()));
            }
            ExpressionIntrinsic::Float | ExpressionIntrinsic::Int | ExpressionIntrinsic::Number => {
            }
        }
        if let Some(result) = operation::decimal_conversion(intrinsic, &argument, &mut || {
            self.check_cancel(span)?;
            self.charge(span)
        }) {
            return result
                .map(|value| (value, intrinsic.result_type()))
                .map_err(|error| match error {
                    crate::decimal::KernelError::Interrupted(abort) => abort,
                    crate::decimal::KernelError::Operation(reason) => self.operation(
                        OperationError::Decimal {
                            operator: intrinsic.name(),
                            reason,
                        },
                        span,
                    ),
                    _ => unreachable!("decimal conversion only returns operation errors"),
                });
        }
        intrinsic
            .invoke(&argument)
            .map(|value| (value, intrinsic.result_type()))
            .map_err(|error| self.operation(error, span))
    }

    /// Resolves a callee. A bare name resolves in scope; any other form is an
    /// ordinary expression.
    fn callee_value(&mut self, callee: &Expression, scope: &mut ScopeStack) -> Eval<Value> {
        if let ExpressionKind::Name(reference) = callee.kind() {
            let name = self.text(reference.name.span());
            return self.binding_value(name, scope, callee.span());
        }
        if let ExpressionKind::Qualified(name) = callee.kind() {
            let name = name
                .segments
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>()
                .join("::");
            if let Some(value) = scope.get(&name) {
                return Ok(value.clone());
            }
        }
        self.expression(callee, scope)
    }

    /// Runs a function body, tracking the last expression value as the result.
    fn body_statements(&mut self, statements: &[Statement], scope: &mut ScopeStack) -> Eval<Flow> {
        let mut last = None;
        for (index, statement) in statements.iter().enumerate() {
            let flow = if index + 1 == statements.len()
                && let StatementKind::Job(job) = statement.kind()
            {
                self.charge(statement.span())?;
                let expected = self.current_result_type.clone();
                self.job(job, scope, statement.span(), expected.as_ref())?
            } else {
                self.statement(statement, scope)?
            };
            match flow {
                Flow::Fallthrough(Some(result)) if !self.statement_is_terminated(statement) => {
                    last = Some(result);
                }
                Flow::Fallthrough(Some(_) | None) => last = None,
                transfer => return Ok(transfer),
            }
        }
        Ok(Flow::Fallthrough(last))
    }

    fn statement_is_terminated(&self, statement: &Statement) -> bool {
        self.source.text()[statement.span().end()..]
            .chars()
            .find(|character| !matches!(character, ' ' | '\t'))
            == Some(';')
    }

    /// Formats a callable's `source:line:column` origin for display.
    fn location(&self, span: Span) -> String {
        let location = self
            .source
            .location(span.start())
            .expect("ast spans always address their own source");
        format!(
            "{}:{}:{}",
            self.source.name(),
            location.line(),
            location.column()
        )
    }
}

fn action_has_declared_effects(source: &SourceFile, origin_span: Span) -> bool {
    #[cfg(test)]
    CLASSIFICATION_PARSES.with(|count| count.set(count.get() + 1));
    let opaal_syntax::ParseOutcome::Complete(script) = opaal_syntax::parse_opaal(source) else {
        return false;
    };
    parsed_action_has_declared_effects(&script, origin_span)
}

fn parsed_action_has_declared_effects(script: &Script, origin_span: Span) -> bool {
    script.statements().iter().any(|statement| {
        matches!(
            statement.kind(),
            StatementKind::Action(action)
                if action.name.span() == origin_span && !action.effects.is_empty()
        )
    })
}

fn chain_contains_command_stage(chain: &ConditionalChain) -> bool {
    chain.or_terms().iter().any(|and_chain| {
        and_chain.and_terms().iter().any(|pipeline| {
            pipeline
                .stages()
                .iter()
                .any(|stage| matches!(stage.kind(), StageKind::Command(_)))
        })
    })
}

fn infer_runtime_substitution(
    expected: &ValueType,
    value: &Value,
    substitutions: &mut BTreeMap<String, ValueType>,
) {
    match (expected, value) {
        (ValueType::TypeParameter(name), value) => {
            if let Some(actual) = runtime_value_type(value)
                && !actual.has_incomplete_tuple_evidence()
            {
                substitutions.entry(name.clone()).or_insert(actual);
            }
        }
        (ValueType::Tuple(expected), Value::Tuple(values)) if expected.len() == values.len() => {
            for (expected, value) in expected.iter().zip(values.iter()) {
                infer_runtime_substitution(expected, value, substitutions);
            }
        }
        (ValueType::List(expected), Value::List(values)) => {
            for value in values.iter() {
                infer_runtime_substitution(expected, value, substitutions);
            }
        }
        (
            ValueType::Nominal {
                id: expected_id,
                arguments: expected_arguments,
            },
            Value::NominalRecord(value),
        ) if expected_id.as_ref() == value.id() => {
            for (expected, actual) in expected_arguments.iter().zip(value.type_arguments()) {
                infer_runtime_type_value(expected, actual, substitutions);
            }
        }
        (
            ValueType::Nominal {
                id: expected_id,
                arguments: expected_arguments,
            },
            Value::Variant(value),
        ) if expected_id.as_ref() == value.id() => {
            for (expected, actual) in expected_arguments.iter().zip(value.type_arguments()) {
                infer_runtime_type_value(expected, actual, substitutions);
            }
        }
        _ => {}
    }
}

fn infer_argument_type(
    expected: &ValueType,
    value: &Value,
    value_type: Option<&ValueType>,
    substitutions: &mut BTreeMap<String, ValueType>,
) {
    match (expected, value, value_type) {
        (_, _, None | Some(ValueType::Unknown)) => {
            infer_runtime_substitution(expected, value, substitutions);
        }
        (ValueType::Tuple(expected), Value::Tuple(values), Some(ValueType::Tuple(types)))
            if expected.len() == values.len() && expected.len() == types.len() =>
        {
            for ((expected, value), ty) in expected.iter().zip(values.iter()).zip(types) {
                infer_argument_type(expected, value, Some(ty), substitutions);
            }
        }
        (ValueType::List(expected), Value::List(items), Some(ValueType::List(ty)))
            if ty.has_incomplete_tuple_evidence() =>
        {
            for item in items.iter() {
                infer_argument_type(expected, item, Some(ty), substitutions);
            }
        }
        (ValueType::TypeParameter(_), value, Some(ty)) if ty.has_incomplete_tuple_evidence() => {
            if let Some(ty) = complete_tuple_evidence(ty, value) {
                crate::module::unify_type(expected, &ty, substitutions);
            }
        }
        (_, _, Some(ty)) => {
            crate::module::unify_type(expected, ty, substitutions);
        }
    }
}

fn complete_tuple_evidence(evidence: &ValueType, value: &Value) -> Option<ValueType> {
    if !evidence.has_incomplete_tuple_evidence() {
        return Some(evidence.clone());
    }
    match (evidence, value) {
        (ValueType::Unknown, value) => {
            runtime_value_type(value).filter(|ty| !ty.has_incomplete_tuple_evidence())
        }
        (ValueType::Tuple(types), Value::Tuple(items)) if types.len() == items.len() => types
            .iter()
            .zip(items.iter())
            .map(|(ty, item)| complete_tuple_evidence(ty, item))
            .collect::<Option<_>>()
            .map(ValueType::Tuple),
        (ValueType::List(ty), Value::List(items)) => {
            let (first, rest) = items.split_first()?;
            let ty_for_first = complete_tuple_evidence(ty, first)?;
            rest.iter()
                .all(|item| complete_tuple_evidence(ty, item).as_ref() == Some(&ty_for_first))
                .then(|| ValueType::List(Box::new(ty_for_first)))
        }
        _ => None,
    }
}

fn infer_runtime_type_value(
    expected: &ValueType,
    actual: &ValueType,
    substitutions: &mut BTreeMap<String, ValueType>,
) {
    match (expected, actual) {
        (ValueType::TypeParameter(name), actual) => {
            substitutions
                .entry(name.clone())
                .or_insert_with(|| actual.clone());
        }
        (ValueType::Tuple(expected), ValueType::Tuple(actual))
            if expected.len() == actual.len() =>
        {
            for (expected, actual) in expected.iter().zip(actual) {
                infer_runtime_type_value(expected, actual, substitutions);
            }
        }
        (ValueType::List(expected), ValueType::List(actual)) => {
            infer_runtime_type_value(expected, actual, substitutions);
        }
        (
            ValueType::Nominal {
                id: expected_id,
                arguments: expected_arguments,
            },
            ValueType::Nominal {
                id: actual_id,
                arguments: actual_arguments,
            },
        ) if expected_id == actual_id && expected_arguments.len() == actual_arguments.len() => {
            for (expected, actual) in expected_arguments.iter().zip(actual_arguments) {
                infer_runtime_type_value(expected, actual, substitutions);
            }
        }
        _ => {}
    }
}

pub(crate) fn unproven_tuple_slot(value: &Value) -> ValueType {
    match value {
        Value::List(items) if items.is_empty() => ValueType::EmptyList,
        _ => ValueType::Unknown,
    }
}

pub(crate) fn runtime_value_type(value: &Value) -> Option<ValueType> {
    Some(match value {
        Value::Null => ValueType::Null,
        Value::Bool(_) => ValueType::Bool,
        Value::Int(_) => ValueType::Int,
        Value::Float(_) => ValueType::Float,
        Value::Number(_) => ValueType::Number,
        Value::String(_) => ValueType::String,
        Value::Bytes(_) => ValueType::Bytes,
        Value::Path(_) => ValueType::Path,
        Value::Duration(_) => ValueType::Duration,
        Value::ByteSize(_) => ValueType::ByteSize,
        Value::Tuple(values) => ValueType::Tuple(
            values
                .iter()
                .map(|value| {
                    runtime_value_type(value).unwrap_or_else(|| unproven_tuple_slot(value))
                })
                .collect(),
        ),
        Value::List(values) => ValueType::List(Box::new(runtime_value_type(values.first()?)?)),
        Value::Record(_) => ValueType::Record,
        Value::Table(_) => ValueType::Table,
        Value::Range(_) => ValueType::Range,
        Value::Status(_) => ValueType::Status,
        Value::Error(_) => ValueType::Error,
        Value::Callable(callable) if callable.family() == "closure" => ValueType::Closure,
        Value::Callable(_) => ValueType::Function,
        Value::NominalRecord(value) => ValueType::Nominal {
            id: Box::new(value.id().clone()),
            arguments: value.type_arguments().to_vec(),
        },
        Value::Variant(value) => ValueType::Nominal {
            id: Box::new(value.id().clone()),
            arguments: value.type_arguments().to_vec(),
        },
    })
}

// Immutable defining metadata shared only by related callable views. Fresh
// definitions and restores allocate a new family, even for identical source.
struct CallableFamily {
    source: Arc<SourceFile>,
    origin_span: Span,
    type_parameters: Vec<ResolvedTypeParameter>,
    classification: AtomicU8,
}

/// The single runtime callable: a named function or an anonymous closure.
#[derive(Clone)]
struct CallableValue {
    /// `Some` for a `def` function, `None` for a closure.
    name: Option<Arc<str>>,
    parameters: Vec<CallableParameter>,
    family: Arc<CallableFamily>,
    body: CallableBody,
    captured: ScopeStack,
    binding_types: Arc<RuntimeBindingTypes>,
    /// `Some`, including `Any`, for a named function; `None` for a closure.
    result_type: Option<ValueType>,
    location: String,
    inspection: Option<crate::help::FunctionInspection>,
    captured_type_arguments: BTreeMap<String, ValueType>,
}

#[derive(Clone, Debug)]
pub(crate) struct CallableSnapshot {
    pub(crate) name: Option<String>,
    pub(crate) parameters: Vec<(String, ValueType)>,
    pub(crate) captured: ScopeStack,
    pub(crate) source: SourceFile,
    pub(crate) result_type: Option<ValueType>,
    pub(crate) location: String,
    pub(crate) origin_span: Span,
    pub(crate) captured_type_arguments: BTreeMap<String, ValueType>,
    pub(crate) type_context: crate::module::RuntimeTypeContext,
}

pub(crate) fn snapshot_callable(callable: &Arc<dyn Callable>) -> Option<CallableSnapshot> {
    let callable = (callable.as_ref() as &dyn std::any::Any).downcast_ref::<CallableValue>()?;
    Some(CallableSnapshot {
        name: callable.name.as_deref().map(str::to_owned),
        parameters: callable
            .parameters
            .iter()
            .map(|parameter| (parameter.name.to_string(), parameter.value_type.clone()))
            .collect(),
        captured: callable.captured.clone(),
        source: callable.family.source.as_ref().clone(),
        result_type: callable.result_type.clone(),
        location: callable.location.clone(),
        origin_span: callable.family.origin_span,
        captured_type_arguments: callable.captured_type_arguments.clone(),
        type_context: callable.binding_types.context.clone(),
    })
}

#[cfg(test)]
pub(crate) fn callable_contains_control_carrier(callable: &Arc<dyn Callable>) -> bool {
    callable_contains_nominal_identity(callable, crate::module::is_opaque_operational_nominal)
}

pub(crate) fn callable_contains_nominal_identity(
    callable: &Arc<dyn Callable>,
    matches: fn(&crate::module::NominalTypeId) -> bool,
) -> bool {
    (callable.as_ref() as &dyn std::any::Any)
        .downcast_ref::<CallableValue>()
        .is_some_and(|callable| {
            callable
                .captured
                .values()
                .any(|value| crate::operational::source::contains_nominal_identity(value, matches))
        })
}

pub(crate) fn callable_binding_types(
    callable: &Arc<dyn Callable>,
) -> Option<Arc<RuntimeBindingTypes>> {
    (callable.as_ref() as &dyn std::any::Any)
        .downcast_ref::<CallableValue>()
        .map(|callable| Arc::clone(&callable.binding_types))
}

pub(crate) fn retained_function_signature(
    value: &Value,
) -> Option<(&crate::module::ModuleId, &crate::module::FunctionSignature)> {
    let Value::Callable(callable) = value else {
        return None;
    };
    let callable = (callable.as_ref() as &dyn std::any::Any).downcast_ref::<CallableValue>()?;
    callable
        .binding_types
        .owned_function_signature(callable.family.source.id(), callable.family.origin_span)
}

pub(crate) fn retained_callback_shape(value: &Value) -> Option<crate::operation::CallbackShape> {
    let Value::Callable(callable) = value else {
        return None;
    };
    let callable = (callable.as_ref() as &dyn Any).downcast_ref::<CallableValue>()?;
    Some(callable.resolved_callback_shape())
}

impl CallableValue {
    fn resolved_callback_shape(&self) -> crate::operation::CallbackShape {
        let mut captured = self.captured_type_arguments.clone();
        for parameter in &self.family.type_parameters {
            captured.remove(parameter.name());
        }
        crate::operation::CallbackShape {
            action: self
                .binding_types
                .function_signature(self.family.source.id(), self.family.origin_span)
                .is_some_and(|signature| signature.kind() == crate::module::CallableKind::Action),
            generics: self.family.type_parameters.clone(),
            parameters: self
                .parameters
                .iter()
                .map(|parameter| crate::module::substitute_type(&parameter.value_type, &captured))
                .collect(),
            result: self.result_type.as_ref().map_or(ValueType::Any, |result| {
                crate::module::substitute_type(result, &captured)
            }),
        }
    }
}

pub(crate) fn restore_callable(
    snapshot: CallableSnapshot,
    work_remaining: &mut u64,
) -> Result<Arc<dyn Callable>, String> {
    let parsed = match opaal_syntax::parse_opaal(&snapshot.source) {
        opaal_syntax::ParseOutcome::Complete(script) => script,
        opaal_syntax::ParseOutcome::Incomplete(_) => {
            return Err("callable source is incomplete".to_owned());
        }
        opaal_syntax::ParseOutcome::Invalid(_) => {
            return Err("callable source is invalid".to_owned());
        }
    };
    let syntax = find_callable_body(&parsed, &snapshot)
        .ok_or_else(|| "callable definition is absent from its source".to_owned())?;
    let binding_types = snapshot.type_context.restore(
        &snapshot.source,
        &parsed,
        &snapshot.captured,
        work_remaining,
    )?;
    let signature = binding_types.function_signature(snapshot.source.id(), snapshot.origin_span);
    let parameters = syntax
        .parameters
        .iter()
        .enumerate()
        .map(|(index, parameter)| {
            let name = snapshot
                .source
                .slice(parameter.name.span())
                .map_err(|_| "invalid parameter span")?;
            let value_type = signature
                .and_then(|signature| signature.parameters().get(index))
                .map(|parameter| parameter.value_type().clone())
                .or_else(|| {
                    parameter.type_annotation.as_ref().and_then(|annotation| {
                        binding_types
                            .annotation_type(snapshot.source.id(), annotation.span)
                            .cloned()
                    })
                })
                .unwrap_or(ValueType::Any);
            Ok((name.to_owned(), value_type))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let result_type = if snapshot.name.is_some() {
        signature.map(|signature| signature.result().clone())
    } else {
        syntax.result_type.as_ref().and_then(|annotation| {
            binding_types
                .annotation_type(snapshot.source.id(), annotation.span)
                .cloned()
        })
    };
    if snapshot.parameters != parameters || snapshot.result_type != result_type {
        return Err("callable signature does not match its retained source".to_owned());
    }
    let source = Arc::new(snapshot.source);
    let inspection = snapshot.name.as_deref().and_then(|_| {
        binding_types
            .function_signature(source.id(), snapshot.origin_span)
            .cloned()
            .map(|signature| crate::help::FunctionInspection::new(signature, &source))
    });
    let type_parameters = binding_types
        .function_signature(source.id(), snapshot.origin_span)
        .map_or_else(Vec::new, |signature| signature.type_parameters().to_vec());
    let callable = CallableValue {
        name: snapshot.name.map(Arc::from),
        parameters: snapshot
            .parameters
            .into_iter()
            .zip(syntax.parameters)
            .map(|((name, value_type), parameter)| CallableParameter {
                name: Arc::from(name),
                value_type,
                pattern: Some(parameter.pattern),
            })
            .collect(),
        family: Arc::new(CallableFamily {
            source,
            origin_span: snapshot.origin_span,
            type_parameters,
            classification: AtomicU8::new(
                if parsed_action_has_declared_effects(&parsed, snapshot.origin_span) {
                    2
                } else {
                    1
                },
            ),
        }),
        body: syntax.body,
        captured: snapshot.captured,
        binding_types: Arc::new(binding_types),
        result_type: snapshot.result_type,
        location: snapshot.location,
        inspection,
        captured_type_arguments: snapshot.captured_type_arguments,
    };
    #[cfg(test)]
    RESTORED_FAMILIES.with(|families| {
        if let Some(observed) = families.borrow_mut().as_mut() {
            observed.push(Arc::downgrade(&callable.family));
        }
    });
    Ok(Arc::new(callable))
}

struct RestoredCallableSyntax {
    body: CallableBody,
    parameters: Vec<Parameter>,
    result_type: Option<opaal_syntax::TypeReference>,
}

fn find_callable_body(
    script: &Script,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    script
        .statements()
        .iter()
        .find_map(|statement| find_callable_in_statement(statement, snapshot))
}

fn find_callable_in_statement(
    statement: &Statement,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    match statement.kind() {
        StatementKind::ModuleImport(_)
        | StatementKind::ModuleMemberImport(_)
        | StatementKind::ModuleImportGroup(_)
        | StatementKind::ModuleExport(_)
        | StatementKind::NominalType(_)
        | StatementKind::VariantType(_) => None,
        StatementKind::Declaration(declaration) => {
            find_callable_in_expression(&declaration.value, snapshot)
                .or_else(|| find_callable_in_pattern_selection(&declaration.pattern, snapshot))
        }
        StatementKind::IndexedAssignment(assignment) => {
            find_callable_in_expression(&assignment.index, snapshot)
                .or_else(|| find_callable_in_expression(&assignment.value, snapshot))
        }
        StatementKind::Assignment(assignment) => {
            find_callable_in_expression(&assignment.value, snapshot)
        }
        StatementKind::Environment(EnvironmentStatement::Export { value, .. }) => {
            find_callable_in_expression(value, snapshot)
        }
        StatementKind::Environment(EnvironmentStatement::Unset { .. }) => None,
        StatementKind::Function(definition) => {
            let matches = snapshot.name.as_deref().is_some_and(|name| {
                definition.name.span() == snapshot.origin_span
                    && snapshot
                        .source
                        .slice(definition.name.span())
                        .is_ok_and(|candidate| candidate == name)
            });
            matches
                .then(|| RestoredCallableSyntax {
                    body: CallableBody::Block(definition.body.clone()),
                    parameters: definition.parameters.clone(),
                    result_type: definition.return_type.clone(),
                })
                .or_else(|| {
                    definition.parameters.iter().find_map(|parameter| {
                        find_callable_in_pattern_selection(&parameter.pattern, snapshot)
                    })
                })
                .or_else(|| find_callable_in_block(&definition.body, snapshot))
        }
        StatementKind::Action(definition) => {
            let matches = snapshot.name.as_deref().is_some_and(|name| {
                definition.name.span() == snapshot.origin_span
                    && snapshot
                        .source
                        .slice(definition.name.span())
                        .is_ok_and(|candidate| candidate == name)
            });
            matches
                .then(|| RestoredCallableSyntax {
                    body: CallableBody::Block(definition.body.clone()),
                    parameters: definition.parameters.clone(),
                    result_type: Some(definition.return_type.clone()),
                })
                .or_else(|| {
                    definition.parameters.iter().find_map(|parameter| {
                        find_callable_in_pattern_selection(&parameter.pattern, snapshot)
                    })
                })
                .or_else(|| find_callable_in_block(&definition.body, snapshot))
        }
        StatementKind::Task(_) => None,
        StatementKind::If(statement) => find_callable_in_chain(&statement.condition, snapshot)
            .or_else(|| find_callable_in_block(&statement.then_block, snapshot))
            .or_else(|| {
                statement
                    .else_branch
                    .as_ref()
                    .and_then(|branch| match branch {
                        ElseBranch::Block(block) => find_callable_in_block(block, snapshot),
                        ElseBranch::If(statement) => {
                            find_callable_in_if(statement.kind(), snapshot)
                        }
                    })
            }),
        StatementKind::While(statement) => find_callable_in_chain(&statement.condition, snapshot)
            .or_else(|| find_callable_in_block(&statement.body, snapshot)),
        StatementKind::For(statement) => find_callable_in_expression(&statement.iterable, snapshot)
            .or_else(|| find_callable_in_block(&statement.body, snapshot)),
        StatementKind::Match(statement) => find_callable_in_expression(&statement.value, snapshot)
            .or_else(|| {
                statement.arms.iter().find_map(|arm| {
                    find_callable_in_pattern_selection(&arm.pattern, snapshot)
                        .or_else(|| {
                            arm.guard
                                .as_ref()
                                .and_then(|guard| find_callable_in_expression(guard, snapshot))
                        })
                        .or_else(|| find_callable_in_block(&arm.body, snapshot))
                })
            }),
        StatementKind::Try(statement) => find_callable_in_block(&statement.try_block, snapshot)
            .or_else(|| find_callable_in_block(&statement.catch_block, snapshot)),
        StatementKind::Throw(expression) => find_callable_in_expression(expression, snapshot),
        StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
            find_callable_in_expression(expression, snapshot)
        }
        StatementKind::Control(
            ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
        ) => None,
        StatementKind::Job(job) => find_callable_in_chain(&job.chain, snapshot),
    }
}

fn find_callable_in_if(
    statement: &IfStatement,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    find_callable_in_chain(&statement.condition, snapshot)
        .or_else(|| find_callable_in_block(&statement.then_block, snapshot))
        .or_else(|| {
            statement
                .else_branch
                .as_ref()
                .and_then(|branch| match branch {
                    ElseBranch::Block(block) => find_callable_in_block(block, snapshot),
                    ElseBranch::If(statement) => find_callable_in_if(statement.kind(), snapshot),
                })
        })
}

fn find_callable_in_block(
    block: &Block,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    block
        .statements
        .iter()
        .find_map(|statement| find_callable_in_statement(statement, snapshot))
}

fn find_callable_in_chain(
    chain: &ConditionalChain,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    chain.or_terms().iter().find_map(|and_chain| {
        and_chain.and_terms().iter().find_map(|pipeline| {
            pipeline
                .stages()
                .iter()
                .find_map(|stage| match stage.kind() {
                    StageKind::Expression(expression) => {
                        find_callable_in_expression(expression, snapshot)
                    }
                    StageKind::Command(command) => {
                        find_callable_in_word(command.head.word(), snapshot).or_else(|| {
                            command.items.iter().find_map(|item| match item.kind() {
                                CommandItemKind::Word(word) => {
                                    find_callable_in_word(word, snapshot)
                                }
                                CommandItemKind::Closure(closure) => {
                                    find_callable_in_closure(closure, snapshot)
                                }
                                CommandItemKind::Redirection(redirection) => {
                                    match redirection.kind() {
                                        RedirectionKind::Input { target, .. }
                                        | RedirectionKind::File(opaal_syntax::FileRedirection {
                                            target,
                                            ..
                                        }) => find_callable_in_word(target, snapshot),
                                        RedirectionKind::Duplicate { .. }
                                        | RedirectionKind::Close { .. } => None,
                                    }
                                }
                                CommandItemKind::Spread(expression) => {
                                    find_callable_in_expression(expression, snapshot)
                                }
                            })
                        })
                    }
                })
        })
    })
}

fn find_callable_in_closure(
    closure: &Closure,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    (snapshot.name.is_none() && closure.span == snapshot.origin_span)
        .then(|| RestoredCallableSyntax {
            body: CallableBody::Expression(closure.body.clone()),
            parameters: closure.parameters.clone(),
            result_type: closure.result_type.clone(),
        })
        .or_else(|| {
            closure.parameters.iter().find_map(|parameter| {
                find_callable_in_pattern_selection(&parameter.pattern, snapshot)
            })
        })
        .or_else(|| find_callable_in_chain(&closure.body, snapshot))
}

fn find_callable_in_pattern_selection(
    pattern: &Pattern,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    opaal_syntax::value_matches_in_pattern(pattern, &|| false)
        .into_iter()
        .find_map(|expression| find_callable_in_expression(expression, snapshot))
}

fn find_callable_in_expression(
    expression: &Expression,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    match expression.kind() {
        ExpressionKind::Literal(literal) => match literal.kind() {
            LiteralKind::DoubleQuoted(parts) => parts
                .iter()
                .find_map(|part| find_callable_in_word_part(part, snapshot)),
            _ => None,
        },
        ExpressionKind::Name(_) | ExpressionKind::Builtin(_) | ExpressionKind::Qualified(_) => None,
        ExpressionKind::Tuple(tuple) => tuple
            .elements
            .iter()
            .find_map(|element| find_callable_in_expression(element, snapshot)),
        ExpressionKind::List(elements) => elements
            .iter()
            .find_map(|element| find_callable_in_expression(element.expression(), snapshot)),
        ExpressionKind::ListComprehension(comprehension) => comprehension
            .operands()
            .find_map(|operand| find_callable_in_expression(operand, snapshot)),
        ExpressionKind::Record(entries) => entries.iter().find_map(|entry| {
            let key = match &entry.key {
                RecordKey::DoubleQuoted(part) => find_callable_in_word_part(part, snapshot),
                RecordKey::Identifier(_) | RecordKey::SingleQuoted(_) => None,
            };
            key.or_else(|| find_callable_in_expression(&entry.value, snapshot))
        }),
        ExpressionKind::NominalRecord(record) => record
            .fields
            .iter()
            .find_map(|field| find_callable_in_expression(&field.value, snapshot)),
        ExpressionKind::Closure(closure) => find_callable_in_closure(closure, snapshot),
        ExpressionKind::GroupedJob(chain) => find_callable_in_chain(chain, snapshot),
        ExpressionKind::If(branch) => branch
            .arms
            .iter()
            .find_map(|arm| {
                find_callable_in_chain(&arm.condition, snapshot)
                    .or_else(|| find_callable_in_expression(&arm.value, snapshot))
            })
            .or_else(|| find_callable_in_expression(&branch.fallback, snapshot)),
        ExpressionKind::Match(selection) => {
            find_callable_in_expression(&selection.subject, snapshot).or_else(|| {
                selection.arms.iter().find_map(|arm| {
                    arm.pattern
                        .literals()
                        .find_map(|literal| match literal.kind() {
                            LiteralKind::DoubleQuoted(parts) => parts
                                .iter()
                                .find_map(|part| find_callable_in_word_part(part, snapshot)),
                            _ => None,
                        })
                        .or_else(|| {
                            arm.guard
                                .as_ref()
                                .and_then(|guard| find_callable_in_expression(guard, snapshot))
                        })
                        .or_else(|| find_callable_in_expression(&arm.value, snapshot))
                })
            })
        }
        ExpressionKind::Call(call) => {
            find_callable_in_expression(&call.callee, snapshot).or_else(|| {
                call.arguments
                    .iter()
                    .find_map(|argument| find_callable_in_expression(argument, snapshot))
            })
        }
        ExpressionKind::Index(index) => find_callable_in_expression(&index.target, snapshot)
            .or_else(|| find_callable_in_expression(&index.index, snapshot)),
        ExpressionKind::Slice(slice) => slice
            .operands()
            .find_map(|operand| find_callable_in_expression(operand, snapshot)),
        ExpressionKind::Member(member) => find_callable_in_expression(&member.target, snapshot),
        ExpressionKind::Unary(unary) => find_callable_in_expression(&unary.operand, snapshot),
        ExpressionKind::Binary(binary) => find_callable_in_expression(&binary.left, snapshot)
            .or_else(|| find_callable_in_expression(&binary.right, snapshot)),
    }
}

fn find_callable_in_word(
    word: &Word,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    word.parts()
        .iter()
        .find_map(|part| find_callable_in_word_part(part, snapshot))
}

fn find_callable_in_word_part(
    part: &WordPart,
    snapshot: &CallableSnapshot,
) -> Option<RestoredCallableSyntax> {
    match part.kind() {
        WordPartKind::DoubleQuoted(parts) => parts
            .iter()
            .find_map(|part| find_callable_in_word_part(part, snapshot)),
        WordPartKind::Interpolation(expression) => {
            find_callable_in_expression(expression, snapshot)
        }
        WordPartKind::Bare
        | WordPartKind::BareEscape
        | WordPartKind::SingleQuoted
        | WordPartKind::DoubleText
        | WordPartKind::DoubleEscape
        | WordPartKind::EscapedBrace => None,
    }
}

#[derive(Clone)]
struct CallableParameter {
    name: Arc<str>,
    value_type: ValueType,
    pattern: Option<Pattern>,
}

struct RuntimeArgument {
    value: Value,
    span: Span,
    value_type: Option<ValueType>,
}

#[derive(Clone)]
enum CallableBody {
    /// A `def` body block; its value is the last expression statement.
    Block(Block),
    /// A closure body; its value is the single expression it evaluates.
    Expression(Box<ConditionalChain>),
}

#[cfg(test)]
thread_local! {
    static CLASSIFICATION_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COLD_OBSERVER: std::cell::RefCell<Option<ColdObserver>> = const { std::cell::RefCell::new(None) };
    static RESTORED_FAMILIES: std::cell::RefCell<Option<Vec<std::sync::Weak<CallableFamily>>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
type ColdObserver = (usize, Box<dyn Fn()>);
#[cfg(test)]
fn observe_cold_classification(function: &CallableValue) {
    let identity = Arc::as_ptr(&function.family) as usize;
    COLD_OBSERVER.with(|observer| {
        if let Some((expected, callback)) = observer.borrow().as_ref()
            && *expected == identity
        {
            callback();
        }
    });
}

impl CallableValue {
    fn effect_requirement(&self) -> bool {
        // Cache source classification, never host permission. A cold race may
        // derive twice; one publication attempt lets each entrant finish without
        // waiting for another parser. The retained source makes both facts equal.
        match self.family.classification.load(Ordering::Acquire) {
            1 => false,
            2 => true,
            0 => {
                #[cfg(test)]
                observe_cold_classification(self);
                let required =
                    action_has_declared_effects(&self.family.source, self.family.origin_span);
                let encoded = if required { 2 } else { 1 };
                let _ = self.family.classification.compare_exchange(
                    0,
                    encoded,
                    Ordering::Release,
                    Ordering::Acquire,
                );
                required
            }
            _ => unreachable!("invalid private callable classification"),
        }
    }

    fn write_form(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) => write!(formatter, "<function {name} at {}>", self.location),
            None => write!(formatter, "<closure at {}>", self.location),
        }
    }
}

impl fmt::Debug for CallableValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_form(formatter)
    }
}

impl Callable for CallableValue {
    fn family(&self) -> &'static str {
        if self.name.is_some() {
            "function"
        } else {
            "closure"
        }
    }

    fn display(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_form(formatter)
    }

    fn inspection(&self) -> Option<&crate::help::FunctionInspection> {
        self.inspection.as_ref()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn loop_pattern_is_supported(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(_) | Pattern::Wildcard(_) => true,
        Pattern::Tuple(tuple) => {
            tuple.elements.len() >= 2 && tuple.elements.iter().all(loop_pattern_is_supported)
        }
        Pattern::Literal(_)
        | Pattern::List(_)
        | Pattern::NominalRecord(_)
        | Pattern::Variant(_) => false,
    }
}

fn loop_index(position: u64) -> Result<i64, RuntimeErrorKind> {
    i64::try_from(position).map_err(|_| RuntimeErrorKind::LoopIndexOverflow)
}

/// Decodes one validated double-quoted escape token (`\X` or `\u{H...}`).
///
/// A `Complete` parse guarantees the token is one of the ratified double-quote
/// escapes, so malformed spellings are unreachable and decode defensively to the
/// raw scalar rather than panicking.
fn decode_double_escape(raw: &str) -> String {
    let body = &raw[1..]; // the scalar(s) after the leading backslash
    let marker = body.chars().next().expect("an escape has a body");
    match marker {
        '\\' => "\\".to_owned(),
        '"' => "\"".to_owned(),
        'n' => "\n".to_owned(),
        'r' => "\r".to_owned(),
        't' => "\t".to_owned(),
        '0' => "\0".to_owned(),
        'u' => {
            let hex = body
                .trim_start_matches('u')
                .trim_start_matches('{')
                .trim_end_matches('}');
            u32::from_str_radix(hex, 16)
                .ok()
                .and_then(char::from_u32)
                .map_or_else(|| body.to_owned(), |scalar| scalar.to_string())
        }
        _ => body.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    mod callable_classification;
    mod indexed_list_replacement;
    mod numeric_operations;
    mod random_operations;
    mod slices;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use opaal_platform::{DirectoryEntry, DirectoryEntryKind, DirectoryReadError};
    use opaal_syntax::{ParseOutcome, SourceId, parse_opaal};

    use super::*;

    #[test]
    fn match_checks_the_retained_domain_before_attempting_any_arm() {
        let source = Arc::new(SourceFile::new(
            SourceId::new(0),
            "match-domain.opaal",
            "let input: Bool = true\nlet selected = match input { true => { 1 }; false => { 2 } }",
        ));
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("expected a complete match expression");
        };
        let StatementKind::Declaration(declaration) = script.statements()[1].kind() else {
            panic!("expected a binding with a match expression");
        };
        let selection = &declaration.value;
        let types = RuntimeBindingTypes::analyze_repl_source(
            &source,
            &script,
            &crate::module::ModuleAliasRegistry::default(),
        )
        .unwrap();
        assert_eq!(
            types.match_domain(selection.span()),
            Some(&MatchDomain::Bool)
        );

        let mut environment = Environment::new();
        let mut host = PureEvaluationHost {
            environment: &mut environment,
            policy: EvaluationPolicy::PureOpaal,
        };
        let mut budget = ResourceBudget::steps(2);
        let mut evaluator = Evaluator {
            source: Arc::clone(&source),
            binding_types: Arc::new(types),
            current_result_type: None,
            current_type_arguments: BTreeMap::new(),
            budgeted_callback: false,
            standard_effects: None,
            cancel: CancellationToken::never(),
            budget: &mut budget,
            host: &mut host,
        };
        let mut scope = ScopeStack::new();
        scope
            .declare("input", BindingMutability::Immutable, &Value::Int(7))
            .unwrap();
        let original = scope.clone();
        let Err(Abort::Error(error)) = evaluator.expression(selection, &mut scope) else {
            panic!("an invalid subject should fail before the first arm charge");
        };
        assert!(matches!(
            error.kind(),
            RuntimeErrorKind::MatchSubjectTypeMismatch { .. }
        ));
        assert_eq!(source.slice(error.span()).unwrap(), "input");
        assert_eq!(scope, original);

        let mut budget = ResourceBudget::unlimited();
        evaluator.budget = &mut budget;
        evaluator.binding_types = Arc::new(RuntimeBindingTypes::default());
        let Err(Abort::Error(error)) = evaluator.expression(selection, &mut scope) else {
            panic!("unchecked matching should report that no arm matched");
        };
        assert_eq!(error.kind(), &RuntimeErrorKind::NoMatchingArm);
        assert_eq!(source.slice(error.span()).unwrap(), "input");
        assert_eq!(scope, original);
    }

    #[test]
    fn callable_from_a_match_arm_restores_its_original_capture() {
        let text = "(match [@int(7)] { [item] => { {|| -> Int item} }; _ => { {|| -> Int 0} } })";
        let source = Arc::new(SourceFile::new(
            SourceId::new(0),
            "match-callable.opaal",
            text,
        ));
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("expected a complete match expression");
        };
        let mut scope = ScopeStack::new();
        let types = RuntimeBindingTypes::analyze_repl_source(
            &source,
            &script,
            &crate::module::ModuleAliasRegistry::default(),
        )
        .unwrap();
        let Completion::Value(callable) = evaluate_in_environment_owned_with_binding_types(
            &script,
            Arc::clone(&source),
            &mut scope,
            &mut Environment::new(),
            &EvalLimits::default(),
            Arc::new(types),
        )
        .unwrap() else {
            panic!("expected a selected callable");
        };
        assert!(scope.get("item").is_none());
        scope
            .declare("selected", BindingMutability::Immutable, &callable)
            .unwrap();
        let wire = crate::capsule::encode_background_capsule(
            "match-callable.opaal",
            text,
            Path::new("/fixture"),
            &Environment::new(),
            None,
            &scope,
            crate::plan::SessionOptions::default(),
        )
        .unwrap();
        let decoded = crate::capsule::decode_background_capsule(&wire).unwrap();
        assert!(matches!(
            apply_callable(
                decoded.scope().get("selected").unwrap(),
                &[],
                &source,
                script.span(),
                &mut Environment::new(),
                &EvalLimits::default(),
            )
            .unwrap(),
            Completion::Value(Value::Int(7))
        ));
    }

    #[test]
    fn indexed_loop_checks_the_first_out_of_range_position() {
        let last = i64::MAX as u64;
        assert_eq!(loop_index(last), Ok(i64::MAX));
        assert_eq!(
            loop_index(last + 1),
            Err(RuntimeErrorKind::LoopIndexOverflow)
        );
    }

    struct DirectoryHost {
        environment: Environment,
        advances: Arc<AtomicUsize>,
    }

    impl EvaluationHost for DirectoryHost {
        fn environment(&mut self) -> &mut Environment {
            &mut self.environment
        }

        fn current_status(&self) -> Option<&Status> {
            None
        }

        fn policy(&self) -> EvaluationPolicy {
            EvaluationPolicy::General
        }

        fn read_directory(
            &mut self,
            _path: &Path,
        ) -> Result<Box<dyn DirectoryStream>, RuntimeErrorKind> {
            Ok(Box::new(CountingDirectoryStream {
                entries: vec![
                    DirectoryEntry::new("a.opaal".into(), DirectoryEntryKind::File, Some(0)),
                    DirectoryEntry::new("b.opaal".into(), DirectoryEntryKind::File, Some(0)),
                ]
                .into_iter(),
                advances: Arc::clone(&self.advances),
            }))
        }

        fn execute_chain(
            &mut self,
            _chain: &ConditionalChain,
            _scope: &mut ScopeStack,
            _context: EvaluationContext,
        ) -> Result<Status, Abort> {
            unreachable!("glob tests do not execute commands")
        }
    }

    struct StoppedHost {
        environment: Environment,
    }

    #[derive(Default)]
    struct AmbientRouteCalls {
        directory: AtomicUsize,
        operational: AtomicUsize,
        action: AtomicUsize,
    }

    struct AmbientRouteHost {
        environment: Environment,
        calls: Arc<AmbientRouteCalls>,
    }

    impl EvaluationHost for AmbientRouteHost {
        fn environment(&mut self) -> &mut Environment {
            &mut self.environment
        }

        fn current_status(&self) -> Option<&Status> {
            None
        }

        fn policy(&self) -> EvaluationPolicy {
            EvaluationPolicy::AmbientProcess
        }

        fn invoke_operational(
            &mut self,
            _module: &ModuleId,
            _operation: &str,
            _arguments: Vec<Value>,
            _budget: &mut ResourceBudget,
            _cancel: CancellationToken,
        ) -> Option<Result<Value, OperationalModuleError>> {
            self.calls.operational.fetch_add(1, Ordering::Relaxed);
            None
        }

        fn action_start(
            &mut self,
            _action: &ActionId,
        ) -> Option<Result<(), OperationalModuleError>> {
            self.calls.action.fetch_add(1, Ordering::Relaxed);
            None
        }

        fn read_directory(
            &mut self,
            _path: &Path,
        ) -> Result<Box<dyn DirectoryStream>, RuntimeErrorKind> {
            self.calls.directory.fetch_add(1, Ordering::Relaxed);
            Err(RuntimeErrorKind::ExecutionUnsupported)
        }

        fn execute_chain(
            &mut self,
            chain: &ConditionalChain,
            _scope: &mut ScopeStack,
            _context: EvaluationContext,
        ) -> Result<Status, Abort> {
            Err(Abort::Refused(Refusal::new(
                RefusalReason::Unsupported,
                "process execution",
                chain.span(),
            )))
        }
    }

    impl EvaluationHost for StoppedHost {
        fn environment(&mut self) -> &mut Environment {
            &mut self.environment
        }

        fn current_status(&self) -> Option<&Status> {
            None
        }

        fn policy(&self) -> EvaluationPolicy {
            EvaluationPolicy::General
        }

        fn resolves_bare_commands(&self) -> bool {
            true
        }

        fn read_directory(
            &mut self,
            _path: &Path,
        ) -> Result<Box<dyn DirectoryStream>, RuntimeErrorKind> {
            unreachable!("stopped control test does not read directories")
        }

        fn execute_chain(
            &mut self,
            _chain: &ConditionalChain,
            _scope: &mut ScopeStack,
            _context: EvaluationContext,
        ) -> Result<Status, Abort> {
            Err(Abort::Stopped(
                crate::job::JobId::new(1).expect("test job identity is nonzero"),
            ))
        }
    }

    #[derive(Debug)]
    struct CountingDirectoryStream {
        entries: std::vec::IntoIter<DirectoryEntry>,
        advances: Arc<AtomicUsize>,
    }

    impl DirectoryStream for CountingDirectoryStream {
        fn next_entry(&mut self) -> Result<Option<DirectoryEntry>, DirectoryReadError> {
            self.advances.fetch_add(1, Ordering::SeqCst);
            Ok(self.entries.next())
        }
    }

    fn evaluate_glob(
        limits: &EvalLimits,
        advances: Arc<AtomicUsize>,
    ) -> Result<HostedEvaluationOutcome, HostedEvaluationFailure> {
        let source = Arc::new(SourceFile::new(
            SourceId::new(1),
            "glob.opaal",
            "@glob('*.opaal')",
        ));
        let script = match parse_opaal(&source) {
            ParseOutcome::Complete(script) => script,
            other => panic!("glob fixture did not parse: {other:?}"),
        };
        let mut scope = ScopeStack::new();
        let mut host = DirectoryHost {
            environment: Environment::new(),
            advances,
        };
        evaluate_with_host(
            &script,
            source,
            &mut scope,
            limits,
            Arc::new(RuntimeBindingTypes::default()),
            &mut host,
        )
    }

    fn evaluate_ambient_routes(
        text: &str,
    ) -> (
        Result<HostedEvaluationOutcome, HostedEvaluationFailure>,
        Arc<AmbientRouteCalls>,
    ) {
        let source = Arc::new(SourceFile::new(
            SourceId::new(1),
            "ambient-routes.opaal",
            text,
        ));
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("ambient route fixture must parse: {text:?}");
        };
        let binding_types = RuntimeBindingTypes::analyze_repl_source(
            &source,
            &script,
            &crate::module::ModuleAliasRegistry::default(),
        )
        .unwrap_or_else(|diagnostic| panic!("ambient route fixture must analyze: {diagnostic:?}"));
        let calls = Arc::new(AmbientRouteCalls::default());
        let mut host = AmbientRouteHost {
            environment: Environment::new(),
            calls: Arc::clone(&calls),
        };
        let outcome = evaluate_with_host(
            &script,
            source,
            &mut ScopeStack::new(),
            &EvalLimits::ambient_process(CancellationToken::never(), ResourceBudget::unlimited()),
            Arc::new(binding_types),
            &mut host,
        );
        (outcome, calls)
    }

    #[test]
    fn ambient_process_policy_propagates_into_lazy_transform_closures() {
        let source = SourceFile::new(
            SourceId::new(1),
            "ambient-closure.opaal",
            "{|value| @env('OPAAL_POLICY_SECRET')}",
        );
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("ambient closure fixture must parse");
        };
        let callable = evaluate(&script, &source, &mut ScopeStack::new())
            .expect("closure construction is effect free");
        let mut environment = Environment::from_snapshot([("OPAAL_POLICY_SECRET", "not-readable")]);
        let error = apply_callable(
            &callable,
            &[Value::Null],
            &source,
            script.span(),
            &mut environment,
            &EvalLimits::ambient_process(CancellationToken::never(), ResourceBudget::unlimited()),
        )
        .expect_err("an ambient transform closure must not read the environment");

        assert_eq!(
            error.kind(),
            &RuntimeErrorKind::PolicyRefused {
                reason: RefusalReason::Unsupported,
                operation: "environment read",
            }
        );
    }

    #[test]
    fn ambient_process_policy_structurally_refuses_commands_in_lazy_transform_closures() {
        let source = SourceFile::new(
            SourceId::new(1),
            "ambient-command-closure.opaal",
            "{|value| open file}",
        );
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("ambient command closure fixture must parse");
        };
        let callable = evaluate(&script, &source, &mut ScopeStack::new())
            .expect("closure construction is effect free");
        let error = apply_callable(
            &callable,
            &[Value::Null],
            &source,
            script.span(),
            &mut Environment::new(),
            &EvalLimits::ambient_process(CancellationToken::never(), ResourceBudget::unlimited()),
        )
        .expect_err("an ambient transform closure must refuse nested commands");

        assert_eq!(
            error.kind(),
            &RuntimeErrorKind::PolicyRefused {
                reason: RefusalReason::Unsupported,
                operation: "process execution",
            }
        );
    }

    #[test]
    fn ambient_process_policy_refuses_nested_host_routes_before_their_boundaries() {
        for (source, operation) in [
            (
                "let read = {|value| @glob('*')}\nread(null)\n",
                "filesystem read",
            ),
            (
                "import std::time as time\nlet run = {|value| time::wall_now()}\nrun(null)\n",
                "operational standard module",
            ),
            (
                "action effect() -> String { effects { clock.wall, }  return 'done' }\nlet run = {|value| effect()}\nrun(null)\n",
                "effectful action execution",
            ),
        ] {
            let (outcome, calls) = evaluate_ambient_routes(source);
            assert!(
                matches!(
                    outcome,
                    Ok(HostedEvaluationOutcome::Refused(refusal))
                        if refusal.reason() == RefusalReason::Unsupported
                            && refusal.operation() == operation
                ),
                "unexpected outcome for {source:?}",
            );
            assert_eq!(
                calls.directory.load(Ordering::Relaxed),
                0,
                "{source:?} reached directory access"
            );
            assert_eq!(
                calls.operational.load(Ordering::Relaxed),
                0,
                "{source:?} reached an operational adapter"
            );
            assert_eq!(
                calls.action.load(Ordering::Relaxed),
                0,
                "{source:?} reached action execution"
            );
        }
    }

    #[test]
    fn glob_cancellation_aborts_mid_walk_without_returning_a_partial_list() {
        let checks = Arc::new(AtomicUsize::new(0));
        let token_checks = Arc::clone(&checks);
        let token =
            CancellationToken::from_fn(move || token_checks.fetch_add(1, Ordering::SeqCst) >= 3);
        let advances = Arc::new(AtomicUsize::new(0));
        let limits = EvalLimits::new(token, ResourceBudget::unlimited());

        assert!(matches!(
            evaluate_glob(&limits, Arc::clone(&advances)),
            Ok(HostedEvaluationOutcome::Cancelled(_))
        ));
        assert_eq!(advances.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stopped_job_control_bypasses_language_catch() {
        let source = Arc::new(SourceFile::new(
            SourceId::new(1),
            "stopped.opaal",
            "try { pwd } catch error { throw \"caught\" }",
        ));
        let script = match parse_opaal(&source) {
            ParseOutcome::Complete(script) => script,
            other => panic!("stopped fixture did not parse: {other:?}"),
        };
        let mut scope = ScopeStack::new();
        let mut host = StoppedHost {
            environment: Environment::new(),
        };

        let outcome = evaluate_with_host(
            &script,
            source,
            &mut scope,
            &EvalLimits::default(),
            Arc::new(RuntimeBindingTypes::default()),
            &mut host,
        )
        .unwrap_or_else(|_| panic!("stopped control must not become a runtime failure"));
        assert!(matches!(outcome, HostedEvaluationOutcome::Stopped(job) if job.get() == 1));
    }

    #[test]
    fn glob_charges_each_walk_step_to_the_evaluation_budget() {
        let advances = Arc::new(AtomicUsize::new(0));
        let limits = EvalLimits::new(CancellationToken::never(), ResourceBudget::steps(5));

        assert!(matches!(
            evaluate_glob(&limits, Arc::clone(&advances)),
            Err(HostedEvaluationFailure::Runtime(error))
                if matches!(error.kind(), RuntimeErrorKind::ResourceBudgetExceeded)
        ));
        assert_eq!(advances.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn glob_entry_limit_fails_before_a_partial_batch_can_escape() {
        let source = Arc::new(SourceFile::new(
            SourceId::new(1),
            "glob.opaal",
            "@glob('*')",
        ));
        let span = source.span(0..source.text().len()).unwrap();
        let advances = Arc::new(AtomicUsize::new(0));
        let mut host = DirectoryHost {
            environment: Environment::new(),
            advances: Arc::clone(&advances),
        };
        let mut budget = ResourceBudget::unlimited();
        let mut evaluator = Evaluator {
            source,
            binding_types: Arc::new(RuntimeBindingTypes::default()),
            current_result_type: None,
            current_type_arguments: BTreeMap::new(),
            budgeted_callback: false,
            standard_effects: None,
            cancel: CancellationToken::never(),
            budget: &mut budget,
            host: &mut host,
        };

        assert!(matches!(
            evaluator.glob_directory(Path::new("."), span, 1),
            Err(Abort::Error(error))
                if matches!(
                    error.kind(),
                    RuntimeErrorKind::GlobLimitExceeded {
                        limit: DEFAULT_GLOB_ENTRY_LIMIT
                    }
                )
        ));
        assert_eq!(advances.load(Ordering::SeqCst), 2);
    }
}
