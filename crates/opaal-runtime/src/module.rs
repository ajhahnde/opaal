//! Canonical module identity and import-graph analysis.
//!
//! This module is deliberately host-free. A caller injects path
//! canonicalization through [`ModuleCanonicalizer`], while the resolver records
//! the original request and source span alongside the canonical target. The
//! graph uses only canonical identities, rejects cycles before mutation, and
//! exposes structured diagnostics for checker, editor, and protocol clients.
//!
//! Static import syntax and injected recursive source loading build on this
//! graph. Program construction also resolves explicit exports/imports and every
//! lexical read without execution. Frontend wiring and execution remain
//! separate layers.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use opaal_syntax::{
    BinaryOperator, Block, Closure, CommandHeadKind, CommandItemKind, ConditionalChain,
    ControlTransfer, ControlledParseOutcome, Diagnostic, ElseBranch, Expression, ExpressionKind,
    Identifier, ListItem, LiteralKind, MatchArm, ParseOutcome, Pattern, Pipeline, RecordKey,
    RedirectionKind, Script, Severity, SourceFile, SourceId, Span, StageKind, Statement,
    StatementKind, TypeConstraint, TypeReference, TypeReferenceKind, UnaryOperator, Word, WordPart,
    WordPartKind, parse_opaal_with_control, render_diagnostic_sources,
};
use sha2::{Digest, Sha256};

use crate::Value;
use crate::builtin::standard_registry;
use crate::carrier::{
    CarrierBridge, PipelineCarrierFault, StageCarrierContract, analyze_pipeline_carriers,
};
use crate::command::{
    Carrier, CommandArgumentFault, CommandArgumentFaultKind, CommandArgumentInput,
    CommandClassification, CommandLifecycle, CommandOutput, CommandRegistry, CommandSignature,
};
use crate::documentation::Documentation;
use crate::intrinsic::{Builtin, ExpressionIntrinsic};
use crate::numeric_literal::NumericLiteral;
use crate::operation::{
    OperationDescriptor, OperationInputType, StandardOperation, standard_operation,
    standard_operations,
};

/// Host-free cooperative cancellation for static source analysis.
#[derive(Clone)]
pub struct AnalysisControl {
    is_cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    cancelled: Arc<AtomicBool>,
    budget: Option<Arc<Mutex<AnalysisBudget>>>,
}

impl AnalysisControl {
    /// A control that preserves legacy checker and execution analysis behavior.
    #[must_use]
    pub fn never() -> Self {
        Self::cooperative(|| false)
    }

    /// Creates a control backed by a thread-safe cancellation predicate.
    ///
    /// The predicate must remain `true` after it first requests cancellation.
    #[must_use]
    pub fn cooperative(predicate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            is_cancelled: Arc::new(predicate),
            cancelled: Arc::new(AtomicBool::new(false)),
            budget: None,
        }
    }

    /// Whether the current analysis should stop at its next polling boundary.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return true;
        }
        if (self.is_cancelled)() {
            self.cancelled.store(true, Ordering::Release);
            return true;
        }
        !self.charge(AnalysisLimitKind::WorkUnits, 1)
    }

    pub(crate) fn for_run(&self, limits: AnalysisLimits) -> Self {
        Self {
            is_cancelled: Arc::clone(&self.is_cancelled),
            cancelled: Arc::clone(&self.cancelled),
            budget: Some(Arc::new(Mutex::new(AnalysisBudget::new(limits)))),
        }
    }

    fn charge(&self, kind: AnalysisLimitKind, amount: u64) -> bool {
        self.budget.as_ref().is_none_or(|budget| {
            budget
                .lock()
                .expect("analysis budget state must not be poisoned")
                .charge(kind, amount)
        })
    }

    fn observe(&self, kind: AnalysisLimitKind, value: u64) -> bool {
        self.budget.as_ref().is_none_or(|budget| {
            budget
                .lock()
                .expect("analysis budget state must not be poisoned")
                .observe(kind, value)
        })
    }

    fn remaining(&self, kind: AnalysisLimitKind) -> Option<u64> {
        self.budget.as_ref().and_then(|budget| {
            budget
                .lock()
                .expect("analysis budget state must not be poisoned")
                .remaining(kind)
        })
    }

    fn limit_exceeded(&self) -> Option<AnalysisLimitExceeded> {
        self.budget.as_ref().and_then(|budget| {
            budget
                .lock()
                .expect("analysis budget state must not be poisoned")
                .exceeded
        })
    }

    fn usage(&self) -> AnalysisUsage {
        self.budget
            .as_ref()
            .map_or_else(AnalysisUsage::default, |budget| {
                budget
                    .lock()
                    .expect("analysis budget state must not be poisoned")
                    .usage()
            })
    }
}

/// One deterministic resource dimension charged by OPAAL analysis.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AnalysisLimitKind {
    SourceBytes,
    Modules,
    ModuleDepth,
    AstNodes,
    TypeDepth,
    GenericInstantiations,
    OverloadCandidates,
    Diagnostics,
    WorkUnits,
}

impl AnalysisLimitKind {
    const COUNT: usize = 9;

    const fn index(self) -> usize {
        match self {
            Self::SourceBytes => 0,
            Self::Modules => 1,
            Self::ModuleDepth => 2,
            Self::AstNodes => 3,
            Self::TypeDepth => 4,
            Self::GenericInstantiations => 5,
            Self::OverloadCandidates => 6,
            Self::Diagnostics => 7,
            Self::WorkUnits => 8,
        }
    }

    /// Stable machine-readable name for this measurement unit.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SourceBytes => "source-bytes",
            Self::Modules => "modules",
            Self::ModuleDepth => "module-depth",
            Self::AstNodes => "ast-nodes",
            Self::TypeDepth => "type-depth",
            Self::GenericInstantiations => "generic-instantiations",
            Self::OverloadCandidates => "overload-candidates",
            Self::Diagnostics => "diagnostics",
            Self::WorkUnits => "work-units",
        }
    }
}

/// Exact configured ceilings for one OPAAL root-closure analysis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnalysisLimits {
    limits: [Option<u64>; AnalysisLimitKind::COUNT],
}

/// Exact deterministic counters consumed by one complete analysis.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnalysisUsage {
    used: [u64; AnalysisLimitKind::COUNT],
}

impl AnalysisUsage {
    /// The consumed count for one measurement dimension.
    #[must_use]
    pub const fn get(self, kind: AnalysisLimitKind) -> u64 {
        self.used[kind.index()]
    }
}

impl AnalysisLimits {
    /// Default OPAAL analysis ceilings. These are semantic counters, never clocks.
    pub const OPAAL: Self = Self {
        limits: [
            Some(8 * 1024 * 1024),
            Some(256),
            Some(64),
            Some(1_000_000),
            Some(64),
            Some(100_000),
            Some(100_000),
            Some(1_024),
            Some(5_000_000),
        ],
    };

    /// No resource ceilings, retained only for low-level tests.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            limits: [None; AnalysisLimitKind::COUNT],
        }
    }

    /// Replaces one measurement ceiling while retaining every other setting.
    #[must_use]
    pub const fn with_limit(mut self, kind: AnalysisLimitKind, limit: u64) -> Self {
        self.limits[kind.index()] = Some(limit);
        self
    }

    /// The configured ceiling for one dimension, or `None` when unlimited.
    #[must_use]
    pub const fn limit(self, kind: AnalysisLimitKind) -> Option<u64> {
        self.limits[kind.index()]
    }
}

impl Default for AnalysisLimits {
    fn default() -> Self {
        Self::OPAAL
    }
}

/// A deterministic analysis refusal at the first charge beyond one ceiling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnalysisLimitExceeded {
    kind: AnalysisLimitKind,
    limit: u64,
}

impl AnalysisLimitExceeded {
    /// The exhausted measurement dimension.
    #[must_use]
    pub const fn kind(self) -> AnalysisLimitKind {
        self.kind
    }

    /// The exact inclusive ceiling that was exceeded.
    #[must_use]
    pub const fn limit(self) -> u64 {
        self.limit
    }
}

impl fmt::Display for AnalysisLimitExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "OPAAL analysis exceeded the {} limit of {}",
            self.kind.name(),
            self.limit
        )
    }
}

#[derive(Debug)]
struct AnalysisBudget {
    limits: AnalysisLimits,
    used: [u64; AnalysisLimitKind::COUNT],
    exceeded: Option<AnalysisLimitExceeded>,
}

impl AnalysisBudget {
    const fn new(limits: AnalysisLimits) -> Self {
        Self {
            limits,
            used: [0; AnalysisLimitKind::COUNT],
            exceeded: None,
        }
    }

    fn charge(&mut self, kind: AnalysisLimitKind, amount: u64) -> bool {
        if self.exceeded.is_some() {
            return false;
        }
        let index = kind.index();
        let Some(limit) = self.limits.limit(kind) else {
            self.used[index] = self.used[index].saturating_add(amount);
            return true;
        };
        let Some(next) = self.used[index].checked_add(amount) else {
            self.exceeded = Some(AnalysisLimitExceeded { kind, limit });
            return false;
        };
        if next > limit {
            self.exceeded = Some(AnalysisLimitExceeded { kind, limit });
            return false;
        }
        self.used[index] = next;
        true
    }

    fn observe(&mut self, kind: AnalysisLimitKind, value: u64) -> bool {
        if self.exceeded.is_some() {
            return false;
        }
        let Some(limit) = self.limits.limit(kind) else {
            self.used[kind.index()] = self.used[kind.index()].max(value);
            return true;
        };
        if value > limit {
            self.exceeded = Some(AnalysisLimitExceeded { kind, limit });
            return false;
        }
        self.used[kind.index()] = self.used[kind.index()].max(value);
        true
    }

    fn remaining(&self, kind: AnalysisLimitKind) -> Option<u64> {
        self.limits
            .limit(kind)
            .map(|limit| limit.saturating_sub(self.used[kind.index()]))
    }

    const fn usage(&self) -> AnalysisUsage {
        AnalysisUsage { used: self.used }
    }
}

/// The sole host capability needed to turn a candidate source path into its
/// unique module path.
///
/// Implementations must resolve relative components and filesystem aliases,
/// including symbolic links where the target supports them, and return an
/// absolute path. The runtime never accesses the filesystem directly.
pub trait ModuleCanonicalizer {
    /// Returns the unique absolute identity for `candidate`.
    fn canonicalize(&self, candidate: &Path) -> Result<PathBuf, ModulePathError>;
}

/// A host-independent failure reported by a [`ModuleCanonicalizer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModulePathError {
    message: String,
}

impl ModulePathError {
    /// Creates a canonicalization failure with a human-readable cause.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The canonicalizer's explanation.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ModulePathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModulePathError {}

/// The injected capability for reading one already canonical source module.
///
/// Implementations may use a host filesystem or another target-appropriate
/// source store. The runtime receives owned bytes and performs UTF-8 decoding
/// and parsing itself.
pub trait ModuleSourceLoader {
    /// Reads all source bytes for `module`.
    fn load(&self, module: &ModuleId) -> Result<Vec<u8>, ModuleSourceError>;

    /// Reads at most `maximum` bytes for a resource-bounded analysis.
    ///
    /// Host adapters should stop reading at this boundary. The default keeps
    /// compatibility with injected in-memory loaders while ensuring callers
    /// never retain more than the requested amount.
    fn load_bounded(
        &self,
        module: &ModuleId,
        maximum: usize,
    ) -> Result<Vec<u8>, ModuleSourceError> {
        let mut bytes = self.load(module)?;
        bytes.truncate(maximum);
        Ok(bytes)
    }
}

/// A host-independent source read failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleSourceError {
    message: String,
}

impl ModuleSourceError {
    /// Creates a source read failure with a human-readable cause.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The source loader's explanation.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ModuleSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModuleSourceError {}

/// One canonical local or compiled-standard OPAAL module identity.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ModuleId {
    path: PathBuf,
    origin: ModuleOrigin,
}

/// The closed module-origin set admitted by OPAAL.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ModuleOrigin {
    /// A source module resolved by the injected native-path canonicalizer.
    Local,
    /// A compiled descriptor in the standard namespace.
    Standard { namespace: String, module: String },
}

impl ModuleId {
    pub(crate) fn interactive() -> Self {
        Self {
            path: PathBuf::from("<interactive>"),
            origin: ModuleOrigin::Local,
        }
    }

    pub(crate) fn local(path: PathBuf) -> Self {
        Self {
            path,
            origin: ModuleOrigin::Local,
        }
    }

    /// The canonical native path for a local module, or `std::name` identity
    /// spelling for a compiled standard module.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The canonical provenance class retained by this identity.
    #[must_use]
    pub const fn origin(&self) -> &ModuleOrigin {
        &self.origin
    }

    pub(crate) fn standard(namespace: &str, module: &str) -> Self {
        Self {
            path: PathBuf::from(format!("{namespace}::{module}")),
            origin: ModuleOrigin::Standard {
                namespace: namespace.to_owned(),
                module: module.to_owned(),
            },
        }
    }
}

/// One explicit import after its requested path has been resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleImport {
    importer: ModuleId,
    requested: PathBuf,
    target: ModuleId,
    span: Span,
}

impl ModuleImport {
    /// The canonical module containing the import.
    #[must_use]
    pub const fn importer(&self) -> &ModuleId {
        &self.importer
    }

    /// The path spelling requested by the source.
    #[must_use]
    pub fn requested(&self) -> &Path {
        &self.requested
    }

    /// The canonical target identity.
    #[must_use]
    pub const fn target(&self) -> &ModuleId {
        &self.target
    }

    /// The source range containing the requested path.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// Resolves root and imported module paths through one injected canonicalizer.
pub struct ModuleResolver<'a> {
    canonicalizer: &'a dyn ModuleCanonicalizer,
}

impl<'a> ModuleResolver<'a> {
    /// Creates a resolver over `canonicalizer`.
    #[must_use]
    pub const fn new(canonicalizer: &'a dyn ModuleCanonicalizer) -> Self {
        Self { canonicalizer }
    }

    /// Resolves a root source path without an importing source span.
    pub fn resolve_root(&self, requested: &Path) -> Result<ModuleId, ModuleResolutionError> {
        self.resolve_candidate(None, requested, requested, None)
    }

    /// Resolves `requested` relative to the importing module's directory.
    ///
    /// An absolute request remains absolute. The import span is retained for
    /// diagnostics even when multiple spellings resolve to the same target.
    pub fn resolve_import(
        &self,
        importer: &ModuleId,
        requested: &Path,
        span: Span,
    ) -> Result<ModuleImport, ModuleResolutionError> {
        let candidate = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            importer
                .path()
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .join(requested)
        };
        let candidate = candidate.components().collect::<PathBuf>();
        let target =
            self.resolve_candidate(Some(importer.clone()), requested, &candidate, Some(span))?;

        Ok(ModuleImport {
            importer: importer.clone(),
            requested: requested.to_path_buf(),
            target,
            span,
        })
    }

    fn resolve_candidate(
        &self,
        importer: Option<ModuleId>,
        requested: &Path,
        candidate: &Path,
        span: Option<Span>,
    ) -> Result<ModuleId, ModuleResolutionError> {
        let canonical = self
            .canonicalizer
            .canonicalize(candidate)
            .map_err(|cause| ModuleResolutionError {
                context: Box::new(ModuleResolutionContext {
                    importer: importer.clone(),
                    requested: requested.to_path_buf(),
                    candidate: candidate.to_path_buf(),
                    span,
                }),
                cause,
            })?;

        if !canonical.is_absolute() {
            return Err(ModuleResolutionError {
                context: Box::new(ModuleResolutionContext {
                    importer,
                    requested: requested.to_path_buf(),
                    candidate: candidate.to_path_buf(),
                    span,
                }),
                cause: ModulePathError::new("canonicalizer returned a non-absolute path"),
            });
        }

        Ok(ModuleId {
            path: canonical,
            origin: ModuleOrigin::Local,
        })
    }
}

/// A failed root or import path resolution with all original context retained.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleResolutionError {
    context: Box<ModuleResolutionContext>,
    cause: ModulePathError,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ModuleResolutionContext {
    importer: Option<ModuleId>,
    requested: PathBuf,
    candidate: PathBuf,
    span: Option<Span>,
}

impl ModuleResolutionError {
    /// The importing module, or `None` when resolving a root.
    #[must_use]
    pub const fn importer(&self) -> Option<&ModuleId> {
        self.context.importer.as_ref()
    }

    /// The path spelling supplied by the caller or source.
    #[must_use]
    pub fn requested(&self) -> &Path {
        &self.context.requested
    }

    /// The path sent to the canonicalizer after relative joining.
    #[must_use]
    pub fn candidate(&self) -> &Path {
        &self.context.candidate
    }

    /// The import request span, absent only for a root request.
    #[must_use]
    pub const fn span(&self) -> Option<Span> {
        self.context.span
    }

    /// The canonicalizer's failure.
    #[must_use]
    pub const fn cause(&self) -> &ModulePathError {
        &self.cause
    }

    /// Builds a source-anchored diagnostic for an import request.
    ///
    /// Root resolution has no source span and therefore returns `None`.
    #[must_use]
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        let span = self.context.span?;
        Some(
            Diagnostic::new(Severity::Error, "MOD001", self.to_string())
                .with_primary(span, "this module path could not be resolved"),
        )
    }
}

impl fmt::Display for ModuleResolutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.context.importer {
            Some(importer) => write!(
                formatter,
                "cannot resolve module `{}` imported by `{}`: {}",
                self.context.requested.display(),
                importer.path().display(),
                self.cause
            ),
            None => write!(
                formatter,
                "cannot resolve root module `{}`: {}",
                self.context.requested.display(),
                self.cause
            ),
        }
    }
}

impl std::error::Error for ModuleResolutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// One canonical module's source and parsed syntax.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisteredModuleSource {
    module: ModuleId,
    source: SourceFile,
    script: Script,
    value_selection_spans: Vec<Span>,
    comprehension_spans: Vec<Span>,
    slice_spans: Vec<Span>,
}

impl RegisteredModuleSource {
    /// The canonical module identity.
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        &self.module
    }

    /// The stable source file assigned during traversal.
    #[must_use]
    pub const fn source(&self) -> &SourceFile {
        &self.source
    }

    /// The complete parsed module syntax.
    #[must_use]
    pub const fn script(&self) -> &Script {
        &self.script
    }

    fn intersects_value_expression(&self, span: Span) -> bool {
        intersects_regions(span, &self.value_selection_spans)
            || intersects_regions(span, &self.comprehension_spans)
            || intersects_regions(span, &self.slice_spans)
    }
}

/// A bidirectional registry of canonical modules and stable source identities.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleSourceRegistry {
    by_module: BTreeMap<ModuleId, usize>,
    by_source: BTreeMap<SourceId, usize>,
    entries: Vec<RegisteredModuleSource>,
}

/// One required OPAAL alias bound to a singular canonical module identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAlias {
    name: String,
    importer: ModuleId,
    target: ModuleId,
    requested: Option<PathBuf>,
    declaration_span: Span,
}

impl ModuleAlias {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn importer(&self) -> &ModuleId {
        &self.importer
    }

    #[must_use]
    pub const fn target(&self) -> &ModuleId {
        &self.target
    }

    /// The exact local path request, absent for compiled standard modules.
    #[must_use]
    pub fn requested(&self) -> Option<&Path> {
        self.requested.as_deref()
    }

    #[must_use]
    pub const fn declaration_span(&self) -> Span {
        self.declaration_span
    }
}

/// One explicit alias re-export retaining its original target identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAliasExport {
    name: String,
    target: ModuleId,
    declaration_span: Span,
    export_span: Span,
}

impl ModuleAliasExport {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn target(&self) -> &ModuleId {
        &self.target
    }

    #[must_use]
    pub const fn declaration_span(&self) -> Span {
        self.declaration_span
    }

    #[must_use]
    pub const fn export_span(&self) -> Span {
        self.export_span
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ModuleAliases {
    aliases: BTreeMap<String, ModuleAlias>,
    exports: BTreeMap<String, ModuleAliasExport>,
    selections: BTreeMap<String, ModuleSelection>,
    exported_names: BTreeMap<String, ExpandedExport>,
    export_errors: Vec<ModuleNameError>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExportOrigin {
    Exact,
    Prefix,
    Inline,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExpandedExport {
    span: Span,
    origin: ExportOrigin,
}

fn expand_exports(
    module: &ModuleId,
    source: &SourceFile,
    script: &Script,
    control: &AnalysisControl,
) -> (BTreeMap<String, ExpandedExport>, Vec<ModuleNameError>) {
    let mut declarations = BTreeSet::new();
    let mut inline_declarations = Vec::new();
    let mut selected = BTreeMap::<String, ExpandedExport>::new();
    let mut errors = Vec::new();
    for statement in script.statements() {
        if control.is_cancelled() {
            return (selected, errors);
        }
        let Some(identifiers) = declared_identifiers(statement, Some(control)) else {
            return (selected, errors);
        };
        for identifier in &identifiers {
            let name = source.slice(identifier.span()).unwrap();
            if !control.charge(
                AnalysisLimitKind::WorkUnits,
                (name.len() as u64 + 1) * (u64::from(declarations.len().max(1).ilog2()) + 2),
            ) {
                return (selected, errors);
            }
            declarations.insert(name);
        }
        if script.inline_export_span(statement).is_some() {
            inline_declarations.push((statement.span().start(), identifiers));
        }
    }
    let mut inline_declarations = inline_declarations.into_iter().peekable();
    for statement in script.statements() {
        let grouped = match statement.kind() {
            StatementKind::ModuleExport(export) => export.names.as_slice(),
            _ => &[],
        };
        let inline = inline_declarations
            .next_if(|(start, _)| *start == statement.span().start())
            .into_iter()
            .flat_map(|(_, names)| names)
            .map(|name| (name, ExportOrigin::Inline, name.span()));
        let grouped = grouped.iter().map(|selector| {
            let (identifier, origin) = match selector {
                opaal_syntax::ModuleExportSelector::Name(name) => (*name, ExportOrigin::Exact),
                opaal_syntax::ModuleExportSelector::Prefix { prefix, .. } => {
                    (*prefix, ExportOrigin::Prefix)
                }
            };
            (identifier, origin, selector.span())
        });
        for (identifier, origin, span) in inline.chain(grouped) {
            if control.is_cancelled() {
                return (selected, errors);
            }
            let spelling = source.slice(identifier.span()).unwrap();
            let is_prefix = origin == ExportOrigin::Prefix;
            let mut matched = false;
            // Ordered traversal bounds prefix comparisons and avoids scanning unrelated names.
            if !control.charge(
                AnalysisLimitKind::WorkUnits,
                (spelling.len() as u64 + 1) * (u64::from(declarations.len().max(1).ilog2()) + 2),
            ) {
                return (selected, errors);
            }
            let mut candidates = declarations.range(spelling..);
            loop {
                if control.is_cancelled() {
                    return (selected, errors);
                }
                if !control.charge(AnalysisLimitKind::WorkUnits, spelling.len() as u64 + 1) {
                    return (selected, errors);
                }
                let name = if is_prefix {
                    let Some(name) = candidates.next() else {
                        break;
                    };
                    if !name.starts_with(spelling) {
                        break;
                    }
                    *name
                } else {
                    spelling
                };
                matched = true;
                if !control.charge(
                    AnalysisLimitKind::WorkUnits,
                    (name.len() as u64 + 1) * (u64::from(selected.len().max(1).ilog2()) + 2),
                ) {
                    return (selected, errors);
                }
                if let Some(first) = selected.get(name) {
                    if !control.charge(AnalysisLimitKind::Diagnostics, 1) {
                        return (selected, errors);
                    }
                    errors.push(ModuleNameError::DuplicateExport {
                        module: module.clone(),
                        name: name.to_owned(),
                        first_span: first.span,
                        duplicate_span: span,
                    });
                } else {
                    selected.insert(name.to_owned(), ExpandedExport { span, origin });
                }
                if !is_prefix {
                    break;
                }
            }
            if !matched {
                if !control.charge(AnalysisLimitKind::Diagnostics, 1) {
                    return (selected, errors);
                }
                errors.push(ModuleNameError::UnmatchedExportPrefix {
                    module: module.clone(),
                    prefix: spelling.to_owned(),
                    export_span: span,
                });
            }
        }
    }
    (selected, errors)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ModuleSelection {
    pub name: String,
    pub target: ModuleId,
    pub member: String,
    pub member_span: Span,
    pub local_span: Span,
    pub declaration_span: Span,
}

impl ModuleSelection {
    pub(crate) fn charge(&self, budget: &mut crate::eval::ResourceBudget) -> bool {
        let Some(bytes) = self.name.len().checked_add(self.member.len()) else {
            return false;
        };
        budget.charge()
            && budget.charge_collection_items(1)
            && budget.charge_collection_bytes(bytes)
    }
}

pub(crate) fn operation_stage_name(
    stage: &opaal_syntax::Stage,
) -> Option<opaal_syntax::QualifiedName> {
    match stage.kind() {
        StageKind::Expression(expression) => match expression.kind() {
            ExpressionKind::Qualified(name) => Some(name.clone()),
            ExpressionKind::Name(name) => Some(opaal_syntax::QualifiedName {
                segments: vec![name.name],
                span: expression.span(),
            }),
            _ => None,
        },
        StageKind::Command(command)
            if command.head.kind() == CommandHeadKind::Bare && command.items.is_empty() =>
        {
            let [part] = command.head.word().parts() else {
                return None;
            };
            matches!(part.kind(), WordPartKind::Bare).then(|| opaal_syntax::QualifiedName {
                segments: vec![opaal_syntax::Identifier::new(part.span())],
                span: command.head.span(),
            })
        }
        _ => None,
    }
}

/// Canonical alias and explicit re-export tables for a complete opaal program.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleAliasRegistry {
    by_module: BTreeMap<ModuleId, ModuleAliases>,
}

impl ModuleAliasRegistry {
    pub(crate) fn aliases<'a>(
        &'a self,
        module: &ModuleId,
    ) -> impl Iterator<Item = &'a ModuleAlias> {
        self.by_module
            .get(module)
            .into_iter()
            .flat_map(|aliases| aliases.aliases.values())
    }

    #[must_use]
    pub fn alias(&self, module: &ModuleId, name: &str) -> Option<&ModuleAlias> {
        self.by_module
            .get(module)
            .and_then(|aliases| aliases.aliases.get(name))
    }

    #[must_use]
    pub fn export(&self, module: &ModuleId, name: &str) -> Option<&ModuleAliasExport> {
        self.by_module
            .get(module)
            .and_then(|aliases| aliases.exports.get(name))
    }

    /// Explicit exported module aliases in deterministic name order.
    pub fn exports<'a>(&'a self, module: &ModuleId) -> impl Iterator<Item = &'a ModuleAliasExport> {
        self.by_module
            .get(module)
            .into_iter()
            .flat_map(|aliases| aliases.exports.values())
    }

    pub(crate) fn selections<'a>(
        &'a self,
        module: &ModuleId,
    ) -> impl Iterator<Item = &'a ModuleSelection> {
        self.by_module
            .get(module)
            .into_iter()
            .flat_map(|table| table.selections.values())
    }

    pub(crate) fn selection(&self, module: &ModuleId, name: &str) -> Option<&ModuleSelection> {
        self.by_module.get(module)?.selections.get(name)
    }

    /// Follow explicit selections/re-exports to the original entity, never ambient names.
    pub(crate) fn selected_entity<'a>(
        &'a self,
        module: &'a ModuleId,
        name: &'a str,
    ) -> Option<(&'a ModuleId, &'a str)> {
        let selection = self.selection(module, name)?;
        self.exported_entity(&selection.target, &selection.member)
    }

    fn exported_entity<'a>(
        &'a self,
        module: &'a ModuleId,
        name: &'a str,
    ) -> Option<(&'a ModuleId, &'a str)> {
        let mut owner = module;
        let mut member = name;
        for _ in 0..=self.by_module.len() {
            if standard_operation(owner, member).is_some() {
                return Some((owner, member));
            }
            let table = self.by_module.get(owner)?;
            let export = table.exported_names.get(member)?;
            if export.origin == ExportOrigin::Exact
                && let Some(selection) = table.selections.get(member)
            {
                owner = &selection.target;
                member = &selection.member;
            } else {
                return Some((owner, member));
            }
        }
        None
    }

    pub(crate) fn resolve_entity<'a>(
        &'a self,
        module: &'a ModuleId,
        segments: &'a [&'a str],
    ) -> Option<(&'a ModuleId, &'a str)> {
        let (name, modules) = segments.split_last()?;
        if modules.is_empty() {
            self.selected_entity(module, name).or(Some((module, name)))
        } else {
            let owner = self.resolve(module, modules)?;
            self.exported_entity(owner, name).or(Some((owner, name)))
        }
    }

    fn pipeline_operation(
        &self,
        module: &ModuleId,
        source: &SourceFile,
        stage: &opaal_syntax::Stage,
        names: &ModuleNameRegistry,
    ) -> Option<OperationDescriptor> {
        let name = operation_stage_name(stage)?;
        let segments = name
            .segments
            .iter()
            .map(|segment| source.slice(segment.span()).ok())
            .collect::<Option<Vec<_>>>()?;
        if let [local] = segments.as_slice() {
            let selection = self.selection(module, local)?;
            if !matches!(names.reference(module, name.span)?.target(), ModuleReferenceTarget::Imported { alias_span, .. } if *alias_span == selection.local_span)
            {
                return None;
            }
        }
        let (owner, member) = self.resolve_entity(module, &segments)?;
        standard_operation(owner, member)
    }

    pub(crate) fn retain_selection(&mut self, module: ModuleId, selection: ModuleSelection) {
        self.by_module
            .entry(module)
            .or_default()
            .selections
            .insert(selection.name.clone(), selection);
    }

    pub(crate) fn operation_spellings(&self) -> Vec<String> {
        let mut spellings = self
            .by_module
            .values()
            .flat_map(|aliases| aliases.aliases.values())
            .flat_map(|alias| {
                standard_operations(alias.target())
                    .into_iter()
                    .map(move |operation| format!("{}::{}", alias.name(), operation.id().name()))
            })
            .collect::<Vec<_>>();
        for module in self.by_module.keys() {
            for selection in self.selections(module) {
                if self
                    .selected_entity(module, &selection.name)
                    .is_some_and(|(owner, member)| standard_operation(owner, member).is_some())
                {
                    spellings.push(selection.name.clone());
                }
            }
        }
        spellings.sort();
        spellings.dedup();
        spellings
    }

    pub(crate) fn retain_alias(&mut self, alias: ModuleAlias) {
        self.by_module
            .entry(alias.importer().clone())
            .or_default()
            .aliases
            .insert(alias.name().to_owned(), alias);
    }

    /// Resolves a local alias followed only by explicitly re-exported aliases.
    #[must_use]
    pub fn resolve(&self, module: &ModuleId, segments: &[&str]) -> Option<&ModuleId> {
        let (first, remainder) = segments.split_first()?;
        let mut target = self.alias(module, first)?.target();
        for segment in remainder {
            target = self.export(target, segment)?.target();
        }
        Some(target)
    }

    pub(crate) fn target_at(&self, module: &ModuleId, offset: usize) -> Option<&ModuleAlias> {
        let aliases = self.by_module.get(module)?;
        if let Some(alias) = aliases
            .aliases
            .values()
            .find(|alias| span_contains(alias.declaration_span(), offset))
        {
            return Some(alias);
        }
        aliases
            .exports
            .values()
            .find(|export| span_contains(export.export_span(), offset))
            .and_then(|export| aliases.aliases.get(export.name()))
    }

    fn analyze(
        graph: &ModuleGraph,
        sources: &ModuleSourceRegistry,
        control: &AnalysisControl,
    ) -> Result<Self, Vec<ModuleAliasError>> {
        let mut registry = Self::default();
        let mut errors = Vec::new();
        for entry in sources.entries() {
            registry
                .by_module
                .insert(entry.module().clone(), ModuleAliases::default());
        }

        for entry in sources.entries() {
            let table = registry.by_module.get_mut(entry.module()).unwrap();
            (table.exported_names, table.export_errors) =
                expand_exports(entry.module(), entry.source(), entry.script(), control);
            if control.is_cancelled() {
                return Ok(registry);
            }
        }

        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let mut occupied = BTreeMap::<String, Span>::new();
            for statement in entry.script().statements() {
                for identifier in top_level_declared_identifiers(statement) {
                    let name = entry
                        .source()
                        .slice(identifier.span())
                        .expect("parsed identifiers belong to their source")
                        .to_owned();
                    occupied.entry(name).or_insert(identifier.span());
                }
            }
            for import in entry.script().module_imports() {
                for identifier in import.alias().map(|alias| alias.alias).into_iter().chain(
                    import
                        .members()
                        .into_iter()
                        .flat_map(|entry| entry.members.iter().map(|member| member.local)),
                ) {
                    if !control.charge(AnalysisLimitKind::WorkUnits, 1) {
                        return Ok(registry);
                    }
                    let name = entry.source().slice(identifier.span()).unwrap().to_owned();
                    if let Some(first_span) = occupied.get(&name).copied() {
                        errors.push(ModuleAliasError::Conflict {
                            module: entry.module().clone(),
                            name,
                            first_span,
                            duplicate_span: identifier.span(),
                        });
                    } else {
                        occupied.insert(name, identifier.span());
                    }
                }
            }
            for import in entry
                .script()
                .module_imports()
                .filter_map(opaal_syntax::ModuleImportRef::members)
            {
                let target = graph
                    .imports()
                    .iter()
                    .find(|edge| {
                        edge.importer() == entry.module() && edge.span() == import.source.span()
                    })
                    .expect("each import has a graph edge")
                    .target();
                for member in &import.members {
                    if !control.charge(AnalysisLimitKind::WorkUnits, 1) {
                        return Ok(registry);
                    }
                    let name = entry
                        .source()
                        .slice(member.local.span())
                        .unwrap()
                        .to_owned();
                    registry.retain_selection(
                        entry.module().clone(),
                        ModuleSelection {
                            name,
                            target: target.clone(),
                            member: entry
                                .source()
                                .slice(member.member.span())
                                .unwrap()
                                .to_owned(),
                            member_span: member.member.span(),
                            local_span: member.local.span(),
                            declaration_span: import.span,
                        },
                    );
                }
            }
            for import in entry
                .script()
                .module_imports()
                .filter_map(opaal_syntax::ModuleImportRef::alias)
            {
                if control.is_cancelled() {
                    break;
                }
                let name = entry
                    .source()
                    .slice(import.alias.span())
                    .expect("parsed aliases belong to their source")
                    .to_owned();
                let edge = graph
                    .imports()
                    .iter()
                    .find(|edge| {
                        edge.importer() == entry.module() && edge.span() == import.source.span()
                    })
                    .expect("each validated module alias has one graph edge");
                let requested = match import.source {
                    opaal_syntax::ModuleImportSource::Local { path } => {
                        let quoted = entry
                            .source()
                            .slice(path)
                            .expect("local import paths belong to their source");
                        Some(PathBuf::from(&quoted[1..quoted.len() - 1]))
                    }
                    opaal_syntax::ModuleImportSource::Standard { .. }
                    | opaal_syntax::ModuleImportSource::Project { .. } => None,
                };
                registry
                    .by_module
                    .get_mut(entry.module())
                    .expect("each source has an alias table")
                    .aliases
                    .insert(
                        name.clone(),
                        ModuleAlias {
                            name,
                            importer: entry.module().clone(),
                            target: edge.target().clone(),
                            requested,
                            declaration_span: import.alias.span(),
                        },
                    );
            }
        }

        for entry in sources.entries() {
            let table = registry.by_module.get_mut(entry.module()).unwrap();
            for (name, selection) in &table.exported_names {
                if selection.origin != ExportOrigin::Exact {
                    continue;
                }
                let Some(alias) = table.aliases.get(name) else {
                    continue;
                };
                table.exports.insert(
                    name.clone(),
                    ModuleAliasExport {
                        name: name.clone(),
                        target: alias.target().clone(),
                        declaration_span: alias.declaration_span(),
                        export_span: selection.span,
                    },
                );
            }
        }

        if errors.is_empty()
            && registry
                .by_module
                .values()
                .any(|table| !table.export_errors.is_empty())
        {
            return Ok(registry);
        }

        for entry in sources.entries() {
            let selections = registry
                .selections(entry.module())
                .cloned()
                .collect::<Vec<_>>();
            for selection in selections {
                if !control.charge(AnalysisLimitKind::WorkUnits, 1) {
                    return Ok(registry);
                }
                let Some((owner, name)) = registry.selected_entity(entry.module(), &selection.name)
                else {
                    errors.push(ModuleAliasError::UnknownMember {
                        module: entry.module().clone(),
                        target: selection.target.clone(),
                        name: selection.member.clone(),
                        span: selection.member_span,
                        declaration_span: sources
                            .entries()
                            .find(|source| source.module() == &selection.target)
                            .and_then(|source| {
                                source
                                    .script()
                                    .statements()
                                    .iter()
                                    .flat_map(top_level_declared_identifiers)
                                    .find(|name| {
                                        source.source().slice(name.span()).ok()
                                            == Some(&selection.member)
                                    })
                            })
                            .map(|name| name.span()),
                    });
                    continue;
                };
                if let Some(alias) = registry.alias(owner, name).cloned() {
                    registry.retain_alias(ModuleAlias {
                        name: selection.name.clone(),
                        importer: entry.module().clone(),
                        target: alias.target().clone(),
                        requested: None,
                        declaration_span: selection.local_span,
                    });
                }
            }
        }
        // Re-export selected module aliases after all category identities are known.
        for entry in sources.entries() {
            let exported = registry
                .by_module
                .get(entry.module())
                .unwrap()
                .exported_names
                .clone();
            for (name, selection) in exported {
                if selection.origin == ExportOrigin::Exact
                    && let Some(alias) = registry.alias(entry.module(), &name).cloned()
                {
                    registry
                        .by_module
                        .get_mut(entry.module())
                        .unwrap()
                        .exports
                        .entry(name.clone())
                        .or_insert(ModuleAliasExport {
                            name,
                            target: alias.target().clone(),
                            declaration_span: alias.declaration_span(),
                            export_span: selection.span,
                        });
                }
            }
        }
        if errors.is_empty() {
            Ok(registry)
        } else {
            Err(errors)
        }
    }
}

/// One top-level name made visible by a module export list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleExport {
    name: String,
    target_module: ModuleId,
    declaration_span: Span,
    export_span: Span,
    origin: ExportOrigin,
}

impl ModuleExport {
    /// The canonical defining module, including selections and re-exports.
    #[must_use]
    pub const fn target_module(&self) -> &ModuleId {
        &self.target_module
    }
    /// The exact exported identifier spelling.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The local declaration that owns the exported name.
    #[must_use]
    pub const fn declaration_span(&self) -> Span {
        self.declaration_span
    }

    /// Whether this export was generated by a prefix selector.
    #[must_use]
    pub const fn is_prefix(&self) -> bool {
        matches!(self.origin, ExportOrigin::Prefix)
    }

    pub(crate) const fn is_exact_selector(&self) -> bool {
        matches!(self.origin, ExportOrigin::Exact)
    }

    /// The originating selector or inline declaration name range.
    #[must_use]
    pub const fn export_span(&self) -> Span {
        self.export_span
    }
}

/// The lexical binding selected by one statically resolved name read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleReferenceTarget {
    /// The reserved live current-status value supplied by the evaluation host.
    DynamicStatus,
    /// The synthetic immutable `args: List[String]` root-program input.
    ScriptArguments,
    /// A declaration in the same canonical source module.
    Local {
        /// The module that owns the declaration.
        module: ModuleId,
        /// The identifier that introduced the binding.
        declaration_span: Span,
    },
    /// A qualified alias reference whose definition lives in another canonical
    /// source module.
    Imported {
        /// The identifier that introduced the module alias.
        alias_span: Span,
        /// The canonical module that owns the exported declaration.
        target_module: ModuleId,
        /// The target module's declaration identifier.
        declaration_span: Span,
        /// The target module's explicit export-list identifier.
        export_span: Span,
    },
}

/// One source-spanned lexical read and its statically selected binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleNameReference {
    name: String,
    reference_span: Span,
    target: ModuleReferenceTarget,
}

impl ModuleNameReference {
    /// The exact identifier spelling used by this read.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The complete syntactic read, such as `name` or `...{name}`.
    #[must_use]
    pub const fn reference_span(&self) -> Span {
        self.reference_span
    }

    /// The local or imported binding selected for this read.
    #[must_use]
    pub const fn target(&self) -> &ModuleReferenceTarget {
        &self.target
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ModuleNames {
    locals: BTreeMap<String, Span>,
    exports: BTreeMap<String, ModuleExport>,
    references: Vec<ModuleNameReference>,
    reference_indices: HashMap<Span, usize>,
    visible: Vec<ModuleVisibleBinding>,
    reassigned: BTreeSet<usize>,
    type_changing_assignments: BTreeSet<usize>,
    outer_type_changing_assignments: BTreeSet<String>,
}

impl ModuleNames {
    fn set_references(&mut self, references: Vec<ModuleNameReference>) {
        self.reference_indices.clear();
        for (index, reference) in references.iter().enumerate() {
            self.reference_indices
                .entry(reference.reference_span())
                .or_insert(index);
        }
        self.references = references;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ModuleVisibleBinding {
    name: String,
    target: ModuleReferenceTarget,
    scope_span: Span,
    alternate_span: Option<Span>,
    visible_from: usize,
    depth: usize,
}

impl ModuleVisibleBinding {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) const fn target(&self) -> &ModuleReferenceTarget {
        &self.target
    }
}

/// Deterministic local, exported, and referenced names by module.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleNameRegistry {
    by_module: BTreeMap<ModuleId, ModuleNames>,
}

impl ModuleNameRegistry {
    /// Looks up one exported name from a canonical module.
    #[must_use]
    pub fn export(&self, module: &ModuleId, name: &str) -> Option<&ModuleExport> {
        self.by_module
            .get(module)
            .and_then(|names| names.exports.get(name))
    }

    /// Lexical reads in deterministic source-traversal order for one module.
    #[must_use]
    pub fn references(&self, module: &ModuleId) -> &[ModuleNameReference] {
        self.by_module
            .get(module)
            .map_or(&[], |names| names.references.as_slice())
    }

    /// Looks up the lexical read occupying one exact complete source span.
    #[must_use]
    pub fn reference(
        &self,
        module: &ModuleId,
        reference_span: Span,
    ) -> Option<&ModuleNameReference> {
        let names = self.by_module.get(module)?;
        names
            .references
            .get(*names.reference_indices.get(&reference_span)?)
    }

    /// Explicit exports in deterministic name order for one canonical module.
    pub fn exports<'a>(&'a self, module: &ModuleId) -> impl Iterator<Item = &'a ModuleExport> {
        self.by_module
            .get(module)
            .into_iter()
            .flat_map(|names| names.exports.values())
    }

    pub(crate) fn visible_bindings(
        &self,
        module: &ModuleId,
        cursor: usize,
    ) -> Vec<&ModuleVisibleBinding> {
        let Some(names) = self.by_module.get(module) else {
            return Vec::new();
        };
        let mut selected = BTreeMap::<&str, &ModuleVisibleBinding>::new();
        for binding in &names.visible {
            let contains = |span: Span| span.start() <= cursor && cursor <= span.end();
            if (contains(binding.scope_span) || binding.alternate_span.is_some_and(contains))
                && binding.visible_from <= cursor
            {
                let replace = selected.get(binding.name()).is_none_or(|current| {
                    (binding.depth, binding.visible_from) > (current.depth, current.visible_from)
                });
                if replace {
                    selected.insert(binding.name(), binding);
                }
            }
        }
        selected.into_values().collect()
    }

    pub(crate) fn target_at(
        &self,
        module: &ModuleId,
        offset: usize,
    ) -> Option<(String, ModuleReferenceTarget)> {
        let names = self.by_module.get(module)?;
        if let Some(reference) = names
            .references
            .iter()
            .find(|reference| span_contains(reference.reference_span(), offset))
        {
            return Some((reference.name.clone(), reference.target.clone()));
        }
        if let Some((name, declaration_span)) = names
            .visible
            .iter()
            .filter_map(|binding| match &binding.target {
                ModuleReferenceTarget::Local {
                    module: target_module,
                    declaration_span,
                } if target_module == module => Some((binding.name(), *declaration_span)),
                ModuleReferenceTarget::ScriptArguments
                | ModuleReferenceTarget::DynamicStatus
                | ModuleReferenceTarget::Local { .. }
                | ModuleReferenceTarget::Imported { .. } => None,
            })
            .find(|(_, span)| span_contains(*span, offset))
        {
            return Some((
                name.to_owned(),
                ModuleReferenceTarget::Local {
                    module: module.clone(),
                    declaration_span,
                },
            ));
        }
        names
            .exports
            .values()
            .find(|export| !export.is_prefix() && span_contains(export.export_span(), offset))
            .map(|export| {
                (
                    export.name.clone(),
                    ModuleReferenceTarget::Local {
                        module: export.target_module().clone(),
                        declaration_span: export.declaration_span(),
                    },
                )
            })
    }

    fn analyze(
        graph: &ModuleGraph,
        sources: &ModuleSourceRegistry,
        aliases: &ModuleAliasRegistry,
        root_arguments: bool,
        commands: &CommandRegistry,
        control: &AnalysisControl,
    ) -> Result<Self, Vec<ModuleNameError>> {
        let mut registry = Self::default();
        let mut errors = Vec::new();
        let mut poisoned_exports = BTreeMap::<ModuleId, BTreeSet<String>>::new();

        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let mut names = ModuleNames::default();
            for statement in entry.script().statements() {
                for identifier in top_level_declared_identifiers(statement) {
                    let name = entry
                        .source()
                        .slice(identifier.span())
                        .expect("parsed identifiers belong to their module source")
                        .to_owned();
                    names.locals.entry(name).or_insert(identifier.span());
                }
            }
            for selection in aliases.selections(entry.module()) {
                names
                    .locals
                    .insert(selection.name.clone(), selection.local_span);
            }
            registry.by_module.insert(entry.module().clone(), names);
        }

        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let table = aliases.by_module.get(entry.module()).unwrap();
            let names = registry.by_module.get_mut(entry.module()).unwrap();
            for (name, selection) in &table.exported_names {
                if control.is_cancelled() {
                    return Ok(registry);
                }
                let Some(declaration_span) = names.locals.get(name).copied() else {
                    if aliases.export(entry.module(), name).is_some() {
                        continue;
                    }
                    poisoned_exports
                        .entry(entry.module().clone())
                        .or_default()
                        .insert(name.clone());
                    errors.push(ModuleNameError::UnknownExport {
                        module: entry.module().clone(),
                        name: name.clone(),
                        export_span: selection.span,
                    });
                    continue;
                };
                names.exports.insert(
                    name.clone(),
                    ModuleExport {
                        target_module: entry.module().clone(),
                        name: name.clone(),
                        declaration_span,
                        export_span: selection.span,
                        origin: selection.origin,
                    },
                );
            }
        }

        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let selected_exports = aliases
                .selections(entry.module())
                .filter_map(|selection| {
                    let (owner, name) = aliases.selected_entity(entry.module(), &selection.name)?;
                    let declaration_span = registry
                        .export(owner, name)
                        .map_or(selection.local_span, ModuleExport::declaration_span);
                    Some((selection.name.clone(), owner.clone(), declaration_span))
                })
                .collect::<Vec<_>>();
            for (name, owner, declaration_span) in selected_exports {
                if let Some(export) = registry
                    .by_module
                    .get_mut(entry.module())
                    .unwrap()
                    .exports
                    .get_mut(&name)
                    && export.is_exact_selector()
                {
                    export.target_module = owner;
                    export.declaration_span = declaration_span;
                }
            }
        }

        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let ReferenceResolver {
                references,
                visible,
                reassigned,
                type_changing_assignments,
                errors: mut reference_errors,
                ..
            } = ReferenceResolver::new(
                entry,
                &registry,
                aliases,
                entry.module() == graph.root(),
                control,
            )
            .resolve_program(root_arguments, commands);
            errors.append(&mut reference_errors);
            let names = registry
                .by_module
                .get_mut(entry.module())
                .expect("every registered source has a name table");
            names.set_references(references);
            names.visible = visible;
            names.reassigned = reassigned;
            names.type_changing_assignments = type_changing_assignments;
        }

        if errors.is_empty() {
            Ok(registry)
        } else {
            Err(errors)
        }
    }
}

/// A resolved OPAAL value type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ValueType {
    Any,
    /// An inferred tuple slot without static type evidence.
    Unknown,
    /// An inferred empty list slot with no element type.
    EmptyList,
    Null,
    Bool,
    Int,
    Float,
    /// An independent finite decimal value.
    Number,
    String,
    Bytes,
    Path,
    Duration,
    ByteSize,
    List(Box<Self>),
    Tuple(Vec<Self>),
    Record,
    Table,
    Range,
    Status,
    Error,
    Function,
    Closure,
    TypeParameter(String),
    Nominal {
        id: Box<NominalTypeId>,
        arguments: Vec<Self>,
    },
}

impl ValueType {
    pub(crate) const fn is_numeric(&self) -> bool {
        matches!(self, Self::Int | Self::Float | Self::Number)
    }

    pub(crate) fn contains_numeric(&self) -> bool {
        match self {
            Self::Int | Self::Float | Self::Number => true,
            Self::List(element) => element.contains_numeric(),
            Self::Nominal { arguments, .. } | Self::Tuple(arguments) => {
                arguments.iter().any(Self::contains_numeric)
            }
            _ => false,
        }
    }

    pub(crate) fn has_incomplete_tuple_evidence(&self) -> bool {
        self.has_incomplete_evidence(false)
    }

    fn has_incomplete_evidence(&self, include_dynamic: bool) -> bool {
        match self {
            Self::Unknown | Self::EmptyList => true,
            Self::Any => include_dynamic,
            Self::List(element) => element.has_incomplete_evidence(include_dynamic),
            Self::Nominal { arguments, .. } | Self::Tuple(arguments) => arguments
                .iter()
                .any(|argument| argument.has_incomplete_evidence(include_dynamic)),
            _ => false,
        }
    }

    /// Whether this resolved type admits one runtime value.
    ///
    /// `Any` accepts every value, and `List[T]` recursively checks every element.
    /// No numeric, text, path, or callable-family conversion is attempted.
    #[must_use]
    pub fn accepts(&self, value: &Value) -> bool {
        match (self, value) {
            (Self::Any | Self::Unknown, _) => true,
            (Self::EmptyList, Value::List(values)) => values.is_empty(),
            (Self::Null, Value::Null) => true,
            (Self::Bool, Value::Bool(_)) => true,
            (Self::Int, Value::Int(_)) => true,
            (Self::Float, Value::Float(_)) => true,
            (Self::Number, Value::Number(_)) => true,
            (Self::String, Value::String(_)) => true,
            (Self::Bytes, Value::Bytes(_)) => true,
            (Self::Path, Value::Path(_)) => true,
            (Self::Duration, Value::Duration(_)) => true,
            (Self::ByteSize, Value::ByteSize(_)) => true,
            (Self::List(element_type), Value::List(values)) => {
                values.iter().all(|value| element_type.accepts(value))
            }
            (Self::Tuple(types), Value::Tuple(values)) => {
                types.len() >= 2
                    && types.len() == values.len()
                    && types
                        .iter()
                        .zip(values.iter())
                        .all(|(ty, value)| ty.accepts(value))
            }
            (Self::Record, Value::Record(_)) => true,
            (Self::Table, Value::Table(_)) => true,
            (Self::Range, Value::Range(_)) => true,
            (Self::Status, Value::Status(_)) => true,
            (Self::Error, Value::Error(_)) => true,
            (Self::Function, Value::Callable(callable)) => callable.family() == "function",
            (Self::Closure, Value::Callable(callable)) => callable.family() == "closure",
            (Self::TypeParameter(_), _) => true,
            (Self::Nominal { id, arguments }, Value::NominalRecord(value)) => {
                nominal_runtime_type_matches(id, arguments, value.id(), value.type_arguments())
            }
            (Self::Nominal { id, arguments }, Value::Variant(value)) => {
                nominal_runtime_type_matches(id, arguments, value.id(), value.type_arguments())
            }
            _ => false,
        }
    }

    pub(crate) fn accepts_type(&self, actual: &Self) -> bool {
        match (self, actual) {
            (Self::Any | Self::Unknown, _) | (_, Self::Unknown) => true,
            (Self::List(_), Self::EmptyList) => true,
            (Self::List(expected), Self::List(actual)) => expected.accepts_type(actual),
            (Self::Tuple(expected), Self::Tuple(actual)) => {
                expected.len() == actual.len()
                    && expected.iter().zip(actual).all(|(expected, actual)| {
                        actual == &Self::Any || expected.accepts_type(actual)
                    })
            }
            _ => self == actual,
        }
    }
}

fn nominal_runtime_type_matches(
    id: &NominalTypeId,
    arguments: &[ValueType],
    runtime_id: &NominalTypeId,
    runtime_arguments: &[ValueType],
) -> bool {
    id == runtime_id && arguments == runtime_arguments
}

impl fmt::Display for ValueType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => formatter.write_str("Any"),
            Self::Unknown => formatter.write_str("unknown"),
            Self::EmptyList => formatter.write_str("empty list"),
            Self::Null => formatter.write_str("Null"),
            Self::Bool => formatter.write_str("Bool"),
            Self::Int => formatter.write_str("Int"),
            Self::Float => formatter.write_str("Float"),
            Self::Number => formatter.write_str("Number"),
            Self::String => formatter.write_str("String"),
            Self::Bytes => formatter.write_str("Bytes"),
            Self::Path => formatter.write_str("Path"),
            Self::Duration => formatter.write_str("Duration"),
            Self::ByteSize => formatter.write_str("ByteSize"),
            Self::List(element) => write!(formatter, "List[{element}]"),
            Self::Tuple(elements) => {
                formatter.write_str("(")?;
                for (index, element) in elements.iter().enumerate() {
                    if index != 0 {
                        formatter.write_str(", ")?;
                    }
                    element.fmt(formatter)?;
                }
                formatter.write_str(")")
            }
            Self::Record => formatter.write_str("Record"),
            Self::Table => formatter.write_str("Table"),
            Self::Range => formatter.write_str("Range"),
            Self::Status => formatter.write_str("Status"),
            Self::Error => formatter.write_str("Error"),
            Self::Function => formatter.write_str("Function"),
            Self::Closure => formatter.write_str("Closure"),
            Self::TypeParameter(name) => formatter.write_str(name),
            Self::Nominal { id, arguments } => {
                formatter.write_str(id.name())?;
                if !arguments.is_empty() {
                    formatter.write_str("[")?;
                    for (index, argument) in arguments.iter().enumerate() {
                        if index != 0 {
                            formatter.write_str(", ")?;
                        }
                        argument.fmt(formatter)?;
                    }
                    formatter.write_str("]")?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn substitute_type(
    value_type: &ValueType,
    substitutions: &BTreeMap<String, ValueType>,
) -> ValueType {
    substitute_type_in_context(value_type, substitutions, None)
}

fn substitute_type_in_context(
    value_type: &ValueType,
    substitutions: &BTreeMap<String, ValueType>,
    partial: Option<&BTreeMap<String, ValueType>>,
) -> ValueType {
    let resolve = |ty: &ValueType| substitute_type_in_context(ty, substitutions, partial);
    match value_type {
        ValueType::TypeParameter(name) => substitutions
            .get(name)
            .or_else(|| partial?.get(name).filter(|ty| ty.contains_numeric()))
            .cloned()
            .unwrap_or_else(|| value_type.clone()),
        ValueType::List(element) => ValueType::List(Box::new(resolve(element))),
        ValueType::Tuple(elements) => ValueType::Tuple(elements.iter().map(resolve).collect()),
        ValueType::Nominal { id, arguments } => ValueType::Nominal {
            id: id.clone(),
            arguments: arguments.iter().map(resolve).collect(),
        },
        _ => value_type.clone(),
    }
}

/// Descriptor parameters without a binding cannot supply context to another
/// call. Lexical generic parameters with an established binding remain valid.
pub(crate) fn has_unbound_type_parameters(
    value_type: &ValueType,
    substitutions: &BTreeMap<String, ValueType>,
) -> bool {
    match value_type {
        ValueType::TypeParameter(name) => !substitutions.contains_key(name),
        ValueType::List(element) => has_unbound_type_parameters(element, substitutions),
        ValueType::Nominal { arguments, .. } | ValueType::Tuple(arguments) => arguments
            .iter()
            .any(|argument| has_unbound_type_parameters(argument, substitutions)),
        _ => false,
    }
}

fn arithmetic_operator(operator: BinaryOperator) -> bool {
    matches!(
        operator,
        BinaryOperator::Add
            | BinaryOperator::Subtract
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Remainder
    )
}

pub(crate) fn single_value_expression(chain: &ConditionalChain) -> Option<&Expression> {
    match single_stage(chain)?.kind() {
        StageKind::Expression(expression) => Some(expression),
        _ => None,
    }
}

pub(crate) fn is_compound_assignment(assignment: &opaal_syntax::Assignment) -> bool {
    matches!(assignment.value.kind(), ExpressionKind::Binary(binary)
        if binary.left.span() == assignment.target.span
            && binary.operator.span().end() - binary.operator.span().start() == 2)
}

fn has_contextual_comprehension(expression: &Expression) -> bool {
    // A later witness can give a dynamic projection a concrete element guard.
    match expression.kind() {
        ExpressionKind::ListComprehension(_) => true,
        ExpressionKind::GroupedJob(chain) => {
            single_value_expression(chain).is_some_and(has_contextual_comprehension)
        }
        ExpressionKind::If(branch) => {
            has_contextual_comprehension(&branch.fallback)
                || branch
                    .arms
                    .iter()
                    .any(|arm| has_contextual_comprehension(&arm.value))
        }
        ExpressionKind::Match(selection) => selection
            .arms
            .iter()
            .any(|arm| has_contextual_comprehension(&arm.value)),
        ExpressionKind::List(items) => items
            .iter()
            .any(|item| has_contextual_comprehension(item.expression())),
        ExpressionKind::Tuple(tuple) => tuple.elements.iter().any(has_contextual_comprehension),
        ExpressionKind::NominalRecord(record) => record
            .fields
            .iter()
            .any(|field| has_contextual_comprehension(&field.value)),
        _ => false,
    }
}

fn single_stage(chain: &ConditionalChain) -> Option<&opaal_syntax::Stage> {
    let [and_chain] = chain.or_terms() else {
        return None;
    };
    let [pipeline] = and_chain.and_terms() else {
        return None;
    };
    let [stage] = pipeline.stages() else {
        return None;
    };
    Some(stage)
}

pub(crate) fn value_name_span(mut expression: &Expression) -> Option<Span> {
    loop {
        match expression.kind() {
            ExpressionKind::Name(reference) => return Some(reference.span),
            ExpressionKind::GroupedJob(chain) => match single_stage(chain)?.kind() {
                StageKind::Expression(inner) => expression = inner,
                stage => return bare_stage_name(stage),
            },
            _ => return None,
        }
    }
}

fn bare_stage_name(stage: &StageKind) -> Option<Span> {
    let StageKind::Command(command) = stage else {
        return None;
    };
    if command.head.kind() != CommandHeadKind::Bare || !command.items.is_empty() {
        return None;
    }
    let [part] = command.head.word().parts() else {
        return None;
    };
    matches!(part.kind(), WordPartKind::Bare).then(|| part.span())
}

fn inline_map_callback(argument: &Expression) -> Option<(&Closure, &opaal_syntax::Parameter)> {
    let ExpressionKind::Closure(closure) = argument.kind() else {
        return None;
    };
    let [parameter] = closure.parameters.as_slice() else {
        return None;
    };
    (closure.result_type.is_none() && matches!(parameter.pattern, Pattern::Binding(_)))
        .then_some((closure, parameter))
}

// Unknown is an unconstrained slot, never a concrete generic substitution.
// Keep conflicting fixed witnesses for ordinary argument admission to reject.
fn merge_independent_type(witness: &mut ValueType, actual: ValueType, control: &AnalysisControl) {
    if control.is_cancelled() {
        return;
    }
    match (witness, actual) {
        (_, ValueType::Unknown | ValueType::Any | ValueType::EmptyList) => {}
        (slot @ ValueType::Unknown, actual) => *slot = actual,
        (ValueType::Tuple(slots), ValueType::Tuple(actual)) if slots.len() == actual.len() => {
            for (slot, actual) in slots.iter_mut().zip(actual) {
                merge_independent_type(slot, actual, control);
            }
        }
        (ValueType::List(slot), ValueType::List(actual)) => {
            merge_independent_type(slot, *actual, control)
        }
        (
            ValueType::Nominal { id, arguments },
            ValueType::Nominal {
                id: actual_id,
                arguments: actual,
            },
        ) if *id == actual_id && arguments.len() == actual.len() => {
            for (slot, actual) in arguments.iter_mut().zip(actual) {
                merge_independent_type(slot, actual, control);
            }
        }
        _ => {}
    }
}

fn collect_independent_type(
    template: &ValueType,
    actual: ValueType,
    partial: &mut BTreeMap<String, ValueType>,
    control: &AnalysisControl,
) {
    if control.is_cancelled() {
        return;
    }
    match (template, actual) {
        (ValueType::TypeParameter(name), actual) => {
            merge_independent_type(
                partial.entry(name.clone()).or_insert(ValueType::Unknown),
                actual,
                control,
            );
        }
        (ValueType::List(template), ValueType::List(actual)) => {
            collect_independent_type(template, *actual, partial, control);
        }
        (ValueType::Tuple(templates), ValueType::Tuple(actual))
            if templates.len() == actual.len() =>
        {
            for (template, actual) in templates.iter().zip(actual) {
                collect_independent_type(template, actual, partial, control);
            }
        }
        (
            ValueType::Nominal { id, arguments },
            ValueType::Nominal {
                id: actual_id,
                arguments: actual,
            },
        ) if *id == actual_id && arguments.len() == actual.len() => {
            for (template, actual) in arguments.iter().zip(actual) {
                collect_independent_type(template, actual, partial, control);
            }
        }
        _ => {}
    }
}

pub(crate) fn unify_type(
    expected: &ValueType,
    actual: &ValueType,
    substitutions: &mut BTreeMap<String, ValueType>,
) -> bool {
    match (expected, actual) {
        (_, ValueType::Unknown)
        | (ValueType::TypeParameter(_), ValueType::Any | ValueType::EmptyList)
        | (ValueType::List(_), ValueType::EmptyList) => true,
        (ValueType::TypeParameter(_), actual) if actual.has_incomplete_tuple_evidence() => true,
        (ValueType::TypeParameter(name), actual) => match substitutions.get(name) {
            Some(previous) if previous == actual => true,
            Some(_) => false,
            None => {
                substitutions.insert(name.clone(), actual.clone());
                true
            }
        },
        (ValueType::List(expected), ValueType::List(actual)) => {
            unify_type(expected, actual, substitutions)
        }
        (ValueType::Tuple(expected), ValueType::Tuple(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| unify_type(expected, actual, substitutions))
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
            expected_arguments
                .iter()
                .zip(actual_arguments)
                .all(|(expected, actual)| unify_type(expected, actual, substitutions))
        }
        (ValueType::Any, _) | (_, ValueType::Any) => true,
        _ => expected == actual,
    }
}

struct TupleArmWitness {
    span: Span,
    kind: TupleArmWitnessKind,
}

enum TupleArmWitnessKind {
    Tuple(Vec<TupleArmWitness>),
    Slot(ValueType),
}

impl TupleArmWitness {
    fn new(value_type: &ValueType, expression: Option<&Expression>, span: Span) -> Self {
        let span = expression.map_or(span, Expression::span);
        let kind = match value_type {
            ValueType::Tuple(slots) => TupleArmWitnessKind::Tuple(
                slots
                    .iter()
                    .enumerate()
                    .map(|(index, slot)| Self::new(slot, tuple_arm_slot(expression, index), span))
                    .collect(),
            ),
            other => TupleArmWitnessKind::Slot(other.clone()),
        };
        Self { span, kind }
    }

    fn value_type(&self) -> ValueType {
        match &self.kind {
            TupleArmWitnessKind::Tuple(slots) => {
                ValueType::Tuple(slots.iter().map(Self::value_type).collect())
            }
            TupleArmWitnessKind::Slot(slot) => slot.clone(),
        }
    }

    fn merge(
        &mut self,
        mut joined: Option<&mut ValueType>,
        next: &ValueType,
        expression: Option<&Expression>,
        span: Span,
    ) -> Result<(), TupleArmConflict> {
        use TupleArmWitnessKind::{Slot, Tuple};

        let span = expression.map_or(span, Expression::span);
        if matches!(next, ValueType::Any | ValueType::Unknown) {
            if let Some(joined) = joined
                && *joined != ValueType::Unknown
            {
                *joined = next.clone();
            }
            return Ok(());
        }
        match (&mut self.kind, next) {
            (Slot(ValueType::Any | ValueType::Unknown), _) => {
                *self = Self::new(next, expression, span);
            }
            (Slot(witness @ ValueType::EmptyList), ValueType::List(_)) => {
                *witness = next.clone();
                self.span = span;
                if let Some(joined @ ValueType::EmptyList) = joined {
                    *joined = next.clone();
                }
            }
            (Slot(ValueType::List(_)), ValueType::EmptyList) => {}
            (Tuple(witness), ValueType::Tuple(next)) if witness.len() == next.len() => {
                for (index, (witness, next)) in witness.iter_mut().zip(next).enumerate() {
                    let joined = joined.as_deref_mut().and_then(|joined| match joined {
                        ValueType::Tuple(joined) => Some(&mut joined[index]),
                        _ => None,
                    });
                    witness.merge(joined, next, tuple_arm_slot(expression, index), span)?;
                }
            }
            (Slot(witness), next) if witness == next => {}
            _ => {
                return Err(TupleArmConflict {
                    span,
                    related_span: self.span,
                    expected: self.value_type().to_string(),
                    actual: next.to_string(),
                });
            }
        }
        Ok(())
    }
}

struct TupleArmConflict {
    span: Span,
    related_span: Span,
    expected: String,
    actual: String,
}

fn tuple_arm_slot(expression: Option<&Expression>, index: usize) -> Option<&Expression> {
    let mut expression = expression?;
    while let ExpressionKind::GroupedJob(chain) = expression.kind() {
        expression = single_value_expression(chain)?;
    }
    match expression.kind() {
        ExpressionKind::Tuple(tuple) => tuple.elements.get(index),
        _ => None,
    }
}

/// Singular nominal identity: defining canonical module plus declared name.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NominalTypeId {
    module: ModuleId,
    name: String,
}

impl NominalTypeId {
    pub(crate) fn new(module: ModuleId, name: String) -> Self {
        Self { module, name }
    }
    pub(crate) fn standard(module: &str, name: &str) -> Self {
        Self {
            module: ModuleId::standard("std", module),
            name: name.to_owned(),
        }
    }

    pub(crate) fn project(module: &str, name: &str) -> Self {
        Self {
            module: ModuleId::standard("project", module),
            name: name.to_owned(),
        }
    }

    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        &self.module
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

pub(crate) fn is_opaque_operational_nominal(id: &NominalTypeId) -> bool {
    match id.module().origin() {
        ModuleOrigin::Standard { namespace, module } if namespace == "project" => {
            matches!(module.as_str(), "tools" | "endpoints" | "secrets")
        }
        ModuleOrigin::Standard { namespace, module } if namespace == "std" => {
            (module == "http" && id.name() == "SecretHeader")
                || (module == "docker" && id.name() == "TargetIdentity")
        }
        _ => false,
    }
}

/// One checked field in a nominal record declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalTypeField {
    name: String,
    value_type: ValueType,
    span: Span,
}

/// One resolved invariant parameter on a generic nominal or callable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedTypeParameter {
    name: String,
    constraints: Vec<TypeConstraint>,
    span: Span,
}

impl ResolvedTypeParameter {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn constraints(&self) -> &[TypeConstraint] {
        &self.constraints
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// One checked constructor in a closed nominal variant type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalVariant {
    name: String,
    payload: Arc<[ValueType]>,
    span: Span,
}

impl NominalVariant {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn payload(&self) -> &[ValueType] {
        &self.payload
    }

    pub(crate) fn shared_payload(&self) -> Arc<[ValueType]> {
        Arc::clone(&self.payload)
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NominalTypeKind {
    Record,
    Variant,
}

impl NominalTypeField {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn value_type(&self) -> &ValueType {
        &self.value_type
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// Immutable declaration metadata shared by checker, help, and editor queries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalType {
    id: NominalTypeId,
    declaration_span: Span,
    kind: NominalTypeKind,
    type_parameters: Vec<ResolvedTypeParameter>,
    fields: Vec<NominalTypeField>,
    variants: Vec<NominalVariant>,
    variant_indices: BTreeMap<String, usize>,
}

impl NominalType {
    #[must_use]
    pub const fn id(&self) -> &NominalTypeId {
        &self.id
    }

    #[must_use]
    pub const fn declaration_span(&self) -> Span {
        self.declaration_span
    }

    #[must_use]
    pub const fn kind(&self) -> NominalTypeKind {
        self.kind
    }

    #[must_use]
    pub fn type_parameters(&self) -> &[ResolvedTypeParameter] {
        &self.type_parameters
    }

    #[must_use]
    pub fn fields(&self) -> &[NominalTypeField] {
        &self.fields
    }

    #[must_use]
    pub fn variants(&self) -> &[NominalVariant] {
        &self.variants
    }

    pub(crate) fn variant(&self, name: &str) -> Option<&NominalVariant> {
        self.variant_indices
            .get(name)
            .map(|&index| &self.variants[index])
    }
}

/// One source annotation resolved to a built-in value type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedTypeAnnotation {
    span: Span,
    value_type: ValueType,
}

impl ResolvedTypeAnnotation {
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    #[must_use]
    pub const fn value_type(&self) -> &ValueType {
        &self.value_type
    }
}

/// One resolved named-function parameter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionParameterSignature {
    name: String,
    declaration_span: Span,
    value_type: ValueType,
    annotation_span: Option<Span>,
}

impl FunctionParameterSignature {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn declaration_span(&self) -> Span {
        self.declaration_span
    }

    #[must_use]
    pub const fn value_type(&self) -> &ValueType {
        &self.value_type
    }

    #[must_use]
    pub const fn annotation_span(&self) -> Option<Span> {
        self.annotation_span
    }
}

/// A named function's resolved non-executing signature.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionSignature {
    kind: CallableKind,
    name: String,
    declaration_span: Span,
    type_parameters: Vec<ResolvedTypeParameter>,
    parameters: Vec<FunctionParameterSignature>,
    result: ValueType,
    result_annotation_span: Option<Span>,
    documentation: Option<Documentation>,
    declared_effects: Vec<DeclaredEffect>,
    downstream: crate::seam::DownstreamCallMetadata,
}

/// The source declaration that owns one shared callable signature.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallableKind {
    Function,
    Action,
}

/// The stable module-qualified identity of one typed action contract.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ActionId {
    module: ModuleId,
    name: String,
    contract_digest: String,
}

impl ActionId {
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        &self.module
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Lowercase SHA-256 over the normalized signature, effects, and source graph.
    #[must_use]
    pub fn contract_digest(&self) -> &str {
        &self.contract_digest
    }

    #[must_use]
    pub fn qualified_name(&self) -> String {
        format!("{}::{}", self.module.path().display(), self.name)
    }
}

/// One normalized source-order effect request declared by an action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeclaredEffect {
    capability: String,
    arguments: Vec<String>,
    project_bindings: Vec<Option<(String, String)>>,
    span: Span,
}

impl DeclaredEffect {
    #[must_use]
    pub fn capability(&self) -> &str {
        &self.capability
    }

    #[must_use]
    pub fn arguments(&self) -> &[String] {
        &self.arguments
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    pub(crate) fn project_binding(&self, index: usize) -> Option<(&str, &str)> {
        self.project_bindings
            .get(index)
            .and_then(Option::as_ref)
            .map(|(module, name)| (module.as_str(), name.as_str()))
    }

    fn canonical(&self) -> String {
        format!("{}({})", self.capability, self.arguments.join(","))
    }
}

/// One action's shared callable signature and exact static request set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionSignature {
    id: ActionId,
    callable: FunctionSignature,
    effects: Vec<DeclaredEffect>,
    dependencies: Vec<ActionId>,
}

impl ActionSignature {
    #[must_use]
    pub const fn id(&self) -> &ActionId {
        &self.id
    }

    #[must_use]
    pub const fn callable(&self) -> &FunctionSignature {
        &self.callable
    }

    /// Requests in source order, with repeated secret reveals retained for cardinality checks.
    #[must_use]
    pub fn effects(&self) -> &[DeclaredEffect] {
        &self.effects
    }

    /// Direct statically named action callees in first source-call order.
    #[must_use]
    pub fn dependencies(&self) -> &[ActionId] {
        &self.dependencies
    }
}

/// Action contracts indexed by canonical defining module.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleActionRegistry {
    by_module: BTreeMap<ModuleId, Vec<ActionSignature>>,
}

impl ModuleActionRegistry {
    #[must_use]
    pub fn actions(&self, module: &ModuleId) -> &[ActionSignature] {
        self.by_module.get(module).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn action(&self, module: &ModuleId, name: &str) -> Option<&ActionSignature> {
        self.actions(module)
            .iter()
            .find(|action| action.id().name() == name)
    }

    fn analyze(
        graph: &ModuleGraph,
        sources: &ModuleSourceRegistry,
        aliases: &ModuleAliasRegistry,
        types: &mut ModuleTypeRegistry,
        names: &ModuleNameRegistry,
        control: &AnalysisControl,
    ) -> Result<Self, Vec<ModuleActionError>> {
        let graph_digest = source_graph_digest(graph, sources);
        let mut registry = Self::default();
        let mut errors = Vec::new();
        for entry in sources.entries() {
            if control.is_cancelled() {
                break;
            }
            let mut actions = Vec::new();
            for statement in entry.script().statements() {
                if control.is_cancelled() {
                    break;
                }
                let StatementKind::Action(action) = statement.kind() else {
                    continue;
                };
                let name = entry
                    .source()
                    .slice(action.name.span())
                    .expect("action name belongs to its source")
                    .to_owned();
                for parameter in &action.parameters {
                    if parameter.type_annotation.is_none() {
                        errors.push(ModuleActionError::UntypedParameter {
                            module: entry.module().clone(),
                            action: name.clone(),
                            span: parameter.span,
                        });
                    }
                }
                if action.effects.len() > 64 {
                    errors.push(ModuleActionError::TooManyEffects {
                        module: entry.module().clone(),
                        action: name.clone(),
                        span: action.name.span(),
                        count: action.effects.len(),
                    });
                }
                let mut effects = Vec::new();
                let mut seen = BTreeSet::new();
                for request in action.effects.iter().take(65) {
                    if control.is_cancelled() {
                        break;
                    }
                    match normalize_declared_effect(entry, request, aliases) {
                        Ok(effect) => {
                            let first_declaration = seen.insert(effect.canonical());
                            if first_declaration || effect.capability() == "secret.reveal" {
                                effects.push(effect);
                            }
                        }
                        Err(error) => errors.push(*error),
                    }
                }
                let Some(mut callable) =
                    types.function(entry.module(), action.name.span()).cloned()
                else {
                    continue;
                };
                let digest =
                    action_contract_digest(entry.module(), &callable, &effects, &graph_digest);
                let id = ActionId {
                    module: entry.module().clone(),
                    name,
                    contract_digest: digest,
                };
                callable.declared_effects = effects.clone();
                callable.downstream = callable.downstream.with_action(id.clone());
                if let Some(signature) = types.by_module.get_mut(entry.module()).and_then(|types| {
                    types
                        .functions
                        .iter_mut()
                        .find(|signature| signature.declaration_span() == action.name.span())
                }) {
                    *signature = callable.clone();
                }
                actions.push(ActionSignature {
                    id,
                    callable,
                    effects,
                    dependencies: Vec::new(),
                });
            }
            registry.by_module.insert(entry.module().clone(), actions);
        }
        if !control.is_cancelled() {
            validate_action_call_graph(&mut registry, sources, types, names, control, &mut errors);
        }
        if errors.is_empty() {
            Ok(registry)
        } else {
            Err(errors)
        }
    }
}

type ActionKey = (ModuleId, String);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CallOwnerKind {
    Function,
    Action,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CallableRead {
    span: Span,
    is_callee: bool,
}

fn validate_action_call_graph(
    registry: &mut ModuleActionRegistry,
    sources: &ModuleSourceRegistry,
    types: &ModuleTypeRegistry,
    names: &ModuleNameRegistry,
    control: &AnalysisControl,
    errors: &mut Vec<ModuleActionError>,
) {
    if control.is_cancelled() {
        return;
    }
    let action_count = registry.by_module.values().map(Vec::len).sum::<usize>();
    if action_count > 1_024
        && let Some(action) = registry.by_module.values().flatten().next()
    {
        errors.push(ModuleActionError::TooManyActions {
            module: action.id.module().clone(),
            span: action.callable().declaration_span(),
            count: action_count,
        });
        return;
    }

    let mut edges = BTreeMap::<ActionKey, Vec<(ActionKey, Span)>>::new();
    for entry in sources.entries() {
        if control.is_cancelled() {
            return;
        }
        validate_module_action_values(entry, registry, types, names, control, errors);
        validate_callable_definitions(
            entry,
            entry.script().statements(),
            registry,
            types,
            names,
            control,
            &mut edges,
            errors,
        );
    }
    for calls in edges.values_mut() {
        calls.sort_by_key(|(_, span)| span.start());
        calls.dedup_by(|left, right| left.0 == right.0);
    }

    let action_ids = registry
        .by_module
        .values()
        .flatten()
        .map(|action| {
            (
                (action.id.module().clone(), action.id.name().to_owned()),
                action.id.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for actions in registry.by_module.values_mut() {
        for action in actions {
            let key = (action.id.module().clone(), action.id.name().to_owned());
            action.dependencies = edges
                .get(&key)
                .into_iter()
                .flatten()
                .filter_map(|(callee, _)| action_ids.get(callee).cloned())
                .collect();
        }
    }

    for (caller, calls) in &edges {
        if control.is_cancelled() {
            return;
        }
        let Some(caller_action) = registry.action(&caller.0, &caller.1) else {
            continue;
        };
        let caller_effects = caller_action
            .effects()
            .iter()
            .map(DeclaredEffect::canonical)
            .collect::<BTreeSet<_>>();
        for (callee, call_span) in calls {
            let Some(callee_action) = registry.action(&callee.0, &callee.1) else {
                continue;
            };
            for effect in callee_action.effects() {
                if !caller_effects.contains(&effect.canonical()) {
                    errors.push(ModuleActionError::MissingCalleeEffect {
                        module: caller.0.clone(),
                        action: caller.1.clone(),
                        callee: callee.1.clone(),
                        effect: effect.canonical(),
                        span: *call_span,
                    });
                }
            }
        }
    }

    let mut cycle_states = BTreeMap::<ActionKey, u8>::new();
    for action in registry.by_module.values().flatten() {
        if control.is_cancelled() {
            return;
        }
        let key = (action.id.module().clone(), action.id.name().to_owned());
        detect_action_cycles(&key, 1, &edges, &mut cycle_states, control, errors);
    }
    let mut reported_depths = BTreeSet::new();
    let mut greatest_depth = BTreeMap::new();
    for action in registry.by_module.values().flatten() {
        if control.is_cancelled() {
            return;
        }
        let key = (action.id.module().clone(), action.id.name().to_owned());
        check_action_depth(
            &key,
            1,
            &edges,
            &mut BTreeSet::new(),
            &mut greatest_depth,
            &mut reported_depths,
            control,
            errors,
        );
    }
}

fn validate_module_action_values(
    entry: &RegisteredModuleSource,
    registry: &ModuleActionRegistry,
    types: &ModuleTypeRegistry,
    names: &ModuleNameRegistry,
    control: &AnalysisControl,
    errors: &mut Vec<ModuleActionError>,
) {
    let reads = CallableReadCollector::collect(entry.script().statements(), &[], control);
    for read in reads.into_iter().filter(|read| !read.is_callee) {
        if control.is_cancelled() {
            return;
        }
        let Some(reference) = names.reference(entry.module(), read.span) else {
            continue;
        };
        let (target_module, declaration_span) = match reference.target() {
            ModuleReferenceTarget::Local {
                module,
                declaration_span,
            } => (module, *declaration_span),
            ModuleReferenceTarget::Imported {
                target_module,
                declaration_span,
                ..
            } => (target_module, *declaration_span),
            ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => {
                continue;
            }
        };
        let Some(signature) = types.function(target_module, declaration_span) else {
            continue;
        };
        if signature.kind() == CallableKind::Action
            && registry.action(target_module, signature.name()).is_some()
        {
            errors.push(ModuleActionError::ActionValue {
                module: entry.module().clone(),
                action: signature.name().to_owned(),
                span: read.span,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_callable_definitions(
    entry: &RegisteredModuleSource,
    statements: &[Statement],
    registry: &ModuleActionRegistry,
    types: &ModuleTypeRegistry,
    names: &ModuleNameRegistry,
    control: &AnalysisControl,
    edges: &mut BTreeMap<ActionKey, Vec<(ActionKey, Span)>>,
    errors: &mut Vec<ModuleActionError>,
) {
    for statement in statements {
        if control.is_cancelled() {
            return;
        }
        match statement.kind() {
            StatementKind::Function(function) => {
                validate_callable_body(
                    entry,
                    CallOwnerKind::Function,
                    entry
                        .source()
                        .slice(function.name.span())
                        .expect("function name belongs to its source"),
                    &function.parameters,
                    &function.body,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
                validate_callable_definitions(
                    entry,
                    &function.body.statements,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
            }
            StatementKind::Action(action) => {
                validate_callable_body(
                    entry,
                    CallOwnerKind::Action,
                    entry
                        .source()
                        .slice(action.name.span())
                        .expect("action name belongs to its source"),
                    &action.parameters,
                    &action.body,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
                validate_callable_definitions(
                    entry,
                    &action.body.statements,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
            }
            StatementKind::If(statement) => {
                validate_callable_definitions(
                    entry,
                    &statement.then_block.statements,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
                match &statement.else_branch {
                    Some(ElseBranch::Block(block)) => validate_callable_definitions(
                        entry,
                        &block.statements,
                        registry,
                        types,
                        names,
                        control,
                        edges,
                        errors,
                    ),
                    Some(ElseBranch::If(nested)) => {
                        let nested =
                            Statement::new(StatementKind::If(nested.kind().clone()), nested.span());
                        validate_callable_definitions(
                            entry,
                            std::slice::from_ref(&nested),
                            registry,
                            types,
                            names,
                            control,
                            edges,
                            errors,
                        );
                    }
                    None => {}
                }
            }
            StatementKind::While(statement) => validate_callable_definitions(
                entry,
                &statement.body.statements,
                registry,
                types,
                names,
                control,
                edges,
                errors,
            ),
            StatementKind::For(statement) => validate_callable_definitions(
                entry,
                &statement.body.statements,
                registry,
                types,
                names,
                control,
                edges,
                errors,
            ),
            StatementKind::Match(statement) => {
                for arm in &statement.arms {
                    validate_callable_definitions(
                        entry,
                        &arm.body.statements,
                        registry,
                        types,
                        names,
                        control,
                        edges,
                        errors,
                    );
                }
            }
            StatementKind::Try(statement) => {
                validate_callable_definitions(
                    entry,
                    &statement.try_block.statements,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
                validate_callable_definitions(
                    entry,
                    &statement.catch_block.statements,
                    registry,
                    types,
                    names,
                    control,
                    edges,
                    errors,
                );
            }
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_)
            | StatementKind::Declaration(_)
            | StatementKind::IndexedAssignment(_)
            | StatementKind::Assignment(_)
            | StatementKind::Environment(_)
            | StatementKind::Task(_)
            | StatementKind::Throw(_)
            | StatementKind::Control(_)
            | StatementKind::Job(_) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_callable_body(
    entry: &RegisteredModuleSource,
    owner_kind: CallOwnerKind,
    owner_name: &str,
    parameters: &[opaal_syntax::Parameter],
    body: &Block,
    registry: &ModuleActionRegistry,
    types: &ModuleTypeRegistry,
    names: &ModuleNameRegistry,
    control: &AnalysisControl,
    edges: &mut BTreeMap<ActionKey, Vec<(ActionKey, Span)>>,
    errors: &mut Vec<ModuleActionError>,
) {
    let reads = CallableReadCollector::collect(&body.statements, parameters, control);
    for read in reads {
        if control.is_cancelled() {
            return;
        }
        let Some(reference) = names.reference(entry.module(), read.span) else {
            continue;
        };
        let (target_module, declaration_span) = match reference.target() {
            ModuleReferenceTarget::Local {
                module,
                declaration_span,
            } => (module, *declaration_span),
            ModuleReferenceTarget::Imported {
                target_module,
                declaration_span,
                ..
            } => (target_module, *declaration_span),
            ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => {
                continue;
            }
        };
        let Some(signature) = types.function(target_module, declaration_span) else {
            continue;
        };
        if signature.kind() != CallableKind::Action
            || registry.action(target_module, signature.name()).is_none()
        {
            continue;
        }
        if !read.is_callee {
            errors.push(ModuleActionError::ActionValue {
                module: entry.module().clone(),
                action: signature.name().to_owned(),
                span: read.span,
            });
        } else if owner_kind == CallOwnerKind::Function {
            errors.push(ModuleActionError::FunctionCallsAction {
                module: entry.module().clone(),
                function: owner_name.to_owned(),
                action: signature.name().to_owned(),
                span: read.span,
            });
        } else {
            edges
                .entry((entry.module().clone(), owner_name.to_owned()))
                .or_default()
                .push((
                    (target_module.clone(), signature.name().to_owned()),
                    read.span,
                ));
        }
    }
}

fn detect_action_cycles(
    action: &ActionKey,
    depth: usize,
    edges: &BTreeMap<ActionKey, Vec<(ActionKey, Span)>>,
    states: &mut BTreeMap<ActionKey, u8>,
    control: &AnalysisControl,
    errors: &mut Vec<ModuleActionError>,
) {
    if control.is_cancelled() || matches!(states.get(action).copied(), Some(1 | 2)) {
        return;
    }
    states.insert(action.clone(), 1);
    for (callee, span) in edges.get(action).into_iter().flatten() {
        if control.is_cancelled() {
            return;
        }
        if states.get(callee) == Some(&1) {
            errors.push(ModuleActionError::CallCycle {
                module: action.0.clone(),
                action: action.1.clone(),
                callee: callee.1.clone(),
                span: *span,
            });
        } else if depth < 64 {
            detect_action_cycles(callee, depth + 1, edges, states, control, errors);
        }
    }
    states.insert(action.clone(), 2);
}

#[allow(clippy::too_many_arguments)]
fn check_action_depth(
    action: &ActionKey,
    depth: usize,
    edges: &BTreeMap<ActionKey, Vec<(ActionKey, Span)>>,
    path: &mut BTreeSet<ActionKey>,
    greatest_depth: &mut BTreeMap<ActionKey, usize>,
    reported: &mut BTreeSet<(ActionKey, usize)>,
    control: &AnalysisControl,
    errors: &mut Vec<ModuleActionError>,
) {
    if control.is_cancelled()
        || greatest_depth
            .get(action)
            .is_some_and(|greatest| *greatest >= depth)
    {
        return;
    }
    greatest_depth.insert(action.clone(), depth);
    if !path.insert(action.clone()) {
        return;
    }
    for (callee, span) in edges.get(action).into_iter().flatten() {
        if control.is_cancelled() {
            return;
        }
        let next_depth = depth + 1;
        if next_depth > 64 {
            if reported.insert((action.clone(), span.start())) {
                errors.push(ModuleActionError::CallDepth {
                    module: action.0.clone(),
                    action: action.1.clone(),
                    span: *span,
                    depth: next_depth,
                });
            }
        } else {
            check_action_depth(
                callee,
                next_depth,
                edges,
                path,
                greatest_depth,
                reported,
                control,
                errors,
            );
        }
    }
    path.remove(action);
}

struct CallableReadCollector<'a> {
    reads: Vec<CallableRead>,
    control: &'a AnalysisControl,
}

impl<'a> CallableReadCollector<'a> {
    fn collect(
        statements: &[Statement],
        parameters: &[opaal_syntax::Parameter],
        control: &'a AnalysisControl,
    ) -> Vec<CallableRead> {
        let mut collector = Self {
            reads: Vec::new(),
            control,
        };
        for parameter in parameters {
            collector.pattern_selections(&parameter.pattern);
        }
        collector.statements(statements);
        collector.reads
    }

    fn statements(&mut self, statements: &[Statement]) {
        for statement in statements {
            if self.control.is_cancelled() {
                return;
            }
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: &Statement) {
        if self.control.is_cancelled() {
            return;
        }
        match statement.kind() {
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_)
            | StatementKind::Function(_)
            | StatementKind::Action(_)
            | StatementKind::Task(_) => {}
            StatementKind::Declaration(declaration) => {
                self.expression(&declaration.value);
                self.pattern_selections(&declaration.pattern);
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.expression(&assignment.index);
                self.expression(&assignment.value);
            }
            StatementKind::Assignment(assignment) => self.expression(&assignment.value),
            StatementKind::Environment(environment) => {
                if let opaal_syntax::EnvironmentStatement::Export { value, .. } = environment {
                    self.expression(value);
                }
            }
            StatementKind::If(statement) => {
                self.chain(&statement.condition);
                self.statements(&statement.then_block.statements);
                match &statement.else_branch {
                    Some(ElseBranch::Block(block)) => self.statements(&block.statements),
                    Some(ElseBranch::If(nested)) => self.statement(&Statement::new(
                        StatementKind::If(nested.kind().clone()),
                        nested.span(),
                    )),
                    None => {}
                }
            }
            StatementKind::While(statement) => {
                self.chain(&statement.condition);
                self.statements(&statement.body.statements);
            }
            StatementKind::For(statement) => {
                self.expression(&statement.iterable);
                self.statements(&statement.body.statements);
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value);
                for arm in &statement.arms {
                    self.pattern_selections(&arm.pattern);
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.statements(&arm.body.statements);
                }
            }
            StatementKind::Try(statement) => {
                self.statements(&statement.try_block.statements);
                self.statements(&statement.catch_block.statements);
            }
            StatementKind::Throw(expression) => self.expression(expression),
            StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
                self.expression(expression)
            }
            StatementKind::Control(
                ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
            ) => {}
            StatementKind::Job(job) => self.chain(&job.chain),
        }
    }

    fn chain(&mut self, chain: &ConditionalChain) {
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                for stage in pipeline.stages() {
                    if self.control.is_cancelled() {
                        return;
                    }
                    match stage.kind() {
                        StageKind::Expression(expression) => self.expression(expression),
                        StageKind::Command(command) => {
                            self.word(command.head.word());
                            for item in &command.items {
                                match item.kind() {
                                    CommandItemKind::Word(word) => self.word(word),
                                    CommandItemKind::Closure(closure) => self.chain(&closure.body),
                                    CommandItemKind::Redirection(redirection) => match redirection
                                        .kind()
                                    {
                                        RedirectionKind::Input { target, .. } => self.word(target),
                                        RedirectionKind::File(file) => self.word(&file.target),
                                        RedirectionKind::Duplicate { .. }
                                        | RedirectionKind::Close { .. } => {}
                                    },
                                    CommandItemKind::Spread(expression) => {
                                        self.expression(expression)
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn pattern_selections(&mut self, pattern: &Pattern) {
        for expression in
            opaal_syntax::value_matches_in_pattern(pattern, &|| self.control.is_cancelled())
        {
            self.expression(expression);
        }
    }

    fn expression(&mut self, expression: &Expression) {
        if self.control.is_cancelled() {
            return;
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal),
            ExpressionKind::Builtin(_) => {}
            ExpressionKind::Name(_) | ExpressionKind::Qualified(_) => {
                self.reads.push(CallableRead {
                    span: expression.span(),
                    is_callee: false,
                })
            }
            ExpressionKind::Tuple(tuple) => {
                for element in &tuple.elements {
                    self.expression(element);
                }
            }
            ExpressionKind::List(elements) => elements
                .iter()
                .for_each(|element| self.expression(element.expression())),
            ExpressionKind::ListComprehension(comprehension) => {
                for operand in comprehension.operands() {
                    self.expression(operand);
                }
            }
            ExpressionKind::Record(entries) => {
                for entry in entries {
                    if let RecordKey::DoubleQuoted(part) = &entry.key {
                        self.word_part(part);
                    }
                    self.expression(&entry.value);
                }
            }
            ExpressionKind::NominalRecord(record) => record
                .fields
                .iter()
                .for_each(|field| self.expression(&field.value)),
            ExpressionKind::Closure(closure) => {
                for parameter in &closure.parameters {
                    self.pattern_selections(&parameter.pattern);
                }
                self.chain(&closure.body);
            }
            ExpressionKind::GroupedJob(chain) => self.chain(chain),
            ExpressionKind::If(branch) => {
                for arm in &branch.arms {
                    self.chain(&arm.condition);
                    self.expression(&arm.value);
                }
                self.expression(&branch.fallback);
            }
            ExpressionKind::Match(selection) => {
                self.expression(&selection.subject);
                for arm in &selection.arms {
                    for literal in arm.pattern.literals() {
                        self.literal(literal);
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.expression(&arm.value);
                }
            }
            ExpressionKind::Call(call) => {
                if matches!(
                    call.callee.kind(),
                    ExpressionKind::Name(_) | ExpressionKind::Qualified(_)
                ) {
                    self.reads.push(CallableRead {
                        span: call.callee.span(),
                        is_callee: true,
                    });
                } else {
                    self.expression(&call.callee);
                }
                for argument in &call.arguments {
                    self.expression(argument);
                }
            }
            ExpressionKind::Index(index) => {
                self.expression(&index.target);
                self.expression(&index.index);
            }
            ExpressionKind::Slice(slice) => {
                for operand in slice.operands() {
                    self.expression(operand);
                }
            }
            ExpressionKind::Member(member) => self.expression(&member.target),
            ExpressionKind::Unary(unary) => self.expression(&unary.operand),
            ExpressionKind::Binary(binary) => {
                self.expression(&binary.left);
                self.expression(&binary.right);
            }
        }
    }

    fn literal(&mut self, literal: &opaal_syntax::Literal) {
        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
            for part in parts {
                self.word_part(part);
            }
        }
    }

    fn word(&mut self, word: &Word) {
        for part in word.parts() {
            if self.control.is_cancelled() {
                return;
            }
            self.word_part(part);
        }
    }

    fn word_part(&mut self, part: &WordPart) {
        if self.control.is_cancelled() {
            return;
        }
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => parts.iter().for_each(|part| self.word_part(part)),
            WordPartKind::Interpolation(expression) => self.expression(expression),
            WordPartKind::Bare
            | WordPartKind::BareEscape
            | WordPartKind::SingleQuoted
            | WordPartKind::DoubleText
            | WordPartKind::DoubleEscape
            | WordPartKind::EscapedBrace => {}
        }
    }
}

fn normalize_declared_effect(
    entry: &RegisteredModuleSource,
    request: &opaal_syntax::EffectRequest,
    aliases: &ModuleAliasRegistry,
) -> Result<DeclaredEffect, Box<ModuleActionError>> {
    let source = entry.source();
    let family = source
        .slice(request.capability.family.span())
        .expect("capability family belongs to its source");
    let operation = source
        .slice(request.capability.operation.span())
        .expect("capability operation belongs to its source");
    let capability = format!("{family}.{operation}");
    let expected = match capability.as_str() {
        "filesystem.read" | "filesystem.write" | "process.run" | "network.http" => 1,
        "secret.reveal" => 2,
        "clock.wall" | "clock.monotonic" | "entropy.system" | "stdin.read" | "stdout.write"
        | "stderr.write" => 0,
        _ => {
            return Err(Box::new(ModuleActionError::UnknownCapability {
                module: entry.module().clone(),
                capability,
                span: request.capability.span,
            }));
        }
    };
    if request.arguments.len() != expected {
        return Err(Box::new(ModuleActionError::InvalidEffectArity {
            module: entry.module().clone(),
            capability,
            span: request.span,
            expected,
            actual: request.arguments.len(),
        }));
    }
    let arguments = request
        .arguments
        .iter()
        .map(|argument| match argument {
            opaal_syntax::StaticEffectArgument::Qualified(name) => {
                let segments = name
                    .segments
                    .iter()
                    .map(|segment| {
                        source
                            .slice(segment.span())
                            .expect("effect argument segment belongs to its source")
                    })
                    .collect::<Vec<_>>();
                let Some((binding, qualifiers)) = segments.split_last() else {
                    return Ok((String::new(), None));
                };
                if let Some(ModuleId {
                    origin: ModuleOrigin::Standard { namespace, module },
                    ..
                }) = aliases.resolve(entry.module(), qualifiers)
                    && namespace == "project"
                {
                    Ok((
                        format!("project::{module}::{binding}"),
                        Some((module.clone(), (*binding).to_owned())),
                    ))
                } else {
                    Ok((segments.join("::"), None))
                }
            }
            opaal_syntax::StaticEffectArgument::Literal(literal) => {
                if let LiteralKind::DoubleQuoted(parts) = literal.kind()
                    && parts.iter().any(|part| {
                        !matches!(
                            part.kind(),
                            WordPartKind::DoubleText | WordPartKind::DoubleEscape
                        )
                    })
                {
                    return Err(Box::new(ModuleActionError::DynamicEffectArgument {
                        module: entry.module().clone(),
                        span: argument.span(),
                    }));
                }
                Ok((
                    source
                        .slice(argument.span())
                        .expect("effect argument belongs to its source")
                        .to_owned(),
                    None,
                ))
            }
        })
        .collect::<Result<Vec<_>, Box<ModuleActionError>>>()?;
    let (arguments, project_bindings) = arguments.into_iter().unzip();
    Ok(DeclaredEffect {
        capability,
        arguments,
        project_bindings,
        span: request.span,
    })
}

fn source_graph_digest(graph: &ModuleGraph, sources: &ModuleSourceRegistry) -> String {
    let mut digest = Sha256::new();
    for module in graph.modules() {
        digest.update(module.path().as_os_str().as_encoded_bytes());
        digest.update([0]);
        if let Some(source) = sources.source(module) {
            digest.update(source.text().as_bytes());
        }
        digest.update([0xff]);
    }
    hex_digest(digest.finalize().as_slice())
}

fn action_contract_digest(
    module: &ModuleId,
    callable: &FunctionSignature,
    effects: &[DeclaredEffect],
    graph_digest: &str,
) -> String {
    let mut normalized = String::new();
    normalized.push_str(&module.path().to_string_lossy());
    normalized.push('\0');
    normalized.push_str(callable.name());
    for parameter in callable.parameters() {
        normalized.push('\0');
        normalized.push_str(parameter.name());
        normalized.push(':');
        normalized.push_str(&parameter.value_type().to_string());
    }
    normalized.push_str("->");
    normalized.push_str(&callable.result().to_string());
    let mut canonical_effects = effects
        .iter()
        .map(DeclaredEffect::canonical)
        .collect::<Vec<_>>();
    canonical_effects.sort();
    for effect in canonical_effects {
        normalized.push('\0');
        normalized.push_str(&effect);
    }
    normalized.push('\0');
    normalized.push_str(graph_digest);
    hex_digest(Sha256::digest(normalized.as_bytes()).as_slice())
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

/// A static action-contract failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleActionError {
    UntypedParameter {
        module: ModuleId,
        action: String,
        span: Span,
    },
    UnknownCapability {
        module: ModuleId,
        capability: String,
        span: Span,
    },
    InvalidEffectArity {
        module: ModuleId,
        capability: String,
        span: Span,
        expected: usize,
        actual: usize,
    },
    TooManyEffects {
        module: ModuleId,
        action: String,
        span: Span,
        count: usize,
    },
    FunctionCallsAction {
        module: ModuleId,
        function: String,
        action: String,
        span: Span,
    },
    ActionValue {
        module: ModuleId,
        action: String,
        span: Span,
    },
    MissingCalleeEffect {
        module: ModuleId,
        action: String,
        callee: String,
        effect: String,
        span: Span,
    },
    CallCycle {
        module: ModuleId,
        action: String,
        callee: String,
        span: Span,
    },
    TooManyActions {
        module: ModuleId,
        span: Span,
        count: usize,
    },
    CallDepth {
        module: ModuleId,
        action: String,
        span: Span,
        depth: usize,
    },
    DynamicEffectArgument {
        module: ModuleId,
        span: Span,
    },
}

impl ModuleActionError {
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        match self {
            Self::UntypedParameter { module, .. }
            | Self::UnknownCapability { module, .. }
            | Self::InvalidEffectArity { module, .. }
            | Self::TooManyEffects { module, .. }
            | Self::FunctionCallsAction { module, .. }
            | Self::ActionValue { module, .. }
            | Self::MissingCalleeEffect { module, .. }
            | Self::CallCycle { module, .. }
            | Self::TooManyActions { module, .. }
            | Self::CallDepth { module, .. }
            | Self::DynamicEffectArgument { module, .. } => module,
        }
    }

    #[must_use]
    pub fn diagnostic(&self) -> Diagnostic {
        let (code, span, label) = match self {
            Self::UntypedParameter { span, .. } => (
                "ACT001",
                *span,
                "action parameters require explicit types".to_owned(),
            ),
            Self::UnknownCapability { span, .. } => (
                "ACT002",
                *span,
                "this capability is not in the OPAAL 1.0 taxonomy".to_owned(),
            ),
            Self::InvalidEffectArity {
                span,
                expected,
                actual,
                ..
            } => (
                "ACT003",
                *span,
                format!("expected {expected} static arguments, found {actual}"),
            ),
            Self::TooManyEffects { span, count, .. } => (
                "ACT004",
                *span,
                format!("action declares {count} requests; maximum is 64"),
            ),
            Self::FunctionCallsAction { span, .. } => {
                ("ACT005", *span, "functions cannot call actions".to_owned())
            }
            Self::ActionValue { span, .. } => (
                "ACT006",
                *span,
                "actions are static callees, not first-class values".to_owned(),
            ),
            Self::MissingCalleeEffect { span, effect, .. } => (
                "ACT007",
                *span,
                format!("the caller must also declare `{effect}`"),
            ),
            Self::CallCycle { span, .. } => (
                "ACT008",
                *span,
                "the static action call graph must be acyclic".to_owned(),
            ),
            Self::TooManyActions { span, count, .. } => (
                "ACT009",
                *span,
                format!("source closure contains {count} actions; maximum is 1024"),
            ),
            Self::CallDepth { span, depth, .. } => (
                "ACT010",
                *span,
                format!("action call depth is {depth}; maximum is 64"),
            ),
            Self::DynamicEffectArgument { span, .. } => (
                "ACT011",
                *span,
                "effect arguments must be statically literal".to_owned(),
            ),
        };
        Diagnostic::new(Severity::Error, code, self.to_string()).with_primary(span, label)
    }
}

impl fmt::Display for ModuleActionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UntypedParameter { action, .. } => {
                write!(formatter, "action `{action}` has an untyped parameter")
            }
            Self::UnknownCapability { capability, .. } => {
                write!(formatter, "unknown action capability `{capability}`")
            }
            Self::InvalidEffectArity {
                capability,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "capability `{capability}` expects {expected} arguments, found {actual}"
            ),
            Self::TooManyEffects { action, count, .. } => {
                write!(
                    formatter,
                    "action `{action}` declares {count} effect requests"
                )
            }
            Self::FunctionCallsAction {
                function, action, ..
            } => {
                write!(
                    formatter,
                    "function `{function}` cannot call action `{action}`"
                )
            }
            Self::ActionValue { action, .. } => {
                write!(formatter, "action `{action}` cannot be used as a value")
            }
            Self::MissingCalleeEffect {
                action,
                callee,
                effect,
                ..
            } => write!(
                formatter,
                "action `{action}` calls `{callee}` without declaring `{effect}`"
            ),
            Self::CallCycle { action, callee, .. } => {
                write!(formatter, "action call cycle from `{action}` to `{callee}`")
            }
            Self::TooManyActions { count, .. } => {
                write!(formatter, "source closure contains {count} actions")
            }
            Self::CallDepth { action, depth, .. } => {
                write!(formatter, "action `{action}` reaches call depth {depth}")
            }
            Self::DynamicEffectArgument { .. } => {
                formatter.write_str("effect argument contains a dynamic interpolation")
            }
        }
    }
}

impl std::error::Error for ModuleActionError {}

impl FunctionSignature {
    #[must_use]
    pub const fn kind(&self) -> CallableKind {
        self.kind
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn declaration_span(&self) -> Span {
        self.declaration_span
    }

    #[must_use]
    pub fn type_parameters(&self) -> &[ResolvedTypeParameter] {
        &self.type_parameters
    }

    #[must_use]
    pub fn parameters(&self) -> &[FunctionParameterSignature] {
        &self.parameters
    }

    #[must_use]
    pub const fn result(&self) -> &ValueType {
        &self.result
    }

    #[must_use]
    pub const fn result_annotation_span(&self) -> Option<Span> {
        self.result_annotation_span
    }

    /// Normalized documentation attached to this named definition.
    #[must_use]
    pub const fn documentation(&self) -> Option<&Documentation> {
        self.documentation.as_ref()
    }

    /// Exact source-ordered requests for an action; empty for a function.
    #[must_use]
    pub fn declared_effects(&self) -> &[DeclaredEffect] {
        &self.declared_effects
    }

    /// Empty operational metadata plus later-owned action/project slots.
    #[must_use]
    pub const fn downstream(&self) -> &crate::seam::DownstreamCallMetadata {
        &self.downstream
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ModuleTypes {
    annotations: Vec<ResolvedTypeAnnotation>,
    nominal_references: Vec<ResolvedNominalReference>,
    functions: Vec<FunctionSignature>,
    bindings: Vec<ResolvedBindingType>,
    nominals: BTreeMap<String, NominalType>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedNominalReference {
    span: Span,
    id: NominalTypeId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedBindingType {
    declaration_span: Span,
    value_type: ValueType,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MatchDomain {
    Bool,
    Variant(NominalTypeId),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ExpressionTypes {
    numeric_literals: BTreeMap<(usize, usize), NumericLiteral>,
    results: BTreeMap<(usize, usize), ValueType>,
    match_domains: BTreeMap<(usize, usize), MatchDomain>,
    call_arguments: BTreeMap<(usize, usize), Vec<ValueType>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeBindingTypes {
    by_source: BTreeMap<SourceId, Vec<ResolvedBindingType>>,
    functions_by_source: BTreeMap<SourceId, Vec<FunctionSignature>>,
    annotations_by_source: BTreeMap<SourceId, Vec<ResolvedTypeAnnotation>>,
    nominal_references_by_source: BTreeMap<SourceId, Vec<ResolvedNominalReference>>,
    operation_types_by_source: BTreeMap<SourceId, BTreeMap<usize, Vec<ValueType>>>,
    expression_types_by_source: BTreeMap<SourceId, ExpressionTypes>,
    inferred_maps_by_source: BTreeMap<SourceId, BTreeSet<(usize, usize)>>,
    modules_by_source: BTreeMap<SourceId, ModuleId>,
    nominals_by_module: BTreeMap<ModuleId, BTreeMap<String, NominalType>>,
    aliases: ModuleAliasRegistry,
    pub(crate) context: RuntimeTypeContext,
}

/// Retained, host-free inputs for restoring the defining type context.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeTypeContext {
    pub(crate) programs: Vec<Arc<ModuleProgram>>,
    pub(crate) cells: Vec<ReplTypeSource>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReplTypeSource {
    pub(crate) source: Arc<SourceFile>,
    pub(crate) local_imports: BTreeMap<usize, ModuleId>,
    // One ordinary statement or import entry; the private wire field stays unchanged.
    pub(crate) statement_count: usize,
    pub(crate) nominal_offsets: BTreeSet<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum InteractiveScope<'a> {
    Live(&'a crate::ScopeStack),
    Runtime(&'a crate::ScopeStack),
    Captured {
        scope: &'a crate::ScopeStack,
        untyped_mutable: &'a BTreeSet<String>,
    },
    Historical,
}

impl<'a> InteractiveScope<'a> {
    fn scope(self) -> Option<&'a crate::ScopeStack> {
        match self {
            Self::Live(scope) | Self::Runtime(scope) | Self::Captured { scope, .. } => Some(scope),
            Self::Historical => None,
        }
    }
}

impl RuntimeTypeContext {
    pub(crate) fn restore(
        &self,
        defining_source: &SourceFile,
        defining_script: &Script,
        captured: &crate::ScopeStack,
        work_remaining: &mut u64,
    ) -> Result<RuntimeBindingTypes, String> {
        if self.cells.is_empty() {
            if let Some(program) = self.programs.iter().find(|program| {
                program
                    .sources()
                    .entries()
                    .any(|entry| entry.source() == defining_source)
            }) {
                return Ok(program.runtime_binding_types_in_context(self.programs.clone()));
            }
            if !self.programs.is_empty() {
                return Err("callable source is absent from its retained module context".to_owned());
            }
        }
        let mut types: Option<RuntimeBindingTypes> = None;
        let mut aliases = ModuleAliasRegistry::default();
        let mut untyped_mutable = BTreeSet::new();
        let restore_capture_types = !self.cells.is_empty() && {
            let metrics = SyntaxMetrics::for_script(defining_script);
            metrics.has_numeric_literal
                || !metrics.value_selection_spans.is_empty()
                || !metrics.loop_spans.is_empty()
                || !metrics.comprehension_spans.is_empty()
                || !metrics.slice_spans.is_empty()
                || metrics.has_inline_map_candidate
        };
        let control = AnalysisControl::never().for_run(
            AnalysisLimits::OPAAL.with_limit(AnalysisLimitKind::WorkUnits, *work_remaining),
        );
        for cell in &self.cells {
            let ParseOutcome::Complete(parsed) = opaal_syntax::parse_opaal(&cell.source) else {
                return Err("retained interactive source does not parse".to_owned());
            };
            let units = parsed
                .semantic_statements(&cell.source)
                .map(std::borrow::Cow::into_owned)
                .collect::<Vec<_>>();
            if cell.statement_count > units.len() {
                return Err("invalid retained statement count".to_owned());
            }
            let local_offsets = parsed
                .module_imports()
                .filter_map(|import| {
                    matches!(
                        import.source(),
                        opaal_syntax::ModuleImportSource::Local { .. }
                    )
                    .then_some(import.source().span().start())
                })
                .collect::<BTreeSet<_>>();
            if !cell
                .local_imports
                .keys()
                .all(|offset| local_offsets.contains(offset))
            {
                return Err("invalid retained import entry offset".to_owned());
            }
            let nominal_offsets = parsed
                .statements()
                .iter()
                .filter(|statement| {
                    matches!(
                        statement.kind(),
                        StatementKind::NominalType(_) | StatementKind::VariantType(_)
                    )
                })
                .map(|statement| statement.span().start())
                .collect::<BTreeSet<_>>();
            if !cell.nominal_offsets.is_subset(&nominal_offsets) {
                return Err("invalid retained nominal declaration offset".to_owned());
            }
            // Standard imports are compiled metadata and were available to the
            // original whole-cell analysis, even when execution stopped before
            // the import. Keep that input without publishing its alias.
            let mut statements = units[..cell.statement_count].to_vec();
            statements.extend(
                units[cell.statement_count..]
                    .iter()
                    .filter(|statement| {
                        statement.kind().module_imports().any(|import| {
                            matches!(
                                import.source(),
                                opaal_syntax::ModuleImportSource::Standard { .. }
                            ) || cell
                                .local_imports
                                .contains_key(&import.source().span().start())
                        }) || (cell.nominal_offsets.contains(&statement.span().start())
                            && matches!(
                                statement.kind(),
                                StatementKind::NominalType(_) | StatementKind::VariantType(_)
                            ))
                    })
                    .cloned(),
            );
            let script = Script::new(statements, parsed.span());
            let defining_cell = cell.source.as_ref() == defining_source;
            let scope = if defining_cell {
                InteractiveScope::Captured {
                    scope: captured,
                    untyped_mutable: &untyped_mutable,
                }
            } else {
                InteractiveScope::Historical
            };
            let analyzed = RuntimeBindingTypes::analyze_interactive_with_control(
                &cell.source,
                &script,
                &aliases,
                &self.programs,
                &cell.local_imports,
                (types.as_ref(), Some(scope)),
                &control,
            )
            .map_err(|_| "retained interactive types cannot be restored".to_owned())?;
            let mut published = analyzed.aliases.clone();
            if let Some(current) = published
                .by_module
                .get_mut(&ModuleId::local(PathBuf::from("<interactive>")))
            {
                current.selections.retain(|_, selection| {
                    selection.local_span.source_id() != cell.source.id()
                        || units[..cell.statement_count].iter().any(|statement| {
                            statement.span().start() <= selection.local_span.start()
                                && statement.span().end() >= selection.local_span.end()
                        })
                });
                current.aliases.retain(|_, alias| {
                    alias.declaration_span.source_id() != cell.source.id()
                        || units[..cell.statement_count].iter().any(|statement| {
                            statement.span().start() <= alias.declaration_span.start()
                                && statement.span().end() >= alias.declaration_span.end()
                        })
                });
            }
            let retained = analyzed.retain_interactive_prefix(
                &cell.source,
                &script,
                cell.statement_count,
                &published,
                &self.programs,
                types.as_ref(),
            );
            if restore_capture_types && !defining_cell {
                for statement in &units[..cell.statement_count] {
                    if control.is_cancelled() {
                        return Err(
                            "retained interactive type recovery exceeded its work limit".to_owned()
                        );
                    }
                    let untyped = matches!(statement.kind(), StatementKind::Declaration(decl) if decl.mutable && decl.type_annotation.is_none());
                    for identifier in top_level_declared_identifiers(statement) {
                        let name = cell
                            .source
                            .slice(identifier.span())
                            .expect("retained identifier belongs to its source");
                        if untyped {
                            untyped_mutable.insert(name.to_owned());
                        } else {
                            untyped_mutable.remove(name);
                        }
                    }
                }
            }
            aliases = published;
            types = Some(retained);
        }
        *work_remaining =
            work_remaining.saturating_sub(control.usage().get(AnalysisLimitKind::WorkUnits));
        if let Some(types) = types {
            if self
                .cells
                .last()
                .is_none_or(|cell| cell.source.as_ref() != defining_source)
            {
                return Err(
                    "callable source does not match its retained interactive context".to_owned(),
                );
            }
            return Ok(types);
        }
        let ParseOutcome::Complete(script) = opaal_syntax::parse_opaal(defining_source) else {
            return Err("callable source does not parse".to_owned());
        };
        let types = RuntimeBindingTypes::analyze_interactive_with_control(
            defining_source,
            &script,
            &aliases,
            &[],
            &BTreeMap::new(),
            (
                None,
                Some(InteractiveScope::Captured {
                    scope: captured,
                    untyped_mutable: &untyped_mutable,
                }),
            ),
            &control,
        )
        .map_err(|_| "callable source types cannot be restored".to_owned())?;
        *work_remaining =
            work_remaining.saturating_sub(control.usage().get(AnalysisLimitKind::WorkUnits));
        Ok(types)
    }
}

impl RuntimeBindingTypes {
    pub(crate) fn nominal_by_id(&self, id: &NominalTypeId) -> Option<&NominalType> {
        self.nominals_by_module.get(id.module())?.get(id.name())
    }
    /// Local type schemas become usable only after their dependency initializer
    /// succeeds. Analysis can resolve forward imports without publishing them.
    pub(crate) fn uninitialized_interactive_type(
        &self,
        statement: Span,
        initialized: &BTreeMap<ModuleId, BTreeMap<String, crate::Value>>,
        control: &AnalysisControl,
    ) -> Option<Diagnostic> {
        fn missing<'a>(
            types: &'a RuntimeBindingTypes,
            value_type: &'a ValueType,
            initialized: &BTreeMap<ModuleId, BTreeMap<String, crate::Value>>,
            control: &AnalysisControl,
        ) -> Result<Option<&'a ModuleId>, ()> {
            let mut pending = vec![value_type];
            let mut visited = BTreeSet::new();
            while let Some(value_type) = pending.pop() {
                if control.is_cancelled() {
                    return Err(());
                }
                match value_type {
                    ValueType::List(element) => pending.push(element),
                    ValueType::Tuple(types) => pending.extend(types),
                    ValueType::Nominal { id, arguments } => {
                        if id.module().origin() == &ModuleOrigin::Local
                            && id.module().path() != Path::new("<interactive>")
                            && !initialized.contains_key(id.module())
                        {
                            return Ok(Some(id.module()));
                        }
                        pending.extend(arguments);
                        if visited.insert(id.as_ref().clone())
                            && let Some(nominal) = types.nominal_by_id(id)
                        {
                            pending
                                .extend(nominal.fields().iter().map(NominalTypeField::value_type));
                            pending.extend(
                                nominal.variants().iter().flat_map(NominalVariant::payload),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Ok(None)
        }
        let contains = |span: Span| {
            span.source_id() == statement.source_id()
                && span.start() >= statement.start()
                && span.end() <= statement.end()
        };
        let mut candidates = self
            .annotations_by_source
            .get(&statement.source_id())
            .into_iter()
            .flatten()
            .filter(|annotation| !control.is_cancelled() && contains(annotation.span()))
            .map(|annotation| (annotation.span(), annotation.value_type().clone()))
            .collect::<Vec<_>>();
        candidates.extend(
            self.nominal_references_by_source
                .get(&statement.source_id())
                .into_iter()
                .flatten()
                .filter(|reference| !control.is_cancelled() && contains(reference.span))
                .map(|reference| {
                    (
                        reference.span,
                        ValueType::Nominal {
                            id: Box::new(reference.id.clone()),
                            arguments: Vec::new(),
                        },
                    )
                }),
        );
        for (span, value_type) in candidates {
            match missing(self, &value_type, initialized, control) {
                Ok(Some(module)) => {
                    return Some(
                        Diagnostic::new(
                            Severity::Error,
                            "MOD013",
                            format!(
                                "initialize local module `{}` before using its types",
                                module.path().display()
                            ),
                        )
                        .with_primary(span, "move the local import before this statement"),
                    );
                }
                Ok(None) => {}
                Err(()) => break,
            }
        }
        control.is_cancelled().then(|| {
            Diagnostic::new(
                Severity::Error,
                "RUN001",
                "interactive type admission did not complete",
            )
            .with_primary(
                statement,
                "analysis was cancelled or exceeded a resource limit",
            )
        })
    }

    pub(crate) fn render_interactive_diagnostic(
        source: &SourceFile,
        diagnostic: &Diagnostic,
        programs: &[Arc<ModuleProgram>],
        inherited: Option<&Self>,
    ) -> String {
        let outcome = SourceFile::new(
            SourceId::new(u32::MAX),
            "std::outcome",
            STANDARD_OUTCOME_MODULE,
        );
        let mut available = BTreeMap::from([(source.id(), source), (outcome.id(), &outcome)]);
        for program in programs {
            for entry in program.sources().entries() {
                available.insert(entry.source().id(), entry.source());
            }
        }
        if let Some(inherited) = inherited {
            for cell in &inherited.context.cells {
                available.insert(cell.source.id(), cell.source.as_ref());
            }
        }
        render_diagnostic_sources(available.values().copied(), diagnostic)
            .unwrap_or_else(|_| format!("{}\n", diagnostic.message()))
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn retain_interactive_prefix(
        &self,
        source: &SourceFile,
        script: &Script,
        admitted: usize,
        aliases: &ModuleAliasRegistry,
        programs: &[Arc<ModuleProgram>],
        inherited: Option<&Self>,
    ) -> Self {
        let mut retained = self.clone();
        retained.aliases = aliases.clone();
        for program in programs {
            retained
                .aliases
                .by_module
                .extend(program.aliases.by_module.clone());
        }
        let interactive = ModuleId::local(PathBuf::from("<interactive>"));
        retained.nominals_by_module.retain(|module, _| {
            module == &interactive
                || matches!(module.origin(), ModuleOrigin::Standard { .. })
                || programs
                    .iter()
                    .any(|program| program.types.by_module.contains_key(module))
        });
        let prefix_end = script
            .semantic_statements(source)
            .take(admitted)
            .last()
            .map_or(0, |statement| statement.span().end());
        let in_prefix = |span: Span| span.source_id() != source.id() || span.end() <= prefix_end;
        if let Some(operations) = retained.operation_types_by_source.get_mut(&source.id()) {
            operations.retain(|&start, _| start < prefix_end);
        }
        if let Some(types) = retained.expression_types_by_source.get_mut(&source.id()) {
            types
                .numeric_literals
                .retain(|&(_, end), _| end <= prefix_end);
        }
        if let Some(maps) = retained.inferred_maps_by_source.get_mut(&source.id()) {
            maps.retain(|&(_, end)| end <= prefix_end);
        }
        let mut required = BTreeSet::new();
        let mut pending = Vec::new();
        if let Some(nominals) = self.nominals_by_module.get(&interactive) {
            for nominal in nominals
                .values()
                .filter(|nominal| in_prefix(nominal.declaration_span()))
            {
                required.insert(nominal.id().clone());
                pending.extend(nominal.fields().iter().map(NominalTypeField::value_type));
                pending.extend(nominal.variants().iter().flat_map(NominalVariant::payload));
            }
        }
        pending.extend(
            self.annotations_by_source
                .get(&source.id())
                .into_iter()
                .flatten()
                .filter(|annotation| in_prefix(annotation.span()))
                .map(ResolvedTypeAnnotation::value_type),
        );
        for reference in self
            .nominal_references_by_source
            .get(&source.id())
            .into_iter()
            .flatten()
            .filter(|reference| in_prefix(reference.span))
        {
            if required.insert(reference.id.clone())
                && let Some(nominal) = self.nominal_by_id(&reference.id)
            {
                pending.extend(nominal.fields().iter().map(NominalTypeField::value_type));
                pending.extend(nominal.variants().iter().flat_map(NominalVariant::payload));
            }
        }
        while let Some(value_type) = pending.pop() {
            match value_type {
                ValueType::List(element) => pending.push(element),
                ValueType::Tuple(types) => pending.extend(types),
                ValueType::Nominal { id, arguments } => {
                    pending.extend(arguments);
                    if required.insert(id.as_ref().clone())
                        && let Some(nominal) = self.nominal_by_id(id)
                    {
                        pending.extend(nominal.fields().iter().map(NominalTypeField::value_type));
                        pending.extend(nominal.variants().iter().flat_map(NominalVariant::payload));
                    }
                }
                _ => {}
            }
        }
        let declarations = script
            .statements()
            .iter()
            .filter(|statement| {
                matches!(
                    statement.kind(),
                    StatementKind::NominalType(_) | StatementKind::VariantType(_)
                )
            })
            .map(|statement| (statement.span().start(), statement.span().end()))
            .collect::<BTreeMap<_, _>>();
        let mut nominal_offsets = BTreeSet::new();
        if let Some(nominals) = retained.nominals_by_module.get_mut(&interactive) {
            nominals.retain(|_, nominal| required.contains(nominal.id()));
            for nominal in nominals.values() {
                if nominal.declaration_span().source_id() == source.id()
                    && let Some((start, end)) = declarations
                        .range(..=nominal.declaration_span().start())
                        .next_back()
                    && *end >= nominal.declaration_span().end()
                {
                    nominal_offsets.insert(*start);
                }
            }
        }
        retained.context =
            inherited.map_or_else(RuntimeTypeContext::default, |types| types.context.clone());
        retained.context.programs = programs.to_vec();
        let local_imports =
            self.context
                .cells
                .last()
                .map_or_else(BTreeMap::new, |cell| {
                    cell.local_imports
                        .iter()
                        .filter(|(offset, target)| {
                            programs
                                .iter()
                                .any(|program| program.types.by_module.contains_key(*target))
                                || script.semantic_statements(source).take(admitted).any(
                                    |statement| {
                                        statement
                                            .kind()
                                            .module_imports()
                                            .filter_map(opaal_syntax::ModuleImportRef::alias)
                                            .any(|import| import.source.span().start() == **offset)
                                    },
                                )
                        })
                        .map(|(offset, target)| (*offset, target.clone()))
                        .collect()
                });
        retained.context.cells.push(ReplTypeSource {
            source: Arc::new(source.clone()),
            local_imports,
            statement_count: admitted,
            nominal_offsets,
        });
        retained
    }
    pub(crate) fn operation_type_arguments(
        &self,
        source: SourceId,
        span: Span,
    ) -> Option<&[ValueType]> {
        self.operation_types_by_source
            .get(&source)?
            .get(&span.start())
            .map(Vec::as_slice)
    }

    pub(crate) fn numeric_literal(&self, span: Span) -> Option<NumericLiteral> {
        self.expression_types_by_source
            .get(&span.source_id())?
            .numeric_literals
            .get(&(span.start(), span.end()))
            .copied()
    }

    pub(crate) fn has_expression_analysis(&self, source: SourceId) -> bool {
        self.expression_types_by_source.contains_key(&source)
    }

    pub(crate) fn expression_type(&self, span: Span) -> Option<&ValueType> {
        self.expression_types_by_source
            .get(&span.source_id())?
            .results
            .get(&(span.start(), span.end()))
    }

    pub(crate) fn callable_type_arguments(&self, span: Span) -> Option<&[ValueType]> {
        self.expression_types_by_source
            .get(&span.source_id())?
            .call_arguments
            .get(&(span.start(), span.end()))
            .map(Vec::as_slice)
    }

    pub(crate) fn match_domain(&self, span: Span) -> Option<&MatchDomain> {
        self.expression_types_by_source
            .get(&span.source_id())?
            .match_domains
            .get(&(span.start(), span.end()))
    }

    pub(crate) fn inferred_map_type(&self, span: Span) -> Option<&ValueType> {
        self.inferred_maps_by_source
            .get(&span.source_id())?
            .contains(&(span.start(), span.end()))
            .then(|| self.expression_type(span))
            .flatten()
    }

    pub(crate) fn binding_type(
        &self,
        source: SourceId,
        declaration_span: Span,
    ) -> Option<&ValueType> {
        self.by_source
            .get(&source)
            .and_then(|bindings| {
                bindings
                    .iter()
                    .find(|binding| binding.declaration_span == declaration_span)
            })
            .map(|binding| &binding.value_type)
    }

    pub(crate) fn function_result_type(
        &self,
        source: SourceId,
        declaration_span: Span,
    ) -> Option<&ValueType> {
        self.functions_by_source
            .get(&source)
            .and_then(|functions| {
                functions
                    .iter()
                    .find(|function| function.declaration_span() == declaration_span)
            })
            .map(FunctionSignature::result)
    }

    pub(crate) fn function_signature(
        &self,
        source: SourceId,
        declaration_span: Span,
    ) -> Option<&FunctionSignature> {
        self.functions_by_source.get(&source).and_then(|functions| {
            functions
                .iter()
                .find(|function| function.declaration_span() == declaration_span)
        })
    }

    pub(crate) fn owned_function_signature(
        &self,
        source: SourceId,
        declaration_span: Span,
    ) -> Option<(&ModuleId, &FunctionSignature)> {
        Some((
            self.modules_by_source.get(&source)?,
            self.function_signature(source, declaration_span)?,
        ))
    }

    pub(crate) fn qualified_nominal(
        &self,
        source: SourceId,
        segments: &[&str],
    ) -> Option<&NominalType> {
        let (name, modules) = segments.split_last()?;
        let current = self.modules_by_source.get(&source)?;
        let owner = if modules.is_empty() {
            current
        } else {
            self.aliases.resolve(current, modules)?
        };
        let (owner, name) = self
            .aliases
            .selected_entity(owner, name)
            .unwrap_or((owner, *name));
        self.nominals_by_module.get(owner)?.get(name)
    }

    pub(crate) fn qualified_variant<'name>(
        &self,
        source: SourceId,
        segments: &'name [&'name str],
    ) -> Option<(&NominalType, &'name str)> {
        let (constructor, nominal) = segments.split_last()?;
        Some((self.qualified_nominal(source, nominal)?, *constructor))
    }

    pub(crate) fn qualified_operation(
        &self,
        source: SourceId,
        segments: &[&str],
    ) -> Option<OperationDescriptor> {
        let current = self.modules_by_source.get(&source)?;
        let (owner, name) = self.aliases.resolve_entity(current, segments)?;
        standard_operation(owner, name)
    }

    pub(crate) fn qualified_operational_call(
        &self,
        source: SourceId,
        segments: &[&str],
    ) -> Option<(ModuleId, String)> {
        let current = self.modules_by_source.get(&source)?;
        let (owner, name) = self.aliases.resolve_entity(current, segments)?;
        if standard_operation(owner, name).is_some() {
            return None;
        }
        let ModuleOrigin::Standard { namespace, module } = owner.origin() else {
            return None;
        };
        (namespace == "std" && crate::operational::is_source_module(module))
            .then(|| (owner.clone(), name.to_owned()))
    }

    pub(crate) fn module_selections(
        &self,
        source: SourceId,
    ) -> impl Iterator<Item = &ModuleSelection> {
        self.modules_by_source
            .get(&source)
            .into_iter()
            .flat_map(|module| self.aliases.selections(module))
    }

    pub(crate) fn selected_entity_at(
        &self,
        source: SourceId,
        name: &str,
        offset: usize,
    ) -> Option<(ModuleId, String)> {
        let current = self.modules_by_source.get(&source)?;
        let selection = self.aliases.selection(current, name)?;
        if selection.local_span.source_id() == source && selection.local_span.end() > offset {
            return None;
        }
        self.selected_entity(source, name)
    }

    pub(crate) fn pipeline_operation(
        &self,
        source: &SourceFile,
        stage: &opaal_syntax::Stage,
        scope: &crate::ScopeStack,
    ) -> Option<OperationDescriptor> {
        let name = operation_stage_name(stage)?;
        let segments = name
            .segments
            .iter()
            .map(|segment| source.slice(segment.span()).ok())
            .collect::<Option<Vec<_>>>()?;
        if let [local] = segments.as_slice() {
            if scope.get(local).is_some() {
                return None;
            }
            self.selected_entity_at(source.id(), local, name.span.start())?;
        }
        self.qualified_operation(source.id(), &segments)
    }

    pub(crate) fn selected_entity(
        &self,
        source: SourceId,
        name: &str,
    ) -> Option<(ModuleId, String)> {
        let current = self.modules_by_source.get(&source)?;
        let (module, member) = self.aliases.selected_entity(current, name)?;
        Some((module.clone(), member.to_owned()))
    }

    pub(crate) fn module_alias(&self, source: SourceId, name: &str) -> Option<&ModuleAlias> {
        let current = self.modules_by_source.get(&source)?;
        self.aliases.alias(current, name)
    }

    pub(crate) fn annotation_type(&self, source: SourceId, span: Span) -> Option<&ValueType> {
        self.annotations_by_source
            .get(&source)?
            .iter()
            .find(|annotation| annotation.span() == span)
            .map(ResolvedTypeAnnotation::value_type)
    }

    pub(crate) fn type_satisfies_constraint(
        &self,
        value_type: &ValueType,
        constraint: TypeConstraint,
    ) -> bool {
        self.type_satisfies_constraint_inner(value_type, constraint, &mut BTreeSet::new())
    }

    fn type_satisfies_constraint_inner(
        &self,
        value_type: &ValueType,
        constraint: TypeConstraint,
        visiting: &mut BTreeSet<NominalTypeId>,
    ) -> bool {
        match constraint {
            TypeConstraint::Equal => match value_type {
                ValueType::Any
                | ValueType::Function
                | ValueType::Closure
                | ValueType::TypeParameter(_) => false,
                ValueType::Tuple(types) => types
                    .iter()
                    .all(|ty| self.type_satisfies_constraint_inner(ty, constraint, visiting)),
                ValueType::List(element) => {
                    self.type_satisfies_constraint_inner(element, constraint, visiting)
                }
                ValueType::Nominal { id, arguments } => {
                    if is_opaque_operational_nominal(id) {
                        return false;
                    }
                    if !arguments.iter().all(|argument| {
                        self.type_satisfies_constraint_inner(argument, constraint, visiting)
                    }) {
                        return false;
                    }
                    if !visiting.insert(id.as_ref().clone()) {
                        return true;
                    }
                    let result = self
                        .nominals_by_module
                        .get(id.module())
                        .and_then(|nominals| nominals.get(id.name()))
                        .filter(|nominal| nominal.type_parameters().len() == arguments.len())
                        .is_some_and(|nominal| {
                            let substitutions = nominal
                                .type_parameters()
                                .iter()
                                .zip(arguments)
                                .map(|(parameter, argument)| {
                                    (parameter.name().to_owned(), argument.clone())
                                })
                                .collect::<BTreeMap<_, _>>();
                            nominal.fields().iter().all(|field| {
                                self.type_satisfies_constraint_inner(
                                    &substitute_type(field.value_type(), &substitutions),
                                    constraint,
                                    visiting,
                                )
                            }) && nominal.variants().iter().all(|variant| {
                                variant.payload().iter().all(|payload| {
                                    self.type_satisfies_constraint_inner(
                                        &substitute_type(payload, &substitutions),
                                        constraint,
                                        visiting,
                                    )
                                })
                            })
                        });
                    visiting.remove(id.as_ref());
                    result
                }
                _ => true,
            },
            TypeConstraint::Ordered => match value_type {
                ValueType::Int
                | ValueType::Float
                | ValueType::Number
                | ValueType::String
                | ValueType::Bytes
                | ValueType::Path
                | ValueType::Duration
                | ValueType::ByteSize => true,
                ValueType::List(element) => {
                    self.type_satisfies_constraint_inner(element, constraint, visiting)
                }
                _ => false,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn analyze_repl_source(
        source: &SourceFile,
        script: &Script,
        inherited_aliases: &ModuleAliasRegistry,
    ) -> Result<Self, Diagnostic> {
        Self::analyze_interactive(
            source,
            script,
            inherited_aliases,
            &[],
            &BTreeMap::new(),
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn analyze_interactive(
        source: &SourceFile,
        script: &Script,
        inherited_aliases: &ModuleAliasRegistry,
        programs: &[Arc<ModuleProgram>],
        local_imports: &BTreeMap<usize, ModuleId>,
        inherited: Option<&Self>,
    ) -> Result<Self, Diagnostic> {
        Self::analyze_interactive_with_control(
            source,
            script,
            inherited_aliases,
            programs,
            local_imports,
            (inherited, None),
            &AnalysisControl::never().for_run(AnalysisLimits::OPAAL),
        )
    }

    pub(crate) fn analyze_interactive_with_control(
        source: &SourceFile,
        script: &Script,
        inherited_aliases: &ModuleAliasRegistry,
        programs: &[Arc<ModuleProgram>],
        local_imports: &BTreeMap<usize, ModuleId>,
        prior: (Option<&Self>, Option<InteractiveScope<'_>>),
        control: &AnalysisControl,
    ) -> Result<Self, Diagnostic> {
        let (inherited, outer_scope) = prior;
        if let Some(scope) = outer_scope.and_then(InteractiveScope::scope) {
            let admitted = crate::eval::shape::check(
                || crate::eval::shape::scope(scope),
                |metered| {
                    if control.is_cancelled()
                        || metered && !control.charge(AnalysisLimitKind::WorkUnits, 1)
                    {
                        return Err(());
                    }
                    Ok(())
                },
            );
            if admitted.is_err() {
                return Err(Diagnostic::new(
                    Severity::Error,
                    "RUN001",
                    "interactive value shape exceeds analysis limits",
                )
                .with_primary(script.span(), "analysis did not complete"));
            }
        }
        let metrics = SyntaxMetrics::for_script(script);
        if !control.charge(AnalysisLimitKind::SourceBytes, source.text().len() as u64)
            || !control.charge(AnalysisLimitKind::AstNodes, metrics.nodes)
            || !control.observe(AnalysisLimitKind::TypeDepth, metrics.type_depth)
        {
            return Err(Diagnostic::new(
                Severity::Error,
                "RUN001",
                "interactive analysis resource limit exceeded",
            )
            .with_primary(script.span(), "analysis did not complete"));
        }
        let entry = RegisteredModuleSource {
            module: ModuleId {
                // Submission names remain diagnostic labels. Interactive state
                // needs one stable module identity so aliases retained by an
                // earlier cell resolve from later differently named cells.
                path: PathBuf::from("<interactive>"),
                origin: ModuleOrigin::Local,
            },
            source: source.clone(),
            script: script.clone(),
            value_selection_spans: metrics.value_selection_spans,
            comprehension_spans: metrics.comprehension_spans,
            slice_spans: metrics.slice_spans,
        };
        let mut aliases = inherited_aliases.clone();
        for program in programs {
            aliases.by_module.extend(program.aliases.by_module.clone());
        }
        aliases.by_module.entry(entry.module().clone()).or_default();

        let mut occupied = script
            .statements()
            .iter()
            .flat_map(top_level_declared_identifiers)
            .map(|identifier| {
                (
                    source
                        .slice(identifier.span())
                        .expect("parsed identifiers belong to their source")
                        .to_owned(),
                    identifier.span(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        for alias in aliases.aliases(entry.module()) {
            occupied.insert(alias.name().to_owned(), alias.declaration_span());
        }

        for selection in aliases.selections(entry.module()) {
            occupied.insert(selection.name.clone(), selection.local_span);
        }
        for identifier in script
            .statements()
            .iter()
            .flat_map(top_level_declared_identifiers)
        {
            let name = source.slice(identifier.span()).unwrap();
            if let Some(selection) = inherited_aliases.selection(entry.module(), name) {
                return Err(Diagnostic::new(
                    Severity::Error,
                    "MOD011",
                    format!("imported name `{name}` conflicts"),
                )
                .with_primary(identifier.span(), "this name is already bound")
                .with_secondary(selection.local_span, "the imported name was declared here"));
            }
        }
        for import in script
            .module_imports()
            .filter_map(opaal_syntax::ModuleImportRef::alias)
        {
            if control.is_cancelled() {
                break;
            }
            let alias_name = source
                .slice(import.alias.span())
                .expect("parsed aliases belong to their source")
                .to_owned();
            if occupied.contains_key(&alias_name) {
                return Err(Diagnostic::new(
                    Severity::Error,
                    "MOD011",
                    format!("module alias `{alias_name}` conflicts"),
                )
                .with_primary(import.alias.span(), "this alias conflicts"));
            }
            let (target, requested) = match import.source {
                opaal_syntax::ModuleImportSource::Standard {
                    namespace,
                    module,
                    span,
                } => {
                    let namespace = source.slice(namespace.span()).unwrap();
                    let standard = source.slice(module.span()).unwrap();
                    if !is_standard_module(namespace, standard) {
                        return Err(ModuleAliasError::UnknownStandard {
                            module: entry.module().clone(),
                            name: standard.to_owned(),
                            span,
                        }
                        .diagnostic());
                    }
                    (ModuleId::standard(namespace, standard), None)
                }
                opaal_syntax::ModuleImportSource::Local { path } => {
                    let Some(target) = local_imports.get(&path.start()) else {
                        return Err(Diagnostic::new(Severity::Error, "MOD013",
                            "interactive local module loading requires an explicit source capability")
                            .with_primary(path, "no source loader was supplied"));
                    };
                    let quoted = source.slice(path).unwrap();
                    (
                        target.clone(),
                        Some(PathBuf::from(&quoted[1..quoted.len() - 1])),
                    )
                }
                opaal_syntax::ModuleImportSource::Project { span, .. } => {
                    return Err(Diagnostic::new(
                        Severity::Error,
                        "MOD013",
                        "project imports require a project",
                    )
                    .with_primary(span, "select an explicit project"));
                }
            };
            aliases
                .by_module
                .get_mut(entry.module())
                .expect("the interactive source owns an alias table")
                .aliases
                .insert(
                    alias_name.clone(),
                    ModuleAlias {
                        name: alias_name.clone(),
                        importer: entry.module().clone(),
                        target,
                        requested,
                        declaration_span: import.alias.span(),
                    },
                );
            occupied.insert(alias_name, import.alias.span());
        }

        for import in script
            .module_imports()
            .filter_map(opaal_syntax::ModuleImportRef::members)
        {
            let target = match import.source {
                opaal_syntax::ModuleImportSource::Standard { namespace, module, span } => {
                    let namespace = source.slice(namespace.span()).unwrap();
                    let module = source.slice(module.span()).unwrap();
                    if !is_standard_module(namespace, module) { return Err(ModuleAliasError::UnknownStandard { module: entry.module().clone(), name: module.to_owned(), span }.diagnostic()); }
                    ModuleId::standard(namespace, module)
                }
                opaal_syntax::ModuleImportSource::Local { path } => local_imports.get(&path.start()).cloned().ok_or_else(|| Diagnostic::new(Severity::Error, "MOD013", "interactive local module loading requires an explicit source capability").with_primary(path, "no source loader was supplied"))?,
                opaal_syntax::ModuleImportSource::Project { span, .. } => return Err(Diagnostic::new(Severity::Error, "MOD013", "project imports require a project").with_primary(span, "select an explicit project")),
            };
            for member in &import.members {
                if !control.charge(AnalysisLimitKind::WorkUnits, 1) {
                    break;
                }
                let name = source.slice(member.local.span()).unwrap().to_owned();
                let first = occupied.insert(name.clone(), member.local.span());
                if let Some(first) = first {
                    let diagnostic = Diagnostic::new(
                        Severity::Error,
                        "MOD011",
                        format!("imported name `{name}` conflicts"),
                    )
                    .with_primary(member.local.span(), "this name is already bound");
                    return Err(
                        diagnostic.with_secondary(first, "the first binding was declared here")
                    );
                }
                aliases.retain_selection(
                    entry.module().clone(),
                    ModuleSelection {
                        name,
                        target: target.clone(),
                        member: source.slice(member.member.span()).unwrap().to_owned(),
                        member_span: member.member.span(),
                        local_span: member.local.span(),
                        declaration_span: import.span,
                    },
                );
            }
        }
        let mut names = ModuleNameRegistry::default();
        let mut declarations = ModuleTypeRegistry::default();
        for program in programs {
            names.by_module.extend(program.names.by_module.clone());
            declarations
                .by_module
                .extend(program.types.by_module.clone());
            declarations
                .inferred_bindings
                .extend(program.types.inferred_bindings.clone());
            declarations
                .stable_numeric_bindings
                .extend(program.types.stable_numeric_bindings.clone());
        }
        let mut current = TypeCollector::declarations(&entry, control);
        if let Some(inherited) = inherited
            && let Some(nominals) = inherited.nominals_by_module.get(entry.module())
        {
            for (name, nominal) in nominals {
                if current.nominals.contains_key(name) {
                    return Err(Diagnostic::new(
                        Severity::Error,
                        "MOD011",
                        format!("type `{name}` conflicts"),
                    )
                    .with_primary(script.span(), "a retained nominal type cannot be replaced"));
                }
                current.nominals.insert(name.clone(), nominal.clone());
            }
        }
        declarations
            .by_module
            .insert(entry.module().clone(), current);
        // Interactive constructors and annotations share the compiled module schemas.
        let docker = ModuleId::standard("std", "docker");
        let wants_docker = aliases
            .aliases(entry.module())
            .any(|alias| alias.target() == &docker)
            || aliases
                .selections(entry.module())
                .any(|selection| selection.target == docker);
        for (index, (name, module_source)) in [
            ("outcome", STANDARD_OUTCOME_MODULE),
            ("docker", STANDARD_DOCKER_MODULE),
        ]
        .into_iter()
        .enumerate()
        {
            let standard = ModuleId::standard("std", name);
            let wanted = aliases
                .aliases(entry.module())
                .any(|alias| alias.target() == &standard)
                || aliases
                    .selections(entry.module())
                    .any(|selection| selection.target == standard)
                || (name == "outcome" && wants_docker);
            if wanted && !declarations.by_module.contains_key(&standard) {
                let standard_source = SourceFile::new(
                    SourceId::new(u32::MAX - index as u32),
                    format!("std::{name}"),
                    module_source,
                );
                let ControlledParseOutcome::Parsed(ParseOutcome::Complete(standard_script)) =
                    parse_opaal_source(&standard_source, &|| false)
                else {
                    panic!("compiled standard source must parse");
                };
                let standard_entry = RegisteredModuleSource {
                    module: standard.clone(),
                    source: standard_source,
                    script: standard_script,
                    value_selection_spans: Vec::new(),
                    comprehension_spans: Vec::new(),
                    slice_spans: Vec::new(),
                };
                let mut standard_aliases = ModuleAliases::default();
                for import in standard_entry
                    .script()
                    .module_imports()
                    .filter_map(opaal_syntax::ModuleImportRef::alias)
                {
                    if control.is_cancelled() {
                        break;
                    }
                    let opaal_syntax::ModuleImportSource::Standard {
                        namespace, module, ..
                    } = import.source
                    else {
                        continue;
                    };
                    let alias_name = standard_entry
                        .source()
                        .slice(import.alias.span())
                        .unwrap()
                        .to_owned();
                    standard_aliases.aliases.insert(
                        alias_name.clone(),
                        ModuleAlias {
                            name: alias_name,
                            importer: standard.clone(),
                            target: ModuleId::standard(
                                standard_entry.source().slice(namespace.span()).unwrap(),
                                standard_entry.source().slice(module.span()).unwrap(),
                            ),
                            requested: None,
                            declaration_span: import.alias.span(),
                        },
                    );
                }
                aliases.by_module.insert(standard.clone(), standard_aliases);
                declarations.by_module.insert(
                    standard.clone(),
                    TypeCollector::declarations(&standard_entry, control),
                );
                let (types, errors) =
                    TypeCollector::new(&standard_entry, &aliases, &names, &declarations, control)
                        .collect();
                if control.is_cancelled() {
                    return Err(Diagnostic::new(
                        Severity::Error,
                        "RUN001",
                        "interactive analysis did not complete",
                    )
                    .with_primary(
                        script.span(),
                        "analysis was cancelled or exceeded a resource limit",
                    ));
                }
                assert!(errors.is_empty(), "compiled standard schemas must resolve");
                // Type resolution checks exports as well as declarations. Retained
                // aliases need the same visibility as an import in this submission.
                let mut standard_names = ModuleNames::default();
                let (selected, export_errors) = expand_exports(
                    &standard,
                    standard_entry.source(),
                    standard_entry.script(),
                    control,
                );
                assert!(
                    export_errors.is_empty(),
                    "compiled standard exports must resolve"
                );
                for (name, selection) in selected {
                    let declaration_span = types
                        .nominals
                        .get(&name)
                        .map(NominalType::declaration_span)
                        .or_else(|| {
                            types
                                .functions
                                .iter()
                                .find(|function| function.name() == name)
                                .map(FunctionSignature::declaration_span)
                        })
                        .expect("compiled standard export has a declaration");
                    standard_names.exports.insert(
                        name.clone(),
                        ModuleExport {
                            target_module: standard.clone(),
                            name,
                            declaration_span,
                            export_span: selection.span,
                            origin: selection.origin,
                        },
                    );
                }

                aliases
                    .by_module
                    .entry(standard.clone())
                    .or_default()
                    .exported_names
                    .extend(standard_names.exports.iter().map(|(name, export)| {
                        (
                            name.clone(),
                            ExpandedExport {
                                span: export.export_span(),
                                origin: export.origin,
                            },
                        )
                    }));
                names.by_module.insert(standard.clone(), standard_names);
                declarations.by_module.insert(standard, types);
            }
        }
        let standard_targets = aliases
            .selections(entry.module())
            .map(|selection| selection.target.clone())
            .collect::<BTreeSet<_>>();
        for target in standard_targets {
            if aliases.by_module.contains_key(&target) {
                continue;
            }
            let Some(text) = standard_module_source(&target) else {
                continue;
            };
            let compiled = SourceFile::new(
                SourceId::new(u32::MAX - 100),
                target.path().to_string_lossy(),
                text,
            );
            let ControlledParseOutcome::Parsed(ParseOutcome::Complete(parsed)) =
                parse_opaal_source(&compiled, &|| control.is_cancelled())
            else {
                return Err(Diagnostic::new(
                    Severity::Error,
                    "RUN001",
                    "standard member analysis did not complete",
                )
                .with_primary(script.span(), "analysis cancelled"));
            };
            if !control.charge(AnalysisLimitKind::SourceBytes, text.len() as u64)
                || !control.charge(
                    AnalysisLimitKind::AstNodes,
                    SyntaxMetrics::for_script(&parsed).nodes,
                )
            {
                return Err(Diagnostic::new(
                    Severity::Error,
                    "RUN001",
                    "standard member analysis resource limit exceeded",
                )
                .with_primary(script.span(), "analysis did not complete"));
            }
            let table = aliases.by_module.entry(target.clone()).or_default();
            (table.exported_names, table.export_errors) =
                expand_exports(&target, &compiled, &parsed, control);
        }
        for selection in aliases.selections(entry.module()) {
            if aliases
                .selected_entity(entry.module(), &selection.name)
                .is_none()
            {
                return Err(ModuleAliasError::UnknownMember {
                    module: entry.module().clone(),
                    target: selection.target.clone(),
                    name: selection.member.clone(),
                    span: selection.member_span,
                    declaration_span: programs.iter().find_map(|program| {
                        program
                            .sources()
                            .entries()
                            .find(|source| source.module() == &selection.target)
                            .and_then(|source| {
                                source
                                    .script()
                                    .statements()
                                    .iter()
                                    .flat_map(top_level_declared_identifiers)
                                    .find(|name| {
                                        source.source().slice(name.span()).ok()
                                            == Some(&selection.member)
                                    })
                            })
                            .map(|name| name.span())
                    }),
                }
                .diagnostic());
            }
        }
        let selected_aliases = aliases
            .selections(entry.module())
            .filter_map(|selection| {
                let (owner, member) = aliases.selected_entity(entry.module(), &selection.name)?;
                let alias = aliases.alias(owner, member)?;
                Some(ModuleAlias {
                    name: selection.name.clone(),
                    importer: entry.module().clone(),
                    target: alias.target().clone(),
                    requested: None,
                    declaration_span: selection.local_span,
                })
            })
            .collect::<Vec<_>>();
        for alias in selected_aliases {
            aliases.retain_alias(alias);
        }
        let (types, errors) =
            TypeCollector::new(&entry, &aliases, &names, &declarations, control).collect();
        if control.is_cancelled() {
            return Err(Diagnostic::new(
                Severity::Error,
                "RUN001",
                "interactive analysis did not complete",
            )
            .with_primary(
                script.span(),
                "analysis was cancelled or exceeded a resource limit",
            ));
        }
        if let Some(error) = errors.into_iter().next() {
            return Err(error.diagnostic());
        }
        // Earlier cells contribute imports and schemas. Their live scopes are gone.
        let legacy_control_evidence = (!entry.value_selection_spans.is_empty()
            || !metrics.loop_spans.is_empty()
            || !entry.comprehension_spans.is_empty()
            || !entry.slice_spans.is_empty())
            && !matches!(
                outer_scope,
                Some(InteractiveScope::Historical | InteractiveScope::Runtime(_))
            );
        let mut evidence = if legacy_control_evidence
            || metrics.has_numeric_literal
            || (metrics.has_inline_map_candidate
                && !matches!(outer_scope, Some(InteractiveScope::Historical)))
        {
            let mut resolver = ReferenceResolver::new(&entry, &names, &aliases, false, control);
            if let Some(InteractiveScope::Live(scope) | InteractiveScope::Runtime(scope)) =
                outer_scope
            {
                resolver.outer_scope = Some(scope);
            }
            resolver.retain_selected_imports(inherited_aliases);
            resolver
                .statements(entry.script().statements())
                .expect("accumulating interactive analysis does not fail fast");
            if legacy_control_evidence && let Some(error) = resolver.conditional_error {
                return Err(error);
            }
            if legacy_control_evidence
                && let Some(error) = resolver.errors.iter().find(|error| {
                    let primary = match error {
                        ModuleNameError::ReservedBinding {
                            declaration_span, ..
                        } => *declaration_span,
                        ModuleNameError::DuplicateBinding { duplicate_span, .. } => *duplicate_span,
                        ModuleNameError::ImmutableAssignment {
                            assignment_span, ..
                        }
                        | ModuleNameError::CapturedAssignment {
                            assignment_span, ..
                        } => *assignment_span,
                        _ => return false,
                    };
                    span_in_regions(primary, &metrics.loop_spans)
                        || span_in_regions(primary, &entry.comprehension_spans)
                })
            {
                return Err(error.diagnostic());
            }
            let references = resolver.references;
            let reassigned = resolver.reassigned;
            let type_changing_assignments = resolver.type_changing_assignments;
            let outer_type_changing_assignments = resolver.outer_type_changing_assignments;
            let module_names = names.by_module.entry(entry.module().clone()).or_default();
            module_names.set_references(references);
            module_names.reassigned = reassigned;
            module_names.type_changing_assignments = type_changing_assignments;
            module_names.outer_type_changing_assignments = outer_type_changing_assignments;
            declarations
                .by_module
                .insert(entry.module().clone(), types.clone());
            let sources = ModuleSourceRegistry::default();
            let mut validator =
                SignatureValidator::new(&entry, &sources, &aliases, &names, &declarations, control);
            validator.outer_scope = outer_scope;
            let evidence = validator.validate();
            if legacy_control_evidence
                && let Some(error) = evidence.errors.iter().find(|error| {
                    if matches!(error, ModuleTypeError::NumberLiteral { .. }) {
                        return false;
                    }
                    let primary = error.primary_span();
                    span_in_regions(primary, &entry.value_selection_spans)
                        || span_in_regions(primary, &metrics.loop_spans)
                        || intersects_regions(primary, &entry.comprehension_spans)
                        || intersects_regions(primary, &entry.slice_spans)
                })
            {
                return Err(error.diagnostic());
            }
            evidence
        } else {
            SignatureEvidence::default()
        };
        let mut map_regions = Vec::new();
        for &(start, end) in &evidence.inferred_maps {
            if map_regions
                .last()
                .is_none_or(|&(_, outer_end)| end > outer_end)
            {
                map_regions.push((start, end));
            }
        }
        let in_map = |start, end| {
            let index = map_regions.partition_point(|&(left, _)| left <= start);
            index > 0 && end <= map_regions[index - 1].1
        };
        evidence
            .operations
            .retain(|&start, _| in_map(start, start + 1));
        if !legacy_control_evidence {
            evidence
                .expression_types
                .results
                .retain(|&(start, end), ty| {
                    in_map(start, end) || ty.contains_numeric() || *ty == ValueType::Any
                });
        }
        if control.is_cancelled() {
            return Err(Diagnostic::new(
                Severity::Error,
                "RUN001",
                "interactive analysis did not complete",
            )
            .with_primary(
                script.span(),
                "analysis was cancelled or exceeded a resource limit",
            ));
        }
        declarations
            .by_module
            .get_mut(entry.module())
            .unwrap()
            .nominals = types.nominals.clone();
        let mut context =
            inherited.map_or_else(RuntimeTypeContext::default, |types| types.context.clone());
        context.programs = programs.to_vec();
        context.cells.push(ReplTypeSource {
            source: Arc::new(source.clone()),
            local_imports: local_imports.clone(),
            statement_count: script.semantic_statements(source).count(),
            nominal_offsets: BTreeSet::new(),
        });
        Ok(Self {
            by_source: BTreeMap::from([(source.id(), types.bindings)]),
            functions_by_source: BTreeMap::from([(source.id(), types.functions)]),
            annotations_by_source: BTreeMap::from([(source.id(), types.annotations)]),
            nominal_references_by_source: BTreeMap::from([(source.id(), types.nominal_references)]),
            operation_types_by_source: BTreeMap::from([(source.id(), evidence.operations)]),
            expression_types_by_source: BTreeMap::from([(source.id(), evidence.expression_types)]),
            inferred_maps_by_source: BTreeMap::from([(source.id(), evidence.inferred_maps)]),
            modules_by_source: BTreeMap::from([(source.id(), entry.module().clone())]),
            nominals_by_module: declarations
                .by_module
                .into_iter()
                .map(|(module, types)| (module, types.nominals))
                .collect(),
            aliases,
            context,
        })
    }
}

/// Resolved annotations and named-function signatures by canonical module.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleTypeRegistry {
    by_module: BTreeMap<ModuleId, ModuleTypes>,
    operation_types: BTreeMap<ModuleId, BTreeMap<usize, Vec<ValueType>>>,
    expression_types: BTreeMap<ModuleId, ExpressionTypes>,
    inferred_maps: BTreeMap<ModuleId, BTreeSet<(usize, usize)>>,
    inferred_bindings: BTreeMap<(ModuleId, usize), ValueType>,
    stable_numeric_bindings: BTreeSet<(ModuleId, usize)>,
}

impl ModuleTypeRegistry {
    /// Looks up one nominal declaration by its canonical defining module/name ID.
    #[must_use]
    pub fn nominal(&self, module: &ModuleId, name: &str) -> Option<&NominalType> {
        self.by_module
            .get(module)
            .and_then(|types| types.nominals.get(name))
    }

    pub(crate) fn nominal_at(&self, module: &ModuleId, offset: usize) -> Option<&NominalType> {
        self.by_module
            .get(module)?
            .nominals
            .values()
            .find(|nominal| span_contains(nominal.declaration_span(), offset))
    }

    pub(crate) fn nominal_reference_at(
        &self,
        module: &ModuleId,
        offset: usize,
    ) -> Option<&NominalType> {
        let types = self.by_module.get(module)?;
        let id = types
            .annotations
            .iter()
            .find(|annotation| span_contains(annotation.span(), offset))
            .and_then(|annotation| nominal_type_id(annotation.value_type()))
            .or_else(|| {
                types
                    .nominal_references
                    .iter()
                    .find(|reference| span_contains(reference.span, offset))
                    .map(|reference| &reference.id)
            })?;
        self.nominal(id.module(), id.name())
    }

    /// Resolved annotations in deterministic source traversal order.
    #[must_use]
    pub fn annotations(&self, module: &ModuleId) -> &[ResolvedTypeAnnotation] {
        self.by_module
            .get(module)
            .map_or(&[], |types| types.annotations.as_slice())
    }

    /// Looks up the annotation occupying one exact complete source span.
    #[must_use]
    pub fn annotation(
        &self,
        module: &ModuleId,
        annotation_span: Span,
    ) -> Option<&ResolvedTypeAnnotation> {
        self.annotations(module)
            .iter()
            .find(|annotation| annotation.span() == annotation_span)
    }

    /// Named-function signatures in deterministic source traversal order.
    #[must_use]
    pub fn functions(&self, module: &ModuleId) -> &[FunctionSignature] {
        self.by_module
            .get(module)
            .map_or(&[], |types| types.functions.as_slice())
    }

    /// Looks up a named signature by its function-name declaration span.
    #[must_use]
    pub fn function(
        &self,
        module: &ModuleId,
        declaration_span: Span,
    ) -> Option<&FunctionSignature> {
        self.functions(module)
            .iter()
            .find(|signature| signature.declaration_span() == declaration_span)
    }

    pub(crate) fn binding_type(
        &self,
        module: &ModuleId,
        declaration_span: Span,
    ) -> Option<&ValueType> {
        self.by_module
            .get(module)
            .and_then(|types| {
                types
                    .bindings
                    .iter()
                    .find(|binding| binding.declaration_span == declaration_span)
            })
            .map(|binding| &binding.value_type)
    }

    pub(crate) fn observed_binding_type(
        &self,
        module: &ModuleId,
        declaration: Span,
    ) -> Option<&ValueType> {
        self.binding_type(module, declaration).or_else(|| {
            self.inferred_bindings
                .get(&(module.clone(), declaration.start()))
        })
    }

    fn analyze(
        graph: &ModuleGraph,
        sources: &ModuleSourceRegistry,
        aliases: &ModuleAliasRegistry,
        names: &ModuleNameRegistry,
        control: &AnalysisControl,
    ) -> Result<Self, Vec<ModuleTypeError>> {
        let mut declarations = Self::default();
        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(declarations);
            }
            declarations.by_module.insert(
                entry.module().clone(),
                TypeCollector::declarations(entry, control),
            );
        }
        let mut registry = Self::default();
        let mut errors = Vec::new();
        for entry in sources.entries() {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let (types, mut source_errors) =
                TypeCollector::new(entry, aliases, names, &declarations, control).collect();
            errors.append(&mut source_errors);
            registry.by_module.insert(entry.module().clone(), types);
        }
        for module in graph.dependency_order(control) {
            if control.is_cancelled() {
                return Ok(registry);
            }
            let Some(entry) = sources.entry(&module) else {
                continue;
            };
            let validator =
                SignatureValidator::new(entry, sources, aliases, names, &registry, control);
            let evidence = validator.validate();
            errors.extend(evidence.errors);
            registry
                .stable_numeric_bindings
                .extend(evidence.stable_numeric_bindings);
            registry
                .inferred_bindings
                .extend(evidence.inferred_bindings);
            registry
                .operation_types
                .insert(entry.module().clone(), evidence.operations);
            registry
                .expression_types
                .insert(entry.module().clone(), evidence.expression_types);
            registry
                .inferred_maps
                .insert(entry.module().clone(), evidence.inferred_maps);
        }
        let source_order = sources
            .entries()
            .enumerate()
            .map(|(index, entry)| (entry.module().clone(), index))
            .collect::<BTreeMap<_, _>>();
        errors.sort_by_key(|error| (source_order[error.module()], error.primary_span().start()));
        errors.dedup();
        if errors.is_empty() {
            Ok(registry)
        } else {
            Err(errors)
        }
    }
}

fn nominal_type_id(value_type: &ValueType) -> Option<&NominalTypeId> {
    match value_type {
        ValueType::Nominal { id, .. } => Some(id.as_ref()),
        ValueType::List(element) => nominal_type_id(element),
        _ => None,
    }
}

fn permits_nullable_http_argument(
    module: &ModuleId,
    signature: &FunctionSignature,
    parameter: &FunctionParameterSignature,
    actual: &ValueType,
) -> bool {
    if actual != &ValueType::Null
        || signature.name() != "request"
        || !matches!(
            module.origin(),
            ModuleOrigin::Standard { namespace, module }
                if namespace == "std" && module == "http"
        )
    {
        return false;
    }
    match parameter.name() {
        "secret" => matches!(
            parameter.value_type(),
            ValueType::Nominal { id, arguments }
                if arguments.is_empty()
                    && id.as_ref() == &NominalTypeId::standard("http", "SecretHeader")
        ),
        "body" => parameter.value_type() == &ValueType::Bytes,
        _ => false,
    }
}

fn span_in_regions(primary: Span, regions: &[Span]) -> bool {
    let index = regions.partition_point(|span| span.end() < primary.end());
    regions
        .get(index)
        .is_some_and(|span| span.start() <= primary.start())
}

fn intersects_regions(span: Span, regions: &[Span]) -> bool {
    let index = regions.partition_point(|region| region.end() <= span.start());
    regions
        .get(index)
        .is_some_and(|region| region.start() < span.end())
}

pub(crate) fn pattern_span(pattern: &Pattern) -> Span {
    match pattern {
        Pattern::Binding(identifier) => identifier.span(),
        Pattern::Wildcard(span) => *span,
        Pattern::Literal(literal) => literal.span(),
        Pattern::Tuple(pattern) => pattern.span,
        Pattern::List(pattern) => pattern.span,
        Pattern::NominalRecord(pattern) => pattern.span,
        Pattern::Variant(pattern) => pattern.span,
    }
}

fn collect_pattern_identifiers(
    pattern: &Pattern,
    identifiers: &mut Vec<Identifier>,
    control: Option<&AnalysisControl>,
) -> bool {
    if control.is_some_and(AnalysisControl::is_cancelled) {
        return false;
    }
    match pattern {
        Pattern::Binding(identifier) => identifiers.push(*identifier),
        Pattern::Tuple(pattern) => {
            return pattern
                .elements
                .iter()
                .all(|element| collect_pattern_identifiers(element, identifiers, control));
        }
        Pattern::List(pattern) => {
            if !pattern
                .elements
                .iter()
                .all(|element| collect_pattern_identifiers(element, identifiers, control))
            {
                return false;
            }
            if let Some(rest) = pattern.rest {
                identifiers.push(rest);
            }
        }
        Pattern::NominalRecord(pattern) => {
            return pattern
                .fields
                .iter()
                .all(|field| collect_pattern_identifiers(&field.pattern, identifiers, control));
        }
        Pattern::Variant(pattern) => {
            return pattern
                .payload
                .iter()
                .all(|payload| collect_pattern_identifiers(payload, identifiers, control));
        }
        Pattern::Wildcard(_) | Pattern::Literal(_) => {}
    }
    true
}

fn top_level_declared_identifiers(statement: &Statement) -> Vec<Identifier> {
    declared_identifiers(statement, None).expect("identifier collection without control completes")
}

fn declared_identifiers(
    statement: &Statement,
    control: Option<&AnalysisControl>,
) -> Option<Vec<Identifier>> {
    let mut identifiers = Vec::new();
    match statement.kind() {
        StatementKind::Declaration(declaration) => {
            if !collect_pattern_identifiers(&declaration.pattern, &mut identifiers, control) {
                return None;
            }
        }
        StatementKind::Function(function) => identifiers.push(function.name),
        StatementKind::Action(action) => identifiers.push(action.name),
        StatementKind::NominalType(declaration) => identifiers.push(declaration.name),
        StatementKind::VariantType(declaration) => identifiers.push(declaration.name),
        _ => {}
    }
    Some(identifiers)
}

struct TypeCollector<'a> {
    entry: &'a RegisteredModuleSource,
    aliases: &'a ModuleAliasRegistry,
    names: &'a ModuleNameRegistry,
    declarations: &'a ModuleTypeRegistry,
    types: ModuleTypes,
    type_parameter_scopes: Vec<BTreeMap<String, ResolvedTypeParameter>>,
    errors: Vec<ModuleTypeError>,
    control: &'a AnalysisControl,
}

impl<'a> TypeCollector<'a> {
    fn new(
        entry: &'a RegisteredModuleSource,
        aliases: &'a ModuleAliasRegistry,
        names: &'a ModuleNameRegistry,
        declarations: &'a ModuleTypeRegistry,
        control: &'a AnalysisControl,
    ) -> Self {
        Self {
            entry,
            aliases,
            names,
            declarations,
            types: declarations
                .by_module
                .get(entry.module())
                .cloned()
                .unwrap_or_default(),
            type_parameter_scopes: Vec::new(),
            errors: Vec::new(),
            control,
        }
    }

    fn collect(mut self) -> (ModuleTypes, Vec<ModuleTypeError>) {
        self.resolve_nominal_schemas(self.entry.script().statements());
        self.statements(self.entry.script().statements())
            .expect("accumulating type collection does not fail fast");
        (self.types, self.errors)
    }

    fn declarations(entry: &RegisteredModuleSource, control: &AnalysisControl) -> ModuleTypes {
        let mut types = ModuleTypes::default();
        for statement in entry.script().statements() {
            if control.is_cancelled() {
                break;
            }
            let (name, parameters, kind) = match statement.kind() {
                StatementKind::NominalType(declaration) => (
                    declaration.name,
                    &declaration.type_parameters,
                    NominalTypeKind::Record,
                ),
                StatementKind::VariantType(declaration) => (
                    declaration.name,
                    &declaration.type_parameters,
                    NominalTypeKind::Variant,
                ),
                _ => continue,
            };
            let name_text = entry
                .source()
                .slice(name.span())
                .expect("parsed nominal names belong to their source")
                .to_owned();
            let type_parameters = parameters
                .iter()
                .map(|parameter| ResolvedTypeParameter {
                    name: entry
                        .source()
                        .slice(parameter.name.span())
                        .expect("parsed type parameters belong to their source")
                        .to_owned(),
                    constraints: parameter.constraints.clone(),
                    span: parameter.span,
                })
                .collect();
            types
                .nominals
                .entry(name_text.clone())
                .or_insert_with(|| NominalType {
                    id: NominalTypeId {
                        module: entry.module().clone(),
                        name: name_text,
                    },
                    declaration_span: name.span(),
                    kind,
                    type_parameters,
                    fields: Vec::new(),
                    variants: Vec::new(),
                    variant_indices: BTreeMap::new(),
                });
        }
        types
    }

    fn resolve_nominal_schemas(&mut self, statements: &[Statement]) {
        for statement in statements {
            match statement.kind() {
                StatementKind::NominalType(declaration) => {
                    let parameters = self.resolved_type_parameters(&declaration.type_parameters);
                    self.push_type_parameters(&parameters);
                    let fields = declaration
                        .fields
                        .iter()
                        .map(|field| NominalTypeField {
                            name: self.text(field.name.span()).to_owned(),
                            value_type: self.resolve_type(&field.value_type),
                            span: field.span,
                        })
                        .collect();
                    self.type_parameter_scopes.pop();
                    let name = self.text(declaration.name.span()).to_owned();
                    if let Some(nominal) = self.types.nominals.get_mut(&name) {
                        nominal.fields = fields;
                    }
                }
                StatementKind::VariantType(declaration) => {
                    let parameters = self.resolved_type_parameters(&declaration.type_parameters);
                    self.push_type_parameters(&parameters);
                    let variants: Vec<_> = declaration
                        .variants
                        .iter()
                        .map(|variant| NominalVariant {
                            name: self.text(variant.name.span()).to_owned(),
                            payload: variant
                                .payload
                                .iter()
                                .map(|payload| self.resolve_type(payload))
                                .collect(),
                            span: variant.span,
                        })
                        .collect();
                    self.type_parameter_scopes.pop();
                    let name = self.text(declaration.name.span()).to_owned();
                    if let Some(nominal) = self.types.nominals.get_mut(&name) {
                        nominal.variant_indices.clear();
                        for (index, variant) in variants.iter().enumerate() {
                            nominal
                                .variant_indices
                                .entry(variant.name().to_owned())
                                .or_insert(index);
                        }
                        nominal.variants = variants;
                    }
                }
                _ => {}
            }
        }
    }

    fn resolved_type_parameters(
        &self,
        parameters: &[opaal_syntax::TypeParameter],
    ) -> Vec<ResolvedTypeParameter> {
        parameters
            .iter()
            .map(|parameter| ResolvedTypeParameter {
                name: self.text(parameter.name.span()).to_owned(),
                constraints: parameter.constraints.clone(),
                span: parameter.span,
            })
            .collect()
    }

    fn push_type_parameters(&mut self, parameters: &[ResolvedTypeParameter]) {
        self.type_parameter_scopes.push(
            parameters
                .iter()
                .map(|parameter| (parameter.name.clone(), parameter.clone()))
                .collect(),
        );
    }

    fn statements(&mut self, statements: &[Statement]) -> Result<(), Box<ModuleTypeError>> {
        for statement in statements {
            if self.control.is_cancelled() {
                break;
            }
            self.statement(statement)?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: &Statement) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match statement.kind() {
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_) => Ok(()),
            StatementKind::NominalType(_) | StatementKind::VariantType(_) => Ok(()),
            StatementKind::Declaration(declaration) => {
                self.collect_nominal_pattern_references(&declaration.pattern);
                let value_type = declaration
                    .type_annotation
                    .as_ref()
                    .map(|annotation| self.resolve_type(annotation));
                if let Some(value_type) = value_type {
                    self.collect_pattern_bindings(&declaration.pattern, &value_type);
                }
                self.expression(&declaration.value)?;
                self.pattern_selections(&declaration.pattern)
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.expression(&assignment.index)?;
                self.expression(&assignment.value)
            }
            StatementKind::Assignment(assignment) => self.expression(&assignment.value),
            StatementKind::Environment(environment) => match environment {
                opaal_syntax::EnvironmentStatement::Export { value, .. } => self.expression(value),
                opaal_syntax::EnvironmentStatement::Unset { .. } => Ok(()),
            },
            StatementKind::Function(function) => {
                let type_parameters = self.resolved_type_parameters(&function.type_parameters);
                self.push_type_parameters(&type_parameters);
                let mut parameters = Vec::with_capacity(function.parameters.len());
                for parameter in &function.parameters {
                    self.collect_nominal_pattern_references(&parameter.pattern);
                    let value_type = match &parameter.type_annotation {
                        Some(annotation) => {
                            let value_type = self.resolve_type(annotation);
                            self.collect_pattern_bindings(&parameter.pattern, &value_type);
                            value_type
                        }
                        None => ValueType::Any,
                    };
                    self.pattern_selections(&parameter.pattern)?;
                    parameters.push(FunctionParameterSignature {
                        name: self.text(parameter.name.span()).to_owned(),
                        declaration_span: parameter.name.span(),
                        value_type,
                        annotation_span: parameter
                            .type_annotation
                            .as_ref()
                            .map(|annotation| annotation.span),
                    });
                }
                let result = match &function.return_type {
                    Some(annotation) => self.resolve_type(annotation),
                    None => ValueType::Any,
                };
                self.types.functions.push(FunctionSignature {
                    kind: CallableKind::Function,
                    name: self.text(function.name.span()).to_owned(),
                    declaration_span: function.name.span(),
                    type_parameters,
                    parameters,
                    result,
                    result_annotation_span: function
                        .return_type
                        .as_ref()
                        .map(|annotation| annotation.span),
                    documentation: function
                        .documentation
                        .as_ref()
                        .map(|block| Documentation::from_block(self.entry.source(), block)),
                    declared_effects: Vec::new(),
                    downstream: crate::seam::DownstreamCallMetadata::foundation(),
                });
                let result = self.statements(&function.body.statements);
                self.type_parameter_scopes.pop();
                result
            }
            StatementKind::Action(action) => {
                let signature_index = self.types.functions.len();
                self.statement(&Statement::new(
                    StatementKind::Function(action.as_function()),
                    statement.span(),
                ))?;
                if let Some(signature) = self.types.functions.get_mut(signature_index) {
                    signature.kind = CallableKind::Action;
                }
                Ok(())
            }
            StatementKind::Task(_) => Ok(()),
            StatementKind::If(statement) => {
                self.chain(&statement.condition)?;
                self.statements(&statement.then_block.statements)?;
                match &statement.else_branch {
                    Some(ElseBranch::Block(block)) => self.statements(&block.statements),
                    Some(ElseBranch::If(nested)) => self.statement(&Statement::new(
                        StatementKind::If(nested.kind().clone()),
                        nested.span(),
                    )),
                    None => Ok(()),
                }
            }
            StatementKind::While(statement) => {
                self.chain(&statement.condition)?;
                self.statements(&statement.body.statements)
            }
            StatementKind::For(statement) => {
                self.expression(&statement.iterable)?;
                self.statements(&statement.body.statements)
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value)?;
                for arm in &statement.arms {
                    self.collect_nominal_pattern_references(&arm.pattern);
                    if let Pattern::Literal(literal) = &arm.pattern {
                        self.literal(literal)?;
                    } else {
                        self.pattern_selections(&arm.pattern)?;
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard)?;
                    }
                    self.statements(&arm.body.statements)?;
                }
                Ok(())
            }
            StatementKind::Try(statement) => {
                self.statements(&statement.try_block.statements)?;
                self.types.bindings.push(ResolvedBindingType {
                    declaration_span: statement.catch_binding.span(),
                    value_type: ValueType::Error,
                });
                self.statements(&statement.catch_block.statements)
            }
            StatementKind::Throw(expression) => self.expression(expression),
            StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
                self.expression(expression)
            }
            StatementKind::Control(
                ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
            ) => Ok(()),
            StatementKind::Job(job) => self.chain(&job.chain),
        }
    }

    fn chain(&mut self, chain: &ConditionalChain) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                for stage in pipeline.stages() {
                    match stage.kind() {
                        StageKind::Expression(expression) => self.expression(expression)?,
                        StageKind::Command(command) => {
                            self.word(command.head.word())?;
                            for item in &command.items {
                                match item.kind() {
                                    CommandItemKind::Word(word) => self.word(word)?,
                                    CommandItemKind::Closure(closure) => self.closure(closure)?,
                                    CommandItemKind::Redirection(redirection) => {
                                        self.redirection(redirection.kind())?;
                                    }
                                    CommandItemKind::Spread(expression) => {
                                        self.expression(expression)?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn expression(&mut self, expression: &Expression) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal),
            ExpressionKind::Name(_) | ExpressionKind::Builtin(_) => Ok(()),
            ExpressionKind::Qualified(name) => {
                self.record_nominal_reference(name, true);
                Ok(())
            }
            ExpressionKind::Tuple(tuple) => {
                for element in &tuple.elements {
                    self.expression(element)?;
                }
                Ok(())
            }
            ExpressionKind::List(elements) => {
                for element in elements {
                    self.expression(element.expression())?;
                }
                Ok(())
            }
            ExpressionKind::ListComprehension(comprehension) => {
                for operand in comprehension.operands() {
                    self.expression(operand)?;
                }
                Ok(())
            }
            ExpressionKind::Record(entries) => {
                for entry in entries {
                    if let RecordKey::DoubleQuoted(part) = &entry.key {
                        self.word_part(part)?;
                    }
                    self.expression(&entry.value)?;
                }
                Ok(())
            }
            ExpressionKind::NominalRecord(record) => {
                self.record_nominal_reference(&record.name, false);
                for field in &record.fields {
                    self.expression(&field.value)?;
                }
                Ok(())
            }
            ExpressionKind::Closure(closure) => self.closure(closure),
            ExpressionKind::GroupedJob(chain) => self.chain(chain),
            ExpressionKind::If(branch) => {
                for arm in &branch.arms {
                    self.chain(&arm.condition)?;
                    self.expression(&arm.value)?;
                }
                self.expression(&branch.fallback)
            }
            ExpressionKind::Match(selection) => {
                self.expression(&selection.subject)?;
                for arm in &selection.arms {
                    self.collect_nominal_pattern_references(&arm.pattern);
                    for literal in arm.pattern.literals() {
                        self.literal(literal)?;
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard)?;
                    }
                    self.expression(&arm.value)?;
                }
                Ok(())
            }
            ExpressionKind::Call(call) => {
                self.expression(&call.callee)?;
                for type_argument in &call.type_arguments {
                    self.resolve_type(type_argument);
                }
                for argument in &call.arguments {
                    self.expression(argument)?;
                }
                Ok(())
            }
            ExpressionKind::Index(index) => {
                self.expression(&index.target)?;
                self.expression(&index.index)
            }
            ExpressionKind::Slice(slice) => slice
                .operands()
                .try_for_each(|operand| self.expression(operand)),
            ExpressionKind::Member(member) => self.expression(&member.target),
            ExpressionKind::Unary(unary) => self.expression(&unary.operand),
            ExpressionKind::Binary(binary) => {
                self.expression(&binary.left)?;
                self.expression(&binary.right)
            }
        }
    }

    fn closure(&mut self, closure: &Closure) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        for parameter in &closure.parameters {
            self.collect_nominal_pattern_references(&parameter.pattern);
            if let Some(annotation) = &parameter.type_annotation {
                let value_type = self.resolve_type(annotation);
                self.collect_pattern_bindings(&parameter.pattern, &value_type);
            }
            self.pattern_selections(&parameter.pattern)?;
        }
        if let Some(result_type) = &closure.result_type {
            self.resolve_type(result_type);
        }
        self.chain(&closure.body)
    }

    fn pattern_selections(&mut self, pattern: &Pattern) -> Result<(), Box<ModuleTypeError>> {
        for expression in
            opaal_syntax::value_matches_in_pattern(pattern, &|| self.control.is_cancelled())
        {
            self.expression(expression)?;
        }
        Ok(())
    }

    fn collect_pattern_bindings(&mut self, pattern: &Pattern, value_type: &ValueType) {
        match pattern {
            Pattern::Binding(identifier) => self.types.bindings.push(ResolvedBindingType {
                declaration_span: identifier.span(),
                value_type: value_type.clone(),
            }),
            Pattern::Wildcard(_) | Pattern::Literal(_) => {}
            Pattern::Tuple(pattern) => {
                let types = match value_type {
                    ValueType::Tuple(types) if types.len() == pattern.elements.len() => {
                        types.as_slice()
                    }
                    _ => &[],
                };
                for (index, element) in pattern.elements.iter().enumerate() {
                    self.collect_pattern_bindings(
                        element,
                        types.get(index).unwrap_or(&ValueType::Any),
                    );
                }
            }
            Pattern::List(pattern) => {
                let element_type = match value_type {
                    ValueType::List(element) => element.as_ref().clone(),
                    _ => ValueType::Any,
                };
                for element in &pattern.elements {
                    self.collect_pattern_bindings(element, &element_type);
                }
                if let Some(rest) = pattern.rest {
                    self.types.bindings.push(ResolvedBindingType {
                        declaration_span: rest.span(),
                        value_type: ValueType::List(Box::new(element_type)),
                    });
                }
            }
            Pattern::NominalRecord(pattern) => {
                self.record_nominal_reference(&pattern.name, false);
                let Some((nominal, substitutions)) =
                    self.nominal_for_pattern(&pattern.name, value_type)
                else {
                    for field in &pattern.fields {
                        self.collect_pattern_bindings(&field.pattern, &ValueType::Any);
                    }
                    return;
                };
                let field_types = nominal
                    .fields
                    .iter()
                    .map(|field| {
                        (
                            field.name.clone(),
                            substitute_type(&field.value_type, &substitutions),
                        )
                    })
                    .collect::<BTreeMap<_, _>>();
                for field in &pattern.fields {
                    let name = self.text(field.name.span());
                    self.collect_pattern_bindings(
                        &field.pattern,
                        field_types.get(name).unwrap_or(&ValueType::Any),
                    );
                }
            }
            Pattern::Variant(pattern) => {
                self.record_nominal_reference(&pattern.constructor, true);
                let Some((nominal, substitutions)) =
                    self.nominal_for_pattern(&pattern.constructor, value_type)
                else {
                    for payload in &pattern.payload {
                        self.collect_pattern_bindings(payload, &ValueType::Any);
                    }
                    return;
                };
                let constructor = pattern
                    .constructor
                    .segments
                    .last()
                    .map(|segment| self.text(segment.span()));
                let payload_types = constructor
                    .and_then(|name| nominal.variants.iter().find(|variant| variant.name == name))
                    .map_or(&[][..], NominalVariant::payload);
                let resolved = payload_types
                    .iter()
                    .map(|value_type| substitute_type(value_type, &substitutions))
                    .collect::<Vec<_>>();
                for (index, payload) in pattern.payload.iter().enumerate() {
                    self.collect_pattern_bindings(
                        payload,
                        resolved.get(index).unwrap_or(&ValueType::Any),
                    );
                }
            }
        }
    }

    fn collect_nominal_pattern_references(&mut self, pattern: &Pattern) {
        match pattern {
            Pattern::Tuple(pattern) => {
                for element in &pattern.elements {
                    self.collect_nominal_pattern_references(element);
                }
            }
            Pattern::List(pattern) => {
                for element in &pattern.elements {
                    self.collect_nominal_pattern_references(element);
                }
            }
            Pattern::NominalRecord(pattern) => {
                self.record_nominal_reference(&pattern.name, false);
                for field in &pattern.fields {
                    self.collect_nominal_pattern_references(&field.pattern);
                }
            }
            Pattern::Variant(pattern) => {
                self.record_nominal_reference(&pattern.constructor, true);
                for payload in &pattern.payload {
                    self.collect_nominal_pattern_references(payload);
                }
            }
            Pattern::Binding(_) | Pattern::Wildcard(_) | Pattern::Literal(_) => {}
        }
    }

    fn record_nominal_reference(
        &mut self,
        name: &opaal_syntax::QualifiedName,
        constructor_member: bool,
    ) {
        let type_index = if constructor_member {
            let Some(index) = name.segments.len().checked_sub(2) else {
                return;
            };
            index
        } else {
            let Some(index) = name.segments.len().checked_sub(1) else {
                return;
            };
            index
        };
        let type_name = self.text(name.segments[type_index].span());
        let owner = if type_index == 0 {
            self.entry.module()
        } else {
            let modules = name.segments[..type_index]
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            let Some(owner) = self.aliases.resolve(self.entry.module(), &modules) else {
                return;
            };
            owner
        };
        if type_index != 0 && self.names.export(owner, type_name).is_none() {
            return;
        }
        let (owner, type_name) = self
            .aliases
            .selected_entity(owner, type_name)
            .unwrap_or((owner, type_name));
        let Some(nominal) = self.declarations.nominal(owner, type_name) else {
            return;
        };
        if constructor_member && nominal.kind() != NominalTypeKind::Variant {
            return;
        }
        let reference = ResolvedNominalReference {
            span: name.span,
            id: nominal.id().clone(),
        };
        if !self.types.nominal_references.contains(&reference) {
            self.types.nominal_references.push(reference);
        }
    }

    fn nominal_for_pattern(
        &self,
        name: &opaal_syntax::QualifiedName,
        value_type: &ValueType,
    ) -> Option<(NominalType, BTreeMap<String, ValueType>)> {
        let ValueType::Nominal { id, arguments } = value_type else {
            return None;
        };
        let type_name_index = if name.segments.len() > 1 {
            name.segments.len() - 2
        } else {
            0
        };
        let type_name = self.text(name.segments[type_name_index].span());
        let owner = if type_name_index == 0 {
            self.entry.module()
        } else {
            let modules = name.segments[..type_name_index]
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            self.aliases.resolve(self.entry.module(), &modules)?
        };
        if type_name_index != 0 && self.names.export(owner, type_name).is_none() {
            return None;
        }
        let (owner, type_name) = self
            .aliases
            .selected_entity(owner, type_name)
            .unwrap_or((owner, type_name));
        let nominal = self.declarations.nominal(owner, type_name)?.clone();
        if nominal.id() != id.as_ref() {
            return None;
        }
        let substitutions = nominal
            .type_parameters
            .iter()
            .zip(arguments)
            .map(|(parameter, argument)| (parameter.name.clone(), argument.clone()))
            .collect();
        Some((nominal, substitutions))
    }

    fn literal(&mut self, literal: &opaal_syntax::Literal) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
            self.word_parts(parts)?;
        }
        Ok(())
    }

    fn word(&mut self, word: &Word) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.word_parts(word.parts())
    }

    fn word_parts(&mut self, parts: &[WordPart]) -> Result<(), Box<ModuleTypeError>> {
        for part in parts {
            if self.control.is_cancelled() {
                break;
            }
            self.word_part(part)?;
        }
        Ok(())
    }

    fn word_part(&mut self, part: &WordPart) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => self.word_parts(parts),
            WordPartKind::Interpolation(expression) => self.expression(expression),
            _ => Ok(()),
        }
    }

    fn redirection(&mut self, redirection: &RedirectionKind) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match redirection {
            RedirectionKind::Input { target, .. } => self.word(target),
            RedirectionKind::File(file) => self.word(&file.target),
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => Ok(()),
        }
    }

    fn resolve_type(&mut self, reference: &TypeReference) -> ValueType {
        if self.control.is_cancelled() {
            return ValueType::Any;
        }
        let value_type = match self.resolve_type_value(reference) {
            Ok(value_type) => value_type,
            Err(error) => {
                self.errors.push(*error);
                ValueType::Any
            }
        };
        self.types.annotations.push(ResolvedTypeAnnotation {
            span: reference.span,
            value_type: value_type.clone(),
        });
        value_type
    }

    fn resolve_type_value(
        &mut self,
        reference: &TypeReference,
    ) -> Result<ValueType, Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(ValueType::Any);
        }
        let (name, arguments) = match &reference.kind {
            TypeReferenceKind::Named { name, arguments } => (name, arguments),
            TypeReferenceKind::Tuple(tuple) => {
                return Ok(ValueType::Tuple(
                    tuple
                        .elements
                        .iter()
                        .map(|slot| self.resolve_type(slot))
                        .collect(),
                ));
            }
        };
        let segments = name
            .segments
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let name = segments
            .last()
            .copied()
            .expect("a type reference has a name");
        if segments.len() == 1
            && let Some(parameter) = self
                .type_parameter_scopes
                .iter()
                .rev()
                .find_map(|scope| scope.get(name))
        {
            if !arguments.is_empty() {
                return Err(Box::new(ModuleTypeError::InvalidTypeArity {
                    module: self.entry.module().clone(),
                    name: name.to_owned(),
                    expected: 0,
                    actual: arguments.len(),
                    span: reference.span,
                }));
            }
            return Ok(ValueType::TypeParameter(parameter.name.clone()));
        }
        let nominal_owner = if segments.len() == 1 {
            Some(self.entry.module())
        } else {
            self.aliases.resolve(
                self.entry.module(),
                &segments[..segments.len().saturating_sub(1)],
            )
        };
        let nominal = nominal_owner.and_then(|owner| {
            (segments.len() == 1 || self.names.export(owner, name).is_some())
                .then(|| {
                    let (owner, name) = self
                        .aliases
                        .selected_entity(owner, name)
                        .unwrap_or((owner, name));
                    self.declarations.nominal(owner, name)
                })
                .flatten()
        });
        let value_type = if segments.len() == 1 && name == "List" {
            if arguments.len() != 1 {
                return Err(Box::new(ModuleTypeError::InvalidTypeArity {
                    module: self.entry.module().clone(),
                    name: name.to_owned(),
                    expected: 1,
                    actual: arguments.len(),
                    span: reference.span,
                }));
            }
            ValueType::List(Box::new(self.resolve_type_argument(&arguments[0])?))
        } else if let Some(nominal) = nominal {
            let expected = nominal.type_parameters().len();
            let id = nominal.id().clone();
            if arguments.len() != expected {
                return Err(Box::new(ModuleTypeError::InvalidTypeArity {
                    module: self.entry.module().clone(),
                    name: name.to_owned(),
                    expected,
                    actual: arguments.len(),
                    span: reference.span,
                }));
            }
            ValueType::Nominal {
                id: Box::new(id),
                arguments: arguments
                    .iter()
                    .map(|argument| self.resolve_type_argument(argument))
                    .collect::<Result<_, _>>()?,
            }
        } else {
            if !arguments.is_empty() {
                return Err(Box::new(ModuleTypeError::InvalidTypeArity {
                    module: self.entry.module().clone(),
                    name: name.to_owned(),
                    expected: 0,
                    actual: arguments.len(),
                    span: reference.span,
                }));
            }
            match (segments.len() == 1).then_some(name) {
                Some("Any") => ValueType::Any,
                Some("Null") => ValueType::Null,
                Some("Bool") => ValueType::Bool,
                Some("Int") => ValueType::Int,
                Some("Float") => ValueType::Float,
                Some("Number") => ValueType::Number,
                Some("String") => ValueType::String,
                Some("Bytes") => ValueType::Bytes,
                Some("Path") => ValueType::Path,
                Some("Duration") => ValueType::Duration,
                Some("ByteSize") => ValueType::ByteSize,
                Some("Record") => ValueType::Record,
                Some("Table") => ValueType::Table,
                Some("Range") => ValueType::Range,
                Some("Status") => ValueType::Status,
                Some("Error") => ValueType::Error,
                Some("Function") => ValueType::Function,
                Some("Closure") => ValueType::Closure,
                _ => {
                    return Err(Box::new(ModuleTypeError::UnknownType {
                        module: self.entry.module().clone(),
                        name: name.to_owned(),
                        span: reference.span,
                    }));
                }
            }
        };
        Ok(value_type)
    }

    fn resolve_type_argument(
        &mut self,
        reference: &TypeReference,
    ) -> Result<ValueType, Box<ModuleTypeError>> {
        let value_type = self.resolve_type_value(reference)?;
        if value_type == ValueType::Number {
            self.types.annotations.push(ResolvedTypeAnnotation {
                span: reference.span,
                value_type: ValueType::Number,
            });
        }
        Ok(value_type)
    }

    fn text(&self, span: Span) -> &str {
        self.entry
            .source()
            .slice(span)
            .expect("parsed syntax spans belong to their module source")
    }
}

#[derive(Default)]
struct SignatureEvidence {
    errors: Vec<ModuleTypeError>,
    operations: BTreeMap<usize, Vec<ValueType>>,
    expression_types: ExpressionTypes,
    inferred_bindings: BTreeMap<(ModuleId, usize), ValueType>,
    stable_numeric_bindings: BTreeSet<(ModuleId, usize)>,
    inferred_maps: BTreeSet<(usize, usize)>,
}

enum ClosedMatchDomain<'a> {
    Bool,
    Variant(&'a NominalType),
}

impl ClosedMatchDomain<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Bool => 2,
            Self::Variant(nominal) => nominal.variant_indices.len(),
        }
    }

    fn retained(&self) -> MatchDomain {
        match self {
            Self::Bool => MatchDomain::Bool,
            Self::Variant(nominal) => MatchDomain::Variant(nominal.id().clone()),
        }
    }
}

struct SignatureValidator<'a> {
    entry: &'a RegisteredModuleSource,
    sources: &'a ModuleSourceRegistry,
    aliases: &'a ModuleAliasRegistry,
    names: &'a ModuleNameRegistry,
    types: &'a ModuleTypeRegistry,
    inferred_bindings: RefCell<BTreeMap<(ModuleId, usize), ValueType>>,
    unstable_inferred_bindings: RefCell<BTreeSet<usize>>,
    reads_unstable_type: Cell<bool>,
    checking_loop_iterable: Cell<bool>,
    callback_bindings: RefCell<BTreeMap<(ModuleId, usize), crate::operation::CallbackShape>>,
    operation_types: RefCell<BTreeMap<usize, Vec<ValueType>>>,
    expression_types: RefCell<ExpressionTypes>,
    sequential_numeric_assignments: RefCell<BTreeMap<String, ValueType>>,
    untyped_mutable_bindings: RefCell<BTreeSet<(SourceId, usize)>>,
    checking_match_subject: Cell<bool>,
    in_value_selection: Cell<bool>,
    in_comprehension: Cell<bool>,
    in_map_body: Cell<bool>,
    unstable_map_input: Cell<Option<bool>>,
    unstable_map_bindings: RefCell<BTreeSet<usize>>,
    inferred_maps: RefCell<BTreeSet<(usize, usize)>>,
    type_parameter_scopes: RefCell<Vec<BTreeMap<String, Vec<TypeConstraint>>>>,
    errors: RefCell<Vec<ModuleTypeError>>,
    control: &'a AnalysisControl,
    outer_scope: Option<InteractiveScope<'a>>,
}

impl<'a> SignatureValidator<'a> {
    fn new(
        entry: &'a RegisteredModuleSource,
        sources: &'a ModuleSourceRegistry,
        aliases: &'a ModuleAliasRegistry,
        names: &'a ModuleNameRegistry,
        types: &'a ModuleTypeRegistry,
        control: &'a AnalysisControl,
    ) -> Self {
        Self {
            entry,
            sources,
            aliases,
            names,
            types,
            inferred_bindings: RefCell::new(BTreeMap::new()),
            unstable_inferred_bindings: RefCell::new(BTreeSet::new()),
            reads_unstable_type: Cell::new(false),
            checking_loop_iterable: Cell::new(false),
            callback_bindings: RefCell::new(BTreeMap::new()),
            operation_types: RefCell::new(BTreeMap::new()),
            expression_types: RefCell::new(ExpressionTypes::default()),
            sequential_numeric_assignments: RefCell::new(BTreeMap::new()),
            untyped_mutable_bindings: RefCell::new(BTreeSet::new()),
            checking_match_subject: Cell::new(false),
            in_value_selection: Cell::new(false),
            in_comprehension: Cell::new(false),
            in_map_body: Cell::new(false),
            unstable_map_input: Cell::new(None),
            unstable_map_bindings: RefCell::new(BTreeSet::new()),
            inferred_maps: RefCell::new(BTreeSet::new()),
            type_parameter_scopes: RefCell::new(Vec::new()),
            errors: RefCell::new(Vec::new()),
            control,
            outer_scope: None,
        }
    }

    fn validate(self) -> SignatureEvidence {
        self.statements(self.entry.script().statements())
            .expect("accumulating signature validation does not fail fast");
        // Contextual inference can revisit a literal with a newly resolved
        // family. Report input faults from the final source selection only.
        let expression_types = self.expression_types.into_inner();
        let mut errors = self.errors.into_inner();
        for (&(start, end), literal) in &expression_types.numeric_literals {
            if self.control.is_cancelled() {
                break;
            }
            if let NumericLiteral::Number(Err(reason)) = literal {
                errors.push(ModuleTypeError::NumberLiteral {
                    module: self.entry.module().clone(),
                    span: self
                        .entry
                        .source()
                        .span(start..end)
                        .expect("retained literal source span"),
                    reason: *reason,
                });
            }
        }
        let inferred_bindings = self.inferred_bindings.into_inner();
        let unstable = self.unstable_inferred_bindings.into_inner();
        let unstable_for_map = self.unstable_map_bindings.into_inner();
        let mutable = self.untyped_mutable_bindings.into_inner();
        let stable_numeric_bindings = inferred_bindings
            .iter()
            .filter_map(|((module, offset), ty)| {
                if self.control.is_cancelled()
                    || !ty.contains_numeric()
                    || unstable.contains(offset)
                    || unstable_for_map.contains(offset)
                    || mutable.contains(&(self.entry.source().id(), *offset))
                    || self
                        .names
                        .by_module
                        .get(module)
                        .is_some_and(|names| names.reassigned.contains(offset))
                {
                    None
                } else {
                    Some((module.clone(), *offset))
                }
            })
            .collect();
        SignatureEvidence {
            errors,
            operations: self.operation_types.into_inner(),
            expression_types,
            inferred_bindings,
            stable_numeric_bindings,
            inferred_maps: self.inferred_maps.into_inner(),
        }
    }

    // A type-changing assignment supplies evidence within its straight-line
    // statement sequence. Entry to another block and a control-flow join do
    // not inherit this evidence, since its assignment may not have executed.
    fn statement_sequence(
        &self,
        check: impl FnOnce() -> Result<(), Box<ModuleTypeError>>,
    ) -> Result<(), Box<ModuleTypeError>> {
        let previous = self.sequential_numeric_assignments.take();
        let result = check();
        self.sequential_numeric_assignments.replace(previous);
        result
    }

    fn clear_branch_evidence(&self, statement: &Statement) {
        if matches!(
            statement.kind(),
            StatementKind::If(_)
                | StatementKind::While(_)
                | StatementKind::For(_)
                | StatementKind::Match(_)
                | StatementKind::Try(_)
        ) {
            self.sequential_numeric_assignments.borrow_mut().clear();
        }
    }

    fn statements(&self, statements: &[Statement]) -> Result<(), Box<ModuleTypeError>> {
        self.statement_sequence(|| {
            for statement in statements {
                if self.control.is_cancelled() {
                    break;
                }
                self.clear_branch_evidence(statement);
                self.statement(statement)?;
            }
            Ok(())
        })
    }

    fn function(
        &self,
        function: &opaal_syntax::FunctionDefinition,
    ) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        let signature = self
            .types
            .function(self.entry.module(), function.name.span())
            .expect("every collected named function has one resolved signature");
        self.type_parameter_scopes.borrow_mut().push(
            signature
                .type_parameters()
                .iter()
                .map(|parameter| {
                    (
                        parameter.name().to_owned(),
                        parameter.constraints().to_vec(),
                    )
                })
                .collect(),
        );
        let result = (|| {
            for (parameter, resolved) in function.parameters.iter().zip(signature.parameters()) {
                self.validate_pattern(&parameter.pattern, resolved.value_type());
                self.pattern_selections(&parameter.pattern)?;
            }
            self.function_statements(&function.body.statements, signature, true)?;
            self.function_block_result(&function.body, signature)
        })();
        self.type_parameter_scopes
            .borrow_mut()
            .pop()
            .expect("function validation pushes one type-parameter scope");
        result
    }

    fn function_statements(
        &self,
        statements: &[Statement],
        signature: &FunctionSignature,
        tail: bool,
    ) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.statement_sequence(|| {
            for (index, statement) in statements.iter().enumerate() {
                if self.control.is_cancelled() {
                    break;
                }
                self.clear_branch_evidence(statement);
                let tail = tail
                    && index + 1 == statements.len()
                    && !self.statement_is_terminated(statement);
                self.function_statement(statement, signature, tail)?;
            }
            Ok(())
        })
    }

    fn function_statement(
        &self,
        statement: &Statement,
        signature: &FunctionSignature,
        tail: bool,
    ) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match statement.kind() {
            StatementKind::Function(function) => self.function(function),
            StatementKind::Action(action) => self.function(&action.as_function()),
            StatementKind::Task(_) => Ok(()),
            StatementKind::Control(ControlTransfer::Return(value)) => {
                let (span, actual) = match value {
                    Some(expression) => {
                        let actual = self.expression_with_expected_at(
                            expression,
                            Some(signature.result()),
                            signature
                                .result_annotation_span()
                                .unwrap_or(signature.declaration_span()),
                        )?;
                        (
                            tuple_mismatch_span(
                                expression,
                                Some(signature.result()),
                                actual.as_ref(),
                            ),
                            actual,
                        )
                    }
                    None => (statement.span(), Some(ValueType::Null)),
                };
                self.check_result(signature, span, actual)
            }
            StatementKind::If(statement) => self.function_if_statement(statement, signature, tail),
            StatementKind::While(statement) => {
                self.chain(&statement.condition)?;
                self.function_statements(&statement.body.statements, signature, false)
            }
            StatementKind::For(statement) => {
                self.for_bindings(statement)?;
                self.function_statements(&statement.body.statements, signature, false)
            }
            StatementKind::Match(statement) => {
                let (subject_type, unstable, unstable_for_map) =
                    self.observe_inference(|| self.expression(&statement.value))?;
                self.validate_match(statement, subject_type.as_ref())?;
                for arm in &statement.arms {
                    if let Some(subject_type) = &subject_type {
                        self.record_pattern_inference(
                            &arm.pattern,
                            subject_type,
                            unstable,
                            unstable_for_map,
                        );
                    }
                    self.pattern_selections(&arm.pattern)?;
                    if let Some(guard) = &arm.guard {
                        self.validate_guard(guard)?;
                    }
                    self.function_statements(&arm.body.statements, signature, tail)?;
                }
                Ok(())
            }
            StatementKind::Try(statement) => {
                self.function_statements(&statement.try_block.statements, signature, tail)?;
                self.function_statements(&statement.catch_block.statements, signature, tail)
            }
            StatementKind::Job(job) if tail && single_value_expression(&job.chain).is_some() => {
                Ok(())
            }
            _ => self.statement(statement),
        }
    }

    fn function_if_statement(
        &self,
        statement: &opaal_syntax::IfStatement,
        signature: &FunctionSignature,
        tail: bool,
    ) -> Result<(), Box<ModuleTypeError>> {
        self.chain(&statement.condition)?;
        self.function_statements(&statement.then_block.statements, signature, tail)?;
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => {
                self.function_statements(&block.statements, signature, tail)
            }
            Some(ElseBranch::If(nested)) => {
                self.function_if_statement(nested.kind(), signature, tail)
            }
            None => Ok(()),
        }
    }

    fn function_block_result(
        &self,
        block: &Block,
        signature: &FunctionSignature,
    ) -> Result<(), Box<ModuleTypeError>> {
        let Some(statement) = block.statements.last() else {
            return self.check_result(signature, block.span, Some(ValueType::Null));
        };
        self.function_statement_result(statement, signature)
    }

    fn function_statement_result(
        &self,
        statement: &Statement,
        signature: &FunctionSignature,
    ) -> Result<(), Box<ModuleTypeError>> {
        if matches!(
            statement.kind(),
            StatementKind::Throw(_) | StatementKind::Control(_)
        ) {
            return Ok(());
        }
        if self.statement_is_terminated(statement) {
            return self.check_result(signature, statement.span(), Some(ValueType::Null));
        }
        match statement.kind() {
            StatementKind::Job(job) => {
                if let Some(expression) = single_value_expression(&job.chain) {
                    let actual = self.expression_with_expected_at(
                        expression,
                        Some(signature.result()),
                        signature
                            .result_annotation_span()
                            .unwrap_or(signature.declaration_span()),
                    )?;
                    let span =
                        tuple_mismatch_span(expression, Some(signature.result()), actual.as_ref());
                    return self.check_result(signature, span, actual);
                }
                let Some((span, actual)) =
                    self.chain_value_with_expected(&job.chain, Some(signature.result()))?
                else {
                    return Ok(());
                };
                self.check_result(signature, span, Some(actual))
            }
            StatementKind::If(statement) => {
                self.function_block_result(&statement.then_block, signature)?;
                match &statement.else_branch {
                    Some(ElseBranch::Block(block)) => self.function_block_result(block, signature),
                    Some(ElseBranch::If(nested)) => {
                        self.function_if_result(nested.kind(), nested.span(), signature)
                    }
                    None => self.check_result(
                        signature,
                        statement.then_block.span,
                        Some(ValueType::Null),
                    ),
                }
            }
            StatementKind::Match(statement) => {
                for arm in &statement.arms {
                    self.function_block_result(&arm.body, signature)?;
                }
                Ok(())
            }
            StatementKind::Try(statement) => {
                self.function_block_result(&statement.try_block, signature)?;
                self.function_block_result(&statement.catch_block, signature)
            }
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_)
            | StatementKind::Declaration(_)
            | StatementKind::IndexedAssignment(_)
            | StatementKind::Assignment(_)
            | StatementKind::Environment(_)
            | StatementKind::Function(_)
            | StatementKind::Action(_)
            | StatementKind::Task(_)
            | StatementKind::While(_)
            | StatementKind::For(_) => {
                self.check_result(signature, statement.span(), Some(ValueType::Null))
            }
            StatementKind::Throw(_) | StatementKind::Control(_) => {
                unreachable!("control transfers return before implicit fallthrough validation")
            }
        }
    }

    fn function_if_result(
        &self,
        statement: &opaal_syntax::IfStatement,
        span: Span,
        signature: &FunctionSignature,
    ) -> Result<(), Box<ModuleTypeError>> {
        self.function_block_result(&statement.then_block, signature)?;
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.function_block_result(block, signature),
            Some(ElseBranch::If(nested)) => {
                self.function_if_result(nested.kind(), nested.span(), signature)
            }
            None => self.check_result(signature, span, Some(ValueType::Null)),
        }
    }

    fn statement_is_terminated(&self, statement: &Statement) -> bool {
        self.entry.source().text()[statement.span().end()..]
            .chars()
            .find(|character| !matches!(character, ' ' | '\t'))
            == Some(';')
    }

    fn check_result(
        &self,
        signature: &FunctionSignature,
        result_span: Span,
        actual: Option<ValueType>,
    ) -> Result<(), Box<ModuleTypeError>> {
        let Some(actual) = actual else {
            return Ok(());
        };
        if actual == ValueType::Any || signature.result().accepts_type(&actual) {
            return Ok(());
        }
        self.errors
            .borrow_mut()
            .push(ModuleTypeError::ResultMismatch {
                module: self.entry.module().clone(),
                name: signature.name().to_owned(),
                result_span,
                expected: signature.result().clone(),
                actual,
                annotation_span: signature
                    .result_annotation_span()
                    .unwrap_or_else(|| signature.declaration_span()),
            });
        Ok(())
    }

    fn statement(&self, statement: &Statement) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match statement.kind() {
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_) => Ok(()),
            StatementKind::Declaration(declaration) => {
                let expected = declaration.type_annotation.as_ref().and_then(|annotation| {
                    self.types
                        .annotation(self.entry.module(), annotation.span)
                        .map(ResolvedTypeAnnotation::value_type)
                });
                if declaration.mutable && expected.is_none() {
                    let mut identifiers = Vec::new();
                    collect_pattern_identifiers(&declaration.pattern, &mut identifiers, None);
                    self.untyped_mutable_bindings
                        .borrow_mut()
                        .extend(identifiers.into_iter().map(|identifier| {
                            (identifier.span().source_id(), identifier.span().start())
                        }));
                }
                let (actual, unstable, unstable_for_map) = self.observe_inference(|| {
                    self.expression_with_expected_at(
                        &declaration.value,
                        expected,
                        declaration
                            .type_annotation
                            .as_ref()
                            .map_or(declaration.name.span(), |annotation| annotation.span),
                    )
                })?;
                self.retain_composite_argument_type(&declaration.value, actual.as_ref());
                if matches!(declaration.pattern, Pattern::Binding(_)) {
                    let name = self.text(declaration.name.span());
                    let mut evidence = self.sequential_numeric_assignments.borrow_mut();
                    evidence.remove(name);
                    if declaration.mutable
                        && expected.is_none()
                        && let Some(actual) = actual.as_ref().filter(|ty| ty.is_numeric())
                    {
                        evidence.insert(name.to_owned(), actual.clone());
                    }
                }
                if !declaration.mutable
                    && matches!(declaration.pattern, Pattern::Binding(_))
                    && let Some(shape) = self.callback_shape(&declaration.value)
                {
                    self.callback_bindings.borrow_mut().insert(
                        (self.entry.module().clone(), declaration.name.span().start()),
                        shape,
                    );
                }
                if let Some(actual) = actual {
                    if actual != ValueType::Any
                        && let Some(expected) = expected
                        && !expected.accepts_type(&actual)
                    {
                        self.errors
                            .borrow_mut()
                            .push(ModuleTypeError::BindingMismatch {
                                module: self.entry.module().clone(),
                                name: self.text(declaration.name.span()).to_owned(),
                                value_span: tuple_mismatch_span(
                                    &declaration.value,
                                    Some(expected),
                                    Some(&actual),
                                ),
                                expected: expected.clone(),
                                actual: actual.clone(),
                                annotation_span: declaration
                                    .type_annotation
                                    .as_ref()
                                    .expect("an expected declaration type has an annotation")
                                    .span,
                            });
                    }
                    self.validate_pattern(&declaration.pattern, &actual);
                    let evidence = expected
                        .filter(|ty| ty.contains_numeric())
                        .unwrap_or(&actual);
                    self.record_pattern_inference(
                        &declaration.pattern,
                        evidence,
                        unstable,
                        unstable_for_map,
                    );
                }
                self.pattern_selections(&declaration.pattern)?;
                Ok(())
            }
            StatementKind::IndexedAssignment(assignment) => self.indexed_assignment(assignment),
            StatementKind::Assignment(assignment) => self.assignment(assignment),
            StatementKind::Environment(environment) => match environment {
                opaal_syntax::EnvironmentStatement::Export { value, .. } => {
                    self.expression(value).map(|_| ())
                }
                opaal_syntax::EnvironmentStatement::Unset { .. } => Ok(()),
            },
            StatementKind::Function(function) => self.function(function),
            StatementKind::Action(action) => self.function(&action.as_function()),
            StatementKind::Task(_) => Ok(()),
            StatementKind::If(statement) => {
                self.chain(&statement.condition)?;
                self.statements(&statement.then_block.statements)?;
                match &statement.else_branch {
                    Some(ElseBranch::Block(block)) => self.statements(&block.statements),
                    Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
                    None => Ok(()),
                }
            }
            StatementKind::While(statement) => {
                self.chain(&statement.condition)?;
                self.statements(&statement.body.statements)
            }
            StatementKind::For(statement) => {
                self.for_bindings(statement)?;
                self.statements(&statement.body.statements)
            }
            StatementKind::Match(statement) => {
                let (subject_type, unstable, unstable_for_map) =
                    self.observe_inference(|| self.expression(&statement.value))?;
                self.validate_match(statement, subject_type.as_ref())?;
                for arm in &statement.arms {
                    if let Some(subject_type) = &subject_type {
                        self.record_pattern_inference(
                            &arm.pattern,
                            subject_type,
                            unstable,
                            unstable_for_map,
                        );
                    }
                    self.pattern_selections(&arm.pattern)?;
                    if let Some(guard) = &arm.guard {
                        self.validate_guard(guard)?;
                    }
                    self.statements(&arm.body.statements)?;
                }
                Ok(())
            }
            StatementKind::Try(statement) => {
                self.statements(&statement.try_block.statements)?;
                self.statements(&statement.catch_block.statements)
            }
            StatementKind::Throw(expression) => {
                let actual = self.expression(expression)?;
                if let Some(actual) = actual
                    && !matches!(
                        actual,
                        ValueType::Any | ValueType::String | ValueType::Error
                    )
                {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::ThrowMismatch {
                            module: self.entry.module().clone(),
                            span: expression.span(),
                            actual,
                        });
                }
                Ok(())
            }
            StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
                self.expression(expression).map(|_| ())
            }
            StatementKind::Control(
                ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
            ) => Ok(()),
            StatementKind::Job(job) => self.chain(&job.chain),
        }
    }

    fn if_statement(
        &self,
        statement: &opaal_syntax::IfStatement,
    ) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.chain(&statement.condition)?;
        self.statements(&statement.then_block.statements)?;
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.statements(&block.statements),
            Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
            None => Ok(()),
        }
    }

    fn indexed_assignment(
        &self,
        assignment: &opaal_syntax::IndexedAssignment,
    ) -> Result<(), Box<ModuleTypeError>> {
        let destination = self.assignment_destination(&assignment.target);
        let (root, declaration_span) = destination.unwrap_or((None, assignment.target.span));
        let expected = match root {
            Some(ValueType::List(element)) => Some(element.as_ref()),
            Some(ValueType::Any) | None => None,
            Some(actual) => {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::IndexedAssignmentTargetMismatch {
                        module: self.entry.module().clone(),
                        span: assignment.target.span,
                        actual: actual.clone(),
                        declaration_span,
                    });
                None
            }
        };
        if let Some(actual) = self.expression(&assignment.index)?
            && !matches!(actual, ValueType::Int | ValueType::Number | ValueType::Any)
            && (destination.is_some() || actual == ValueType::Number)
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::IndexedAssignmentIndexMismatch {
                    module: self.entry.module().clone(),
                    span: assignment.index.span(),
                    actual,
                });
        }
        let actual =
            self.expression_with_expected_at(&assignment.value, expected, declaration_span)?;
        if let (Some(expected), Some(actual)) = (expected, actual)
            && actual != ValueType::Any
            && !expected.accepts_type(&actual)
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::AssignmentMismatch {
                    module: self.entry.module().clone(),
                    name: self.text(assignment.target.name.span()).to_owned(),
                    assignment_span: assignment.value.span(),
                    expected: expected.clone(),
                    actual,
                    declaration_span,
                });
        }
        Ok(())
    }

    fn assignment(
        &self,
        assignment: &opaal_syntax::Assignment,
    ) -> Result<(), Box<ModuleTypeError>> {
        let destination = self.assignment_destination(&assignment.target);
        let (expected, declaration_span) = destination.unwrap_or((None, assignment.target.span));
        let target = &assignment.target;
        let name = self.text(target.name.span());
        let compound = is_compound_assignment(assignment);
        let outer_declared = destination.is_none()
            && self
                .outer_scope
                .and_then(InteractiveScope::scope)
                .is_some_and(|scope| scope.declared_type(name).is_some());
        let inferred =
            if expected.is_none() && !outer_declared && compound {
                let sequential = self
                    .sequential_numeric_assignments
                    .borrow()
                    .get(name)
                    .cloned();
                sequential
                    .or_else(
                        || match self.names.reference(self.entry.module(), target.span) {
                            Some(reference) => self.reference_type(reference.target()),
                            None => self.outer_scope.and_then(InteractiveScope::scope).and_then(
                                |scope| {
                                    let name = self.text(target.name.span());
                                    let changed =
                                        self.names.by_module.get(self.entry.module()).is_some_and(
                                            |names| {
                                                names.outer_type_changing_assignments.contains(name)
                                            },
                                        );
                                    (!changed)
                                        .then(|| scope.inferred_type(name).cloned())
                                        .flatten()
                                },
                            ),
                        },
                    )
                    .filter(ValueType::is_numeric)
            } else {
                None
            };
        let expected = expected.or(inferred.as_ref());
        let context = expected.filter(|ty| ty.contains_numeric());
        let actual =
            self.expression_with_expected_at(&assignment.value, context, declaration_span)?;
        if !compound && expected.is_none() && !outer_declared {
            let mut evidence = self.sequential_numeric_assignments.borrow_mut();
            evidence.remove(name);
            if let Some(actual) = actual.as_ref().filter(|ty| ty.is_numeric()) {
                evidence.insert(name.to_owned(), actual.clone());
            }
        }
        if let (Some(expected), Some(actual)) = (expected, actual)
            && actual != ValueType::Any
            && !expected.accepts_type(&actual)
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::AssignmentMismatch {
                    module: self.entry.module().clone(),
                    name: self.text(assignment.target.name.span()).to_owned(),
                    assignment_span: context.map_or(assignment.value.span(), |expected| {
                        tuple_mismatch_span(&assignment.value, Some(expected), Some(&actual))
                    }),
                    expected: expected.clone(),
                    actual,
                    declaration_span,
                });
        }
        Ok(())
    }

    fn assignment_destination(
        &self,
        target: &opaal_syntax::NameReference,
    ) -> Option<(Option<&ValueType>, Span)> {
        let Some(reference) = self.names.reference(self.entry.module(), target.span) else {
            let outer = self
                .outer_scope?
                .scope()?
                .declared_type(self.text(target.name.span()))?;
            return outer
                .contains_numeric()
                .then_some((Some(outer), target.span));
        };
        let (module, span) = match reference.target() {
            ModuleReferenceTarget::Local {
                module,
                declaration_span,
            }
            | ModuleReferenceTarget::Imported {
                target_module: module,
                declaration_span,
                ..
            } => (module, *declaration_span),
            ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => {
                return None;
            }
        };
        Some((self.types.binding_type(module, span), span))
    }

    fn chain(&self, chain: &ConditionalChain) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                if pipeline.stages().len() > 1
                    && self.pipeline_value_with_expected(pipeline, None)?.is_some()
                {
                    continue;
                }
                self.validate_pipeline_operands(pipeline)?;
            }
        }
        Ok(())
    }

    fn validate_pipeline_operands(&self, pipeline: &Pipeline) -> Result<(), Box<ModuleTypeError>> {
        for stage in pipeline.stages() {
            match stage.kind() {
                StageKind::Expression(expression) => {
                    self.expression(expression)?;
                }
                StageKind::Command(command) => {
                    self.word(command.head.word())?;
                    for item in &command.items {
                        match item.kind() {
                            CommandItemKind::Word(word) => self.word(word)?,
                            CommandItemKind::Closure(closure) => {
                                self.closure_type(closure)?;
                            }
                            CommandItemKind::Redirection(redirection) => {
                                self.redirection(redirection.kind())?;
                            }
                            CommandItemKind::Spread(expression) => {
                                self.validate_spread(expression, item.span())?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_spread(
        &self,
        expression: &Expression,
        span: Span,
    ) -> Result<(), Box<ModuleTypeError>> {
        let Some(actual) = self.expression(expression)? else {
            return Ok(());
        };
        match actual {
            ValueType::Any | ValueType::TypeParameter(_) => {}
            ValueType::List(element) => {
                if !matches!(
                    element.as_ref(),
                    ValueType::Any
                        | ValueType::Bool
                        | ValueType::Int
                        | ValueType::Float
                        | ValueType::Number
                        | ValueType::String
                        | ValueType::Path
                        | ValueType::Duration
                        | ValueType::ByteSize
                        | ValueType::TypeParameter(_)
                ) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::SpreadElementMismatch {
                            module: self.entry.module().clone(),
                            span,
                            actual: *element,
                        });
                }
            }
            actual => {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::SpreadValueMismatch {
                        module: self.entry.module().clone(),
                        span,
                        actual,
                    });
            }
        }
        Ok(())
    }

    fn chain_value_with_expected(
        &self,
        chain: &ConditionalChain,
        expected: Option<&ValueType>,
    ) -> Result<Option<(Span, ValueType)>, Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(None);
        }
        if chain.or_terms().len() != 1 || chain.or_terms()[0].and_terms().len() != 1 {
            return Ok(None);
        }
        self.pipeline_value_with_expected(&chain.or_terms()[0].and_terms()[0], expected)
    }

    fn pipeline_value_with_expected(
        &self,
        pipeline: &Pipeline,
        expected: Option<&ValueType>,
    ) -> Result<Option<(Span, ValueType)>, Box<ModuleTypeError>> {
        let Some(first) = pipeline.stages().first() else {
            return Ok(None);
        };
        if pipeline.stages().len() == 1
            && let StageKind::Command(command) = first.kind()
            && command.head.kind() == CommandHeadKind::Bare
            && command.items.is_empty()
            && let Some(reference) = self
                .names
                .reference(self.entry.module(), command.head.span())
        {
            return Ok(self
                .reference_type(reference.target())
                .map(|value_type| (command.head.span(), value_type)));
        }
        let StageKind::Expression(expression) = first.kind() else {
            return Ok(Some((pipeline.span(), ValueType::Status)));
        };
        let first_expected = (pipeline.stages().len() == 1).then_some(expected).flatten();
        let mut value_type = self.expression_with_expected(expression, first_expected)?;
        let mut result_span = expression.span();
        for stage in &pipeline.stages()[1..] {
            let Some(operation) = self.aliases.pipeline_operation(
                self.entry.module(),
                self.entry.source(),
                stage,
                self.names,
            ) else {
                if matches!(stage.kind(), StageKind::Command(_)) {
                    return Ok(Some((pipeline.span(), ValueType::Status)));
                }
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::InvalidOperationStage {
                        module: self.entry.module().clone(),
                        stage_span: stage.span(),
                    });
                return Ok(Some((stage.span(), ValueType::Any)));
            };
            if !operation.supports_value_pipeline() {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::InvalidOperationStage {
                        module: self.entry.module().clone(),
                        stage_span: stage.span(),
                    });
                return Ok(Some((stage.span(), ValueType::Any)));
            }
            if !self.control.charge(
                AnalysisLimitKind::OverloadCandidates,
                operation.overloads().len() as u64,
            ) || (!operation.type_parameters().is_empty()
                && !self
                    .control
                    .charge(AnalysisLimitKind::GenericInstantiations, 1))
            {
                return Ok(None);
            }
            let (input, result) = operation
                .overloads()
                .iter()
                .find_map(|overload| match overload.input() {
                    OperationInputType::Value(input) => Some((input, overload.result())),
                    OperationInputType::ValueStream(_) => None,
                })
                .expect("a pipeline-eligible standard operation has a value overload");
            let mut substitutions = BTreeMap::new();
            if let Some(actual) = value_type.as_ref()
                && !unify_type(input, actual, &mut substitutions)
            {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::OperationArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: operation.id().qualified_name(),
                        argument_span: stage.span(),
                        expected: input.clone(),
                        actual: actual.clone(),
                    });
                return Ok(Some((stage.span(), ValueType::Any)));
            }
            for parameter in operation.type_parameters() {
                if !substitutions.contains_key(parameter) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::AmbiguousOperationGeneric {
                            module: self.entry.module().clone(),
                            name: operation.id().qualified_name(),
                            parameter: parameter.clone(),
                            call_span: stage.span(),
                        });
                    return Ok(Some((stage.span(), ValueType::Any)));
                }
            }
            let resolved_input = substitute_type(input, &substitutions);
            if let Some(actual) = value_type
                && actual != ValueType::Any
                && !resolved_input.accepts_type(&actual)
            {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::OperationArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: operation.id().qualified_name(),
                        argument_span: stage.span(),
                        expected: resolved_input,
                        actual,
                    });
                return Ok(Some((stage.span(), ValueType::Any)));
            }
            value_type = Some(substitute_type(result, &substitutions));
            result_span = stage.span();
        }
        Ok(value_type.map(|value_type| (result_span, value_type)))
    }

    fn expression(
        &self,
        expression: &Expression,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        self.expression_with_expected(expression, None)
    }

    fn expression_with_expected(
        &self,
        expression: &Expression,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        self.expression_with_expected_at(expression, expected, expression.span())
    }

    fn expression_with_expected_at(
        &self,
        expression: &Expression,
        expected: Option<&ValueType>,
        expected_span: Span,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(None);
        }
        let result = match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal, expected),
            ExpressionKind::Name(_) => Ok(match self.value_reference(expression) {
                Some(reference) => self.reference_type(reference.target()),
                None => self.outer_value_type(expression),
            }),
            ExpressionKind::Builtin(_) => {
                Ok(Builtin::at(self.entry.source(), expression).and_then(Builtin::value_type))
            }
            ExpressionKind::Qualified(name) => Ok(self.qualified_value_type(name, expected)),
            ExpressionKind::Tuple(tuple) => {
                self.tuple_literal_type(&tuple.elements, expected, expected_span, false)
            }
            ExpressionKind::List(elements) => self.list_literal_type(elements, expected, false),
            ExpressionKind::ListComprehension(comprehension) => {
                let previous = self.in_comprehension.replace(true);
                let result = self.comprehension_type(
                    comprehension,
                    expression.span(),
                    expected,
                    expected_span,
                );
                self.in_comprehension.set(previous);
                result
            }
            ExpressionKind::Record(entries) => {
                let prior_map_input = self.unstable_map_input.get();
                for entry in entries {
                    if let RecordKey::DoubleQuoted(part) = &entry.key {
                        self.word_part(part)?;
                    }
                    self.expression(&entry.value)?;
                }
                self.unstable_map_input.set(prior_map_input);
                Ok(Some(ValueType::Record))
            }
            ExpressionKind::NominalRecord(record) => self.nominal_record_type(record, expected),
            ExpressionKind::Closure(closure) => self.closure_type(closure),
            ExpressionKind::GroupedJob(chain) => {
                if let Some(expression) = single_value_expression(chain) {
                    return self.expression_with_expected_at(expression, expected, expected_span);
                }
                if self.in_map_body.get()
                    && let Some(span) = value_name_span(expression)
                {
                    return Ok(self.lexical_value_type(span));
                }
                if let Some(value_type) = value_name_span(expression)
                    .and_then(|span| {
                        if let Some(reference) = self.names.reference(self.entry.module(), span) {
                            self.declared_reference_type(reference.target())
                                .cloned()
                                .or_else(|| self.reference_type(reference.target()))
                        } else {
                            self.outer_value_type_with_observation(span, false)
                        }
                    })
                    .filter(|ty| ty.contains_numeric())
                {
                    return Ok(Some(value_type));
                }
                if !self.entry.value_selection_spans.is_empty()
                    || !self.entry.comprehension_spans.is_empty()
                {
                    let value_type = match self.value_reference(expression) {
                        Some(reference) => self.reference_type(reference.target()),
                        None => self.outer_value_type(expression),
                    };
                    if let Some(value_type) = value_type
                        && (self.in_value_selection.get()
                            || self.in_comprehension.get()
                            || matches!(value_type, ValueType::List(_)))
                    {
                        return Ok(Some(value_type));
                    }
                }
                if self.in_comprehension.get() {
                    return self.comprehension_group_type(chain, expected);
                }
                self.chain(chain)?;
                Ok(None)
            }
            ExpressionKind::If(branch) => {
                let was_in_if = self.in_value_selection.replace(true);
                let result = self.if_expression(branch, expression.span(), expected, expected_span);
                self.in_value_selection.set(was_in_if);
                result
            }
            ExpressionKind::Match(selection) => {
                let previous = self.in_value_selection.replace(true);
                let result =
                    self.match_expression(selection, expression.span(), expected, expected_span);
                self.in_value_selection.set(previous);
                result
            }
            ExpressionKind::Call(call) => self.call(expression.span(), call, expected),
            ExpressionKind::Index(index) => {
                let target = self.expression(&index.target)?;
                let index_type = self.expression(&index.index)?;
                if index_type == Some(ValueType::Float) {
                    self.operation_operand_mismatch(
                        "[]",
                        index.index.span(),
                        ValueType::Int,
                        ValueType::Float,
                    );
                }
                Ok(match (target, index_type) {
                    (Some(ValueType::List(element)), Some(ValueType::Int | ValueType::Number)) => {
                        Some(*element)
                    }
                    (Some(ValueType::String), Some(ValueType::Int | ValueType::Number)) => {
                        Some(ValueType::String)
                    }
                    _ => None,
                })
            }
            ExpressionKind::Slice(slice) => self.slice_type(slice, expected, expression.span()),
            ExpressionKind::Member(member) => {
                let target = self.expression(&member.target)?;
                let name = self.text(member.member.span());
                Ok(match (target, name) {
                    (Some(ValueType::Status), "ok") => Some(ValueType::Bool),
                    (Some(ValueType::Status), "stages") => {
                        Some(ValueType::List(Box::new(ValueType::Status)))
                    }
                    (Some(ValueType::Status), "duration") => Some(ValueType::Duration),
                    (Some(ValueType::Error), "category" | "message") => Some(ValueType::String),
                    (Some(ValueType::Error), "labels" | "frames") => {
                        Some(ValueType::List(Box::new(ValueType::Record)))
                    }
                    (Some(ValueType::Error), "source" | "cause" | "status") => Some(ValueType::Any),
                    (Some(ValueType::Nominal { id, arguments }), name) => self
                        .types
                        .nominal(id.module(), id.name())
                        .and_then(|nominal| {
                            let field =
                                nominal.fields().iter().find(|field| field.name() == name)?;
                            let substitutions = nominal
                                .type_parameters()
                                .iter()
                                .zip(arguments)
                                .map(|(parameter, value)| (parameter.name().to_owned(), value))
                                .collect();
                            let ty = substitute_type(field.value_type(), &substitutions);
                            ty.contains_numeric().then_some(ty)
                        }),
                    _ => None,
                })
            }
            ExpressionKind::Unary(unary) => {
                let context = matches!(
                    unary.operator.kind(),
                    UnaryOperator::Positive | UnaryOperator::Negative
                )
                .then_some(expected)
                .flatten()
                .filter(|ty| ty.is_numeric());
                let operand = self.expression_with_expected(&unary.operand, context)?;
                if *unary.operator.kind() == UnaryOperator::Not
                    && operand == Some(ValueType::Number)
                {
                    self.operation_operand_mismatch(
                        self.text(unary.operator.span()),
                        unary.operand.span(),
                        ValueType::Bool,
                        ValueType::Number,
                    );
                }
                Ok(match (unary.operator.kind(), operand) {
                    (UnaryOperator::Not, Some(ValueType::Bool)) => Some(ValueType::Bool),
                    (UnaryOperator::Positive | UnaryOperator::Negative, Some(value_type))
                        if value_type.is_numeric() =>
                    {
                        Some(value_type)
                    }
                    _ => None,
                })
            }
            ExpressionKind::Binary(binary) => {
                let prior_map_input = self.unstable_map_input.get();
                let (left, right) = self.binary_operand_types(binary, expected)?;
                if matches!(
                    binary.operator.kind(),
                    BinaryOperator::Equal | BinaryOperator::NotEqual
                ) {
                    self.unstable_map_input.set(prior_map_input);
                }
                let operator = *binary.operator.kind();
                let result = self.binary_type(operator, left.as_ref(), right.as_ref());
                if result.is_none() {
                    self.check_number_operands(binary, left.as_ref(), right.as_ref());
                }
                Ok(result)
            }
        };
        if let Ok(Some(value_type)) = &result {
            self.retain_number_evidence(expression.span(), value_type);
        }
        result
    }

    fn closure_type(&self, closure: &Closure) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        for parameter in &closure.parameters {
            self.pattern_selections(&parameter.pattern)?;
        }
        let expected = closure.result_type.as_ref().and_then(|annotation| {
            self.types
                .annotation(self.entry.module(), annotation.span)
                .map(ResolvedTypeAnnotation::value_type)
        });
        let actual = if let Some(value) = single_value_expression(&closure.body) {
            let expected_span = closure
                .result_type
                .as_ref()
                .map_or(closure.span, |annotation| annotation.span);
            self.expression_with_expected_at(value, expected, expected_span)?
                .map(|actual| (value.span(), actual))
        } else {
            let actual = self.chain_value_with_expected(&closure.body, expected)?;
            if actual.is_none() {
                self.chain(&closure.body)?;
            }
            actual
        };
        if let Some(annotation) = &closure.result_type
            && let Some((result_span, actual)) = actual
            && actual != ValueType::Any
        {
            let expected = self
                .types
                .annotation(self.entry.module(), annotation.span)
                .map_or(ValueType::Any, |annotation| annotation.value_type().clone());
            if !expected.accepts_type(&actual) {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::ResultMismatch {
                        module: self.entry.module().clone(),
                        name: "closure".to_owned(),
                        result_span,
                        expected,
                        actual,
                        annotation_span: annotation.span,
                    });
            }
        }
        Ok(Some(ValueType::Closure))
    }

    fn flexible_numeric_tree(&self, expression: &Expression) -> bool {
        self.compatible_numeric_tree(expression, None)
    }

    fn contextual_variant(
        &self,
        call: &opaal_syntax::CallExpression,
    ) -> Option<(&NominalType, &NominalVariant)> {
        if !call.type_arguments.is_empty() {
            return None;
        }
        let ExpressionKind::Qualified(name) = call.callee.kind() else {
            return None;
        };
        let nominal = self.nominal_for_qualified_prefix(name)?;
        let constructor = self.text(name.segments.last()?.span());
        let variant = nominal
            .variants()
            .iter()
            .find(|variant| variant.name() == constructor)?;
        (variant.payload().len() == call.arguments.len() && !nominal.type_parameters().is_empty())
            .then_some((nominal, variant))
    }

    /// A generic argument containing a flexible numeric slot must wait for
    /// independently established substitutions, even inside a composite.
    fn has_flexible_numeric_slot(&self, expression: &Expression) -> bool {
        if self.control.is_cancelled() {
            return false;
        }
        if self.flexible_numeric_tree(expression) {
            return true;
        }
        match expression.kind() {
            ExpressionKind::GroupedJob(chain) => single_value_expression(chain)
                .is_some_and(|inner| self.has_flexible_numeric_slot(inner)),
            ExpressionKind::List(items) => items
                .iter()
                .any(|item| self.has_flexible_numeric_slot(item.expression())),
            ExpressionKind::Tuple(tuple) => tuple
                .elements
                .iter()
                .any(|item| self.has_flexible_numeric_slot(item)),
            ExpressionKind::If(branch) => {
                self.has_flexible_numeric_slot(&branch.fallback)
                    || branch
                        .arms
                        .iter()
                        .any(|arm| self.has_flexible_numeric_slot(&arm.value))
            }
            ExpressionKind::Match(selection) => selection
                .arms
                .iter()
                .any(|arm| self.has_flexible_numeric_slot(&arm.value)),
            ExpressionKind::Call(call) if self.contextual_variant(call).is_some() => call
                .arguments
                .iter()
                .any(|argument| self.has_flexible_numeric_slot(argument)),
            ExpressionKind::NominalRecord(record) => record
                .fields
                .iter()
                .any(|field| self.has_flexible_numeric_slot(&field.value)),
            _ => false,
        }
    }

    fn argument_needs_result_context(&self, expression: &Expression) -> bool {
        match expression.kind() {
            ExpressionKind::GroupedJob(chain) => single_value_expression(chain)
                .is_some_and(|inner| self.argument_needs_result_context(inner)),
            ExpressionKind::Call(call)
                if call.arguments.is_empty() && call.type_arguments.is_empty() =>
            {
                self.callback_shape(&call.callee).is_some_and(|shape| {
                    !shape.generics.is_empty()
                        && has_unbound_type_parameters(&shape.result, &BTreeMap::new())
                })
            }
            _ => false,
        }
    }

    fn callback_input_needs_context(&self, expression: &Expression) -> bool {
        if self.control.is_cancelled() {
            return false;
        }
        match expression.kind() {
            ExpressionKind::GroupedJob(chain) => single_value_expression(chain)
                .is_some_and(|inner| self.callback_input_needs_context(inner)),
            ExpressionKind::Call(call) if call.type_arguments.is_empty() => {
                call.arguments.is_empty()
                    || call
                        .arguments
                        .iter()
                        .any(|arg| self.callback_input_needs_context(arg))
            }
            _ => self.has_flexible_numeric_slot(expression),
        }
    }

    fn compatible_numeric_tree(&self, expression: &Expression, family: Option<&ValueType>) -> bool {
        if self.control.is_cancelled() {
            return false;
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => {
                NumericLiteral::selected_type(literal.kind(), self.text(literal.span()), family)
                    .is_some_and(|selected| family.is_none_or(|family| family == &selected))
            }
            ExpressionKind::GroupedJob(chain) => single_value_expression(chain)
                .is_some_and(|inner| self.compatible_numeric_tree(inner, family)),
            ExpressionKind::Unary(unary) => {
                matches!(
                    unary.operator.kind(),
                    UnaryOperator::Positive | UnaryOperator::Negative
                ) && self.compatible_numeric_tree(&unary.operand, family)
            }
            ExpressionKind::Binary(binary) => {
                arithmetic_operator(*binary.operator.kind())
                    && self.compatible_numeric_tree(&binary.left, family)
                    && self.compatible_numeric_tree(&binary.right, family)
            }
            _ => false,
        }
    }

    /// Collect independently known slots while leaving literal families open.
    /// A whole generic parameter can itself describe a partially known tuple
    /// or list. Its evidence is only used as context until actual argument
    /// analysis establishes a complete substitution.
    fn independent_argument_type(
        &self,
        expression: &Expression,
    ) -> Result<ValueType, Box<ModuleTypeError>> {
        if self.control.is_cancelled() || self.flexible_numeric_tree(expression) {
            return Ok(ValueType::Unknown);
        }
        match expression.kind() {
            ExpressionKind::GroupedJob(chain)
                if let Some(inner) = single_value_expression(chain) =>
            {
                self.independent_argument_type(inner)
            }
            ExpressionKind::Tuple(tuple) => Ok(ValueType::Tuple(
                tuple
                    .elements
                    .iter()
                    .map(|element| self.independent_argument_type(element))
                    .collect::<Result<_, _>>()?,
            )),
            ExpressionKind::List(items) => {
                let mut element = ValueType::Unknown;
                for item in items {
                    let actual = self.independent_argument_type(item.expression())?;
                    let actual = match (item, actual) {
                        (ListItem::Element(_), actual) => actual,
                        (ListItem::Spread { .. }, ValueType::List(element)) => *element,
                        _ => continue,
                    };
                    merge_independent_type(&mut element, actual, self.control);
                }
                Ok(ValueType::List(Box::new(element)))
            }
            ExpressionKind::If(branch) => {
                let mut result = ValueType::Unknown;
                for value in branch
                    .arms
                    .iter()
                    .map(|arm| &arm.value)
                    .chain(std::iter::once(&branch.fallback))
                {
                    merge_independent_type(
                        &mut result,
                        self.independent_argument_type(value)?,
                        self.control,
                    );
                }
                Ok(result)
            }
            ExpressionKind::Match(selection) => {
                let prior_errors = self.errors.borrow().len();
                let subject = self.match_subject_evidence(&selection.subject)?;
                let valid = self.errors.borrow().len() == prior_errors;
                self.errors.borrow_mut().truncate(prior_errors);
                let (subject_type, unstable, observed) = subject;
                let mut result = ValueType::Unknown;
                for arm in &selection.arms {
                    if valid && let Some(subject_type) = &subject_type {
                        // Pattern bindings supply the same independent evidence
                        // as in the final match analysis. Normal validation
                        // still owns pattern admission and coverage diagnostics.
                        self.record_pattern_inference(
                            &arm.pattern,
                            subject_type,
                            unstable,
                            observed,
                        );
                    }
                    merge_independent_type(
                        &mut result,
                        self.independent_argument_type(&arm.value)?,
                        self.control,
                    );
                }
                Ok(result)
            }
            ExpressionKind::NominalRecord(record)
                if let Some(nominal) = self.nominal_for_qualified(&record.name) =>
            {
                let mut partial = BTreeMap::new();
                for field in &record.fields {
                    if let Some(template) = nominal
                        .fields()
                        .iter()
                        .find(|template| template.name() == self.text(field.name.span()))
                    {
                        let actual = self.independent_argument_type(&field.value)?;
                        collect_independent_type(
                            template.value_type(),
                            actual,
                            &mut partial,
                            self.control,
                        );
                    }
                }
                Ok(self.nominal_evidence(nominal, &mut partial))
            }
            ExpressionKind::Call(call)
                if let Some((nominal, variant)) = self.contextual_variant(call) =>
            {
                let mut partial = BTreeMap::new();
                for (argument, template) in call.arguments.iter().zip(variant.payload()) {
                    let actual = self.independent_argument_type(argument)?;
                    collect_independent_type(template, actual, &mut partial, self.control);
                }
                Ok(self.nominal_evidence(nominal, &mut partial))
            }
            _ if !self.has_flexible_numeric_slot(expression) => {
                let prior_errors = self.errors.borrow().len();
                let actual = self.expression(expression)?;
                let valid = self.errors.borrow().len() == prior_errors;
                self.errors.borrow_mut().truncate(prior_errors);
                Ok(actual.filter(|_| valid).unwrap_or(ValueType::Unknown))
            }
            _ => Ok(ValueType::Unknown),
        }
    }

    fn nominal_evidence(
        &self,
        nominal: &NominalType,
        partial: &mut BTreeMap<String, ValueType>,
    ) -> ValueType {
        ValueType::Nominal {
            id: Box::new(nominal.id().clone()),
            arguments: nominal
                .type_parameters()
                .iter()
                .map(|parameter| {
                    partial
                        .remove(parameter.name())
                        .unwrap_or(ValueType::Unknown)
                })
                .collect(),
        }
    }

    /// Gather independent context across arguments before construction.
    fn infer_independent_slots(
        &self,
        expression: &Expression,
        template: &ValueType,
        substitutions: &BTreeMap<String, ValueType>,
        partial: &mut BTreeMap<String, ValueType>,
    ) -> Result<(), Box<ModuleTypeError>> {
        if !self.control.is_cancelled() && has_unbound_type_parameters(template, substitutions) {
            let actual = self.independent_argument_type(expression)?;
            collect_independent_type(template, actual, partial, self.control);
        }
        Ok(())
    }

    fn binary_operand_types(
        &self,
        binary: &opaal_syntax::BinaryExpression,
        expected: Option<&ValueType>,
    ) -> Result<(Option<ValueType>, Option<ValueType>), Box<ModuleTypeError>> {
        let operator = *binary.operator.kind();
        if arithmetic_operator(operator)
            && let Some(expected) = expected.filter(|ty| ty.is_numeric())
        {
            return Ok((
                self.expression_with_expected(&binary.left, Some(expected))?,
                self.expression_with_expected(&binary.right, Some(expected))?,
            ));
        }
        if arithmetic_operator(operator)
            || matches!(
                operator,
                BinaryOperator::Equal
                    | BinaryOperator::NotEqual
                    | BinaryOperator::Less
                    | BinaryOperator::LessEqual
                    | BinaryOperator::Greater
                    | BinaryOperator::GreaterEqual
            )
        {
            let left_flexible = self.flexible_numeric_tree(&binary.left);
            let right_flexible = self.flexible_numeric_tree(&binary.right);
            if left_flexible && !right_flexible {
                let right = self.operation_argument_type(&binary.right, None)?;
                let left = self.expression_with_expected(
                    &binary.left,
                    right.as_ref().filter(|ty| ty.is_numeric()),
                )?;
                return Ok((left, right));
            }
            if right_flexible && !left_flexible {
                let left = self.operation_argument_type(&binary.left, None)?;
                let right = self.expression_with_expected(
                    &binary.right,
                    left.as_ref().filter(|ty| ty.is_numeric()),
                )?;
                return Ok((left, right));
            }
        }
        if operator == BinaryOperator::In && self.flexible_numeric_tree(&binary.left) {
            let right = self.operation_argument_type(&binary.right, None)?;
            let expected = match right.as_ref() {
                Some(ValueType::List(element)) if element.is_numeric() => Some(element.as_ref()),
                _ => None,
            };
            return Ok((
                self.expression_with_expected(&binary.left, expected)?,
                right,
            ));
        }
        Ok((
            self.expression(&binary.left)?,
            self.expression(&binary.right)?,
        ))
    }

    fn comprehension_group_type(
        &self,
        chain: &ConditionalChain,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let single = chain.or_terms().len() == 1 && chain.or_terms()[0].and_terms().len() == 1;
        let expected = single.then_some(expected).flatten();
        let mut joined = None;
        let mut uniform = true;
        for pipeline in chain.or_terms().iter().flat_map(|term| term.and_terms()) {
            let ty = if pipeline.stages().iter().enumerate().any(|(index, stage)| {
                matches!(stage.kind(), StageKind::Command(_))
                    && (index == 0
                        || self
                            .aliases
                            .pipeline_operation(
                                self.entry.module(),
                                self.entry.source(),
                                stage,
                                self.names,
                            )
                            .is_none())
            }) {
                self.validate_pipeline_operands(pipeline)?;
                match pipeline.stages() {
                    [stage]
                        if let Some(reference) =
                            self.names.reference(self.entry.module(), stage.span()) =>
                    {
                        self.reference_type(reference.target())
                    }
                    _ => Some(ValueType::Status),
                }
            } else {
                self.pipeline_value_with_expected(pipeline, expected)?
                    .map(|(_, ty)| ty)
            };
            uniform &= ty.is_some()
                && joined
                    .as_ref()
                    .is_none_or(|known| Some(known) == ty.as_ref());
            joined = ty;
        }
        Ok(if uniform { joined } else { None })
    }

    fn comprehension_type(
        &self,
        comprehension: &opaal_syntax::ListComprehension,
        span: Span,
        expected: Option<&ValueType>,
        expected_span: Span,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        self.iteration_bindings(
            comprehension.index,
            &comprehension.binding,
            &comprehension.iterable,
            ValueType::Unknown,
        )?;
        if let Some((_, filter)) = &comprehension.filter
            && let Some(actual) = self.operation_argument_type(filter, Some(&ValueType::Bool))?
            && !matches!(
                actual,
                ValueType::Bool | ValueType::Any | ValueType::Unknown | ValueType::TypeParameter(_)
            )
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::ComprehensionFilterMismatch {
                    module: self.entry.module().clone(),
                    span: filter.span(),
                    actual,
                });
        }
        let element = match expected {
            Some(ValueType::List(element))
                if !has_unbound_type_parameters(
                    element,
                    &self
                        .type_parameter_scopes
                        .borrow()
                        .iter()
                        .flat_map(|scope| scope.keys().map(|name| (name.clone(), ValueType::Any)))
                        .collect(),
                ) =>
            {
                Some(element.as_ref())
            }
            _ => None,
        };
        let projection = &comprehension.projection;
        let actual = self.operation_argument_type(projection, element)?;
        let actual = actual.or_else(|| {
            empty_list_literal(projection, self.control).then_some(ValueType::EmptyList)
        });
        if let (Some(expected), Some(actual)) = (element, actual.as_ref())
            && !matches!(
                actual,
                ValueType::Any | ValueType::Unknown | ValueType::TypeParameter(_)
            )
            && !expected.accepts_type(actual)
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::ComprehensionProjectionMismatch {
                    module: self.entry.module().clone(),
                    span: tuple_mismatch_span(projection, Some(expected), Some(actual)),
                    expected: expected.clone(),
                    actual: actual.clone(),
                    expected_span,
                });
        }
        let result = element
            .cloned()
            .or(actual)
            .filter(|ty| !matches!(ty, ValueType::Unknown | ValueType::EmptyList))
            .map(|ty| ValueType::List(Box::new(ty)));
        if let Some(result) = &result {
            self.expression_types
                .borrow_mut()
                .results
                .insert((span.start(), span.end()), result.clone());
        }
        Ok(result)
    }

    fn if_expression(
        &self,
        branch: &opaal_syntax::IfExpression,
        span: Span,
        expected: Option<&ValueType>,
        expected_span: Span,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let arms = branch
            .arms
            .iter()
            .map(|arm| {
                self.chain(&arm.condition)?;
                Ok(&arm.value)
            })
            .chain(std::iter::once(Ok(&branch.fallback)));
        self.join_selection_arms(arms, span, expected, expected_span, false)
    }

    fn join_selection_arms<'expression>(
        &self,
        arms: impl Iterator<Item = Result<&'expression Expression, Box<ModuleTypeError>>>,
        span: Span,
        expected: Option<&ValueType>,
        expected_span: Span,
        is_match: bool,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let expected = expected
            .filter(|value_type| !has_unbound_type_parameters(value_type, &BTreeMap::new()));
        let context = expected;
        let expected = expected.filter(|ty| !ty.has_incomplete_tuple_evidence());
        let mut witness: Option<(Option<ValueType>, Span)> = None;
        let mut tuple_evidence = None;
        let mut dynamic = false;
        let mut unknown = false;
        let mut mismatched = false;
        for value in arms {
            if self.control.is_cancelled() {
                return Ok(None);
            }
            let value = value?;
            let actual = match self
                .value_reference(value)
                .and_then(|reference| self.declared_reference_type(reference.target()))
            {
                Some(declared) => Some(declared.clone()),
                None => self.expression_with_expected_at(value, context, expected_span)?,
            };
            match actual {
                Some(ValueType::Any) => {
                    dynamic = true;
                    continue;
                }
                None if !direct_empty_list(value) => {
                    unknown = true;
                    continue;
                }
                Some(ValueType::Unknown) if is_match => {
                    unknown = true;
                    continue;
                }
                _ => {}
            }
            if expected.is_none()
                && let Some(actual @ ValueType::Tuple(_)) = actual.as_ref()
                && matches!(witness, None | Some((Some(ValueType::Tuple(_)), _)))
            {
                let (known, joined) = tuple_evidence.get_or_insert_with(|| {
                    (
                        TupleArmWitness::new(actual, Some(value), value.span()),
                        actual.clone(),
                    )
                });
                match known.merge(Some(joined), actual, Some(value), value.span()) {
                    Ok(()) if witness.is_none() => {
                        witness = Some((Some(actual.clone()), value.span()));
                    }
                    Err(conflict) if !mismatched => {
                        self.report_arm_conflict(conflict, false, is_match);
                        mismatched = true;
                    }
                    _ => {}
                }
                continue;
            }
            let incompatible = if let Some(expected) = expected {
                let fits = match actual.as_ref() {
                    Some(actual) => expected.accepts_type(actual),
                    None => matches!(expected, ValueType::Any | ValueType::List(_)),
                };
                (!fits).then_some((Some(expected), expected_span))
            } else if let Some((known, known_span)) = &witness {
                let fits = match (known.as_ref(), actual.as_ref()) {
                    (Some(known), Some(actual)) => known == actual,
                    (None, Some(other)) | (Some(other), None) => {
                        matches!(other, ValueType::List(_))
                    }
                    (None, None) => true,
                };
                (!fits).then_some((known.as_ref(), *known_span))
            } else {
                None
            };
            if let Some((other, related_span)) = incompatible {
                if !mismatched {
                    let describe = |ty: Option<&ValueType>| {
                        ty.map_or_else(|| "empty list".to_owned(), ToString::to_string)
                    };
                    self.report_arm_conflict(
                        TupleArmConflict {
                            span: tuple_mismatch_span(value, other, actual.as_ref()),
                            related_span,
                            expected: describe(other),
                            actual: describe(actual.as_ref()),
                        },
                        expected.is_some(),
                        is_match,
                    );
                    mismatched = true;
                }
            } else if witness.as_ref().is_none_or(|(known, _)| known.is_none()) {
                witness = Some((actual, value.span()));
            }
        }
        let joined = if let Some(expected) = expected {
            Some(expected.clone())
        } else if mismatched || unknown {
            None
        } else if dynamic {
            Some(ValueType::Any)
        } else if let Some((_, joined)) = tuple_evidence {
            Some(joined)
        } else {
            witness.and_then(|(known, _)| known)
        };
        let mut types = self.expression_types.borrow_mut();
        if let Some(joined) = &joined {
            types
                .results
                .insert((span.start(), span.end()), joined.clone());
        } else {
            types.results.remove(&(span.start(), span.end()));
        }
        Ok(joined)
    }

    fn report_arm_conflict(&self, conflict: TupleArmConflict, contextual: bool, is_match: bool) {
        let TupleArmConflict {
            span,
            related_span,
            expected,
            actual,
        } = conflict;
        let module = self.entry.module().clone();
        let error = if is_match {
            ModuleTypeError::MatchArmMismatch {
                module,
                span,
                related_span,
                expected,
                actual,
                contextual,
            }
        } else {
            ModuleTypeError::IfArmMismatch {
                module,
                span,
                related_span,
                expected,
                actual,
                contextual,
            }
        };
        self.errors.borrow_mut().push(error);
    }

    fn value_reference(&self, expression: &Expression) -> Option<&ModuleNameReference> {
        self.names
            .reference(self.entry.module(), value_name_span(expression)?)
    }

    fn lexical_value_type(&self, span: Span) -> Option<ValueType> {
        match self.names.reference(self.entry.module(), span) {
            Some(reference) => self.reference_type(reference.target()),
            None => self.outer_value_type_at(span),
        }
    }

    fn outer_value_type(&self, expression: &Expression) -> Option<ValueType> {
        self.outer_value_type_at(value_name_span(expression)?)
    }

    fn outer_value_type_at(&self, span: Span) -> Option<ValueType> {
        self.outer_value_type_with_observation(span, !self.checking_match_subject.get())
    }

    fn outer_value_type_with_observation(&self, span: Span, observe: bool) -> Option<ValueType> {
        let name = self.text(span);
        let outer = self.outer_scope?;
        if matches!(outer, InteractiveScope::Captured { untyped_mutable, .. } if untyped_mutable.contains(name))
        {
            return None;
        }
        let scope = outer.scope()?;
        if let Some(declared) = scope.declared_type(name) {
            return Some(declared.clone());
        }
        // A later statement in this cell can change an untyped mutable binding.
        if scope.mutability(name) != Some(crate::BindingMutability::Immutable) {
            return None;
        }
        if let Some(inferred) = scope.inferred_type(name) {
            return Some(inferred.clone());
        }
        if !observe || self.in_map_body.get() {
            return None;
        }
        self.mark_unstable_map_input();
        self.observed_value_type(scope.get(name)?, 1)
    }

    fn mark_unstable_map_input(&self) {
        if self.unstable_map_input.get().is_some() {
            self.unstable_map_input.set(Some(true));
        }
    }

    fn observed_value_type(&self, value: &Value, depth: u64) -> Option<ValueType> {
        if self.control.is_cancelled() || !self.control.observe(AnalysisLimitKind::TypeDepth, depth)
        {
            return None;
        }
        let items = match value {
            Value::List(items) => items,
            Value::Tuple(items) => {
                let mut types = Vec::with_capacity(items.len());
                for item in items.iter() {
                    if !self.control.charge(AnalysisLimitKind::WorkUnits, 1) {
                        return None;
                    }
                    types.push(
                        self.observed_value_type(item, depth + 1)
                            .unwrap_or_else(|| crate::eval::unproven_tuple_slot(item)),
                    );
                }
                return Some(ValueType::Tuple(types));
            }
            _ => return crate::eval::runtime_value_type(value),
        };
        let (first, rest) = items.split_first()?;
        let element = self.observed_value_type(first, depth + 1)?;
        rest.iter()
            .all(|item| self.observed_value_type(item, depth + 1).as_ref() == Some(&element))
            .then(|| ValueType::List(Box::new(element)))
    }

    fn declared_reference_type(&self, target: &ModuleReferenceTarget) -> Option<&ValueType> {
        match target {
            ModuleReferenceTarget::Local {
                module,
                declaration_span,
            }
            | ModuleReferenceTarget::Imported {
                target_module: module,
                declaration_span,
                ..
            } => self.types.binding_type(module, *declaration_span),
            _ => None,
        }
    }

    fn retain_composite_argument_type(&self, argument: &Expression, actual: Option<&ValueType>) {
        if let Some(actual @ (ValueType::List(_) | ValueType::Tuple(_))) = actual {
            self.retain_expression_type(argument.span(), actual);
        }
    }

    fn retain_expression_type(&self, span: Span, value_type: &ValueType) {
        self.expression_types
            .borrow_mut()
            .results
            .insert((span.start(), span.end()), value_type.clone());
    }

    fn retain_number_evidence(&self, span: Span, value_type: &ValueType) {
        if value_type.contains_numeric()
            || *value_type == ValueType::Any
            || has_unbound_type_parameters(value_type, &BTreeMap::new())
        {
            self.retain_expression_type(span, value_type);
        }
    }

    fn needs_argument_context(
        &self,
        argument: &Expression,
        actual: Option<&ValueType>,
        parameter: &ValueType,
        substitutions: &BTreeMap<String, ValueType>,
        prior_errors: usize,
    ) -> bool {
        self.errors.borrow().len() == prior_errors
            && intersects_regions(argument.span(), &self.entry.comprehension_spans)
            && has_unbound_type_parameters(parameter, substitutions)
            && actual.is_none_or(|actual| {
                actual.has_incomplete_tuple_evidence()
                    || (actual.has_incomplete_evidence(true)
                        && has_contextual_comprehension(argument))
            })
    }

    fn reference_type(&self, target: &ModuleReferenceTarget) -> Option<ValueType> {
        match target {
            ModuleReferenceTarget::DynamicStatus => Some(ValueType::Any),
            ModuleReferenceTarget::ScriptArguments => {
                Some(ValueType::List(Box::new(ValueType::String)))
            }
            ModuleReferenceTarget::Local {
                module,
                declaration_span,
            } => self.declaration_type(module, *declaration_span),
            ModuleReferenceTarget::Imported {
                target_module,
                declaration_span,
                ..
            } => self.declaration_type(target_module, *declaration_span),
        }
    }

    fn declaration_type(&self, module: &ModuleId, declaration_span: Span) -> Option<ValueType> {
        let declared = self.types.binding_type(module, declaration_span);
        if self.checking_match_subject.get()
            && self
                .untyped_mutable_bindings
                .borrow()
                .contains(&(declaration_span.source_id(), declaration_span.start()))
        {
            return None;
        }
        let stable_only = self.checking_loop_iterable.get()
            || self.in_map_body.get()
            || self.checking_match_subject.get();
        if (stable_only && declared.is_some())
            || declared.is_some_and(ValueType::contains_numeric)
            || declared == Some(&ValueType::Any)
        {
            return declared.cloned();
        }
        let offset = declaration_span.start();
        if let Some(inferred) = self
            .inferred_bindings
            .borrow()
            .get(&(module.clone(), offset))
        {
            let unstable = self.unstable_inferred_bindings.borrow().contains(&offset)
                || self
                    .names
                    .by_module
                    .get(module)
                    .is_some_and(|names| names.reassigned.contains(&offset));
            let numeric_unstable = self.unstable_inferred_bindings.borrow().contains(&offset)
                || self
                    .names
                    .by_module
                    .get(module)
                    .is_some_and(|names| names.type_changing_assignments.contains(&offset));
            if numeric_unstable && inferred.contains_numeric() {
                return declared.cloned();
            }
            if unstable {
                self.reads_unstable_type.set(true);
            }
            let unstable_for_map = (module == self.entry.module()
                && self.unstable_map_bindings.borrow().contains(&offset))
                || declared.is_some_and(|declared| declared != inferred);
            if unstable || unstable_for_map {
                self.mark_unstable_map_input();
            }
            if unstable_for_map && self.in_map_body.get() {
                return None;
            }
            if !unstable || !stable_only {
                return Some(inferred.clone());
            }
        }
        if self.types.function(module, declaration_span).is_some() {
            return Some(ValueType::Function);
        }
        if module != self.entry.module() && declared.is_none() {
            let key = (module.clone(), offset);
            if self.types.stable_numeric_bindings.contains(&key) {
                return self.types.inferred_bindings.get(&key).cloned();
            }
        }
        declared.cloned()
    }

    fn qualified_value_type(
        &self,
        name: &opaal_syntax::QualifiedName,
        expected: Option<&ValueType>,
    ) -> Option<ValueType> {
        if let Some((value_name, modules)) = name.segments.split_last()
            && !modules.is_empty()
        {
            let modules = modules
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            if let Some(owner) = self.aliases.resolve(self.entry.module(), &modules) {
                let value_name = self.text(value_name.span());
                if let Some(export) = self.names.export(owner, value_name) {
                    return self
                        .declaration_type(export.target_module(), export.declaration_span());
                }
            }
        }
        let constructor = self.text(name.segments.last()?.span());
        let variant = self.nominal_for_qualified_prefix(name).and_then(|nominal| {
            nominal
                .variants()
                .iter()
                .find(|variant| variant.name() == constructor)
                .map(|variant| (nominal, variant))
        });
        let Some((nominal, variant)) = variant else {
            if (self.in_value_selection.get() || self.in_comprehension.get())
                && self.operation_for_qualified(name).is_none()
            {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::UnknownQualifiedReference {
                        module: self.entry.module().clone(),
                        name: self.text(name.span).to_owned(),
                        span: name.span,
                    });
            }
            return None;
        };
        if !nominal.type_parameters().is_empty()
            && !self
                .control
                .charge(AnalysisLimitKind::GenericInstantiations, 1)
        {
            return None;
        }
        if !variant.payload().is_empty() {
            return None;
        }
        let arguments = if nominal.type_parameters().is_empty() {
            Vec::new()
        } else if let Some(ValueType::Nominal { id, arguments }) = expected
            && id.as_ref() == nominal.id()
            && arguments.len() == nominal.type_parameters().len()
        {
            arguments.clone()
        } else {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::AmbiguousGeneric {
                    module: self.entry.module().clone(),
                    name: nominal.id().name().to_owned(),
                    parameter: nominal.type_parameters()[0].name().to_owned(),
                    call_span: name.span,
                    parameter_span: nominal.type_parameters()[0].span(),
                });
            return Some(ValueType::Any);
        };
        if !self.validate_nominal_constraints(nominal, &arguments, name.span) {
            return Some(ValueType::Any);
        }
        Some(ValueType::Nominal {
            id: Box::new(nominal.id().clone()),
            arguments,
        })
    }

    fn nominal_record_type(
        &self,
        record: &opaal_syntax::NominalRecordExpression,
        expected_result: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let Some(nominal) = self.nominal_for_qualified(&record.name) else {
            for field in &record.fields {
                self.expression(&field.value)?;
            }
            let name = record
                .name
                .segments
                .last()
                .map(|segment| self.text(segment.span()))
                .unwrap_or("<unknown>")
                .to_owned();
            self.errors.borrow_mut().push(ModuleTypeError::UnknownType {
                module: self.entry.module().clone(),
                name,
                span: record.name.span,
            });
            return Ok(Some(ValueType::Any));
        };
        if !nominal.type_parameters().is_empty()
            && !self
                .control
                .charge(AnalysisLimitKind::GenericInstantiations, 1)
        {
            return Ok(None);
        }
        let mut substitutions = BTreeMap::new();
        let mut partial = BTreeMap::new();
        if let Some(ValueType::Nominal { id, arguments }) = expected_result
            && id.as_ref() == nominal.id()
            && arguments.len() == nominal.type_parameters().len()
        {
            for (parameter, argument) in nominal.type_parameters().iter().zip(arguments) {
                let context = if argument.has_incomplete_tuple_evidence() {
                    &mut partial
                } else {
                    &mut substitutions
                };
                context.insert(parameter.name().to_owned(), argument.clone());
            }
        }
        let mut actual_fields = Vec::with_capacity(record.fields.len());
        let mut supplied = BTreeSet::new();
        let mut first_spans = BTreeMap::new();
        let mut invalid = false;
        for field in &record.fields {
            let field_name = self.text(field.name.span());
            if let Some(first_span) = first_spans.get(field_name).copied() {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::DuplicateNominalField {
                        module: self.entry.module().clone(),
                        name: nominal.id().name().to_owned(),
                        field: field_name.to_owned(),
                        first_span,
                        duplicate_span: field.name.span(),
                    });
                invalid = true;
            } else {
                first_spans.insert(field_name.to_owned(), field.name.span());
            }
        }
        let mut field_order = record.fields.iter().collect::<Vec<_>>();
        if !nominal.type_parameters().is_empty() {
            field_order.sort_by_cached_key(|field| self.has_flexible_numeric_slot(&field.value));
            for field in &field_order {
                if self.has_flexible_numeric_slot(&field.value)
                    && let Some(template) = nominal
                        .fields()
                        .iter()
                        .find(|item| item.name() == self.text(field.name.span()))
                {
                    self.infer_independent_slots(
                        &field.value,
                        template.value_type(),
                        &substitutions,
                        &mut partial,
                    )?;
                }
            }
        }
        for field in field_order {
            let field_name = self.text(field.name.span());
            let expected = nominal
                .fields()
                .iter()
                .find(|item| item.name() == field_name);
            let expected_value = expected.map(|field| {
                substitute_type_in_context(field.value_type(), &substitutions, Some(&partial))
            });
            let actual = self.expression_with_expected_at(
                &field.value,
                expected_value.as_ref(),
                expected.map_or(field.span, |field| field.span()),
            )?;
            if !nominal.type_parameters().is_empty() {
                self.retain_composite_argument_type(&field.value, actual.as_ref());
            }
            if expected.is_some() {
                supplied.insert(field_name.to_owned());
            } else {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::UnknownNominalField {
                        module: self.entry.module().clone(),
                        name: nominal.id().name().to_owned(),
                        field: field_name.to_owned(),
                        field_span: field.name.span(),
                        declaration_span: nominal.declaration_span(),
                    });
                invalid = true;
            }
            if let (Some(expected), Some(actual)) = (expected, actual.as_ref()) {
                unify_type(expected.value_type(), actual, &mut substitutions);
            }
            actual_fields.push((field, actual));
        }
        for expected in nominal.fields() {
            if !supplied.contains(expected.name()) {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::MissingNominalField {
                        module: self.entry.module().clone(),
                        name: nominal.id().name().to_owned(),
                        field: expected.name().to_owned(),
                        construction_span: record.name.span,
                        field_span: expected.span(),
                    });
                invalid = true;
            }
        }
        for (field, actual) in &actual_fields {
            let Some(actual) = actual else {
                continue;
            };
            if actual == &ValueType::Any {
                continue;
            }
            let field_name = self.text(field.name.span());
            let Some(expected_field) = nominal
                .fields()
                .iter()
                .find(|item| item.name() == field_name)
            else {
                continue;
            };
            let expected = substitute_type(expected_field.value_type(), &substitutions);
            if !expected.accepts_type(actual) {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::ArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: nominal.id().name().to_owned(),
                        parameter: field_name.to_owned(),
                        argument_span: field.value.span(),
                        expected,
                        actual: actual.clone(),
                        parameter_span: expected_field.span(),
                    });
                invalid = true;
            }
        }
        if let Some(parameter) = nominal
            .type_parameters()
            .iter()
            .find(|parameter| !substitutions.contains_key(parameter.name()))
        {
            if actual_fields.iter().any(|(_, actual)| {
                actual
                    .as_ref()
                    .is_none_or(|actual| actual == &ValueType::Any)
            }) {
                return Ok(Some(ValueType::Any));
            }
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::AmbiguousGeneric {
                    module: self.entry.module().clone(),
                    name: nominal.id().name().to_owned(),
                    parameter: parameter.name().to_owned(),
                    call_span: record.name.span,
                    parameter_span: parameter.span(),
                });
            return Ok(Some(ValueType::Any));
        }
        for parameter in nominal.type_parameters() {
            let actual = substitutions[parameter.name()].clone();
            for constraint in parameter.constraints() {
                if !self.type_satisfies_constraint(&actual, *constraint) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::UnsatisfiedConstraint {
                            module: self.entry.module().clone(),
                            name: nominal.id().name().to_owned(),
                            parameter: parameter.name().to_owned(),
                            constraint: *constraint,
                            actual: actual.clone(),
                            call_span: record.name.span,
                            parameter_span: parameter.span(),
                        });
                    invalid = true;
                }
            }
        }
        if invalid {
            return Ok(Some(ValueType::Any));
        }
        Ok(Some(ValueType::Nominal {
            id: Box::new(nominal.id().clone()),
            arguments: nominal
                .type_parameters()
                .iter()
                .map(|parameter| substitutions[parameter.name()].clone())
                .collect(),
        }))
    }

    fn for_bindings(
        &self,
        statement: &opaal_syntax::ForStatement,
    ) -> Result<(), Box<ModuleTypeError>> {
        if statement.index.is_none() && matches!(statement.binding, Pattern::Binding(_)) {
            return self.expression(&statement.iterable).map(|_| ());
        }
        self.iteration_bindings(
            statement.index,
            &statement.binding,
            &statement.iterable,
            ValueType::Any,
        )
    }

    fn iteration_bindings(
        &self,
        index: Option<opaal_syntax::Identifier>,
        binding: &Pattern,
        iterable: &Expression,
        unresolved_element: ValueType,
    ) -> Result<(), Box<ModuleTypeError>> {
        let previous = self.checking_loop_iterable.replace(true);
        let (evidence, unstable_for_map) = self.observe_map_input(|| {
            self.expression(iterable).map(|value_type| {
                value_type.or_else(|| match self.value_reference(iterable) {
                    Some(reference) => self.reference_type(reference.target()),
                    None => self.outer_value_type(iterable),
                })
            })
        });
        self.checking_loop_iterable.set(previous);
        let evidence = evidence?;
        if let Some(index) = index {
            self.inferred_bindings.borrow_mut().insert(
                (self.entry.module().clone(), index.span().start()),
                ValueType::Int,
            );
        }
        self.retain_composite_argument_type(iterable, evidence.as_ref());
        let element = match evidence {
            Some(ValueType::List(element)) => *element,
            Some(ValueType::Range) => ValueType::Int,
            None
            | Some(
                ValueType::Any
                | ValueType::Unknown
                | ValueType::EmptyList
                | ValueType::TypeParameter(_),
            ) => unresolved_element,
            Some(actual) => {
                self.errors.borrow_mut().push(ModuleTypeError::NotIterable {
                    module: self.entry.module().clone(),
                    span: iterable.span(),
                    actual,
                });
                return Ok(());
            }
        };
        // The call determines the shape of any generic slots in the element.
        let unresolved = self
            .type_parameter_scopes
            .borrow()
            .iter()
            .flat_map(|scope| scope.keys().map(|name| (name.clone(), ValueType::Unknown)))
            .collect();
        let shape = substitute_type(&element, &unresolved);
        if self.validate_pattern(binding, &shape) {
            self.record_pattern_inference(binding, &element, false, unstable_for_map);
        }
        Ok(())
    }

    fn observe_inference(
        &self,
        check: impl FnOnce() -> Result<Option<ValueType>, Box<ModuleTypeError>>,
    ) -> Result<(Option<ValueType>, bool, bool), Box<ModuleTypeError>> {
        let previous = self.reads_unstable_type.replace(false);
        let (value_type, unstable_for_map) = self.observe_map_input(check);
        let unstable = self.reads_unstable_type.replace(previous);
        value_type.map(|value_type| (value_type, unstable, unstable_for_map))
    }

    fn observe_map_input<T>(&self, check: impl FnOnce() -> T) -> (T, bool) {
        let previous = self.unstable_map_input.replace(Some(false));
        let result = check();
        let unstable = self.unstable_map_input.replace(previous) == Some(true);
        if unstable {
            self.mark_unstable_map_input();
        }
        (result, unstable)
    }

    fn record_pattern_inference(
        &self,
        pattern: &Pattern,
        value_type: &ValueType,
        unstable: bool,
        unstable_for_map: bool,
    ) {
        self.infer_pattern_bindings(pattern, value_type);
        if unstable || unstable_for_map {
            let mut identifiers = Vec::new();
            collect_pattern_identifiers(pattern, &mut identifiers, None);
            let offsets = || {
                identifiers
                    .iter()
                    .map(|identifier| identifier.span().start())
            };
            if unstable {
                self.unstable_inferred_bindings
                    .borrow_mut()
                    .extend(offsets());
            }
            if unstable_for_map {
                self.unstable_map_bindings.borrow_mut().extend(offsets());
            }
        }
    }

    fn infer_pattern_bindings(&self, pattern: &Pattern, value_type: &ValueType) {
        match pattern {
            Pattern::Binding(identifier) => {
                self.inferred_bindings.borrow_mut().insert(
                    (self.entry.module().clone(), identifier.span().start()),
                    value_type.clone(),
                );
            }
            Pattern::Tuple(pattern) => {
                let types = match value_type {
                    ValueType::Tuple(types) if types.len() == pattern.elements.len() => {
                        types.as_slice()
                    }
                    _ => &[],
                };
                let unresolved = if value_type == &ValueType::Unknown {
                    &ValueType::Unknown
                } else {
                    &ValueType::Any
                };
                for (index, element) in pattern.elements.iter().enumerate() {
                    self.infer_pattern_bindings(element, types.get(index).unwrap_or(unresolved));
                }
            }
            Pattern::List(pattern) => {
                let element = match value_type {
                    ValueType::List(element) => element.as_ref().clone(),
                    _ => ValueType::Any,
                };
                for item in &pattern.elements {
                    self.infer_pattern_bindings(item, &element);
                }
                if let Some(rest) = pattern.rest {
                    self.inferred_bindings.borrow_mut().insert(
                        (self.entry.module().clone(), rest.span().start()),
                        ValueType::List(Box::new(element)),
                    );
                }
            }
            Pattern::NominalRecord(pattern) => {
                let ValueType::Nominal { id, arguments } = value_type else {
                    return;
                };
                let Some(nominal) = self.types.nominal(id.module(), id.name()) else {
                    return;
                };
                let substitutions = nominal
                    .type_parameters()
                    .iter()
                    .zip(arguments)
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone()))
                    .collect();
                for field in &pattern.fields {
                    let name = self.text(field.name.span());
                    if let Some(schema) = nominal.fields().iter().find(|item| item.name() == name) {
                        self.infer_pattern_bindings(
                            &field.pattern,
                            &substitute_type(schema.value_type(), &substitutions),
                        );
                    }
                }
            }
            Pattern::Variant(pattern) => {
                let ValueType::Nominal { id, arguments } = value_type else {
                    return;
                };
                let Some(nominal) = self.types.nominal(id.module(), id.name()) else {
                    return;
                };
                let Some(constructor) = pattern.constructor.segments.last() else {
                    return;
                };
                let Some(variant) = nominal.variant(self.text(constructor.span())) else {
                    return;
                };
                let substitutions = nominal
                    .type_parameters()
                    .iter()
                    .zip(arguments)
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone()))
                    .collect();
                for (pattern, payload) in pattern.payload.iter().zip(variant.payload()) {
                    self.infer_pattern_bindings(pattern, &substitute_type(payload, &substitutions));
                }
            }
            Pattern::Wildcard(_) | Pattern::Literal(_) => {}
        }
    }

    fn validate_guard(&self, guard: &Expression) -> Result<(), Box<ModuleTypeError>> {
        self.check_guard_type(guard, false)
    }

    fn pattern_selections(&self, pattern: &Pattern) -> Result<(), Box<ModuleTypeError>> {
        for expression in
            opaal_syntax::value_matches_in_pattern(pattern, &|| self.control.is_cancelled())
        {
            self.expression(expression)?;
        }
        for literal in pattern.literals() {
            let span = literal.span();
            if !self
                .expression_types
                .borrow()
                .numeric_literals
                .contains_key(&(span.start(), span.end()))
            {
                self.literal(literal, None)?;
            }
        }
        Ok(())
    }

    fn check_guard_type(
        &self,
        guard: &Expression,
        is_match_expression: bool,
    ) -> Result<(), Box<ModuleTypeError>> {
        if let Some(actual) = self.expression(guard)?
            && !matches!(actual, ValueType::Any | ValueType::Bool)
            && !(is_match_expression && actual == ValueType::Unknown)
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::GuardMismatch {
                    module: self.entry.module().clone(),
                    guard_span: guard.span(),
                    actual,
                });
        }
        Ok(())
    }

    fn validate_pattern(&self, pattern: &Pattern, value_type: &ValueType) -> bool {
        let valid = self.pattern_accepts_type(pattern, value_type);
        if !valid {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::PatternTypeMismatch {
                    module: self.entry.module().clone(),
                    pattern_span: pattern_span(pattern),
                    value_type: value_type.clone(),
                });
        }
        valid
    }

    fn pattern_accepts_type(&self, pattern: &Pattern, value_type: &ValueType) -> bool {
        if matches!(value_type, ValueType::Any | ValueType::Unknown) {
            return true;
        }
        match pattern {
            Pattern::Binding(_) | Pattern::Wildcard(_) => true,
            Pattern::Literal(literal) => {
                if matches!(literal.kind(), LiteralKind::Integer | LiteralKind::Float) {
                    let _ = self.literal(literal, Some(value_type));
                    return value_type.is_numeric();
                }
                let literal_type = match literal.kind() {
                    LiteralKind::Null => ValueType::Null,
                    LiteralKind::Boolean(_) => ValueType::Bool,
                    LiteralKind::Integer => ValueType::Int,
                    LiteralKind::Float => ValueType::Float,
                    LiteralKind::SingleQuoted | LiteralKind::DoubleQuoted(_) => ValueType::String,
                };
                value_type.accepts_type(&literal_type)
            }
            Pattern::Tuple(pattern) => {
                let ValueType::Tuple(types) = value_type else {
                    return false;
                };
                types.len() == pattern.elements.len()
                    && pattern
                        .elements
                        .iter()
                        .zip(types)
                        .all(|(pattern, ty)| self.pattern_accepts_type(pattern, ty))
            }
            Pattern::List(pattern) => {
                if value_type == &ValueType::EmptyList {
                    return pattern.elements.is_empty();
                }
                let ValueType::List(element) = value_type else {
                    return false;
                };
                pattern
                    .elements
                    .iter()
                    .all(|pattern| self.pattern_accepts_type(pattern, element))
            }
            Pattern::NominalRecord(pattern) => {
                let ValueType::Nominal { id, arguments } = value_type else {
                    return false;
                };
                let Some(nominal) = self.nominal_for_qualified(&pattern.name) else {
                    return false;
                };
                if nominal.kind() != NominalTypeKind::Record
                    || nominal.id() != id.as_ref()
                    || nominal.type_parameters().len() != arguments.len()
                {
                    return false;
                }
                let substitutions = nominal
                    .type_parameters()
                    .iter()
                    .zip(arguments)
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone()))
                    .collect::<BTreeMap<_, _>>();
                pattern.fields.iter().all(|field| {
                    nominal
                        .fields()
                        .iter()
                        .find(|schema| schema.name() == self.text(field.name.span()))
                        .is_some_and(|schema| {
                            self.pattern_accepts_type(
                                &field.pattern,
                                &substitute_type(schema.value_type(), &substitutions),
                            )
                        })
                })
            }
            Pattern::Variant(pattern) => {
                let ValueType::Nominal { id, arguments } = value_type else {
                    return false;
                };
                let Some(nominal) = self.nominal_for_qualified_prefix(&pattern.constructor) else {
                    return false;
                };
                if nominal.kind() != NominalTypeKind::Variant
                    || nominal.id() != id.as_ref()
                    || nominal.type_parameters().len() != arguments.len()
                {
                    return false;
                }
                let Some(constructor) = pattern.constructor.segments.last() else {
                    return false;
                };
                let Some(variant) = nominal.variant(self.text(constructor.span())) else {
                    return false;
                };
                if variant.payload().len() != pattern.payload.len() {
                    return false;
                }
                let substitutions = nominal
                    .type_parameters()
                    .iter()
                    .zip(arguments)
                    .map(|(parameter, argument)| (parameter.name().to_owned(), argument.clone()))
                    .collect::<BTreeMap<_, _>>();
                pattern
                    .payload
                    .iter()
                    .zip(variant.payload())
                    .all(|(pattern, payload)| {
                        self.pattern_accepts_type(
                            pattern,
                            &substitute_type(payload, &substitutions),
                        )
                    })
            }
        }
    }

    fn validate_match(
        &self,
        statement: &opaal_syntax::MatchStatement,
        subject_type: Option<&ValueType>,
    ) -> Result<(), Box<ModuleTypeError>> {
        let nominal = subject_type
            .and_then(|value_type| match value_type {
                ValueType::Nominal { id, .. } => self.types.nominal(id.module(), id.name()),
                _ => None,
            })
            .filter(|nominal| nominal.kind() == NominalTypeKind::Variant);
        let mut covered = BTreeMap::<String, Span>::new();
        let mut covers_all = None;
        for arm in &statement.arms {
            let compatible = subject_type
                .is_none_or(|value_type| self.validate_pattern(&arm.pattern, value_type));
            let constructor = match &arm.pattern {
                Pattern::Variant(pattern) => pattern
                    .constructor
                    .segments
                    .last()
                    .map(|constructor| self.text(constructor.span()).to_owned()),
                _ => None,
            };
            let covering_span = covers_all.or_else(|| {
                constructor
                    .as_ref()
                    .and_then(|constructor| covered.get(constructor).copied())
            });
            if let Some(covering_span) = covering_span {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::UnreachableMatchArm {
                        module: self.entry.module().clone(),
                        arm_span: arm.span,
                        covering_span,
                    });
            }
            if compatible && arm.guard.is_none() {
                match &arm.pattern {
                    Pattern::Wildcard(_) | Pattern::Binding(_) => covers_all = Some(arm.span),
                    Pattern::Variant(_) => {
                        if let Some(constructor) = constructor {
                            covered.entry(constructor).or_insert(arm.span);
                        }
                    }
                    _ => {}
                }
            }
        }
        let Some(nominal) = nominal else {
            return Ok(());
        };
        if covers_all.is_some() {
            return Ok(());
        }
        let missing = nominal
            .variants()
            .iter()
            .map(|variant| variant.name().to_owned())
            .filter(|name| !covered.contains_key(name))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::NonExhaustiveMatch {
                    module: self.entry.module().clone(),
                    match_span: statement.value.span(),
                    nominal: nominal.id().clone(),
                    missing,
                    declaration_span: nominal.declaration_span(),
                });
        }
        Ok(())
    }

    fn match_subject_evidence(
        &self,
        subject: &Expression,
    ) -> Result<(Option<ValueType>, bool, bool), Box<ModuleTypeError>> {
        let previous = self.checking_match_subject.replace(true);
        let result = self.observe_inference(|| self.expression(subject));
        self.checking_match_subject.set(previous);
        result
    }

    fn match_expression(
        &self,
        selection: &opaal_syntax::MatchExpression,
        span: Span,
        expected: Option<&ValueType>,
        expected_span: Span,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let (subject_type, unstable, observed) = self.match_subject_evidence(&selection.subject)?;
        let domain = if unstable || observed {
            None
        } else {
            match subject_type.as_ref() {
                Some(ValueType::Bool) => Some(ClosedMatchDomain::Bool),
                Some(ValueType::Nominal { id, .. }) => self
                    .types
                    .nominal(id.module(), id.name())
                    .filter(|nominal| {
                        nominal.kind() == NominalTypeKind::Variant && !nominal.variants().is_empty()
                    })
                    .map(ClosedMatchDomain::Variant),
                _ => None,
            }
        };
        let mut covered = BTreeMap::new();
        let mut exhausted_at = None;
        let mut used_catch_all = false;
        let mut invalid_pattern = false;
        let arms = selection.arms.iter().map(|arm| {
            if self.control.is_cancelled() {
                return Ok(&arm.value);
            }
            let before_pattern = self.errors.borrow().len();
            let ty = subject_type.as_ref().unwrap_or(&ValueType::Unknown);
            let valid = self.validate_pattern(&arm.pattern, ty)
                && self.validate_match_pattern_entities(&arm.pattern, ty);
            if valid {
                self.record_pattern_inference(&arm.pattern, ty, unstable, observed);
            }
            self.pattern_selections(&arm.pattern)?;
            if valid && self.errors.borrow().len() == before_pattern {
                let case = match (&domain, &arm.pattern) {
                    (Some(ClosedMatchDomain::Bool), Pattern::Literal(literal)) => {
                        match literal.kind() {
                            LiteralKind::Boolean(true) => Some("true"),
                            LiteralKind::Boolean(false) => Some("false"),
                            _ => None,
                        }
                    }
                    (Some(ClosedMatchDomain::Variant(_)), Pattern::Variant(variant)) => variant
                        .constructor
                        .segments
                        .last()
                        .map(|name| self.text(name.span())),
                    _ => None,
                };
                let earlier_case = case.and_then(|case| covered.get(case).copied());
                if let Some(covering_span) = earlier_case.or(exhausted_at) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::UnreachableMatchArm {
                            module: self.entry.module().clone(),
                            arm_span: arm.span,
                            covering_span,
                        });
                } else if arm.guard.is_none() {
                    let is_total_pattern = |pattern: &Pattern| {
                        matches!(pattern, Pattern::Binding(_) | Pattern::Wildcard(_))
                    };
                    if is_total_pattern(&arm.pattern) {
                        used_catch_all = true;
                        exhausted_at = Some(arm.span);
                    } else if let Some(case) = case
                        && match &arm.pattern {
                            Pattern::Variant(variant) => {
                                variant.payload.iter().all(is_total_pattern)
                            }
                            _ => true,
                        }
                    {
                        covered.insert(case, arm.span);
                        if domain
                            .as_ref()
                            .is_some_and(|domain| covered.len() == domain.len())
                        {
                            exhausted_at = Some(arm.span);
                        }
                    }
                }
            } else {
                invalid_pattern = true;
            }
            if let Some(guard) = &arm.guard {
                self.check_guard_type(guard, true)?;
            }
            Ok(&arm.value)
        });
        let result = self.join_selection_arms(arms, span, expected, expected_span, true)?;
        if self.control.is_cancelled() {
            return Ok(None);
        }
        let key = (span.start(), span.end());
        let mut types = self.expression_types.borrow_mut();
        types.match_domains.remove(&key);
        if !invalid_pattern && !used_catch_all {
            if exhausted_at.is_some()
                && let Some(domain) = &domain
            {
                types.match_domains.insert(key, domain.retained());
            } else {
                let (missing, declaration_span) = match domain {
                    Some(ClosedMatchDomain::Bool) => (
                        ["false", "true"]
                            .into_iter()
                            .filter(|name| !covered.contains_key(name))
                            .map(str::to_owned)
                            .collect(),
                        None,
                    ),
                    Some(ClosedMatchDomain::Variant(nominal)) => (
                        nominal
                            .variants()
                            .iter()
                            .enumerate()
                            .filter(|(index, variant)| {
                                nominal.variant_indices.get(variant.name()) == Some(index)
                                    && !covered.contains_key(variant.name())
                            })
                            .map(|(_, variant)| variant.name().to_owned())
                            .collect(),
                        Some(nominal.declaration_span()),
                    ),
                    None => (Vec::new(), None),
                };
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::NonExhaustiveMatchExpression {
                        module: self.entry.module().clone(),
                        subject_span: selection.subject.span(),
                        missing,
                        declaration_span,
                    });
            }
        }
        Ok(result)
    }

    fn validate_match_pattern_entities(&self, pattern: &Pattern, subject_type: &ValueType) -> bool {
        let mut patterns = vec![pattern];
        while let Some(pattern) = patterns.pop() {
            if self.control.is_cancelled() {
                return false;
            }
            let valid = match pattern {
                Pattern::Tuple(tuple) => {
                    patterns.extend(tuple.elements.iter().rev());
                    true
                }
                Pattern::List(list) => {
                    patterns.extend(list.elements.iter().rev());
                    true
                }
                Pattern::NominalRecord(record) => {
                    patterns.extend(record.fields.iter().rev().map(|field| &field.pattern));
                    self.nominal_for_qualified(&record.name)
                        .is_some_and(|nominal| {
                            nominal.kind() == NominalTypeKind::Record
                                && record.fields.iter().all(|field| {
                                    nominal
                                        .fields()
                                        .iter()
                                        .any(|schema| schema.name() == self.text(field.name.span()))
                                })
                        })
                }
                Pattern::Variant(variant) => {
                    patterns.extend(variant.payload.iter().rev());
                    self.nominal_for_qualified_prefix(&variant.constructor)
                        .is_some_and(|nominal| {
                            nominal.kind() == NominalTypeKind::Variant
                                && variant.constructor.segments.last().is_some_and(|name| {
                                    nominal
                                        .variant(self.text(name.span()))
                                        .is_some_and(|schema| {
                                            schema.payload().len() == variant.payload.len()
                                        })
                                })
                        })
                }
                Pattern::Binding(_) | Pattern::Wildcard(_) | Pattern::Literal(_) => true,
            };
            if !valid {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::PatternTypeMismatch {
                        module: self.entry.module().clone(),
                        pattern_span: pattern_span(pattern),
                        value_type: subject_type.clone(),
                    });
                return false;
            }
        }
        true
    }

    fn binary_type(
        &self,
        operator: BinaryOperator,
        left: Option<&ValueType>,
        right: Option<&ValueType>,
    ) -> Option<ValueType> {
        match operator {
            BinaryOperator::Equal | BinaryOperator::NotEqual => Some(ValueType::Bool),
            BinaryOperator::Less
            | BinaryOperator::LessEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterEqual => {
                Self::ordered_pair(left, right).then_some(ValueType::Bool)
            }
            BinaryOperator::In => Self::membership_pair(left, right).then_some(ValueType::Bool),
            BinaryOperator::Range | BinaryOperator::RangeInclusive => matches!(
                (left, right),
                (
                    Some(ValueType::Int | ValueType::Number),
                    Some(ValueType::Int | ValueType::Number)
                )
            )
            .then_some(ValueType::Range),
            BinaryOperator::Add
            | BinaryOperator::Subtract
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Remainder => Self::numeric_pair(left, right),
        }
    }

    fn numeric_pair(left: Option<&ValueType>, right: Option<&ValueType>) -> Option<ValueType> {
        match (left, right) {
            (Some(ValueType::Int), Some(ValueType::Int)) => Some(ValueType::Int),
            (Some(left), Some(right)) if left.is_numeric() && right.is_numeric() => {
                match (left, right) {
                    (ValueType::Number, ValueType::Float)
                    | (ValueType::Float, ValueType::Number) => None,
                    (ValueType::Float, _) | (_, ValueType::Float) => Some(ValueType::Float),
                    _ => Some(ValueType::Number),
                }
            }
            _ => None,
        }
    }

    fn ordered_pair(left: Option<&ValueType>, right: Option<&ValueType>) -> bool {
        match (left, right) {
            (Some(left), Some(right)) if left.is_numeric() && right.is_numeric() => true,
            (Some(ValueType::List(left)), Some(ValueType::List(right)))
                if left == right || left.contains_numeric() || right.contains_numeric() =>
            {
                Self::ordered_pair(Some(left), Some(right))
            }
            (Some(left), Some(right)) if left == right => matches!(
                left,
                ValueType::String
                    | ValueType::Bytes
                    | ValueType::Path
                    | ValueType::Duration
                    | ValueType::ByteSize
            ),
            _ => false,
        }
    }

    fn membership_pair(element: Option<&ValueType>, container: Option<&ValueType>) -> bool {
        match (element, container) {
            (Some(ValueType::Int | ValueType::Number), Some(ValueType::Range))
            | (Some(ValueType::String), Some(ValueType::String | ValueType::Record)) => true,
            (Some(element), Some(ValueType::List(item)))
                if element.is_numeric() && item.is_numeric() =>
            {
                true
            }
            (Some(element), Some(ValueType::List(item))) => item.accepts_type(element),
            _ => false,
        }
    }

    fn check_number_operands(
        &self,
        binary: &opaal_syntax::BinaryExpression,
        left: Option<&ValueType>,
        right: Option<&ValueType>,
    ) {
        let name = self.text(binary.operator.span());
        match (binary.operator.kind(), left, right) {
            (BinaryOperator::Range | BinaryOperator::RangeInclusive, _, _) => {
                for (operand, ty) in [(&binary.left, left), (&binary.right, right)] {
                    if ty == Some(&ValueType::Float) {
                        self.operation_operand_mismatch(
                            name,
                            operand.span(),
                            ValueType::Int,
                            ValueType::Float,
                        );
                    }
                }
            }
            (BinaryOperator::In, Some(ValueType::Float), Some(ValueType::Range)) => {
                self.operation_operand_mismatch(
                    name,
                    binary.left.span(),
                    ValueType::Int,
                    ValueType::Float,
                );
            }
            (
                BinaryOperator::Add
                | BinaryOperator::Subtract
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Remainder
                | BinaryOperator::Less
                | BinaryOperator::LessEqual
                | BinaryOperator::Greater
                | BinaryOperator::GreaterEqual,
                Some(left),
                Some(right),
            ) => {
                for (other, operand, actual) in
                    [(left, &binary.right, right), (right, &binary.left, left)]
                {
                    if other == &ValueType::Number
                        && !matches!(
                            actual,
                            ValueType::Any | ValueType::Unknown | ValueType::TypeParameter(_)
                        )
                    {
                        self.operation_operand_mismatch(
                            name,
                            operand.span(),
                            other.clone(),
                            actual.clone(),
                        );
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    fn operation_operand_mismatch(
        &self,
        name: &str,
        span: Span,
        expected: ValueType,
        actual: ValueType,
    ) {
        self.errors
            .borrow_mut()
            .push(ModuleTypeError::OperationArgumentMismatch {
                module: self.entry.module().clone(),
                name: name.to_owned(),
                argument_span: span,
                expected,
                actual,
            });
    }

    fn call(
        &self,
        call_span: Span,
        call: &opaal_syntax::CallExpression,
        expected_result: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(None);
        }
        if let Some(Builtin::Intrinsic(intrinsic)) = Builtin::at(self.entry.source(), &call.callee)
        {
            let argument_types = call
                .arguments
                .iter()
                .map(|argument| self.expression(argument))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Some(self.validate_intrinsic_call(
                intrinsic,
                call_span,
                call,
                &argument_types,
            )));
        }
        let simple_callee = matches!(
            call.callee.kind(),
            ExpressionKind::Name(_) | ExpressionKind::Qualified(_)
        );
        if !simple_callee {
            self.expression(&call.callee)?;
        }
        if let ExpressionKind::Qualified(name) = call.callee.kind()
            && let Some(value_type) =
                self.variant_call_type(name, call_span, call, expected_result)?
        {
            return Ok(Some(value_type));
        }
        if let ExpressionKind::Name(reference) = call.callee.kind()
            && let Some(selection) = self.aliases.selection(self.entry.module(), self.text(reference.name.span()))
            && self.names.reference(self.entry.module(), call.callee.span()).is_some_and(|reference| matches!(reference.target(), ModuleReferenceTarget::Imported { alias_span, .. } if *alias_span == selection.local_span))
            && let Some((owner, name)) = self.aliases.selected_entity(self.entry.module(), &selection.name)
            && let Some(operation) = standard_operation(owner, name)
        {
            return self.operation_call_type(&operation, call_span, call, expected_result);
        }
        if let ExpressionKind::Qualified(name) = call.callee.kind()
            && let Some(operation) = self.operation_for_qualified(name)
        {
            return self.operation_call_type(&operation, call_span, call, expected_result);
        }
        if let ExpressionKind::Qualified(name) = call.callee.kind()
            && let Some(unknown) = self.unknown_standard_operation(name)
        {
            for argument in &call.arguments {
                self.expression(argument)?;
            }
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::UnknownOperation {
                    module: self.entry.module().clone(),
                    name: unknown,
                    span: name.span,
                });
            return Ok(Some(ValueType::Any));
        }

        let reference = self
            .names
            .reference(self.entry.module(), call.callee.span());
        let resolved = if let ExpressionKind::Qualified(name) = call.callee.kind() {
            self.function_for_qualified(name)
        } else if let Some(reference) = reference {
            let target = match reference.target() {
                ModuleReferenceTarget::Local {
                    module,
                    declaration_span,
                } => Some((module, *declaration_span)),
                ModuleReferenceTarget::Imported {
                    target_module,
                    declaration_span,
                    ..
                } => Some((target_module, *declaration_span)),
                ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => {
                    None
                }
            };
            target.and_then(|(target_module, declaration_span)| {
                self.types
                    .function(target_module, declaration_span)
                    .map(|signature| (target_module, signature))
            })
        } else if let ExpressionKind::Name(reference) = call.callee.kind() {
            let name = self.text(reference.name.span());
            if let Some((scope, value)) = self
                .outer_scope
                .and_then(InteractiveScope::scope)
                .and_then(|scope| Some((scope, scope.get(name)?)))
            {
                (scope.mutability(name) == Some(crate::BindingMutability::Immutable)
                    && scope.value_type(name).is_none())
                .then(|| crate::eval::retained_function_signature(value))
                .flatten()
                .filter(|(_, signature)| signature.name() == name)
            } else {
                None
            }
        } else {
            None
        };
        let Some((signature_module, signature)) = resolved else {
            let check_call = reference.is_some()
                || matches!(call.callee.kind(), ExpressionKind::Qualified(_))
                || self.in_value_selection.get()
                || self.in_comprehension.get();
            let actual = if simple_callee && check_call {
                self.expression(&call.callee)?
            } else {
                None
            };
            let shape = self.callback_shape(&call.callee).filter(|shape| {
                !shape.action
                    && shape.generics.is_empty()
                    && call.type_arguments.is_empty()
                    && shape.parameters.len() == call.arguments.len()
            });
            for (index, argument) in call.arguments.iter().enumerate() {
                let check_argument =
                    check_call || self.entry.intersects_value_expression(argument.span());
                {
                    let expected = shape.as_ref().map(|shape| &shape.parameters[index]);
                    let context = expected.filter(|ty| ty.contains_numeric());
                    let prior_errors = self.errors.borrow().len();
                    let actual = self.expression_with_expected(argument, context)?;
                    if !check_argument {
                        // This argument used to be checked dynamically. Keep
                        // its type evidence for the Number boundary check.
                        self.errors.borrow_mut().truncate(prior_errors);
                    }
                    if let (Some(expected), Some(actual)) = (expected, actual)
                        && actual != ValueType::Any
                        && (expected.contains_numeric() || actual.contains_numeric())
                        && !has_unbound_type_parameters(expected, &BTreeMap::new())
                        && !expected.accepts_type(&actual)
                    {
                        self.operation_operand_mismatch(
                            self.text(call.callee.span()),
                            tuple_mismatch_span(argument, Some(expected), Some(&actual)),
                            expected.clone(),
                            actual,
                        );
                    }
                }
            }
            if let Some(actual) = actual
                && !matches!(
                    actual,
                    ValueType::Any | ValueType::Unknown | ValueType::Closure | ValueType::Function
                )
            {
                self.errors.borrow_mut().push(ModuleTypeError::NonCallable {
                    module: self.entry.module().clone(),
                    call_span: call.callee.span(),
                    actual,
                });
            }
            return Ok(shape
                .map(|shape| shape.result)
                .filter(ValueType::contains_numeric));
        };
        if !signature.type_parameters().is_empty()
            && !self
                .control
                .charge(AnalysisLimitKind::GenericInstantiations, 1)
        {
            return Ok(None);
        }
        if !call.type_arguments.is_empty()
            && call.type_arguments.len() != signature.type_parameters().len()
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::GenericArity {
                    module: self.entry.module().clone(),
                    name: signature.name().to_owned(),
                    call_span,
                    expected: signature.type_parameters().len(),
                    actual: call.type_arguments.len(),
                    declaration_span: signature.declaration_span(),
                });
            return Ok(Some(ValueType::Any));
        }
        let mut substitutions = BTreeMap::new();
        if call.type_arguments.is_empty() {
            if let Some(expected_result) = expected_result {
                unify_type(signature.result(), expected_result, &mut substitutions);
            }
        } else {
            for (parameter, argument) in
                signature.type_parameters().iter().zip(&call.type_arguments)
            {
                let actual = self
                    .types
                    .annotation(self.entry.module(), argument.span)
                    .map_or(ValueType::Any, |annotation| annotation.value_type().clone());
                substitutions.insert(parameter.name().to_owned(), actual);
            }
        }
        let prior_map_input = self.unstable_map_input.get();
        let mut argument_types = vec![None; call.arguments.len()];
        let mut deferred_comprehensions = Vec::new();
        let mut contextual_arguments = Vec::new();
        let mut partial = BTreeMap::new();
        let mut argument_order: Vec<_> = (0..call.arguments.len()).collect();
        if call.type_arguments.is_empty() && !signature.type_parameters().is_empty() {
            // A flexible numeric argument must not establish a generic family
            // before independent evidence in a later argument is available.
            argument_order.sort_by_cached_key(|&index| {
                let argument = &call.arguments[index];
                if self.argument_needs_result_context(argument) {
                    2
                } else {
                    u8::from(self.has_flexible_numeric_slot(argument))
                }
            });
            for (argument, parameter) in call.arguments.iter().zip(signature.parameters()) {
                if self.has_flexible_numeric_slot(argument) {
                    self.infer_independent_slots(
                        argument,
                        parameter.value_type(),
                        &substitutions,
                        &mut partial,
                    )?;
                }
            }
        }
        for index in argument_order {
            let argument = &call.arguments[index];
            let parameter = signature.parameters().get(index);
            let expected = parameter
                .map(|parameter| {
                    substitute_type_in_context(
                        parameter.value_type(),
                        &substitutions,
                        Some(&partial),
                    )
                })
                .filter(|expected| {
                    expected.contains_numeric()
                        || !has_unbound_type_parameters(expected, &BTreeMap::new())
                });
            let expected_span = parameter.map_or(call_span, |parameter| {
                parameter
                    .annotation_span()
                    .unwrap_or(parameter.declaration_span())
            });
            let prior_errors = self.errors.borrow().len();
            let actual =
                self.expression_with_expected_at(argument, expected.as_ref(), expected_span)?;
            if call.type_arguments.is_empty()
                && !signature.type_parameters().is_empty()
                && self.has_flexible_numeric_slot(argument)
            {
                let errors = prior_errors..self.errors.borrow().len();
                contextual_arguments.push((index, expected_span, expected, errors));
            }
            if parameter.is_some_and(|parameter| {
                self.needs_argument_context(
                    argument,
                    actual.as_ref(),
                    parameter.value_type(),
                    &substitutions,
                    prior_errors,
                )
            }) {
                deferred_comprehensions.push((index, expected_span));
            }
            if !signature.type_parameters().is_empty() {
                self.retain_composite_argument_type(argument, actual.as_ref());
            }
            if call.type_arguments.is_empty()
                && let (Some(actual), Some(parameter)) =
                    (actual.as_ref(), signature.parameters().get(index))
            {
                unify_type(parameter.value_type(), actual, &mut substitutions);
            }
            argument_types[index] = actual;
        }
        if call.arguments.len() != signature.parameters().len() {
            self.errors.borrow_mut().push(ModuleTypeError::CallArity {
                module: self.entry.module().clone(),
                name: signature.name().to_owned(),
                call_span,
                expected: signature.parameters().len(),
                actual: call.arguments.len(),
                declaration_span: signature.declaration_span(),
            });
            return Ok(Some(ValueType::Any));
        }
        for parameter in signature.type_parameters() {
            let Some(actual) = substitutions.get(parameter.name()).cloned() else {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::AmbiguousGeneric {
                        module: self.entry.module().clone(),
                        name: signature.name().to_owned(),
                        parameter: parameter.name().to_owned(),
                        call_span,
                        parameter_span: parameter.span(),
                    });
                return Ok(Some(ValueType::Any));
            };
            for constraint in parameter.constraints() {
                if !self.type_satisfies_constraint(&actual, *constraint) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::UnsatisfiedConstraint {
                            module: self.entry.module().clone(),
                            name: signature.name().to_owned(),
                            parameter: parameter.name().to_owned(),
                            constraint: *constraint,
                            actual: actual.clone(),
                            call_span,
                            parameter_span: parameter.span(),
                        });
                    return Ok(Some(ValueType::Any));
                }
            }
        }
        for (index, expected_span, previous, errors) in contextual_arguments.into_iter().rev() {
            let expected =
                substitute_type(signature.parameters()[index].value_type(), &substitutions);
            if !expected.contains_numeric()
                || previous.as_ref() == Some(&expected)
                || argument_types[index].as_ref() == Some(&expected)
            {
                continue;
            }
            if !self.control.charge(AnalysisLimitKind::WorkUnits, 1) {
                return Ok(None);
            }
            self.errors.borrow_mut().drain(errors);
            let argument = &call.arguments[index];
            let actual =
                self.expression_with_expected_at(argument, Some(&expected), expected_span)?;
            self.retain_composite_argument_type(argument, actual.as_ref());
            argument_types[index] = actual;
            deferred_comprehensions.retain(|(deferred, _)| *deferred != index);
        }
        for (index, expected_span) in deferred_comprehensions {
            let argument = &call.arguments[index];
            let expected =
                substitute_type(signature.parameters()[index].value_type(), &substitutions);
            let actual =
                self.expression_with_expected_at(argument, Some(&expected), expected_span)?;
            self.retain_composite_argument_type(argument, actual.as_ref());
            argument_types[index] = actual;
        }
        let mut invalid = false;
        for ((argument, actual), parameter) in call
            .arguments
            .iter()
            .zip(argument_types)
            .zip(signature.parameters())
        {
            let Some(actual) = actual else {
                continue;
            };
            if actual == ValueType::Any {
                continue;
            }
            let expected = substitute_type(parameter.value_type(), &substitutions);
            if !expected.accepts_type(&actual)
                && !permits_nullable_http_argument(signature_module, signature, parameter, &actual)
            {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::ArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: signature.name().to_owned(),
                        parameter: parameter.name().to_owned(),
                        argument_span: tuple_mismatch_span(
                            argument,
                            Some(&expected),
                            Some(&actual),
                        ),
                        expected,
                        actual,
                        parameter_span: parameter
                            .annotation_span()
                            .unwrap_or_else(|| parameter.declaration_span()),
                    });
                invalid = true;
            }
        }
        if invalid {
            return Ok(Some(ValueType::Any));
        }
        if substitutions.values().any(ValueType::contains_numeric) {
            let arguments = signature
                .type_parameters()
                .iter()
                .map(|parameter| substitutions[parameter.name()].clone())
                .collect();
            self.expression_types
                .borrow_mut()
                .call_arguments
                .insert((call_span.start(), call_span.end()), arguments);
        }
        if signature.type_parameters().is_empty() {
            // A fixed result type does not depend on how the arguments were typed.
            self.unstable_map_input.set(prior_map_input);
        }
        Ok(Some(substitute_type(signature.result(), &substitutions)))
    }

    fn variant_call_type(
        &self,
        name: &opaal_syntax::QualifiedName,
        call_span: Span,
        call: &opaal_syntax::CallExpression,
        expected_result: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        if name.segments.len() < 2 {
            return Ok(None);
        }
        let type_name = self.text(name.segments[name.segments.len() - 2].span());
        let constructor = self.text(name.segments[name.segments.len() - 1].span());
        let type_path = &name.segments[..name.segments.len() - 1];
        let type_segment = &type_path[type_path.len() - 1];
        let modules = &type_path[..type_path.len() - 1];
        if !modules.is_empty() {
            let module_names = modules
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            if let Some(owner) = self.aliases.resolve(self.entry.module(), &module_names)
                && self
                    .types
                    .nominal(owner, self.text(type_segment.span()))
                    .is_some()
                && self
                    .names
                    .export(owner, self.text(type_segment.span()))
                    .is_none()
            {
                self.errors.borrow_mut().push(ModuleTypeError::UnknownType {
                    module: self.entry.module().clone(),
                    name: self.text(type_segment.span()).to_owned(),
                    span: type_segment.span(),
                });
                return Ok(Some(ValueType::Any));
            }
        }
        let Some(nominal) = self.nominal_for_qualified_prefix(name) else {
            return Ok(None);
        };
        if !nominal.type_parameters().is_empty()
            && !self
                .control
                .charge(AnalysisLimitKind::GenericInstantiations, 1)
        {
            return Ok(None);
        }
        let Some(variant) = nominal
            .variants()
            .iter()
            .find(|variant| variant.name() == constructor)
        else {
            return Ok(None);
        };
        if !call.type_arguments.is_empty()
            && call.type_arguments.len() != nominal.type_parameters().len()
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::GenericArity {
                    module: self.entry.module().clone(),
                    name: nominal.id().name().to_owned(),
                    call_span,
                    expected: nominal.type_parameters().len(),
                    actual: call.type_arguments.len(),
                    declaration_span: nominal.declaration_span(),
                });
            return Ok(Some(ValueType::Any));
        }
        let mut substitutions = BTreeMap::new();
        let mut partial = BTreeMap::new();
        if call.type_arguments.is_empty() {
            if let Some(ValueType::Nominal { id, arguments }) = expected_result
                && id.as_ref() == nominal.id()
                && arguments.len() == nominal.type_parameters().len()
            {
                for (parameter, argument) in nominal.type_parameters().iter().zip(arguments) {
                    let context = if argument.has_incomplete_tuple_evidence() {
                        &mut partial
                    } else {
                        &mut substitutions
                    };
                    context.insert(parameter.name().to_owned(), argument.clone());
                }
            }
        } else {
            for (parameter, argument) in nominal.type_parameters().iter().zip(&call.type_arguments)
            {
                let actual = self
                    .types
                    .annotation(self.entry.module(), argument.span)
                    .map_or(ValueType::Any, |annotation| annotation.value_type().clone());
                substitutions.insert(parameter.name().to_owned(), actual);
            }
        }
        let mut argument_types = vec![None; call.arguments.len()];
        let mut argument_order: Vec<_> = (0..call.arguments.len()).collect();
        if call.type_arguments.is_empty() && !nominal.type_parameters().is_empty() {
            argument_order.sort_by_cached_key(|&index| {
                self.has_flexible_numeric_slot(&call.arguments[index])
            });
            for (argument, payload) in call.arguments.iter().zip(variant.payload()) {
                if self.has_flexible_numeric_slot(argument) {
                    self.infer_independent_slots(argument, payload, &substitutions, &mut partial)?;
                }
            }
        }
        for index in argument_order {
            let argument = &call.arguments[index];
            let expected = variant
                .payload()
                .get(index)
                .map(|payload| substitute_type_in_context(payload, &substitutions, Some(&partial)));
            let actual = self.expression_with_expected(argument, expected.as_ref())?;
            if !nominal.type_parameters().is_empty() {
                self.retain_composite_argument_type(argument, actual.as_ref());
            }
            if call.type_arguments.is_empty()
                && let (Some(actual), Some(payload)) =
                    (actual.as_ref(), variant.payload().get(index))
            {
                unify_type(payload, actual, &mut substitutions);
            }
            argument_types[index] = actual;
        }
        if call.arguments.len() != variant.payload().len() {
            self.errors.borrow_mut().push(ModuleTypeError::CallArity {
                module: self.entry.module().clone(),
                name: format!("{type_name}::{constructor}"),
                call_span,
                expected: variant.payload().len(),
                actual: call.arguments.len(),
                declaration_span: variant.span(),
            });
            return Ok(Some(ValueType::Any));
        }
        let mut invalid = false;
        for ((argument, actual), expected) in call
            .arguments
            .iter()
            .zip(argument_types.iter())
            .zip(variant.payload())
        {
            let Some(actual) = actual else {
                continue;
            };
            if actual == &ValueType::Any {
                continue;
            }
            let expected = substitute_type(expected, &substitutions);
            if !expected.accepts_type(actual) {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::ArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: format!("{type_name}::{constructor}"),
                        parameter: "payload".to_owned(),
                        argument_span: tuple_mismatch_span(argument, Some(&expected), Some(actual)),
                        expected,
                        actual: actual.clone(),
                        parameter_span: variant.span(),
                    });
                invalid = true;
            }
        }
        if let Some(parameter) = nominal
            .type_parameters()
            .iter()
            .find(|parameter| !substitutions.contains_key(parameter.name()))
        {
            if argument_types.iter().any(|actual| {
                actual
                    .as_ref()
                    .is_none_or(|actual| actual == &ValueType::Any)
            }) {
                return Ok(Some(ValueType::Any));
            }
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::AmbiguousGeneric {
                    module: self.entry.module().clone(),
                    name: nominal.id().name().to_owned(),
                    parameter: parameter.name().to_owned(),
                    call_span,
                    parameter_span: parameter.span(),
                });
            return Ok(Some(ValueType::Any));
        }
        for parameter in nominal.type_parameters() {
            let actual = substitutions[parameter.name()].clone();
            for constraint in parameter.constraints() {
                if !self.type_satisfies_constraint(&actual, *constraint) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::UnsatisfiedConstraint {
                            module: self.entry.module().clone(),
                            name: nominal.id().name().to_owned(),
                            parameter: parameter.name().to_owned(),
                            constraint: *constraint,
                            actual: actual.clone(),
                            call_span,
                            parameter_span: parameter.span(),
                        });
                    invalid = true;
                }
            }
        }
        if invalid {
            return Ok(Some(ValueType::Any));
        }
        Ok(Some(ValueType::Nominal {
            id: Box::new(nominal.id().clone()),
            arguments: nominal
                .type_parameters()
                .iter()
                .map(|parameter| substitutions[parameter.name()].clone())
                .collect(),
        }))
    }

    fn nominal_for_qualified(&self, name: &opaal_syntax::QualifiedName) -> Option<&NominalType> {
        let (last, modules) = name.segments.split_last()?;
        let nominal_name = self.text(last.span());
        let owner = if modules.is_empty() {
            self.entry.module()
        } else {
            let modules = modules
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            self.aliases.resolve(self.entry.module(), &modules)?
        };
        if !modules.is_empty() && self.names.export(owner, nominal_name).is_none() {
            return None;
        }
        let (owner, nominal_name) = self
            .aliases
            .selected_entity(owner, nominal_name)
            .unwrap_or((owner, nominal_name));
        self.types.nominal(owner, nominal_name)
    }

    fn function_for_qualified(
        &self,
        name: &opaal_syntax::QualifiedName,
    ) -> Option<(&ModuleId, &FunctionSignature)> {
        let (function, modules) = name.segments.split_last()?;
        if modules.is_empty() {
            return None;
        }
        let modules = modules
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let owner = self.aliases.resolve(self.entry.module(), &modules)?;
        let function = self.text(function.span());
        self.names.export(owner, function)?;
        let (owner, function) = self
            .aliases
            .selected_entity(owner, function)
            .unwrap_or((owner, function));
        let signature = self
            .types
            .functions(owner)
            .iter()
            .find(|signature| signature.name() == function)?;
        Some((owner, signature))
    }

    fn operation_for_qualified(
        &self,
        name: &opaal_syntax::QualifiedName,
    ) -> Option<OperationDescriptor> {
        let segments = name
            .segments
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let (owner, name) = self
            .aliases
            .resolve_entity(self.entry.module(), &segments)?;
        standard_operation(owner, name)
    }

    fn unknown_standard_operation(&self, name: &opaal_syntax::QualifiedName) -> Option<String> {
        let (operation, modules) = name.segments.split_last()?;
        if modules.is_empty() {
            return None;
        }
        let modules = modules
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let owner = self.aliases.resolve(self.entry.module(), &modules)?;
        matches!(
            owner.origin(),
            ModuleOrigin::Standard { namespace, module }
                if namespace == "std" && matches!(module.as_str(), "value" | "string" | "list" | "record" | "data" | "math" | "random" | "io")
        )
        .then(|| self.text(operation.span()).to_owned())
    }

    fn operation_call_type(
        &self,
        operation: &OperationDescriptor,
        call_span: Span,
        call: &opaal_syntax::CallExpression,
        expected_result: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        if !self.control.charge(
            AnalysisLimitKind::OverloadCandidates,
            operation.overloads().len() as u64,
        ) || (!operation.type_parameters().is_empty()
            && !self
                .control
                .charge(AnalysisLimitKind::GenericInstantiations, 1))
        {
            return Ok(None);
        }
        if call.arguments.len() != operation.call_arity() {
            for argument in &call.arguments {
                self.expression(argument)?;
            }
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::OperationCallArity {
                    module: self.entry.module().clone(),
                    name: operation.id().qualified_name(),
                    call_span,
                    expected: operation.call_arity(),
                    actual: call.arguments.len(),
                });
            return Ok(Some(ValueType::Any));
        }
        if !call.type_arguments.is_empty()
            && call.type_arguments.len() != operation.type_parameters().len()
        {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::OperationGenericArity {
                    module: self.entry.module().clone(),
                    name: operation.id().qualified_name(),
                    call_span,
                    expected: operation.type_parameters().len(),
                    actual: call.type_arguments.len(),
                });
            return Ok(Some(ValueType::Any));
        }
        // Contextual generic/callback inference needs a unique template. Scalar
        // overloads instead collect all argument evidence without a guessed
        // expected type, then use the same full-tuple resolver.
        let Some(overload) = operation.inference_overload() else {
            let mut actuals = vec![None; call.arguments.len()];
            let mut flexible = Vec::new();
            for (index, argument) in call.arguments.iter().enumerate() {
                if self.flexible_numeric_tree(argument) {
                    flexible.push(index);
                } else {
                    actuals[index] = self.operation_argument_type(argument, None)?;
                }
            }
            let arguments = actuals
                .iter()
                .map(|actual| actual.clone().map(OperationInputType::Value))
                .collect::<Vec<_>>();
            let empty = BTreeMap::new();
            let mut candidates = operation
                .resolve_call(&arguments, &empty)
                .unwrap_or_default();
            candidates.retain(|candidate| flexible.iter().all(|&index| {
                matches!(candidate.parameters()[index].input(), OperationInputType::Value(family) if family.is_numeric() && self.compatible_numeric_tree(&call.arguments[index], Some(family)))
            }));
            for index in flexible {
                let mut families = candidates.iter().filter_map(|candidate| {
                    match candidate.parameters()[index].input() {
                        OperationInputType::Value(family) if family.is_numeric() => Some(family),
                        _ => None,
                    }
                });
                let first = families.next();
                let expected = first.filter(|first| families.all(|family| family == *first));
                actuals[index] = self.operation_argument_type(&call.arguments[index], expected)?;
            }
            return Ok(Some(self.operation_tuple_result(
                operation,
                call,
                &actuals,
                &BTreeMap::new(),
            )));
        };
        let mut substitutions = BTreeMap::new();
        if call.type_arguments.is_empty() {
            if let Some(expected) = expected_result {
                unify_type(overload.result(), expected, &mut substitutions);
            }
        } else {
            for (parameter, argument) in
                operation.type_parameters().iter().zip(&call.type_arguments)
            {
                let actual = self
                    .types
                    .annotation(self.entry.module(), argument.span)
                    .map_or(ValueType::Any, |annotation| annotation.value_type().clone());
                substitutions.insert(parameter.clone(), actual);
            }
        }
        let mut actuals = Vec::new();
        let mut callbacks = Vec::new();
        let mut partial = BTreeMap::new();
        let mut deferred_comprehensions = Vec::new();
        // An explicitly typed callback supplies independent generic evidence
        // before a flexible numeric input literal commits to a family.
        if call.type_arguments.is_empty() {
            if call
                .arguments
                .iter()
                .zip(overload.parameters())
                .any(|(argument, parameter)| {
                    parameter.callback().is_none() && self.callback_input_needs_context(argument)
                })
            {
                for (argument, parameter) in call.arguments.iter().zip(overload.parameters()) {
                    if let Some(relation) = parameter.callback()
                        && let Some(shape) = self.callback_shape(argument)
                        && (shape.parameters.iter().any(ValueType::contains_numeric)
                            || shape.result.contains_numeric())
                    {
                        let mut candidate = substitutions.clone();
                        if shape.infer_operation(relation, &mut candidate).is_ok() {
                            substitutions = candidate;
                        }
                    }
                }
            }
            for (index, argument) in call.arguments.iter().enumerate() {
                if self.has_flexible_numeric_slot(argument)
                    && overload.parameters()[index].callback().is_none()
                {
                    self.infer_independent_slots(
                        argument,
                        operation.inference_input(index),
                        &substitutions,
                        &mut partial,
                    )?;
                }
            }
        }
        let map_context = match (
            operation.implementation(),
            operation.type_parameters(),
            call.arguments.as_slice(),
        ) {
            (StandardOperation::Map, [element, result], [_, callback]) => {
                inline_map_callback(callback).and_then(|(closure, binder)| {
                    Some((element, result, self.map_value_body(&closure.body)?, binder))
                })
            }
            _ => None,
        };
        let mut stable_map_input = true;
        let mut inferred_map = false;
        for (index, (argument, parameter)) in
            call.arguments.iter().zip(overload.parameters()).enumerate()
        {
            let input = operation.inference_input(index);
            let expected = substitute_type_in_context(input, &substitutions, Some(&partial));
            let expected = (expected.contains_numeric()
                || !has_unbound_type_parameters(input, &substitutions))
            .then_some(&expected);
            let prior_errors = self.errors.borrow().len();
            let context = parameter.callback().and_then(|relation| {
                if !stable_map_input {
                    return None;
                }
                let (element, result, body, binder) = map_context?;
                let mut candidate = substitutions.clone();
                self.callback_shape(argument)?
                    .infer_operation(relation, &mut candidate)
                    .ok()?;
                let element = candidate.remove(element)?;
                (self.concrete_map_type(&element, 1)
                    && (!substitutions.contains_key(result)
                        || element.contains_numeric()
                        || substitutions[result].contains_numeric()))
                .then_some((body, binder, element, result))
            });
            let actual = if let Some((body, binder, element, result)) = context {
                let expected = substitutions.get(result).cloned();
                let actual = self.check_callback_body(
                    body,
                    std::iter::once((binder, element)),
                    expected.as_ref(),
                )?;
                let body_failed = self.errors.borrow().len() != prior_errors;
                if let Some(actual) =
                    actual.filter(|ty| !body_failed && self.concrete_map_type(ty, 2))
                {
                    if let Some(expected) = expected {
                        if !expected.accepts_type(&actual) {
                            self.callback_error(
                                operation,
                                argument.span(),
                                format!("callback result `{actual}` does not fit `{expected}`"),
                            );
                            return Ok(Some(ValueType::Any));
                        }
                    } else {
                        substitutions.insert(result.clone(), actual);
                        inferred_map = true;
                    }
                } else {
                    let span = argument.span();
                    let mut maps = self.inferred_maps.borrow_mut();
                    let nested = maps
                        .range((span.start(), 0)..(span.end(), 0))
                        .copied()
                        .collect::<Vec<_>>();
                    for nested in nested {
                        maps.remove(&nested);
                    }
                    if body_failed {
                        return Ok(Some(ValueType::Any));
                    }
                }
                Some(ValueType::Closure)
            } else if map_context.is_some() && index == 0 {
                let (actual, unstable) = self.observe_map_input(|| {
                    if matches!(argument.kind(), ExpressionKind::GroupedJob(_))
                        && let Some(span) = value_name_span(argument)
                    {
                        let actual = self
                            .value_reference(argument)
                            .and_then(|reference| self.declared_reference_type(reference.target()))
                            .cloned()
                            .or_else(|| self.lexical_value_type(span));
                        if actual.is_some() {
                            return Ok(actual);
                        }
                    }
                    self.operation_argument_type(argument, expected)
                });
                stable_map_input = !unstable;
                actual?
            } else if let Some(relation) = parameter.callback()
                && let ExpressionKind::Closure(closure) = argument.kind()
                && closure.parameters.len() == relation.parameters().len()
                && closure
                    .parameters
                    .iter()
                    .any(|binder| binder.type_annotation.is_none())
                && let Some(body) = self.map_value_body(&closure.body)
                && !has_unbound_type_parameters(relation.result(), &substitutions)
                && relation
                    .parameters()
                    .iter()
                    .all(|ty| !has_unbound_type_parameters(ty, &substitutions))
            {
                let inputs = relation
                    .parameters()
                    .iter()
                    .map(|ty| substitute_type(ty, &substitutions))
                    .collect::<Vec<_>>();
                let result = substitute_type(relation.result(), &substitutions);
                if inputs.iter().any(ValueType::contains_numeric) || result.contains_numeric() {
                    let annotation = closure.result_type.as_ref().and_then(|annotation| {
                        self.types
                            .annotation(self.entry.module(), annotation.span)
                            .map(ResolvedTypeAnnotation::value_type)
                    });
                    let expected = annotation.unwrap_or(&result);
                    let actual = self.check_callback_body(
                        body,
                        closure.parameters.iter().zip(inputs),
                        Some(expected),
                    )?;
                    if let Some(actual) =
                        actual.filter(|ty| *ty != ValueType::Any && !expected.accepts_type(ty))
                    {
                        if let Some(annotation) = &closure.result_type {
                            self.errors
                                .borrow_mut()
                                .push(ModuleTypeError::ResultMismatch {
                                    module: self.entry.module().clone(),
                                    name: "closure".to_owned(),
                                    result_span: closure.body.span(),
                                    expected: expected.clone(),
                                    actual,
                                    annotation_span: annotation.span,
                                });
                        } else {
                            self.callback_error(
                                operation,
                                argument.span(),
                                format!("callback result `{actual}` does not fit `{expected}`"),
                            );
                        }
                        return Ok(Some(ValueType::Any));
                    }
                    Some(ValueType::Closure)
                } else {
                    self.operation_argument_type(argument, expected)?
                }
            } else {
                self.operation_argument_type(argument, expected)?
            };
            if self.needs_argument_context(
                argument,
                actual.as_ref(),
                input,
                &substitutions,
                prior_errors,
            ) {
                deferred_comprehensions.push((index, input));
            }
            if let Some(relation) = parameter.callback() {
                let shape = self.callback_shape(argument);
                if let Some(shape) = &shape {
                    if call.type_arguments.is_empty()
                        && let Err(message) = shape.infer_operation(relation, &mut substitutions)
                    {
                        self.callback_error(operation, argument.span(), message);
                        return Ok(Some(ValueType::Any));
                    }
                } else if let Some(actual) = &actual
                    && !matches!(
                        actual,
                        ValueType::Any | ValueType::Function | ValueType::Closure
                    )
                {
                    self.callback_error(
                        operation,
                        argument.span(),
                        format!("expected function or closure, found `{actual}`"),
                    );
                    return Ok(Some(ValueType::Any));
                }
                callbacks.push((argument.span(), relation, shape));
            } else if call.type_arguments.is_empty()
                && let Some(actual) = actual.as_ref()
                && !unify_type(input, actual, &mut substitutions)
            {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::OperationArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: operation.id().qualified_name(),
                        argument_span: argument.span(),
                        expected: input.clone(),
                        actual: actual.clone(),
                    });
                return Ok(Some(ValueType::Any));
            }
            actuals.push(actual);
        }
        for parameter in operation.type_parameters() {
            if !substitutions.contains_key(parameter) {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::AmbiguousOperationGeneric {
                        module: self.entry.module().clone(),
                        name: operation.id().qualified_name(),
                        parameter: parameter.clone(),
                        call_span,
                    });
                return Ok(Some(ValueType::Any));
            }
        }
        for (index, input) in deferred_comprehensions {
            let expected = substitute_type(input, &substitutions);
            actuals[index] =
                self.operation_argument_type(&call.arguments[index], Some(&expected))?;
        }
        for (span, relation, shape) in callbacks {
            if let Some(shape) = shape {
                if !shape.generics.is_empty()
                    && !self
                        .control
                        .charge(AnalysisLimitKind::GenericInstantiations, 1)
                {
                    return Ok(None);
                }
                if let Err(message) =
                    shape.instantiate(relation, &substitutions, |actual, constraint| {
                        self.type_satisfies_constraint(actual, constraint)
                    })
                {
                    self.callback_error(operation, span, message);
                    return Ok(Some(ValueType::Any));
                }
            }
        }
        for name in operation.type_parameters() {
            for constraint in operation.type_parameter_constraints(name) {
                if !self.type_satisfies_constraint(&substitutions[name], *constraint) {
                    self.callback_error(
                        operation,
                        call_span,
                        format!(
                            "type `{}` fails Ordered constraint for `{name}`",
                            substitutions[name]
                        ),
                    );
                    return Ok(Some(ValueType::Any));
                }
            }
        }
        for (index, ((argument, parameter), actual)) in call
            .arguments
            .iter()
            .zip(overload.parameters())
            .zip(actuals.iter().cloned())
            .enumerate()
        {
            if parameter.callback().is_some() {
                continue;
            }
            let input = operation.inference_input(index);
            if let Some(actual) = actual
                && actual != ValueType::Any
            {
                let expected = substitute_type(input, &substitutions);
                if !expected.accepts_type(&actual) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::OperationArgumentMismatch {
                            module: self.entry.module().clone(),
                            name: operation.id().qualified_name(),
                            argument_span: argument.span(),
                            expected,
                            actual,
                        });
                    return Ok(Some(ValueType::Any));
                }
            }
        }
        self.operation_types.borrow_mut().insert(
            call_span.start(),
            operation
                .type_parameters()
                .iter()
                .map(|parameter| substitutions[parameter].clone())
                .collect(),
        );
        let result = self.operation_tuple_result(operation, call, &actuals, &substitutions);
        if inferred_map {
            let key = (call_span.start(), call_span.end());
            self.inferred_maps.borrow_mut().insert(key);
            self.expression_types
                .borrow_mut()
                .results
                .insert(key, result.clone());
        }
        Ok(Some(result))
    }

    fn concrete_map_type(&self, ty: &ValueType, depth: u64) -> bool {
        if self.control.is_cancelled() || !self.control.observe(AnalysisLimitKind::TypeDepth, depth)
        {
            return false;
        }
        match ty {
            ValueType::Any
            | ValueType::Unknown
            | ValueType::EmptyList
            | ValueType::TypeParameter(_) => false,
            ValueType::List(element) => self.concrete_map_type(element, depth + 1),
            ValueType::Nominal { arguments, .. } | ValueType::Tuple(arguments) => arguments
                .iter()
                .all(|argument| self.concrete_map_type(argument, depth + 1)),
            _ => true,
        }
    }

    fn map_value_body<'b>(&self, mut chain: &'b ConditionalChain) -> Option<&'b StageKind> {
        loop {
            let stage = single_stage(chain)?.kind();
            if let StageKind::Expression(expression) = stage {
                if let ExpressionKind::GroupedJob(inner) = expression.kind() {
                    chain = inner;
                    continue;
                }
                return Some(stage);
            }
            let name = bare_stage_name(stage)?;
            return (self.names.reference(self.entry.module(), name).is_some()
                || self
                    .outer_scope
                    .and_then(InteractiveScope::scope)
                    .is_some_and(|scope| scope.get(self.text(name)).is_some()))
            .then_some(stage);
        }
    }

    fn check_callback_body<'b>(
        &self,
        body: &StageKind,
        binders: impl Iterator<Item = (&'b opaal_syntax::Parameter, ValueType)>,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let mut inferred = Vec::new();
        for (binder, value_type) in binders {
            if binder.type_annotation.is_none() {
                self.infer_pattern_bindings(&binder.pattern, &value_type);
                collect_pattern_identifiers(&binder.pattern, &mut inferred, None);
            }
        }
        let previous = self.in_map_body.replace(true);
        let result = match body {
            StageKind::Expression(expression) => {
                self.expression_with_expected(expression, expected)
            }
            stage => Ok(bare_stage_name(stage).and_then(|span| self.lexical_value_type(span))),
        };
        self.in_map_body.set(previous);
        for identifier in inferred {
            self.inferred_bindings
                .borrow_mut()
                .remove(&(self.entry.module().clone(), identifier.span().start()));
        }
        result
    }

    fn operation_tuple_result(
        &self,
        operation: &OperationDescriptor,
        call: &opaal_syntax::CallExpression,
        actuals: &[Option<ValueType>],
        substitutions: &BTreeMap<String, ValueType>,
    ) -> ValueType {
        let arguments = actuals
            .iter()
            .map(|actual| actual.clone().map(OperationInputType::Value))
            .collect::<Vec<_>>();
        match operation.resolve_call(&arguments, substitutions) {
            Ok(candidates) => OperationDescriptor::call_result(&candidates, substitutions),
            Err((index, OperationInputType::Value(expected))) => {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::OperationArgumentMismatch {
                        module: self.entry.module().clone(),
                        name: operation.id().qualified_name(),
                        argument_span: call.arguments[index].span(),
                        expected,
                        actual: actuals[index].clone().unwrap_or(ValueType::Any),
                    });
                ValueType::Any
            }
            Err(_) => unreachable!("ordinary calls have value carriers"),
        }
    }

    fn slice_type(
        &self,
        slice: &opaal_syntax::SliceExpression,
        expected: Option<&ValueType>,
        span: Span,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let expected = slice_target_expectation(&slice.target, expected);
        let target = self.slice_operand_type(&slice.target, expected)?;
        let result = match target {
            Some(ty @ (ValueType::List(_) | ValueType::String | ValueType::Any)) => Some(ty),
            Some(ValueType::Unknown | ValueType::EmptyList) => None,
            Some(actual) => {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::SliceTargetMismatch {
                        module: self.entry.module().clone(),
                        span: slice.target.span(),
                        actual,
                    });
                None
            }
            None if direct_empty_list(&slice.target) => expected.cloned(),
            None => None,
        };
        for endpoint in [&slice.start, &slice.end] {
            if let Some(actual) = self.slice_operand_type(endpoint, None)?
                && !matches!(
                    actual,
                    ValueType::Int | ValueType::Number | ValueType::Any | ValueType::Unknown
                )
            {
                self.errors
                    .borrow_mut()
                    .push(ModuleTypeError::SliceEndpointMismatch {
                        module: self.entry.module().clone(),
                        span: endpoint.span(),
                        actual,
                    });
            }
        }
        if let Some(ty) = &result {
            self.expression_types
                .borrow_mut()
                .results
                .insert((span.start(), span.end()), ty.clone());
        }
        Ok(result)
    }

    fn slice_operand_type(
        &self,
        operand: &Expression,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let prior_map_input = self.unstable_map_input.get();
        let result = self.observe_inference(|| self.slice_operand_evidence(operand, expected));
        self.unstable_map_input.set(prior_map_input);
        let (actual, unstable, unstable_for_map) = result?;
        // A reassigned operand needs a runtime check. Endpoint types do not affect the result type.
        Ok(actual.filter(|_| !unstable && !unstable_for_map))
    }

    fn slice_operand_evidence(
        &self,
        mut operand: &Expression,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        while let ExpressionKind::GroupedJob(chain) = operand.kind()
            && let Some(inner) = single_value_expression(chain)
        {
            operand = inner;
        }
        let name = value_name_span(operand);
        if let Some(reference) = self
            .names
            .reference(self.entry.module(), name.unwrap_or(operand.span()))
        {
            return Ok(self
                .declared_reference_type(reference.target())
                .cloned()
                .or_else(|| self.reference_type(reference.target())));
        }
        if let Some(name) = name {
            // A short slice must never infer its type by walking the live receiver.
            return Ok(self.outer_value_type_with_observation(name, false));
        }
        self.operation_argument_type(operand, expected)
    }

    /// Operation inference respects declared dynamic types even when a literal
    /// initializer supplies a more specific type for other source analyses.
    fn operation_argument_type(
        &self,
        expression: &Expression,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(None);
        }
        match expression.kind() {
            ExpressionKind::Name(_) => {
                let declared = self
                    .names
                    .reference(self.entry.module(), expression.span())
                    .and_then(|reference| match reference.target() {
                        ModuleReferenceTarget::Local {
                            module,
                            declaration_span,
                        } => self.types.binding_type(module, *declaration_span),
                        ModuleReferenceTarget::Imported {
                            target_module,
                            declaration_span,
                            ..
                        } => self.types.binding_type(target_module, *declaration_span),
                        _ => None,
                    });
                if let Some(declared) = declared {
                    return Ok(Some(declared.clone()));
                }
            }
            ExpressionKind::Tuple(tuple) => {
                return self.tuple_literal_type(&tuple.elements, expected, expression.span(), true);
            }
            ExpressionKind::List(elements) => {
                return self.list_literal_type(elements, expected, true);
            }
            ExpressionKind::Index(index) => {
                let target = self.operation_argument_type(&index.target, None)?;
                let position = self.expression(&index.index)?;
                if position == Some(ValueType::Float) {
                    self.operation_operand_mismatch(
                        "[]",
                        index.index.span(),
                        ValueType::Int,
                        ValueType::Float,
                    );
                }
                let result = match (target, position) {
                    (Some(ValueType::List(element)), Some(ValueType::Int | ValueType::Number)) => {
                        Some(*element)
                    }
                    (Some(ValueType::String), Some(ValueType::Int | ValueType::Number)) => {
                        Some(ValueType::String)
                    }
                    _ => None,
                };
                if let Some(value_type) = &result {
                    self.retain_number_evidence(expression.span(), value_type);
                }
                return Ok(result);
            }
            ExpressionKind::GroupedJob(chain) => {
                if self.in_comprehension.get()
                    && let Some(declared) = self
                        .value_reference(expression)
                        .and_then(|reference| self.declared_reference_type(reference.target()))
                {
                    return Ok(Some(declared.clone()));
                }
                if let Some(inner) = single_value_expression(chain) {
                    return self.operation_argument_type(inner, expected);
                }
            }
            _ => {}
        }
        self.expression_with_expected(expression, expected)
    }

    fn tuple_literal_type(
        &self,
        elements: &[Expression],
        expected: Option<&ValueType>,
        expected_span: Span,
        operation_argument: bool,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let expected = match expected {
            Some(ValueType::Tuple(types)) if types.len() == elements.len() => types.as_slice(),
            _ => &[],
        };
        let mut types = Vec::with_capacity(elements.len());
        for (index, element) in elements.iter().enumerate() {
            if self.control.is_cancelled() {
                return Ok(None);
            }
            let expected = expected.get(index);
            let actual = if operation_argument {
                self.operation_argument_type(element, expected)?
            } else if let Some(declared) = self
                .value_reference(element)
                .and_then(|reference| self.declared_reference_type(reference.target()))
            {
                Some(declared.clone())
            } else {
                self.expression_with_expected_at(element, expected, expected_span)?
            };
            types.push(actual.unwrap_or_else(|| {
                if direct_empty_list(element) {
                    expected
                        .filter(|ty| matches!(ty, ValueType::List(_)))
                        .filter(|ty| !has_unbound_type_parameters(ty, &BTreeMap::new()))
                        .cloned()
                        .unwrap_or(ValueType::EmptyList)
                } else {
                    ValueType::Unknown
                }
            }));
        }
        Ok(Some(ValueType::Tuple(types)))
    }

    fn list_literal_type(
        &self,
        items: &[ListItem],
        expected: Option<&ValueType>,
        operation: bool,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        let expected_element = match expected {
            Some(ValueType::List(element)) => Some(element.as_ref()),
            _ => None,
        };
        let numeric_element = expected_element.filter(|ty| {
            ty.contains_numeric()
                && !ty.has_incomplete_tuple_evidence()
                && !has_unbound_type_parameters(ty, &BTreeMap::new())
        });
        let mut element_type = None;
        let mut homogeneous = true;
        for item in items {
            if self.control.is_cancelled() {
                return Ok(None);
            }
            let operand = item.expression();
            let current = match item {
                ListItem::Element(_) if operation => {
                    self.operation_argument_type(operand, expected_element)?
                }
                ListItem::Element(_) => self.expression_with_expected(operand, expected_element)?,
                ListItem::Spread { .. } => {
                    match self.operation_argument_type(operand, expected)? {
                        Some(ValueType::List(element)) => Some(*element),
                        Some(ValueType::Any) => None,
                        Some(actual) => {
                            self.errors.borrow_mut().push(
                                ModuleTypeError::ListSpreadValueMismatch {
                                    module: self.entry.module().clone(),
                                    span: operand.span(),
                                    actual,
                                },
                            );
                            None
                        }
                        None if empty_list_literal(operand, self.control) => continue,
                        None => None,
                    }
                }
            };
            if let Some(expected) = numeric_element {
                if let Some(actual) = current.as_ref()
                    && actual != &ValueType::Any
                    && !expected.accepts_type(actual)
                {
                    self.operation_operand_mismatch(
                        "list literal",
                        tuple_mismatch_span(operand, Some(expected), Some(actual)),
                        expected.clone(),
                        actual.clone(),
                    );
                }
                continue;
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
        Ok(if numeric_element.is_some() {
            expected.cloned()
        } else if homogeneous {
            element_type.map(|element| ValueType::List(Box::new(element)))
        } else {
            None
        })
    }

    fn callback_error(
        &self,
        operation: &OperationDescriptor,
        argument_span: Span,
        message: String,
    ) {
        self.errors
            .borrow_mut()
            .push(ModuleTypeError::OperationCallbackMismatch {
                module: self.entry.module().clone(),
                name: operation.id().qualified_name(),
                argument_span,
                message,
            });
    }

    fn callback_shape(&self, expression: &Expression) -> Option<crate::operation::CallbackShape> {
        use crate::operation::CallbackShape;
        let mut expression = expression;
        let mut owner = self.entry.module();
        let mut visited = BTreeSet::new();
        loop {
            if self.control.is_cancelled() {
                return None;
            }
            let signature = match expression.kind() {
                ExpressionKind::Closure(closure) => {
                    let resolve = |annotation: Option<&opaal_syntax::TypeReference>| {
                        annotation
                            .and_then(|annotation| self.types.annotation(owner, annotation.span))
                            .map_or(ValueType::Any, |annotation| annotation.value_type().clone())
                    };
                    return Some(CallbackShape {
                        action: false,
                        generics: Vec::new(),
                        parameters: closure
                            .parameters
                            .iter()
                            .map(|parameter| resolve(parameter.type_annotation.as_ref()))
                            .collect(),
                        result: resolve(closure.result_type.as_ref()),
                    });
                }
                ExpressionKind::GroupedJob(chain)
                    if let Some(inner) = single_value_expression(chain) =>
                {
                    expression = inner;
                    continue;
                }
                ExpressionKind::Qualified(_)
                | ExpressionKind::Name(_)
                | ExpressionKind::GroupedJob(_) => {
                    let span = value_name_span(expression).unwrap_or(expression.span());
                    let Some(reference) = self.names.reference(owner, span) else {
                        let scope = self.outer_scope.and_then(InteractiveScope::scope)?;
                        let name = self.text(span);
                        return (scope.mutability(name)
                            == Some(crate::BindingMutability::Immutable)
                            && scope.value_type(name).is_none())
                        .then(|| crate::eval::retained_callback_shape(scope.get(name)?))
                        .flatten();
                    };
                    let (module, span) = match reference.target() {
                        ModuleReferenceTarget::Local {
                            module,
                            declaration_span,
                        } => (module, *declaration_span),
                        ModuleReferenceTarget::Imported {
                            target_module,
                            declaration_span,
                            ..
                        } => (target_module, *declaration_span),
                        _ => return None,
                    };
                    if let Some(shape) = self
                        .callback_bindings
                        .borrow()
                        .get(&(module.clone(), span.start()))
                    {
                        return Some(shape.clone());
                    }
                    if let Some(signature) = self.types.function(module, span) {
                        signature
                    } else {
                        if !visited.insert((module.clone(), span.start())) {
                            return None;
                        }
                        let declaration =
                            self.sources.script(module)?.statements().iter().find_map(
                                |statement| {
                                    if self.control.is_cancelled() {
                                        return None;
                                    }
                                    match statement.kind() {
                                        StatementKind::Declaration(declaration)
                                            if !declaration.mutable
                                                && matches!(
                                                    declaration.pattern,
                                                    Pattern::Binding(_)
                                                )
                                                && declaration.name.span() == span =>
                                        {
                                            Some(declaration)
                                        }
                                        _ => None,
                                    }
                                },
                            )?;
                        owner = module;
                        expression = &declaration.value;
                        continue;
                    }
                }
                _ => return None,
            };
            return Some(CallbackShape {
                action: signature.kind() == CallableKind::Action,
                generics: signature.type_parameters().to_vec(),
                parameters: signature
                    .parameters()
                    .iter()
                    .map(|parameter| parameter.value_type().clone())
                    .collect(),
                result: signature.result().clone(),
            });
        }
    }

    fn nominal_for_qualified_prefix(
        &self,
        constructor: &opaal_syntax::QualifiedName,
    ) -> Option<&NominalType> {
        let (_, type_path) = constructor.segments.split_last()?;
        let (type_name, modules) = type_path.split_last()?;
        let owner = if modules.is_empty() {
            self.entry.module()
        } else {
            let modules = modules
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>();
            self.aliases.resolve(self.entry.module(), &modules)?
        };
        let type_name = self.text(type_name.span());
        if !modules.is_empty() && self.names.export(owner, type_name).is_none() {
            return None;
        }
        let (owner, type_name) = self
            .aliases
            .selected_entity(owner, type_name)
            .unwrap_or((owner, type_name));
        self.types.nominal(owner, type_name)
    }

    fn type_satisfies_constraint(
        &self,
        value_type: &ValueType,
        constraint: TypeConstraint,
    ) -> bool {
        self.type_satisfies_constraint_inner(value_type, constraint, &mut BTreeSet::new())
    }

    fn validate_nominal_constraints(
        &self,
        nominal: &NominalType,
        arguments: &[ValueType],
        span: Span,
    ) -> bool {
        let mut valid = true;
        for (parameter, actual) in nominal.type_parameters().iter().zip(arguments) {
            for constraint in parameter.constraints() {
                if !self.type_satisfies_constraint(actual, *constraint) {
                    self.errors
                        .borrow_mut()
                        .push(ModuleTypeError::UnsatisfiedConstraint {
                            module: self.entry.module().clone(),
                            name: nominal.id().name().to_owned(),
                            parameter: parameter.name().to_owned(),
                            constraint: *constraint,
                            actual: actual.clone(),
                            call_span: span,
                            parameter_span: parameter.span(),
                        });
                    valid = false;
                }
            }
        }
        valid
    }

    fn type_satisfies_constraint_inner(
        &self,
        value_type: &ValueType,
        constraint: TypeConstraint,
        visiting: &mut BTreeSet<NominalTypeId>,
    ) -> bool {
        match constraint {
            TypeConstraint::Equal => match value_type {
                ValueType::Any | ValueType::Function | ValueType::Closure => false,
                ValueType::TypeParameter(name) => {
                    self.type_parameter_satisfies_constraint(name, constraint)
                }
                ValueType::Tuple(types) => types
                    .iter()
                    .all(|ty| self.type_satisfies_constraint_inner(ty, constraint, visiting)),
                ValueType::List(element) => {
                    self.type_satisfies_constraint_inner(element, constraint, visiting)
                }
                ValueType::Nominal { id, arguments } => {
                    if is_opaque_operational_nominal(id) {
                        return false;
                    }
                    if !arguments.iter().all(|argument| {
                        self.type_satisfies_constraint_inner(argument, constraint, visiting)
                    }) {
                        return false;
                    }
                    if !visiting.insert(id.as_ref().clone()) {
                        return true;
                    }
                    let result = self
                        .types
                        .nominal(id.module(), id.name())
                        .filter(|nominal| nominal.type_parameters().len() == arguments.len())
                        .is_some_and(|nominal| {
                            let substitutions = nominal
                                .type_parameters()
                                .iter()
                                .zip(arguments)
                                .map(|(parameter, argument)| {
                                    (parameter.name().to_owned(), argument.clone())
                                })
                                .collect::<BTreeMap<_, _>>();
                            nominal.fields().iter().all(|field| {
                                self.type_satisfies_constraint_inner(
                                    &substitute_type(field.value_type(), &substitutions),
                                    constraint,
                                    visiting,
                                )
                            }) && nominal.variants().iter().all(|variant| {
                                variant.payload().iter().all(|payload| {
                                    self.type_satisfies_constraint_inner(
                                        &substitute_type(payload, &substitutions),
                                        constraint,
                                        visiting,
                                    )
                                })
                            })
                        });
                    visiting.remove(id.as_ref());
                    result
                }
                _ => true,
            },
            TypeConstraint::Ordered => match value_type {
                ValueType::Int
                | ValueType::Float
                | ValueType::Number
                | ValueType::String
                | ValueType::Bytes
                | ValueType::Path
                | ValueType::Duration
                | ValueType::ByteSize => true,
                ValueType::List(element) => {
                    self.type_satisfies_constraint_inner(element, constraint, visiting)
                }
                ValueType::TypeParameter(name) => {
                    self.type_parameter_satisfies_constraint(name, constraint)
                }
                _ => false,
            },
        }
    }

    fn type_parameter_satisfies_constraint(&self, name: &str, constraint: TypeConstraint) -> bool {
        self.type_parameter_scopes
            .borrow()
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .is_some_and(|constraints| {
                constraints.contains(&constraint)
                    || (constraint == TypeConstraint::Equal
                        && constraints.contains(&TypeConstraint::Ordered))
            })
    }

    fn validate_intrinsic_call(
        &self,
        intrinsic: ExpressionIntrinsic,
        call_span: Span,
        call: &opaal_syntax::CallExpression,
        argument_types: &[Option<ValueType>],
    ) -> ValueType {
        if call.arguments.len() != intrinsic.arity() {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::IntrinsicCallArity {
                    module: self.entry.module().clone(),
                    name: Builtin::Intrinsic(intrinsic).spelling(),
                    call_span,
                    expected: intrinsic.arity(),
                    actual: call.arguments.len(),
                });
            return ValueType::Any;
        }
        let Some(actual) = argument_types[0].as_ref() else {
            return intrinsic.result_type();
        };
        if !intrinsic.accepts_type(actual) {
            self.errors
                .borrow_mut()
                .push(ModuleTypeError::IntrinsicArgumentMismatch {
                    module: self.entry.module().clone(),
                    name: Builtin::Intrinsic(intrinsic).spelling(),
                    argument_span: call.arguments[0].span(),
                    expected: intrinsic.parameter_type_label(),
                    actual: actual.clone(),
                });
            ValueType::Any
        } else {
            intrinsic.result_type()
        }
    }

    fn text(&self, span: Span) -> &str {
        self.entry
            .source()
            .slice(span)
            .expect("parsed syntax spans belong to their module source")
    }

    fn literal(
        &self,
        literal: &opaal_syntax::Literal,
        expected: Option<&ValueType>,
    ) -> Result<Option<ValueType>, Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(None);
        }
        let value_type = match literal.kind() {
            LiteralKind::Null => ValueType::Null,
            LiteralKind::Boolean(_) => ValueType::Bool,
            LiteralKind::Integer | LiteralKind::Float => {
                let span = literal.span();
                let raw = self.text(span);
                let family = NumericLiteral::selected_type(literal.kind(), raw, expected)
                    .expect("numeric literal");
                let key = (span.start(), span.end());
                let prior = self
                    .expression_types
                    .borrow()
                    .numeric_literals
                    .get(&key)
                    .copied();
                if prior.is_some_and(|prior| prior.value_type() == family) {
                    return Ok(Some(family));
                }
                let Ok(checked) = NumericLiteral::construct(raw, &family, &mut || {
                    if self.control.is_cancelled() {
                        Err(())
                    } else {
                        Ok(())
                    }
                }) else {
                    return Ok(None);
                };
                self.expression_types
                    .borrow_mut()
                    .numeric_literals
                    .insert(key, checked);
                family
            }
            LiteralKind::SingleQuoted => ValueType::String,
            LiteralKind::DoubleQuoted(parts) => {
                self.word_parts(parts)?;
                ValueType::String
            }
        };
        Ok(Some(value_type))
    }

    fn word(&self, word: &Word) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.word_parts(word.parts())
    }

    fn word_parts(&self, parts: &[WordPart]) -> Result<(), Box<ModuleTypeError>> {
        for part in parts {
            if self.control.is_cancelled() {
                break;
            }
            self.word_part(part)?;
        }
        Ok(())
    }

    fn word_part(&self, part: &WordPart) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => self.word_parts(parts),
            WordPartKind::Interpolation(expression) => self.expression(expression).map(|_| ()),
            _ => Ok(()),
        }
    }

    fn redirection(&self, redirection: &RedirectionKind) -> Result<(), Box<ModuleTypeError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match redirection {
            RedirectionKind::Input { target, .. } => self.word(target),
            RedirectionKind::File(file) => self.word(&file.target),
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => Ok(()),
        }
    }
}

struct ReferenceResolver<'a> {
    entry: &'a RegisteredModuleSource,
    registry: &'a ModuleNameRegistry,
    aliases: &'a ModuleAliasRegistry,
    scopes: Vec<ReferenceScope>,
    callable_depth: usize,
    references: Vec<ModuleNameReference>,
    visible: Vec<ModuleVisibleBinding>,
    reassigned: BTreeSet<usize>,
    type_changing_assignments: BTreeSet<usize>,
    outer_type_changing_assignments: BTreeSet<String>,
    errors: Vec<ModuleNameError>,
    control: &'a AnalysisControl,
    outer_scope: Option<&'a crate::ScopeStack>,
    conditional_error: Option<Diagnostic>,
    is_root: bool,
    script_arguments: bool,
    commands: Option<&'a CommandRegistry>,
}

struct ReferenceScope {
    bindings: BTreeMap<String, Option<ReferenceBinding>>,
    span: Span,
    alternate_span: Option<Span>,
}

#[derive(Clone)]
struct ReferenceBinding {
    target: ModuleReferenceTarget,
    mutable: bool,
    callable_depth: usize,
}

impl<'a> ReferenceResolver<'a> {
    fn new(
        entry: &'a RegisteredModuleSource,
        registry: &'a ModuleNameRegistry,
        aliases: &'a ModuleAliasRegistry,
        is_root: bool,
        control: &'a AnalysisControl,
    ) -> Self {
        let source_span = entry.script().span();
        let scopes = vec![ReferenceScope {
            bindings: BTreeMap::new(),
            span: source_span,
            alternate_span: None,
        }];
        Self {
            entry,
            registry,
            aliases,
            scopes,
            callable_depth: 0,
            references: Vec::new(),
            visible: Vec::new(),
            reassigned: BTreeSet::new(),
            type_changing_assignments: BTreeSet::new(),
            outer_type_changing_assignments: BTreeSet::new(),
            errors: Vec::new(),
            control,
            outer_scope: None,
            conditional_error: None,
            is_root,
            script_arguments: false,
            commands: None,
        }
    }

    fn resolve_program(mut self, root_arguments: bool, commands: &'a CommandRegistry) -> Self {
        self.script_arguments = self.is_root && root_arguments;
        self.commands = Some(commands);
        self.statements(self.entry.script().statements())
            .expect("accumulating name traversal does not fail fast");
        self
    }

    fn selected_import_target(
        &self,
        local: &str,
        alias_span: Span,
        member_span: Span,
    ) -> Option<ModuleReferenceTarget> {
        if self.aliases.alias(self.entry.module(), local).is_some() {
            return None;
        }
        let (owner, name) = self.aliases.selected_entity(self.entry.module(), local)?;
        let export = self.registry.export(owner, name);
        Some(ModuleReferenceTarget::Imported {
            alias_span,
            target_module: owner.clone(),
            declaration_span: export.map_or(member_span, ModuleExport::declaration_span),
            export_span: export.map_or(member_span, ModuleExport::export_span),
        })
    }

    fn retain_selected_imports(&mut self, inherited: &ModuleAliasRegistry) {
        for selection in inherited.selections(self.entry.module()) {
            if self.control.is_cancelled() {
                break;
            }
            if let Some(target) = self.selected_import_target(
                &selection.name,
                selection.local_span,
                selection.member_span,
            ) {
                self.scopes[0].bindings.insert(
                    selection.name.clone(),
                    Some(ReferenceBinding {
                        target,
                        mutable: false,
                        callable_depth: 0,
                    }),
                );
            }
        }
    }

    fn statements(&mut self, statements: &[Statement]) -> Result<(), Box<ModuleNameError>> {
        for statement in statements {
            if self.control.is_cancelled() {
                break;
            }
            self.statement(statement)?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: &Statement) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match statement.kind() {
            StatementKind::ModuleMemberImport(_) | StatementKind::ModuleImportGroup(_) => {
                for import in statement
                    .kind()
                    .module_imports()
                    .filter_map(opaal_syntax::ModuleImportRef::members)
                {
                    for member in &import.members {
                        if !self.control.charge(AnalysisLimitKind::WorkUnits, 1) {
                            return Ok(());
                        }

                        let local = self.text(member.local.span()).to_owned();
                        let Some(target) = self.selected_import_target(
                            &local,
                            member.local.span(),
                            member.member.span(),
                        ) else {
                            continue;
                        };
                        self.references.push(ModuleNameReference {
                            name: local.clone(),
                            reference_span: member.member.span(),
                            target: target.clone(),
                        });
                        if member.local != member.member {
                            self.references.push(ModuleNameReference {
                                name: local.clone(),
                                reference_span: member.local.span(),
                                target: target.clone(),
                            });
                        }
                        self.scopes.last_mut().unwrap().bindings.insert(
                            local.clone(),
                            Some(ReferenceBinding {
                                target: target.clone(),
                                mutable: false,
                                callable_depth: self.callable_depth,
                            }),
                        );
                        self.visible.push(ModuleVisibleBinding {
                            name: local,
                            target,
                            scope_span: self.entry.script().span(),
                            alternate_span: None,
                            visible_from: statement.span().end(),
                            depth: self.scopes.len() - 1,
                        });
                    }
                }
                Ok(())
            }
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_) => Ok(()),
            StatementKind::Declaration(declaration) => {
                self.expression(&declaration.value)?;
                self.pattern(
                    &declaration.pattern,
                    statement.span().end(),
                    declaration.mutable,
                )
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.assignment_target(
                    assignment.target.name.span(),
                    assignment.target.span,
                    true,
                )?;
                self.expression(&assignment.index)?;
                self.expression(&assignment.value)
            }
            StatementKind::Assignment(assignment) => {
                self.assignment_target(
                    assignment.target.name.span(),
                    assignment.target.span,
                    !is_compound_assignment(assignment),
                )?;
                self.expression(&assignment.value)
            }
            StatementKind::Environment(environment) => match environment {
                opaal_syntax::EnvironmentStatement::Export { value, .. } => self.expression(value),
                opaal_syntax::EnvironmentStatement::Unset { .. } => Ok(()),
            },
            StatementKind::Function(function) => {
                let available = self.ensure_available(function.name.span());
                self.push_scope(function.body.span);
                self.callable_depth += 1;
                self.insert_local(function.name.span(), function.body.span.start(), false);
                self.push_scope(function.body.span);
                let result = (|| {
                    for parameter in &function.parameters {
                        self.pattern(&parameter.pattern, function.body.span.start(), false)?;
                    }
                    self.block(&function.body)
                })();
                self.callable_depth -= 1;
                self.pop_scope();
                self.pop_scope();
                result?;
                if available {
                    self.insert_local(function.name.span(), statement.span().end(), false);
                }
                Ok(())
            }
            StatementKind::Action(action) => self.statement(&Statement::new(
                StatementKind::Function(action.as_function()),
                statement.span(),
            )),
            StatementKind::Task(_) => Ok(()),
            StatementKind::If(statement) => self.if_statement(statement),
            StatementKind::While(statement) => {
                self.chain(&statement.condition)?;
                self.block(&statement.body)
            }
            StatementKind::For(statement) => {
                self.expression(&statement.iterable)?;
                self.push_scope(statement.body.span);
                let result = (|| {
                    let visible_from = statement.body.span.start();
                    if let Some(index) = statement.index {
                        self.declare(index.span(), visible_from, false)?;
                    }
                    self.pattern(&statement.binding, visible_from, false)?;
                    self.statements(&statement.body.statements)
                })();
                self.pop_scope();
                result
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value)?;
                for arm in &statement.arms {
                    self.match_arm(arm)?;
                }
                Ok(())
            }
            StatementKind::Try(statement) => {
                self.block(&statement.try_block)?;
                self.push_scope(statement.catch_block.span);
                let result = (|| {
                    self.declare(
                        statement.catch_binding.span(),
                        statement.catch_block.span.start(),
                        false,
                    )?;
                    self.statements(&statement.catch_block.statements)
                })();
                self.pop_scope();
                result
            }
            StatementKind::Throw(expression) => self.expression(expression),
            StatementKind::Control(control) => match control {
                ControlTransfer::Return(Some(expression)) => self.expression(expression),
                ControlTransfer::Break
                | ControlTransfer::Continue
                | ControlTransfer::Return(None) => Ok(()),
            },
            StatementKind::Job(job) => self.chain(&job.chain),
        }
    }

    fn if_statement(
        &mut self,
        statement: &opaal_syntax::IfStatement,
    ) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.chain(&statement.condition)?;
        self.block(&statement.then_block)?;
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.block(block),
            Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
            None => Ok(()),
        }
    }

    fn match_arm(&mut self, arm: &MatchArm) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.push_scope(arm.span);
        let result = (|| {
            self.pattern(&arm.pattern, arm.span.start(), false)?;
            if let Some(guard) = &arm.guard {
                self.expression(guard)?;
            }
            self.statements(&arm.body.statements)
        })();
        self.pop_scope();
        result
    }

    fn block(&mut self, block: &Block) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.push_scope(block.span);
        let result = self.statements(&block.statements);
        self.pop_scope();
        result
    }

    fn pattern(
        &mut self,
        pattern: &Pattern,
        visible_from: usize,
        mutable: bool,
    ) -> Result<(), Box<ModuleNameError>> {
        self.pattern_with_visibility(pattern, Some(visible_from), mutable)
    }

    fn pattern_with_visibility(
        &mut self,
        pattern: &Pattern,
        visible_from: Option<usize>,
        mutable: bool,
    ) -> Result<(), Box<ModuleNameError>> {
        match pattern {
            Pattern::Binding(identifier) => {
                let span = identifier.span();
                self.declare(span, visible_from.unwrap_or(span.end()), mutable)
            }
            Pattern::Literal(literal) => self.literal(literal),
            Pattern::Wildcard(_) => Ok(()),
            Pattern::Tuple(pattern) => {
                for element in &pattern.elements {
                    self.pattern_with_visibility(element, visible_from, mutable)?;
                }
                Ok(())
            }
            Pattern::List(pattern) => {
                for element in &pattern.elements {
                    self.pattern_with_visibility(element, visible_from, mutable)?;
                }
                if let Some(rest) = pattern.rest {
                    let span = rest.span();
                    self.declare(span, visible_from.unwrap_or(span.end()), mutable)?;
                }
                Ok(())
            }
            Pattern::NominalRecord(pattern) => {
                for field in &pattern.fields {
                    self.pattern_with_visibility(&field.pattern, visible_from, mutable)?;
                }
                Ok(())
            }
            Pattern::Variant(pattern) => {
                for payload in &pattern.payload {
                    self.pattern_with_visibility(payload, visible_from, mutable)?;
                }
                Ok(())
            }
        }
    }

    fn chain(&mut self, chain: &ConditionalChain) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                self.pipeline(pipeline)?;
            }
        }
        Ok(())
    }

    fn pipeline(&mut self, pipeline: &Pipeline) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        for stage in pipeline.stages() {
            match stage.kind() {
                StageKind::Command(command) => {
                    if command.head.kind() == CommandHeadKind::Bare
                        && command.items.is_empty()
                        && let [part] = command.head.word().parts()
                        && matches!(part.kind(), WordPartKind::Bare)
                        && {
                            let name = self.text(part.span());
                            self.visible_target(name).is_some()
                                || (self.commands.is_some_and(|commands| {
                                    matches!(
                                        commands.classify(name),
                                        CommandClassification::Unknown
                                    )
                                }) && Builtin::legacy_value(name, self.is_root).is_some())
                        }
                    {
                        self.variable(part.span(), command.head.span())?;
                    } else {
                        self.word(command.head.word())?;
                    }
                    for item in &command.items {
                        match item.kind() {
                            CommandItemKind::Word(word) => self.word(word)?,
                            CommandItemKind::Spread(expression) => self.expression(expression)?,
                            CommandItemKind::Closure(closure) => self.closure(closure)?,
                            CommandItemKind::Redirection(redirection) => {
                                self.redirection(redirection.kind())?;
                            }
                        }
                    }
                }
                StageKind::Expression(expression)
                    if let Some(message) =
                        Builtin::unknown_stage_message(self.entry.source(), expression) =>
                {
                    self.errors.push(ModuleNameError::Builtin {
                        module: self.entry.module().clone(),
                        reference_span: expression.span(),
                        message,
                        type_arguments: None,
                    });
                }
                StageKind::Expression(expression) => self.expression(expression)?,
            }
        }
        Ok(())
    }

    fn expression(&mut self, expression: &Expression) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal),
            ExpressionKind::Name(reference) => self.variable(reference.name.span(), reference.span),
            ExpressionKind::Builtin(_) => {
                self.builtin(expression, false);
                Ok(())
            }
            ExpressionKind::Qualified(name) => self.qualified(name),
            ExpressionKind::Tuple(tuple) => {
                for element in &tuple.elements {
                    self.expression(element)?;
                }
                Ok(())
            }
            ExpressionKind::List(elements) => {
                for element in elements {
                    self.expression(element.expression())?;
                }
                Ok(())
            }
            ExpressionKind::ListComprehension(comprehension) => {
                let prior_errors = self.errors.len();
                self.expression(&comprehension.iterable)?;
                let visible = comprehension.projection.span();
                self.push_scope(visible);
                self.scopes.last_mut().unwrap().alternate_span =
                    comprehension.filter.as_ref().map(|(_, guard)| guard.span());
                let result = (|| {
                    if let Some(index) = comprehension.index {
                        self.declare(index.span(), visible.start(), false)?;
                    }
                    self.pattern(&comprehension.binding, visible.start(), false)?;
                    if let Some((_, guard)) = &comprehension.filter {
                        self.expression(guard)?;
                    }
                    self.expression(&comprehension.projection)
                })();
                self.pop_scope();
                if self.outer_scope.is_some() && self.conditional_error.is_none() {
                    self.conditional_error = self
                        .errors
                        .get(prior_errors)
                        .map(ModuleNameError::diagnostic);
                }
                result
            }
            ExpressionKind::Record(entries) => {
                for entry in entries {
                    match &entry.key {
                        RecordKey::Identifier(key) => {
                            self.record_field_value(key.span(), &entry.value)?
                        }
                        RecordKey::DoubleQuoted(part) => {
                            self.word_part(part)?;
                            self.expression(&entry.value)?;
                        }
                        RecordKey::SingleQuoted(_) => self.expression(&entry.value)?,
                    }
                }
                Ok(())
            }
            ExpressionKind::NominalRecord(record) => {
                for field in &record.fields {
                    self.record_field_value(field.name.span(), &field.value)?;
                }
                Ok(())
            }
            ExpressionKind::Closure(closure) => self.closure(closure),
            ExpressionKind::GroupedJob(chain) => self.chain(chain),
            ExpressionKind::If(branch) => {
                let prior_errors = self.errors.len();
                for arm in &branch.arms {
                    self.chain(&arm.condition)?;
                    self.expression(&arm.value)?;
                }
                self.expression(&branch.fallback)?;
                if self.outer_scope.is_some() && self.conditional_error.is_none() {
                    self.conditional_error = self
                        .errors
                        .get(prior_errors)
                        .map(ModuleNameError::diagnostic);
                }
                Ok(())
            }
            ExpressionKind::Match(selection) => {
                let prior_errors = self.errors.len();
                self.expression(&selection.subject)?;
                for arm in &selection.arms {
                    self.push_scope(arm.span);
                    let result = (|| {
                        self.pattern_with_visibility(&arm.pattern, None, false)?;
                        if let Some(guard) = &arm.guard {
                            self.expression(guard)?;
                        }
                        self.expression(&arm.value)
                    })();
                    self.pop_scope();
                    result?;
                }
                if self.outer_scope.is_some() && self.conditional_error.is_none() {
                    self.conditional_error = self
                        .errors
                        .get(prior_errors)
                        .map(ModuleNameError::diagnostic);
                }
                Ok(())
            }
            ExpressionKind::Call(call) => {
                match (
                    Builtin::intrinsic_type_arguments(self.entry.source(), call),
                    call.callee.kind(),
                ) {
                    (Some(reference_span), _) => self.errors.push(ModuleNameError::Builtin {
                        module: self.entry.module().clone(),
                        reference_span,
                        message: Builtin::TYPE_ARGUMENT_ERROR.to_owned(),
                        type_arguments: None,
                    }),
                    (None, ExpressionKind::Builtin(_)) => self.builtin(&call.callee, true),
                    (None, ExpressionKind::Name(reference)) => {
                        let name = self.text(reference.name.span());
                        if self.visible_target(name).is_none()
                            && !self
                                .outer_scope
                                .is_some_and(|scope| scope.get(name).is_some())
                            && let Some(intrinsic) = ExpressionIntrinsic::legacy_lookup(name)
                        {
                            let type_arguments = call
                                .type_arguments
                                .first()
                                .zip(call.type_arguments.last())
                                .map(|(first, last)| {
                                    self.entry
                                        .source()
                                        .span(first.span.start()..last.span.end())
                                        .expect("type arguments have valid source spans")
                                });
                            self.legacy_builtin(
                                Builtin::Intrinsic(intrinsic),
                                reference.name.span(),
                                type_arguments,
                                false,
                            );
                        } else {
                            self.variable(reference.name.span(), call.callee.span())?;
                        }
                    }
                    _ => self.expression(&call.callee)?,
                }
                for argument in &call.arguments {
                    self.expression(argument)?;
                }
                Ok(())
            }
            ExpressionKind::Index(index) => {
                self.expression(&index.target)?;
                self.expression(&index.index)
            }
            ExpressionKind::Slice(slice) => slice
                .operands()
                .try_for_each(|operand| self.expression(operand)),
            ExpressionKind::Member(member) => self.expression(&member.target),
            ExpressionKind::Unary(unary) => self.expression(&unary.operand),
            ExpressionKind::Binary(binary) => {
                self.expression(&binary.left)?;
                self.expression(&binary.right)
            }
        }
    }

    fn closure(&mut self, closure: &Closure) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.push_scope(closure.span);
        self.callable_depth += 1;
        let result = (|| {
            for parameter in &closure.parameters {
                self.pattern(&parameter.pattern, closure.body.span().start(), false)?;
            }
            self.chain(&closure.body)
        })();
        self.callable_depth -= 1;
        self.pop_scope();
        result
    }

    fn literal(&mut self, literal: &opaal_syntax::Literal) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
            self.word_parts(parts)?;
        }
        Ok(())
    }

    fn word(&mut self, word: &Word) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        self.word_parts(word.parts())
    }

    fn word_parts(&mut self, parts: &[WordPart]) -> Result<(), Box<ModuleNameError>> {
        for part in parts {
            if self.control.is_cancelled() {
                break;
            }
            self.word_part(part)?;
        }
        Ok(())
    }

    fn word_part(&mut self, part: &WordPart) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => self.word_parts(parts),
            WordPartKind::Interpolation(expression) => self.expression(expression),
            WordPartKind::Bare
            | WordPartKind::BareEscape
            | WordPartKind::SingleQuoted
            | WordPartKind::DoubleText
            | WordPartKind::DoubleEscape
            | WordPartKind::EscapedBrace => Ok(()),
        }
    }

    fn redirection(&mut self, redirection: &RedirectionKind) -> Result<(), Box<ModuleNameError>> {
        if self.control.is_cancelled() {
            return Ok(());
        }
        match redirection {
            RedirectionKind::Input { target, .. } => self.word(target),
            RedirectionKind::File(file) => self.word(&file.target),
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => Ok(()),
        }
    }

    fn variable(
        &mut self,
        name_span: Span,
        reference_span: Span,
    ) -> Result<(), Box<ModuleNameError>> {
        self.variable_read(name_span, reference_span, false)
    }

    fn variable_read(
        &mut self,
        name_span: Span,
        reference_span: Span,
        shorthand: bool,
    ) -> Result<(), Box<ModuleNameError>> {
        let name = self.text(name_span).to_owned();
        let Some(target) = self.visible_target(&name) else {
            if self
                .outer_scope
                .is_some_and(|scope| scope.get(&name).is_some())
            {
                return Ok(());
            }
            if let Some(builtin) = Builtin::legacy_value(&name, self.is_root) {
                self.legacy_builtin(builtin, name_span, None, shorthand);
                return Ok(());
            }
            self.errors.push(ModuleNameError::UnknownReference {
                module: self.entry.module().clone(),
                name,
                reference_span,
            });
            return Ok(());
        };
        let Some(binding) = target else {
            return Ok(());
        };
        self.references.push(ModuleNameReference {
            name,
            reference_span,
            target: binding.target,
        });
        Ok(())
    }

    fn builtin(&mut self, expression: &Expression, called: bool) {
        if let Err(message) = Builtin::resolve_use(
            self.entry.source(),
            expression,
            called,
            self.script_arguments,
        ) {
            self.errors.push(ModuleNameError::Builtin {
                module: self.entry.module().clone(),
                reference_span: expression.span(),
                message,
                type_arguments: None,
            });
        }
    }

    fn legacy_builtin(
        &mut self,
        builtin: Builtin,
        reference_span: Span,
        type_arguments: Option<Span>,
        shorthand: bool,
    ) {
        let message = if builtin == Builtin::Args && !self.script_arguments {
            "script arguments are unavailable here. Use typed inputs for project tasks".to_owned()
        } else {
            builtin.legacy_message(
                self.text(reference_span),
                type_arguments.is_some(),
                shorthand,
            )
        };
        self.errors.push(ModuleNameError::Builtin {
            module: self.entry.module().clone(),
            reference_span,
            message,
            type_arguments,
        });
    }

    fn record_field_value(
        &mut self,
        field: Span,
        value: &Expression,
    ) -> Result<(), Box<ModuleNameError>> {
        if field == value.span() && matches!(value.kind(), ExpressionKind::Name(_)) {
            return self.variable_read(field, field, true);
        }
        self.expression(value)
    }

    fn qualified(
        &mut self,
        qualified: &opaal_syntax::QualifiedName,
    ) -> Result<(), Box<ModuleNameError>> {
        let Some((terminal, module_segments)) = qualified.segments.split_last() else {
            return Ok(());
        };
        if module_segments.is_empty() {
            return Ok(());
        }
        let modules = module_segments
            .iter()
            .map(|segment| self.text(segment.span()))
            .collect::<Vec<_>>();
        let Some(owner) = self.aliases.resolve(self.entry.module(), &modules) else {
            return Ok(());
        };
        let name = self.text(terminal.span()).to_owned();
        let Some(export) = self.registry.export(owner, &name) else {
            return Ok(());
        };
        let Some(alias) = self.aliases.alias(self.entry.module(), modules[0]) else {
            return Ok(());
        };
        self.references.push(ModuleNameReference {
            name: qualified
                .segments
                .iter()
                .map(|segment| self.text(segment.span()))
                .collect::<Vec<_>>()
                .join("::"),
            reference_span: qualified.span,
            target: ModuleReferenceTarget::Imported {
                alias_span: alias.declaration_span(),
                target_module: export.target_module().clone(),
                declaration_span: export.declaration_span(),
                export_span: export.export_span(),
            },
        });
        Ok(())
    }

    fn assignment_target(
        &mut self,
        name_span: Span,
        reference_span: Span,
        type_changing: bool,
    ) -> Result<(), Box<ModuleNameError>> {
        let name = self.text(name_span).to_owned();
        let Some(binding) = self.visible_target(&name) else {
            if type_changing {
                self.outer_type_changing_assignments.insert(name.clone());
            }
            if let Some(builtin) = Builtin::legacy_value(&name, self.is_root) {
                self.errors.push(ModuleNameError::Builtin {
                    module: self.entry.module().clone(),
                    reference_span: name_span,
                    message: builtin.legacy_assignment_message(),
                    type_arguments: None,
                });
                return Ok(());
            }
            self.errors.push(ModuleNameError::UnknownReference {
                module: self.entry.module().clone(),
                name,
                reference_span,
            });
            return Ok(());
        };
        let Some(binding) = binding else {
            return Ok(());
        };
        self.references.push(ModuleNameReference {
            name: name.clone(),
            reference_span,
            target: binding.target.clone(),
        });
        let failure = match &binding.target {
            ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => {
                Some(ModuleNameError::ImmutableAssignment {
                    module: self.entry.module().clone(),
                    name,
                    assignment_span: reference_span,
                    declaration_span: None,
                })
            }
            ModuleReferenceTarget::Imported { alias_span, .. } => {
                Some(ModuleNameError::ImmutableAssignment {
                    module: self.entry.module().clone(),
                    name,
                    assignment_span: reference_span,
                    declaration_span: Some(*alias_span),
                })
            }
            ModuleReferenceTarget::Local {
                declaration_span, ..
            } if binding.callable_depth < self.callable_depth => {
                Some(ModuleNameError::CapturedAssignment {
                    module: self.entry.module().clone(),
                    name,
                    assignment_span: reference_span,
                    declaration_span: *declaration_span,
                })
            }
            ModuleReferenceTarget::Local {
                declaration_span, ..
            } if !binding.mutable => Some(ModuleNameError::ImmutableAssignment {
                module: self.entry.module().clone(),
                name,
                assignment_span: reference_span,
                declaration_span: Some(*declaration_span),
            }),
            ModuleReferenceTarget::Local {
                declaration_span, ..
            } => {
                self.reassigned.insert(declaration_span.start());
                if type_changing {
                    self.type_changing_assignments
                        .insert(declaration_span.start());
                }
                None
            }
        };
        if let Some(failure) = failure {
            self.errors.push(failure);
        }
        Ok(())
    }

    fn visible_target(&self, name: &str) -> Option<Option<ReferenceBinding>> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.bindings.get(name))
            .cloned()
    }

    fn ensure_available(&mut self, declaration_span: Span) -> bool {
        let name = self.text(declaration_span).to_owned();
        let scope = self
            .scopes
            .last()
            .expect("reference resolution always retains a root scope");
        if let Some(Some(first)) = scope.bindings.get(&name) {
            self.errors.push(ModuleNameError::DuplicateBinding {
                module: self.entry.module().clone(),
                name,
                first_span: binding_span(&first.target),
                duplicate_span: declaration_span,
            });
            return false;
        }
        true
    }

    fn declare(
        &mut self,
        declaration_span: Span,
        visible_from: usize,
        mutable: bool,
    ) -> Result<(), Box<ModuleNameError>> {
        if self.ensure_available(declaration_span) {
            self.insert_local(declaration_span, visible_from, mutable);
        }
        Ok(())
    }

    fn insert_local(&mut self, declaration_span: Span, visible_from: usize, mutable: bool) {
        let name = self.text(declaration_span).to_owned();
        let target = ModuleReferenceTarget::Local {
            module: self.entry.module().clone(),
            declaration_span,
        };
        let depth = self.scopes.len().saturating_sub(1);
        let scope = self
            .scopes
            .last_mut()
            .expect("reference resolution always retains a root scope");
        scope.bindings.insert(
            name.clone(),
            Some(ReferenceBinding {
                target: target.clone(),
                mutable,
                callable_depth: self.callable_depth,
            }),
        );
        self.visible.push(ModuleVisibleBinding {
            name,
            target,
            scope_span: scope.span,
            alternate_span: scope.alternate_span,
            visible_from,
            depth,
        });
    }

    fn push_scope(&mut self, span: Span) {
        self.scopes.push(ReferenceScope {
            bindings: BTreeMap::new(),
            span,
            alternate_span: None,
        });
    }

    fn pop_scope(&mut self) {
        self.scopes
            .pop()
            .expect("each reference-analysis scope is popped exactly once");
    }

    fn text(&self, span: Span) -> &str {
        self.entry
            .source()
            .slice(span)
            .expect("parsed syntax spans belong to their module source")
    }
}

fn binding_span(target: &ModuleReferenceTarget) -> Span {
    match target {
        ModuleReferenceTarget::DynamicStatus => {
            unreachable!("the reserved dynamic binding cannot collide as a lexical binding")
        }
        ModuleReferenceTarget::ScriptArguments => {
            unreachable!("the synthetic parent input cannot collide in a module scope")
        }
        ModuleReferenceTarget::Local {
            declaration_span, ..
        } => *declaration_span,
        ModuleReferenceTarget::Imported { alias_span, .. } => *alias_span,
    }
}

fn span_contains(span: Span, offset: usize) -> bool {
    span.start() <= offset && offset < span.end()
}

impl ModuleSourceRegistry {
    /// The number of unique canonical source modules.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no source module has been registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The registered source for a canonical module.
    #[must_use]
    pub fn source(&self, module: &ModuleId) -> Option<&SourceFile> {
        self.entry(module).map(RegisteredModuleSource::source)
    }

    /// The parsed syntax for a canonical module.
    #[must_use]
    pub fn script(&self, module: &ModuleId) -> Option<&Script> {
        self.entry(module).map(RegisteredModuleSource::script)
    }

    /// The canonical module assigned to a stable source identity.
    #[must_use]
    pub fn module(&self, source: SourceId) -> Option<&ModuleId> {
        self.by_source
            .get(&source)
            .and_then(|index| self.entries.get(*index))
            .map(RegisteredModuleSource::module)
    }

    /// Entries in deterministic first-visit depth-first order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &RegisteredModuleSource> {
        self.entries.iter()
    }

    fn entry(&self, module: &ModuleId) -> Option<&RegisteredModuleSource> {
        self.by_module
            .get(module)
            .and_then(|index| self.entries.get(*index))
    }

    fn register(
        &mut self,
        module: ModuleId,
        source: SourceFile,
        script: Script,
        metrics: SyntaxMetrics,
    ) {
        debug_assert!(!self.by_module.contains_key(&module));
        debug_assert!(!self.by_source.contains_key(&source.id()));
        let index = self.entries.len();
        self.by_module.insert(module.clone(), index);
        self.by_source.insert(source.id(), index);
        self.entries.push(RegisteredModuleSource {
            module,
            source,
            script,
            value_selection_spans: metrics.value_selection_spans,
            comprehension_spans: metrics.comprehension_spans,
            slice_spans: metrics.slice_spans,
        });
    }
}

/// One potential module-initializer effect found without execution or probing.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ModuleEffect {
    /// System entropy requested by a compiled operation.
    EntropySystem,
    /// Reading the evaluation-owned standard input.
    StdinRead,
    /// Writing the evaluation-owned standard output.
    StdoutWrite,
    /// Writing the evaluation-owned standard error.
    StderrWrite,
    /// A change to the session-owned logical working directory.
    WorkingDirectory,
    /// A change to the child environment shared by the program session.
    ChildEnvironment,
    /// A change to or dependency on the shared command status.
    Status,
    /// Bytes or structured payloads routed to program output.
    Output,
    /// A filesystem read requested by syntax with known semantics.
    FilesystemRead,
    /// A filesystem write requested by syntax with known semantics.
    FilesystemWrite,
    /// Foreground or background process activity.
    Process,
    /// Observation or mutation of program-owned job state.
    Job,
    /// Whole-program termination requested by `exit`.
    ProgramExit,
    /// Behavior whose external effects cannot be proven more precisely.
    OpaqueExternal,
}

/// One source-anchored potential initializer effect.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ModuleEffectOccurrence {
    effect: ModuleEffect,
    span: Span,
}

impl ModuleEffectOccurrence {
    /// The statically classified effect.
    #[must_use]
    pub const fn effect(self) -> ModuleEffect {
        self.effect
    }

    /// The syntax that introduces this potential effect.
    #[must_use]
    pub const fn span(self) -> Span {
        self.span
    }
}

/// Deterministically ordered potential effects for one initializer boundary.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleEffectSummary {
    occurrences: Vec<ModuleEffectOccurrence>,
    sites: BTreeSet<(ModuleEffect, SourceId, usize, usize)>,
}

impl ModuleEffectSummary {
    /// Source-ordered effect sites, with identical effect/span pairs retained once.
    #[must_use]
    pub fn occurrences(&self) -> &[ModuleEffectOccurrence] {
        &self.occurrences
    }

    fn push(&mut self, effect: ModuleEffect, span: Span) {
        if self
            .sites
            .insert((effect, span.source_id(), span.start(), span.end()))
        {
            self.occurrences
                .push(ModuleEffectOccurrence { effect, span });
        }
    }

    fn extend(&mut self, other: &Self) {
        for occurrence in &other.occurrences {
            self.push(occurrence.effect, occurrence.span);
        }
    }
}

/// Direct and named-dependency-folded effect summaries by canonical module.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleEffectRegistry {
    direct: BTreeMap<ModuleId, ModuleEffectSummary>,
    transitive: BTreeMap<ModuleId, ModuleEffectSummary>,
}

impl ModuleEffectRegistry {
    /// Effects introduced by this module's initializer itself.
    #[must_use]
    pub fn direct(&self, module: &ModuleId) -> &ModuleEffectSummary {
        static EMPTY: ModuleEffectSummary = ModuleEffectSummary {
            occurrences: Vec::new(),
            sites: BTreeSet::new(),
        };
        self.direct.get(module).unwrap_or(&EMPTY)
    }

    /// Effects in once-only named-dependency initialization order, then direct effects.
    #[must_use]
    pub fn transitive(&self, module: &ModuleId) -> &ModuleEffectSummary {
        static EMPTY: ModuleEffectSummary = ModuleEffectSummary {
            occurrences: Vec::new(),
            sites: BTreeSet::new(),
        };
        self.transitive.get(module).unwrap_or(&EMPTY)
    }

    fn analyze(
        graph: &ModuleGraph,
        sources: &ModuleSourceRegistry,
        aliases: &ModuleAliasRegistry,
        names: &ModuleNameRegistry,
        commands: &CommandRegistry,
        control: &AnalysisControl,
    ) -> Self {
        let mut direct = BTreeMap::new();
        let semantics = StaticEffectSemantics { aliases, names };
        for entry in sources.entries() {
            if control.is_cancelled() {
                return Self::default();
            }
            direct.insert(
                entry.module().clone(),
                StaticEffectAnalyzer::analyze(
                    entry.module(),
                    entry.source(),
                    entry.script(),
                    sources,
                    &semantics,
                    commands,
                    control,
                ),
            );
        }

        fn visit(
            module: &ModuleId,
            aliases: &ModuleAliasRegistry,
            direct: &BTreeMap<ModuleId, ModuleEffectSummary>,
            initialized: &mut BTreeSet<ModuleId>,
            summary: &mut ModuleEffectSummary,
            control: &AnalysisControl,
        ) {
            if control.is_cancelled() || initialized.contains(module) {
                return;
            }
            for target in aliases.aliases(module).map(ModuleAlias::target).chain(
                aliases
                    .selections(module)
                    .map(|selection| &selection.target),
            ) {
                visit(target, aliases, direct, initialized, summary, control);
            }
            if initialized.insert(module.clone())
                && let Some(module_summary) = direct.get(module)
            {
                summary.extend(module_summary);
            }
        }

        let mut transitive = BTreeMap::new();
        for entry in sources.entries() {
            if control.is_cancelled() {
                return Self::default();
            }
            let mut summary = ModuleEffectSummary::default();
            visit(
                entry.module(),
                aliases,
                &direct,
                &mut BTreeSet::new(),
                &mut summary,
                control,
            );
            transitive.insert(entry.module().clone(), summary);
        }
        debug_assert!(transitive.contains_key(graph.root()));
        Self { direct, transitive }
    }
}

fn resolve_function_declaration(
    sources: &ModuleSourceRegistry,
    names: &ModuleNameRegistry,
    module: &ModuleId,
    span: Span,
) -> Option<(ModuleId, Span)> {
    let mut module = module.clone();
    let mut span = span;
    let mut visited = BTreeSet::new();
    while visited.len() < 256 && visited.insert((module.clone(), span.start())) {
        let script = sources.script(&module)?;
        let declaration = script
            .statements()
            .iter()
            .find(|statement| match statement.kind() {
                StatementKind::Function(function) => function.name.span() == span,
                StatementKind::Declaration(declaration) => declaration.name.span() == span,
                _ => false,
            })?;
        match declaration.kind() {
            StatementKind::Function(_) => return Some((module, span)),
            StatementKind::Declaration(declaration) if !declaration.mutable => {
                let reference = names.reference(&module, declaration.value.span())?;
                match reference.target() {
                    ModuleReferenceTarget::Local {
                        module: owner,
                        declaration_span,
                    }
                    | ModuleReferenceTarget::Imported {
                        target_module: owner,
                        declaration_span,
                        ..
                    } => {
                        module = owner.clone();
                        span = *declaration_span;
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    None
}

struct StaticEffectSemantics<'a> {
    aliases: &'a ModuleAliasRegistry,
    names: &'a ModuleNameRegistry,
}

struct StaticEffectAnalyzer<'a> {
    module: ModuleId,
    source: SourceFile,
    sources: &'a ModuleSourceRegistry,
    semantics: &'a StaticEffectSemantics<'a>,
    commands: &'a CommandRegistry,
    summary: ModuleEffectSummary,
    active_functions: BTreeSet<(ModuleId, usize)>,
    function_body: bool,
    internal_value: bool,
    visited_functions: BTreeSet<(ModuleId, usize)>,
    control: &'a AnalysisControl,
}

impl<'a> StaticEffectAnalyzer<'a> {
    fn analyze(
        module: &'a ModuleId,
        source: &'a SourceFile,
        script: &'a Script,
        sources: &'a ModuleSourceRegistry,
        semantics: &'a StaticEffectSemantics<'a>,
        commands: &'a CommandRegistry,
        control: &'a AnalysisControl,
    ) -> ModuleEffectSummary {
        let mut analyzer = Self {
            module: module.clone(),
            source: source.clone(),
            sources,
            semantics,
            commands,
            summary: ModuleEffectSummary::default(),
            active_functions: BTreeSet::new(),
            function_body: false,
            internal_value: false,
            visited_functions: BTreeSet::new(),
            control,
        };
        analyzer.statements(script.statements());
        analyzer.summary
    }

    fn statements(&mut self, statements: &[Statement]) {
        for statement in statements {
            if self.control.is_cancelled() {
                break;
            }
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: &Statement) {
        if self.control.is_cancelled() {
            return;
        }
        match statement.kind() {
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_)
            | StatementKind::Function(_)
            | StatementKind::Action(_)
            | StatementKind::Task(_) => {}
            StatementKind::Declaration(declaration) => {
                self.expression(&declaration.value);
                self.pattern_selections(&declaration.pattern);
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.expression(&assignment.index);
                self.expression(&assignment.value);
            }
            StatementKind::Assignment(assignment) => self.expression(&assignment.value),
            StatementKind::Environment(environment) => {
                self.summary
                    .push(ModuleEffect::ChildEnvironment, statement.span());
                if let opaal_syntax::EnvironmentStatement::Export { value, .. } = environment {
                    self.expression(value);
                }
            }
            StatementKind::If(statement) => {
                self.if_statement(statement);
            }
            StatementKind::While(statement) => {
                self.chain(&statement.condition);
                self.statements(&statement.body.statements);
            }
            StatementKind::For(statement) => {
                self.expression(&statement.iterable);
                self.statements(&statement.body.statements);
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value);
                for arm in &statement.arms {
                    if let Pattern::Literal(literal) = &arm.pattern {
                        self.literal(literal);
                    } else {
                        self.pattern_selections(&arm.pattern);
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.statements(&arm.body.statements);
                }
            }
            StatementKind::Try(statement) => {
                self.statements(&statement.try_block.statements);
                self.statements(&statement.catch_block.statements);
            }
            StatementKind::Throw(expression) => self.expression(expression),
            StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
                self.expression(expression);
            }
            StatementKind::Control(
                ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
            ) => {}
            StatementKind::Job(job) => {
                if let Some(span) = job.background_span {
                    self.summary.push(ModuleEffect::Job, span);
                    self.summary.push(ModuleEffect::Process, span);
                    self.summary.push(ModuleEffect::Status, span);
                    self.summary.push(ModuleEffect::OpaqueExternal, span);
                }
                self.chain(&job.chain);
            }
        }
    }

    fn if_statement(&mut self, statement: &opaal_syntax::IfStatement) {
        if self.control.is_cancelled() {
            return;
        }
        self.chain(&statement.condition);
        self.statements(&statement.then_block.statements);
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.statements(&block.statements),
            Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
            None => {}
        }
    }

    fn chain(&mut self, chain: &ConditionalChain) {
        if self.control.is_cancelled() {
            return;
        }
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                self.pipeline(pipeline);
            }
        }
    }

    fn pipeline(&mut self, pipeline: &Pipeline) {
        if self.control.is_cancelled() {
            return;
        }
        if (self.function_body || self.internal_value)
            && let [stage] = pipeline.stages()
            && let StageKind::Command(command) = stage.kind()
            && command.head.kind() == CommandHeadKind::Bare
            && command.items.is_empty()
            && self
                .semantics
                .names
                .reference(&self.module, command.head.span())
                .is_some()
        {
            return;
        }
        if self.pure_operation_pipeline(pipeline)
            || ((self.function_body || self.internal_value)
                && matches!(pipeline.stages(), [stage] if matches!(stage.kind(), StageKind::Expression(_))))
        {
            for (index, stage) in pipeline.stages().iter().enumerate() {
                if let StageKind::Expression(expression) = stage.kind() {
                    self.expression(expression);
                    if index > 0 {
                        self.call(stage.span(), expression, &[]);
                    }
                } else if let Some(name) = operation_stage_name(stage) {
                    self.call(
                        stage.span(),
                        &Expression::new(ExpressionKind::Qualified(name), stage.span()),
                        &[],
                    );
                }
            }
            return;
        }
        if !self.pipeline_is_standalone_help(pipeline) {
            self.summary.push(ModuleEffect::Status, pipeline.span());
        }
        let last = pipeline.stages().len().saturating_sub(1);
        for (index, stage) in pipeline.stages().iter().enumerate() {
            match stage.kind() {
                StageKind::Expression(expression) => {
                    self.expression(expression);
                    if index == last {
                        self.summary.push(ModuleEffect::Output, stage.span());
                    }
                }
                StageKind::Command(command) => self.command(command, index == last),
            }
        }
    }

    fn pure_operation_pipeline(&self, pipeline: &Pipeline) -> bool {
        pipeline.stages().len() > 1
            && matches!(pipeline.stages()[0].kind(), StageKind::Expression(_))
            && pipeline.stages()[1..].iter().all(|stage| {
                self.semantics
                    .aliases
                    .pipeline_operation(&self.module, &self.source, stage, self.semantics.names)
                    .is_some()
            })
    }

    fn qualified_operation(
        &self,
        name: &opaal_syntax::QualifiedName,
    ) -> Option<OperationDescriptor> {
        let segments = name
            .segments
            .iter()
            .map(|segment| self.source.slice(segment.span()).ok())
            .collect::<Option<Vec<_>>>()?;
        let (owner, member) = self
            .semantics
            .aliases
            .resolve_entity(&self.module, &segments)?;
        standard_operation(owner, member)
    }

    fn pipeline_is_standalone_help(&self, pipeline: &Pipeline) -> bool {
        let [stage] = pipeline.stages() else {
            return false;
        };
        let StageKind::Command(command) = stage.kind() else {
            return false;
        };
        command.head.kind() == CommandHeadKind::Bare
            && static_word_text(command.head.word(), &self.source).is_some_and(|name| {
                match self.commands.classify(&name) {
                    CommandClassification::Core { signature, .. }
                    | CommandClassification::Alias { signature, .. } => signature.name() == "help",
                    CommandClassification::Unknown | CommandClassification::Reserved { .. } => {
                        false
                    }
                }
            })
    }

    fn command(&mut self, command: &opaal_syntax::CommandStage, is_last: bool) {
        if self.control.is_cancelled() {
            return;
        }
        self.word(command.head.word());
        let mut redirects_output = false;
        for item in &command.items {
            match item.kind() {
                CommandItemKind::Word(word) => self.word(word),
                CommandItemKind::Spread(expression) => self.expression(expression),
                CommandItemKind::Closure(closure) => self.chain(&closure.body),
                CommandItemKind::Redirection(redirection) => {
                    redirects_output |= self.redirection(redirection.kind(), redirection.span());
                }
            }
        }

        let span = command.head.span();
        if command.head.kind() == CommandHeadKind::ForcedExternal {
            self.external(span, is_last && !redirects_output);
            return;
        }
        let Some(name) = static_word_text(command.head.word(), &self.source) else {
            self.external(span, is_last && !redirects_output);
            return;
        };
        let (canonical, output) = match self.commands.classify(&name) {
            CommandClassification::Core { signature, .. } => {
                (signature.name(), Some(signature.output()))
            }
            CommandClassification::Alias {
                canonical_name,
                signature,
                ..
            } => (canonical_name, Some(signature.output())),
            CommandClassification::Unknown => {
                self.external(span, is_last && !redirects_output);
                return;
            }
            CommandClassification::Reserved { .. } => {
                self.summary.push(ModuleEffect::OpaqueExternal, span);
                return;
            }
        };

        match canonical {
            "cd" => {
                self.summary.push(ModuleEffect::WorkingDirectory, span);
                self.summary.push(ModuleEffect::ChildEnvironment, span);
            }
            "ls" | "open" => self.summary.push(ModuleEffect::FilesystemRead, span),
            "save" => self.summary.push(ModuleEffect::FilesystemWrite, span),
            "fg" | "bg" | "wait" | "kill" => {
                self.summary.push(ModuleEffect::Job, span);
                self.summary.push(ModuleEffect::Process, span);
            }
            "jobs" => self.summary.push(ModuleEffect::Job, span),
            "exit" => self.summary.push(ModuleEffect::ProgramExit, span),
            _ => {}
        }
        if is_last
            && !redirects_output
            && output.is_some_and(|output| match output {
                CommandOutput::Fixed(carrier) => carrier != Carrier::Empty,
                CommandOutput::SameAsInput => true,
            })
        {
            self.summary.push(ModuleEffect::Output, span);
        }
    }

    fn external(&mut self, span: Span, output: bool) {
        self.summary.push(ModuleEffect::Process, span);
        self.summary.push(ModuleEffect::OpaqueExternal, span);
        if output {
            self.summary.push(ModuleEffect::Output, span);
        }
    }

    fn redirection(&mut self, redirection: &RedirectionKind, span: Span) -> bool {
        if self.control.is_cancelled() {
            return false;
        }
        match redirection {
            RedirectionKind::Input { target, .. } => {
                self.summary.push(ModuleEffect::FilesystemRead, span);
                self.word(target);
                false
            }
            RedirectionKind::File(file) => {
                self.summary.push(ModuleEffect::FilesystemWrite, span);
                self.word(&file.target);
                file.descriptor.is_none_or(|descriptor| {
                    self.source
                        .slice(descriptor.span())
                        .is_ok_and(|text| text == "1")
                })
            }
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => false,
        }
    }

    fn expression(&mut self, expression: &Expression) {
        if self.control.is_cancelled() {
            return;
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal),
            ExpressionKind::Name(_) | ExpressionKind::Qualified(_) => {}
            ExpressionKind::Builtin(_) => match Builtin::at(&self.source, expression) {
                Some(Builtin::Status) => self.summary.push(ModuleEffect::Status, expression.span()),
                Some(Builtin::Args) if self.function_body || self.internal_value => {
                    self.summary
                        .push(ModuleEffect::OpaqueExternal, expression.span());
                }
                _ => {}
            },
            ExpressionKind::Tuple(tuple) => {
                for element in &tuple.elements {
                    self.expression(element);
                }
            }
            ExpressionKind::List(items) => {
                for item in items {
                    self.expression(item.expression());
                }
            }
            ExpressionKind::ListComprehension(comprehension) => {
                for operand in comprehension.operands() {
                    self.expression(operand);
                }
            }
            ExpressionKind::Record(entries) => {
                for entry in entries {
                    if let RecordKey::DoubleQuoted(part) = &entry.key {
                        self.word_part(part);
                    }
                    self.expression(&entry.value);
                }
            }
            ExpressionKind::NominalRecord(record) => {
                for field in &record.fields {
                    self.expression(&field.value);
                }
            }
            ExpressionKind::Closure(_) => {}
            ExpressionKind::GroupedJob(chain) => self.chain(chain),
            ExpressionKind::If(branch) => {
                let previous = std::mem::replace(&mut self.internal_value, true);
                for arm in &branch.arms {
                    self.chain(&arm.condition);
                    self.expression(&arm.value);
                }
                self.expression(&branch.fallback);
                self.internal_value = previous;
            }
            ExpressionKind::Match(selection) => {
                let previous = std::mem::replace(&mut self.internal_value, true);
                self.expression(&selection.subject);
                for arm in &selection.arms {
                    for literal in arm.pattern.literals() {
                        self.literal(literal);
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.expression(&arm.value);
                }
                self.internal_value = previous;
            }
            ExpressionKind::Call(call) => {
                for argument in &call.arguments {
                    self.expression(argument);
                }
                self.call(expression.span(), &call.callee, &call.arguments);
            }
            ExpressionKind::Index(index) => {
                self.expression(&index.target);
                self.expression(&index.index);
            }
            ExpressionKind::Slice(slice) => {
                for operand in slice.operands() {
                    self.expression(operand);
                }
            }
            ExpressionKind::Member(member) => self.expression(&member.target),
            ExpressionKind::Unary(unary) => self.expression(&unary.operand),
            ExpressionKind::Binary(binary) => {
                self.expression(&binary.left);
                self.expression(&binary.right);
            }
        }
    }

    fn call(&mut self, call_span: Span, callee: &Expression, arguments: &[Expression]) {
        if self.control.is_cancelled() {
            return;
        }
        let operation = match callee.kind() {
            ExpressionKind::Qualified(name) => self.qualified_operation(name),
            ExpressionKind::Name(name) => self
                .semantics
                .names
                .reference(&self.module, callee.span())
                .and_then(|reference| {
                    let ModuleReferenceTarget::Imported { alias_span, .. } = reference.target()
                    else {
                        return None;
                    };
                    let local = self.source.slice(name.name.span()).ok()?;
                    let selection = self.semantics.aliases.selection(&self.module, local)?;
                    if *alias_span != selection.local_span {
                        return None;
                    }
                    let (owner, member) = self
                        .semantics
                        .aliases
                        .selected_entity(&self.module, local)?;
                    standard_operation(owner, member)
                }),
            _ => None,
        };
        if let Some(operation) = operation {
            for overload in operation.overloads() {
                for (parameter, argument) in overload.parameters().iter().zip(arguments) {
                    if parameter.callback().is_some() {
                        if let ExpressionKind::Closure(closure) = argument.kind() {
                            let previous = std::mem::replace(&mut self.function_body, true);
                            for parameter in &closure.parameters {
                                self.pattern_selections(&parameter.pattern);
                            }
                            self.chain(&closure.body);
                            self.function_body = previous;
                        } else {
                            self.call(argument.span(), argument, &[]);
                        }
                    }
                }
            }
            for request in operation.downstream().effects().iter() {
                let effect = match request.effect() {
                    opaal_platform::AuthorityEffect::EntropySystem => ModuleEffect::EntropySystem,
                    opaal_platform::AuthorityEffect::StdinRead => ModuleEffect::StdinRead,
                    opaal_platform::AuthorityEffect::StdoutWrite => ModuleEffect::StdoutWrite,
                    opaal_platform::AuthorityEffect::StderrWrite => ModuleEffect::StderrWrite,
                    _ => continue,
                };
                self.summary.push(effect, call_span);
            }
            return;
        }
        let Some(reference) = self.semantics.names.reference(&self.module, callee.span()) else {
            if let Some(Builtin::Intrinsic(intrinsic)) = Builtin::at(&self.source, callee) {
                match intrinsic {
                    ExpressionIntrinsic::Env => {
                        self.summary.push(ModuleEffect::ChildEnvironment, call_span);
                    }
                    ExpressionIntrinsic::Glob => {
                        self.summary.push(ModuleEffect::FilesystemRead, call_span);
                    }
                    ExpressionIntrinsic::Float
                    | ExpressionIntrinsic::Int
                    | ExpressionIntrinsic::Number => {}
                }
                return;
            }
            self.expression(callee);
            self.summary.push(ModuleEffect::OpaqueExternal, call_span);
            return;
        };
        let (module, declaration_span) = match reference.target() {
            ModuleReferenceTarget::Local {
                module,
                declaration_span,
            } => (module.clone(), *declaration_span),
            ModuleReferenceTarget::Imported {
                target_module,
                declaration_span,
                ..
            } => (target_module.clone(), *declaration_span),
            ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => {
                self.summary.push(ModuleEffect::OpaqueExternal, call_span);
                return;
            }
        };
        let Some((module, declaration_span)) = resolve_function_declaration(
            self.sources,
            self.semantics.names,
            &module,
            declaration_span,
        ) else {
            self.summary.push(ModuleEffect::OpaqueExternal, call_span);
            return;
        };
        let key = (module.clone(), declaration_span.start());
        if self.visited_functions.contains(&key) {
            return;
        }
        if self.active_functions.len() >= 256 {
            self.summary.push(ModuleEffect::OpaqueExternal, call_span);
            return;
        }
        if !self.active_functions.insert(key.clone()) {
            return;
        }
        let definition = self.sources.script(&module).and_then(|script| {
            script.statements().iter().find_map(|statement| {
                let StatementKind::Function(function) = statement.kind() else {
                    return None;
                };
                (function.name.span() == declaration_span).then(|| function.clone())
            })
        });
        if let Some(definition) = definition {
            let defining_source = self
                .sources
                .source(&module)
                .expect("a known callable belongs to a registered source")
                .clone();
            let previous_module = std::mem::replace(&mut self.module, module);
            let previous_source = std::mem::replace(&mut self.source, defining_source);
            let previous_context = std::mem::replace(&mut self.function_body, true);
            for parameter in &definition.parameters {
                self.pattern_selections(&parameter.pattern);
            }
            self.statements(&definition.body.statements);
            self.function_body = previous_context;
            self.module = previous_module;
            self.source = previous_source;
        } else {
            self.summary.push(ModuleEffect::OpaqueExternal, call_span);
        }
        self.active_functions.remove(&key);
        self.visited_functions.insert(key);
    }

    fn pattern_selections(&mut self, pattern: &Pattern) {
        for expression in
            opaal_syntax::value_matches_in_pattern(pattern, &|| self.control.is_cancelled())
        {
            self.expression(expression);
        }
    }

    fn literal(&mut self, literal: &opaal_syntax::Literal) {
        if self.control.is_cancelled() {
            return;
        }
        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
            for part in parts {
                self.word_part(part);
            }
        }
    }

    fn word(&mut self, word: &Word) {
        if self.control.is_cancelled() {
            return;
        }
        for part in word.parts() {
            self.word_part(part);
        }
    }

    fn word_part(&mut self, part: &WordPart) {
        if self.control.is_cancelled() {
            return;
        }
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => {
                for part in parts {
                    self.word_part(part);
                }
            }
            WordPartKind::Interpolation(expression) => self.expression(expression),
            WordPartKind::Bare
            | WordPartKind::BareEscape
            | WordPartKind::SingleQuoted
            | WordPartKind::DoubleText
            | WordPartKind::DoubleEscape
            | WordPartKind::EscapedBrace => {}
        }
    }
}

/// A completely loaded, parsed, and canonically graphed OPAAL source program.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleProgram {
    graph: ModuleGraph,
    root_arguments: bool,
    sources: ModuleSourceRegistry,
    aliases: ModuleAliasRegistry,
    names: ModuleNameRegistry,
    types: ModuleTypeRegistry,
    actions: ModuleActionRegistry,
    effects: ModuleEffectRegistry,
}

/// One static command diagnostic found without expansion or host probing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModulePipelineError {
    module: ModuleId,
    diagnostic: Diagnostic,
}

impl ModulePipelineError {
    /// The canonical source module containing the faulty pipeline.
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        &self.module
    }

    /// The structured `CMD001`-`CMD006` or `PIP001`-`PIP004` diagnostic.
    #[must_use]
    pub const fn diagnostic(&self) -> &Diagnostic {
        &self.diagnostic
    }

    fn primary_span(&self) -> Span {
        self.diagnostic
            .labels()
            .iter()
            .find(|label| label.style() == opaal_syntax::LabelStyle::Primary)
            .expect("a pipeline diagnostic has a primary label")
            .span()
    }
}

impl fmt::Display for ModulePipelineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.diagnostic.message())
    }
}

impl std::error::Error for ModulePipelineError {}

struct StaticPipelineAnalyzer<'a> {
    module: &'a ModuleId,
    source: &'a SourceFile,
    names: &'a ModuleNameRegistry,
    aliases: &'a ModuleAliasRegistry,
    commands: &'a CommandRegistry,
    errors: Vec<ModulePipelineError>,
    control: &'a AnalysisControl,
}

impl<'a> StaticPipelineAnalyzer<'a> {
    fn analyze(
        module: &'a ModuleId,
        source: &'a SourceFile,
        script: &'a Script,
        names: &'a ModuleNameRegistry,
        aliases: &'a ModuleAliasRegistry,
        commands: &'a CommandRegistry,
        control: &'a AnalysisControl,
    ) -> Vec<ModulePipelineError> {
        let mut analyzer = Self {
            module,
            source,
            names,
            aliases,
            commands,
            errors: Vec::new(),
            control,
        };
        analyzer.statements(script.statements());
        analyzer
            .errors
            .sort_by_key(|error| error.primary_span().start());
        analyzer.errors
    }

    fn statements(&mut self, statements: &[Statement]) {
        for statement in statements {
            if self.control.is_cancelled() {
                break;
            }
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: &Statement) {
        if self.control.is_cancelled() {
            return;
        }
        match statement.kind() {
            StatementKind::ModuleImport(_)
            | StatementKind::ModuleMemberImport(_)
            | StatementKind::ModuleImportGroup(_)
            | StatementKind::ModuleExport(_)
            | StatementKind::NominalType(_)
            | StatementKind::VariantType(_) => {}
            StatementKind::Declaration(declaration) => {
                self.expression(&declaration.value);
                self.pattern_selections(&declaration.pattern);
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.expression(&assignment.index);
                self.expression(&assignment.value);
            }
            StatementKind::Assignment(assignment) => self.expression(&assignment.value),
            StatementKind::Environment(environment) => {
                if let opaal_syntax::EnvironmentStatement::Export { value, .. } = environment {
                    self.expression(value);
                }
            }
            StatementKind::Function(function) => {
                for parameter in &function.parameters {
                    self.pattern_selections(&parameter.pattern);
                }
                self.statements(&function.body.statements);
            }
            StatementKind::Action(action) => {
                for parameter in &action.parameters {
                    self.pattern_selections(&parameter.pattern);
                }
                self.statements(&action.body.statements);
            }
            StatementKind::Task(_) => {}
            StatementKind::If(statement) => self.if_statement(statement),
            StatementKind::While(statement) => {
                self.chain(&statement.condition);
                self.statements(&statement.body.statements);
            }
            StatementKind::For(statement) => {
                self.expression(&statement.iterable);
                self.statements(&statement.body.statements);
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value);
                for arm in &statement.arms {
                    if let Pattern::Literal(literal) = &arm.pattern {
                        self.literal(literal);
                    } else {
                        self.pattern_selections(&arm.pattern);
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.statements(&arm.body.statements);
                }
            }
            StatementKind::Try(statement) => {
                self.statements(&statement.try_block.statements);
                self.statements(&statement.catch_block.statements);
            }
            StatementKind::Throw(expression) => self.expression(expression),
            StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
                self.expression(expression);
            }
            StatementKind::Control(
                ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
            ) => {}
            StatementKind::Job(job) => self.chain(&job.chain),
        }
    }

    fn if_statement(&mut self, statement: &opaal_syntax::IfStatement) {
        if self.control.is_cancelled() {
            return;
        }
        self.chain(&statement.condition);
        self.statements(&statement.then_block.statements);
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.statements(&block.statements),
            Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
            None => {}
        }
    }

    fn chain(&mut self, chain: &ConditionalChain) {
        if self.control.is_cancelled() {
            return;
        }
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                self.pipeline(pipeline);
            }
        }
    }

    fn pipeline(&mut self, pipeline: &Pipeline) {
        if self.control.is_cancelled() {
            return;
        }
        let contracts = pipeline
            .stages()
            .iter()
            .map(|stage| match stage.kind() {
                StageKind::Command(command) => self.command_contract(command, stage.span()),
                StageKind::Expression(_) => StageCarrierContract::unknown(),
            })
            .collect::<Vec<_>>();
        let operators = pipeline
            .operators()
            .iter()
            .map(|operator| *operator.kind())
            .collect::<Vec<_>>();
        for fault in analyze_pipeline_carriers(&contracts, &operators) {
            self.errors.push(self.carrier_diagnostic(pipeline, fault));
        }
        let pure_opaal_expression_pipeline = pipeline.stages().iter().all(|stage| {
            matches!(stage.kind(), StageKind::Expression(_))
                || self
                    .aliases
                    .pipeline_operation(self.module, self.source, stage, self.names)
                    .is_some()
        });
        if pipeline.stages().len() > 1 && !pure_opaal_expression_pipeline {
            for stage in pipeline.stages() {
                if matches!(stage.kind(), StageKind::Expression(_)) {
                    self.errors.push(ModulePipelineError {
                        module: self.module.clone(),
                        diagnostic: Diagnostic::new(
                            Severity::Error,
                            "PIP004",
                            "an expression cannot be a stage in a multi-stage command pipeline",
                        )
                        .with_primary(stage.span(), "this is an expression stage"),
                    });
                }
            }
        }

        for stage in pipeline.stages() {
            match stage.kind() {
                StageKind::Expression(expression) => self.expression(expression),
                StageKind::Command(command) => {
                    self.word(command.head.word());
                    for item in &command.items {
                        match item.kind() {
                            CommandItemKind::Word(word) => self.word(word),
                            CommandItemKind::Closure(closure) => self.closure(closure),
                            CommandItemKind::Redirection(redirection) => {
                                self.redirection(redirection.kind());
                            }
                            CommandItemKind::Spread(expression) => self.expression(expression),
                        }
                    }
                }
            }
        }
    }

    fn command_contract(
        &mut self,
        command: &opaal_syntax::CommandStage,
        stage_span: Span,
    ) -> StageCarrierContract {
        if self.control.is_cancelled() {
            return StageCarrierContract::unknown();
        }
        if command.head.kind() == CommandHeadKind::ForcedExternal {
            if static_word_text(command.head.word(), self.source).is_none() {
                self.errors.push(ModulePipelineError {
                    module: self.module.clone(),
                    diagnostic: Diagnostic::new(
                        Severity::Error,
                        "CMD007",
                        "an explicit external command head must be literal",
                    )
                    .with_primary(
                        command.head.word().span(),
                        "interpolation is not allowed here",
                    ),
                });
                return StageCarrierContract::unknown();
            }
            return StageCarrierContract::known(
                self.source
                    .slice(command.head.word().span())
                    .expect("a parsed command head belongs to its source"),
                [Carrier::ByteStream],
                CommandOutput::Fixed(Carrier::ByteStream),
            );
        }
        if command.items.is_empty()
            && self
                .names
                .reference(self.module, command.head.span())
                .is_some()
        {
            return StageCarrierContract::unknown();
        }
        let Some(name) = static_word_text(command.head.word(), self.source) else {
            self.errors.push(ModulePipelineError {
                module: self.module.clone(),
                diagnostic: Diagnostic::new(
                    Severity::Error,
                    "CMD007",
                    "a bare command head must resolve statically",
                )
                .with_primary(
                    command.head.word().span(),
                    "bind a value and call it explicitly",
                ),
            });
            return StageCarrierContract::unknown();
        };
        match self.commands.classify(&name) {
            CommandClassification::Core {
                signature,
                lifecycle,
            }
            | CommandClassification::Alias {
                signature,
                lifecycle,
                ..
            } => {
                self.command_arguments(command, stage_span, signature);
                if lifecycle.deprecated_since_release().is_some() {
                    self.errors.push(self.deprecated_command_diagnostic(
                        command.head.word().span(),
                        &name,
                        lifecycle,
                    ));
                }
                StageCarrierContract::known(name, signature.inputs(), signature.output())
            }
            CommandClassification::Reserved {
                purpose,
                replacement,
                ..
            } => {
                self.errors.push(self.reserved_command_diagnostic(
                    command.head.word().span(),
                    &name,
                    purpose,
                    replacement,
                ));
                StageCarrierContract::unknown()
            }
            CommandClassification::Unknown => {
                self.errors.push(ModulePipelineError {
                    module: self.module.clone(),
                    diagnostic: Diagnostic::new(
                        Severity::Error,
                        "CMD007",
                        format!("unknown bare command or callable `{name}`"),
                    )
                    .with_primary(
                        command.head.word().span(),
                        "this name cannot fall back to external process lookup",
                    )
                    .with_note(format!(
                        "use `^{name}` for a literal external command or call a declared value"
                    )),
                });
                StageCarrierContract::unknown()
            }
        }
    }

    fn command_arguments(
        &mut self,
        command: &opaal_syntax::CommandStage,
        stage_span: Span,
        signature: &CommandSignature,
    ) {
        let shaped = command
            .items
            .iter()
            .filter_map(|item| match item.kind() {
                CommandItemKind::Word(word) => Some((
                    static_word_text(word, self.source)
                        .map(|text| CommandArgumentInput::Word(Some(text.into_bytes())))
                        .unwrap_or(CommandArgumentInput::Word(None)),
                    item.span(),
                )),
                CommandItemKind::Closure(_) => Some((CommandArgumentInput::Closure, item.span())),
                CommandItemKind::Spread(_) => {
                    Some((CommandArgumentInput::DynamicTail, item.span()))
                }
                CommandItemKind::Redirection(_) => None,
            })
            .collect::<Vec<_>>();
        let inputs = shaped
            .iter()
            .map(|(input, _)| input.clone())
            .collect::<Vec<_>>();
        for fault in signature.arguments().validate(&inputs) {
            let span = fault
                .argument_index()
                .and_then(|index| shaped.get(index))
                .map_or(stage_span, |(_, span)| *span);
            self.errors.push(ModulePipelineError {
                module: self.module.clone(),
                diagnostic: self.command_argument_diagnostic(signature.name(), span, &fault),
            });
        }
    }

    fn command_argument_diagnostic(
        &self,
        command: &str,
        span: Span,
        fault: &CommandArgumentFault,
    ) -> Diagnostic {
        match fault.kind() {
            CommandArgumentFaultKind::Arity {
                minimum,
                maximum,
                actual,
            } => {
                let expected = match maximum {
                    Some(maximum) if minimum == maximum => minimum.to_string(),
                    Some(maximum) => format!("{minimum}..={maximum}"),
                    None => format!("at least {minimum}"),
                };
                Diagnostic::new(
                    Severity::Error,
                    "CMD003",
                    format!(
                        "`{command}` expects {expected} positional argument(s), found {actual}"
                    ),
                )
                .with_primary(span, "this invocation has the wrong positional arity")
            }
            CommandArgumentFaultKind::UnknownOption { option } => Diagnostic::new(
                Severity::Error,
                "CMD004",
                format!("`{command}` does not define option `{option}`"),
            )
            .with_primary(span, "unknown built-in option"),
            CommandArgumentFaultKind::MissingOptionValues {
                option,
                expected,
                actual,
            } => Diagnostic::new(
                Severity::Error,
                "CMD004",
                format!("option `{option}` expects {expected} value(s), found {actual}"),
            )
            .with_primary(span, "this option is missing a required value"),
            CommandArgumentFaultKind::RepeatedOption { option } => Diagnostic::new(
                Severity::Error,
                "CMD004",
                format!("option `{option}` cannot be repeated for `{command}`"),
            )
            .with_primary(span, "this option is repeated"),
            CommandArgumentFaultKind::ConflictingOptions { option, conflict } => Diagnostic::new(
                Severity::Error,
                "CMD004",
                format!("options `{option}` and `{conflict}` conflict for `{command}`"),
            )
            .with_primary(span, "this option conflicts with an earlier option"),
            CommandArgumentFaultKind::OptionAfterPositional { option } => Diagnostic::new(
                Severity::Error,
                "CMD004",
                format!("option `{option}` must precede `{command}` job arguments"),
            )
            .with_primary(span, "move this option before every positional argument"),
            CommandArgumentFaultKind::UnexpectedKind {
                position,
                expected,
                actual,
            } => Diagnostic::new(
                Severity::Error,
                "CMD005",
                format!(
                    "`{command}` argument {} expects {expected:?}, found {actual:?}",
                    position + 1
                ),
            )
            .with_primary(span, "this argument has the wrong source form"),
            CommandArgumentFaultKind::DynamicTail => Diagnostic::new(
                Severity::Error,
                "CMD006",
                format!("`{command}` does not accept a dynamic argument tail"),
            )
            .with_primary(span, "this spread has runtime-dependent arity"),
        }
    }

    fn deprecated_command_diagnostic(
        &self,
        span: Span,
        name: &str,
        lifecycle: &CommandLifecycle,
    ) -> ModulePipelineError {
        let release = lifecycle
            .deprecated_since_release()
            .expect("the caller observed deprecation metadata");
        let mut diagnostic = Diagnostic::new(
            Severity::Warning,
            "CMD001",
            format!("`{name}` is deprecated since {release}"),
        )
        .with_primary(span, "this command spelling is deprecated");
        if let Some(replacement) = lifecycle.replacement() {
            diagnostic = diagnostic.with_note(format!("use `{replacement}` instead"));
        }
        ModulePipelineError {
            module: self.module.clone(),
            diagnostic,
        }
    }

    fn reserved_command_diagnostic(
        &self,
        span: Span,
        name: &str,
        purpose: &str,
        replacement: Option<&str>,
    ) -> ModulePipelineError {
        let mut diagnostic = Diagnostic::new(
            Severity::Error,
            "CMD002",
            format!("`{name}` is reserved and cannot be invoked as a bare command"),
        )
        .with_primary(span, purpose);
        if let Some(replacement) = replacement {
            diagnostic = diagnostic.with_note(format!("use `{replacement}` instead"));
        }
        diagnostic =
            diagnostic.with_note(format!("use `^{name}` for intentional external execution"));
        ModulePipelineError {
            module: self.module.clone(),
            diagnostic,
        }
    }

    fn carrier_diagnostic(
        &self,
        pipeline: &Pipeline,
        fault: PipelineCarrierFault,
    ) -> ModulePipelineError {
        let diagnostic = match fault {
            PipelineCarrierFault::HeadInput {
                stage,
                command,
                accepted,
            } => Diagnostic::new(
                Severity::Error,
                "PIP001",
                format!("`{command}` needs an upstream structured pipeline value"),
            )
            .with_primary(
                pipeline.stages()[stage].span(),
                format!(
                    "accepts {}, not an empty or byte input",
                    carrier_set(&accepted)
                ),
            ),
            PipelineCarrierFault::MergedEdgeNotByteStream {
                edge,
                producer_command,
                produced,
            } => Diagnostic::new(
                Severity::Error,
                "PIP002",
                format!("`|&` requires bytes, but `{producer_command}` produces {produced:?}"),
            )
            .with_primary(
                pipeline.operators()[edge].span(),
                "stderr can merge only with a byte stream",
            ),
            PipelineCarrierFault::CarrierMismatch { edge, mismatch } => {
                let mut diagnostic = Diagnostic::new(
                    Severity::Error,
                    "PIP003",
                    format!(
                        "`{}` produces {:?}, but `{}` accepts {}",
                        mismatch.producer_command,
                        mismatch.produced,
                        mismatch.consumer_command,
                        carrier_set(&mismatch.accepted),
                    ),
                )
                .with_primary(
                    pipeline.operators()[edge].span(),
                    "these adjacent carrier contracts are incompatible",
                );
                diagnostic = match mismatch.bridge {
                    Some(CarrierBridge::StructuredToByte) => diagnostic.with_note(
                        "add an explicit `encode`/`to` boundary to serialize structured values",
                    ),
                    Some(CarrierBridge::ByteToStructured) => diagnostic.with_note(
                        "add an explicit `decode`/`from` boundary to parse bytes into values",
                    ),
                    None => diagnostic,
                };
                diagnostic
            }
        };
        ModulePipelineError {
            module: self.module.clone(),
            diagnostic,
        }
    }

    fn expression(&mut self, expression: &Expression) {
        if self.control.is_cancelled() {
            return;
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal),
            ExpressionKind::Name(_) | ExpressionKind::Builtin(_) | ExpressionKind::Qualified(_) => {
            }
            ExpressionKind::Tuple(tuple) => {
                for element in &tuple.elements {
                    self.expression(element);
                }
            }
            ExpressionKind::List(elements) => {
                for element in elements {
                    self.expression(element.expression());
                }
            }
            ExpressionKind::ListComprehension(comprehension) => {
                for operand in comprehension.operands() {
                    self.expression(operand);
                }
            }
            ExpressionKind::Record(entries) => {
                for entry in entries {
                    if let RecordKey::DoubleQuoted(part) = &entry.key {
                        self.word_part(part);
                    }
                    self.expression(&entry.value);
                }
            }
            ExpressionKind::NominalRecord(record) => {
                for field in &record.fields {
                    self.expression(&field.value);
                }
            }
            ExpressionKind::Closure(closure) => self.closure(closure),
            ExpressionKind::GroupedJob(chain) => self.chain(chain),
            ExpressionKind::If(branch) => {
                for arm in &branch.arms {
                    self.chain(&arm.condition);
                    self.expression(&arm.value);
                }
                self.expression(&branch.fallback);
            }
            ExpressionKind::Match(selection) => {
                self.expression(&selection.subject);
                for arm in &selection.arms {
                    for literal in arm.pattern.literals() {
                        self.literal(literal);
                    }
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.expression(&arm.value);
                }
            }
            ExpressionKind::Call(call) => {
                self.expression(&call.callee);
                for argument in &call.arguments {
                    self.expression(argument);
                }
            }
            ExpressionKind::Index(index) => {
                self.expression(&index.target);
                self.expression(&index.index);
            }
            ExpressionKind::Slice(slice) => {
                for operand in slice.operands() {
                    self.expression(operand);
                }
            }
            ExpressionKind::Member(member) => self.expression(&member.target),
            ExpressionKind::Unary(unary) => self.expression(&unary.operand),
            ExpressionKind::Binary(binary) => {
                self.expression(&binary.left);
                self.expression(&binary.right);
            }
        }
    }

    fn closure(&mut self, closure: &Closure) {
        if self.control.is_cancelled() {
            return;
        }
        for parameter in &closure.parameters {
            self.pattern_selections(&parameter.pattern);
        }
        self.chain(&closure.body);
    }

    fn pattern_selections(&mut self, pattern: &Pattern) {
        for expression in
            opaal_syntax::value_matches_in_pattern(pattern, &|| self.control.is_cancelled())
        {
            self.expression(expression);
        }
    }

    fn literal(&mut self, literal: &opaal_syntax::Literal) {
        if self.control.is_cancelled() {
            return;
        }
        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
            self.word_parts(parts);
        }
    }

    fn word(&mut self, word: &Word) {
        if self.control.is_cancelled() {
            return;
        }
        self.word_parts(word.parts());
    }

    fn word_parts(&mut self, parts: &[WordPart]) {
        for part in parts {
            if self.control.is_cancelled() {
                break;
            }
            self.word_part(part);
        }
    }

    fn word_part(&mut self, part: &WordPart) {
        if self.control.is_cancelled() {
            return;
        }
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => self.word_parts(parts),
            WordPartKind::Interpolation(expression) => self.expression(expression),
            WordPartKind::Bare
            | WordPartKind::BareEscape
            | WordPartKind::SingleQuoted
            | WordPartKind::DoubleText
            | WordPartKind::DoubleEscape
            | WordPartKind::EscapedBrace => {}
        }
    }

    fn redirection(&mut self, redirection: &RedirectionKind) {
        if self.control.is_cancelled() {
            return;
        }
        match redirection {
            RedirectionKind::Input { target, .. } => self.word(target),
            RedirectionKind::File(file) => self.word(&file.target),
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => {}
        }
    }
}

fn carrier_set(carriers: &[Carrier]) -> String {
    carriers
        .iter()
        .map(|carrier| format!("{carrier:?}"))
        .collect::<Vec<_>>()
        .join(" or ")
}

fn static_word_text(word: &Word, source: &SourceFile) -> Option<String> {
    let mut text = String::new();
    append_static_parts(word.parts(), source, &mut text).then_some(text)
}

fn append_static_parts(parts: &[WordPart], source: &SourceFile, text: &mut String) -> bool {
    for part in parts {
        let raw = source
            .slice(part.span())
            .expect("a parsed word part belongs to its source");
        match part.kind() {
            WordPartKind::Bare | WordPartKind::DoubleText => text.push_str(raw),
            WordPartKind::SingleQuoted => text.push_str(&raw[1..raw.len() - 1]),
            WordPartKind::BareEscape => text.push_str(&raw[1..]),
            WordPartKind::DoubleEscape => text.push_str(&decode_static_double_escape(raw)),
            WordPartKind::EscapedBrace => text.push_str(&raw[..1]),
            WordPartKind::DoubleQuoted(inner) => {
                if !append_static_parts(inner, source, text) {
                    return false;
                }
            }
            WordPartKind::Interpolation(_) => return false,
        }
    }
    true
}

fn decode_static_double_escape(raw: &str) -> String {
    if matches!(raw, "\\\n" | "\\\r\n") {
        return String::new();
    }
    let body = &raw[1..];
    match body.chars().next().expect("a validated escape has a body") {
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

/// One decoded source retained by a module-analysis report.
///
/// Invalid syntax leaves `script` absent while preserving the source identity
/// and text needed to render its diagnostics. Read and UTF-8 failures cannot
/// produce a retained [`SourceFile`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAnalysisSource {
    module: ModuleId,
    source: SourceFile,
    script: Option<Script>,
}

impl ModuleAnalysisSource {
    /// The canonical identity assigned to this source.
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        &self.module
    }

    /// The decoded source with its stable discovery identity.
    #[must_use]
    pub const fn source(&self) -> &SourceFile {
        &self.source
    }

    /// Parsed syntax, absent only when parsing this retained source failed.
    #[must_use]
    pub const fn script(&self) -> Option<&Script> {
        self.script.as_ref()
    }
}

/// One structured error retained in deterministic module-analysis order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAnalysisIssue {
    error: ModuleProgramError,
}

impl ModuleAnalysisIssue {
    fn new(error: ModuleProgramError) -> Self {
        Self { error }
    }

    /// The structured module-program error represented by this issue.
    #[must_use]
    pub const fn error(&self) -> &ModuleProgramError {
        &self.error
    }

    /// The issue severity. Namespace deprecations are warnings; construction
    /// failures and reserved-name diagnostics are errors.
    #[must_use]
    pub fn severity(&self) -> Severity {
        match &self.error {
            ModuleProgramError::Pipelines(error) => error.diagnostic().severity(),
            _ => Severity::Error,
        }
    }
}

/// Host-free analysis of one canonical root and its static import closure.
///
/// Retained sources and ordered issues remain available after a failed run. A
/// complete executable program is exposed only when no error was found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAnalysisReport {
    sources: Vec<ModuleAnalysisSource>,
    issues: Vec<ModuleAnalysisIssue>,
    program: Option<ModuleProgram>,
    usage: AnalysisUsage,
}

/// A controlled analysis either exposes one complete report or no partial state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleAnalysisOutcome {
    Complete(Box<ModuleAnalysisReport>),
    Cancelled,
    BudgetExceeded(AnalysisLimitExceeded),
}

impl ModuleAnalysisReport {
    /// Decoded sources in deterministic first-visit depth-first order.
    #[must_use]
    pub fn sources(&self) -> &[ModuleAnalysisSource] {
        &self.sources
    }

    /// Structured issues in analysis-owned order.
    #[must_use]
    pub fn issues(&self) -> &[ModuleAnalysisIssue] {
        &self.issues
    }

    /// The complete program, present exactly when analysis has no errors.
    #[must_use]
    pub const fn program(&self) -> Option<&ModuleProgram> {
        self.program.as_ref()
    }

    /// Deterministic resource counters consumed by this complete analysis.
    #[must_use]
    pub const fn usage(&self) -> AnalysisUsage {
        self.usage
    }

    /// Whether at least one error-classified issue prevents a complete program.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity() == Severity::Error)
    }
}

/// A module-program construction failure rendered while its analyzed sources
/// are still available.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleProgramLoadError {
    error: Box<ModuleProgramError>,
    rendered: String,
}

impl ModuleProgramLoadError {
    pub(crate) fn new(error: ModuleProgramError, sources: &[ModuleAnalysisSource]) -> Self {
        let diagnostics = error.diagnostics();
        let available = sources
            .iter()
            .map(ModuleAnalysisSource::source)
            .collect::<Vec<_>>();
        let rendered = if diagnostics.is_empty() {
            format!("{error}\n")
        } else {
            diagnostics
                .iter()
                .map(|diagnostic| {
                    render_diagnostic_sources(available.iter().copied(), diagnostic)
                        .expect("module diagnostics reference retained analyzed sources")
                })
                .collect()
        };
        Self {
            error: Box::new(error),
            rendered,
        }
    }

    /// The structured construction failure.
    #[must_use]
    pub fn error(&self) -> &ModuleProgramError {
        self.error.as_ref()
    }

    /// The complete registry-backed user-facing diagnostic.
    #[must_use]
    pub fn render(&self) -> &str {
        &self.rendered
    }
}

impl fmt::Display for ModuleProgramLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for ModuleProgramLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

impl ModuleProgram {
    pub(crate) fn has_script_arguments(&self, module: &ModuleId) -> bool {
        self.root_arguments && self.graph.root() == module
    }

    /// Resolve an exported function or immutable function alias to its declaration.
    #[must_use]
    pub fn exported_function(&self, name: &str) -> Option<(ModuleId, &FunctionSignature)> {
        let root = self.graph.root();
        let export = self.names.export(root, name)?;
        let (module, span) = resolve_function_declaration(
            &self.sources,
            &self.names,
            export.target_module(),
            export.declaration_span(),
        )?;
        self.types
            .function(&module, span)
            .map(|signature| (module, signature))
    }

    /// Reachable effects of one resolved function under ordinary body semantics.
    /// Initializer effects remain available separately through `effects()`.
    pub fn function_effects(
        &self,
        module: &ModuleId,
        signature: &FunctionSignature,
        control: &AnalysisControl,
    ) -> ModuleEffectSummary {
        let controlled = control.for_run(AnalysisLimits::OPAAL);
        let control = &controlled;
        let semantics = StaticEffectSemantics {
            aliases: &self.aliases,
            names: &self.names,
        };
        let commands = standard_registry();
        let source = self
            .sources
            .source(module)
            .expect("resolved function source");
        let mut analyzer = StaticEffectAnalyzer {
            module: module.clone(),
            source: source.clone(),
            sources: &self.sources,
            semantics: &semantics,
            commands: &commands,
            summary: ModuleEffectSummary::default(),
            active_functions: BTreeSet::new(),
            function_body: true,
            internal_value: false,
            control,
            visited_functions: BTreeSet::new(),
        };
        let definition = self.sources.script(module).and_then(|script| {
            script
                .statements()
                .iter()
                .find_map(|statement| match statement.kind() {
                    StatementKind::Function(function)
                        if function.name.span() == signature.declaration_span() =>
                    {
                        Some(function)
                    }
                    _ => None,
                })
        });
        if let Some(definition) = definition {
            analyzer
                .active_functions
                .insert((module.clone(), signature.declaration_span().start()));
            for parameter in &definition.parameters {
                analyzer.pattern_selections(&parameter.pattern);
            }
            analyzer.statements(&definition.body.statements);
        } else {
            analyzer
                .summary
                .push(ModuleEffect::OpaqueExternal, signature.declaration_span());
        }
        if control.limit_exceeded().is_some() {
            analyzer
                .summary
                .push(ModuleEffect::OpaqueExternal, signature.declaration_span());
        }
        analyzer.summary
    }

    /// The canonical acyclic dependency graph.
    #[must_use]
    pub const fn graph(&self) -> &ModuleGraph {
        &self.graph
    }

    /// Every canonical module's source and parsed syntax.
    #[must_use]
    pub const fn sources(&self) -> &ModuleSourceRegistry {
        &self.sources
    }

    /// Qualified module aliases and explicit alias re-exports.
    #[must_use]
    pub const fn aliases(&self) -> &ModuleAliasRegistry {
        &self.aliases
    }

    /// Static local, export, explicit-import, and lexical-reference tables.
    #[must_use]
    pub const fn names(&self) -> &ModuleNameRegistry {
        &self.names
    }

    /// Resolved annotations and named-function signatures.
    #[must_use]
    pub const fn types(&self) -> &ModuleTypeRegistry {
        &self.types
    }

    /// Typed action identities and exact declared requests.
    #[must_use]
    pub const fn actions(&self) -> &ModuleActionRegistry {
        &self.actions
    }

    /// Host-free direct and named-dependency-folded initializer effects.
    #[must_use]
    pub const fn effects(&self) -> &ModuleEffectRegistry {
        &self.effects
    }

    /// Resolves a qualified module path and its terminal nominal type name.
    #[must_use]
    pub fn resolve_nominal_type(
        &self,
        module: &ModuleId,
        qualified: &[&str],
    ) -> Option<&NominalType> {
        let (name, modules) = qualified.split_last()?;
        let owner = if modules.is_empty() {
            module
        } else {
            self.aliases.resolve(module, modules)?
        };
        if !modules.is_empty() && self.names.export(owner, name).is_none() {
            return None;
        }
        let (owner, name) = self
            .aliases
            .selected_entity(owner, name)
            .unwrap_or((owner, name));
        self.types.nominal(owner, name)
    }

    /// Resolves a qualified compiled operation through local aliases and
    /// explicit alias re-exports.
    #[must_use]
    pub fn resolve_operation(
        &self,
        module: &ModuleId,
        qualified: &[&str],
    ) -> Option<OperationDescriptor> {
        let (owner, name) = self.aliases.resolve_entity(module, qualified)?;
        standard_operation(owner, name)
    }

    pub(crate) fn runtime_binding_types(&self) -> RuntimeBindingTypes {
        self.runtime_binding_types_in_context(vec![Arc::new(self.clone())])
    }

    pub(crate) fn runtime_binding_types_in_context(
        &self,
        programs: Vec<Arc<ModuleProgram>>,
    ) -> RuntimeBindingTypes {
        let mut by_source = BTreeMap::new();
        let mut functions_by_source = BTreeMap::new();
        let mut annotations_by_source = BTreeMap::new();
        let mut nominal_references_by_source = BTreeMap::new();
        let mut modules_by_source = BTreeMap::new();
        let mut operation_types_by_source = BTreeMap::new();
        let mut expression_types_by_source = BTreeMap::new();
        let mut inferred_maps_by_source = BTreeMap::new();
        for entry in self.sources.entries() {
            let types = self.types.by_module.get(entry.module());
            by_source.insert(
                entry.source().id(),
                types.map_or_else(Vec::new, |types| types.bindings.clone()),
            );
            functions_by_source.insert(
                entry.source().id(),
                types.map_or_else(Vec::new, |types| types.functions.clone()),
            );
            annotations_by_source.insert(
                entry.source().id(),
                types.map_or_else(Vec::new, |types| types.annotations.clone()),
            );
            nominal_references_by_source.insert(
                entry.source().id(),
                types.map_or_else(Vec::new, |types| types.nominal_references.clone()),
            );
            operation_types_by_source.insert(
                entry.source().id(),
                self.types
                    .operation_types
                    .get(entry.module())
                    .cloned()
                    .unwrap_or_default(),
            );
            if let Some(types) = self.types.expression_types.get(entry.module()) {
                expression_types_by_source.insert(entry.source().id(), types.clone());
            }
            if let Some(maps) = self.types.inferred_maps.get(entry.module()) {
                inferred_maps_by_source.insert(entry.source().id(), maps.clone());
            }
            modules_by_source.insert(entry.source().id(), entry.module().clone());
        }
        RuntimeBindingTypes {
            by_source,
            functions_by_source,
            annotations_by_source,
            nominal_references_by_source,
            operation_types_by_source,
            expression_types_by_source,
            inferred_maps_by_source,
            modules_by_source,
            nominals_by_module: self
                .types
                .by_module
                .iter()
                .map(|(module, types)| (module.clone(), types.nominals.clone()))
                .collect(),
            aliases: self.aliases.clone(),
            context: RuntimeTypeContext {
                programs,
                cells: Vec::new(),
            },
        }
    }
}

/// Recursively resolves, reads, decodes, parses, and graphs OPAAL modules.
pub struct ModuleProgramLoader<'a> {
    resolver: ModuleResolver<'a>,
    source_loader: &'a dyn ModuleSourceLoader,
    allow_project: bool,
    root_arguments: bool,
    source_ids: BTreeMap<ModuleId, SourceId>,
    source_id_start: u32,
}

enum PendingModuleImport {
    Local {
        requested: PathBuf,
        span: Span,
    },
    Standard {
        namespace: String,
        module: String,
        span: Span,
    },
    Project {
        namespace: String,
        module: String,
        span: Span,
    },
}

impl<'a> ModuleProgramLoader<'a> {
    /// Creates a program loader over injected path and source capabilities.
    #[must_use]
    pub fn new(
        canonicalizer: &'a dyn ModuleCanonicalizer,
        source_loader: &'a dyn ModuleSourceLoader,
    ) -> Self {
        Self {
            resolver: ModuleResolver::new(canonicalizer),
            source_loader,
            allow_project: false,
            root_arguments: true,
            source_ids: BTreeMap::new(),
            source_id_start: 0,
        }
    }

    /// Creates a loader for an explicitly selected, already validated project.
    #[must_use]
    pub(crate) fn for_project(
        canonicalizer: &'a dyn ModuleCanonicalizer,
        source_loader: &'a dyn ModuleSourceLoader,
    ) -> Self {
        Self {
            resolver: ModuleResolver::new(canonicalizer),
            source_loader,
            allow_project: true,
            root_arguments: false,
            source_ids: BTreeMap::new(),
            source_id_start: 0,
        }
    }

    /// Selects a source route without invocation arguments, such as a policy test.
    #[must_use]
    pub fn without_script_arguments(mut self) -> Self {
        self.root_arguments = false;
        self
    }

    pub(crate) fn with_source_ids(
        mut self,
        source_ids: BTreeMap<ModuleId, SourceId>,
        start: u32,
    ) -> Self {
        self.source_ids = source_ids;
        self.source_id_start = start;
        self
    }

    /// Loads one root and every reachable static import without executing any
    /// source statement.
    pub fn load(&self, requested: &Path) -> Result<ModuleProgram, ModuleProgramError> {
        let report = self.analyze(requested);
        match report.program {
            Some(program) => Ok(program),
            None => Err(report
                .issues
                .into_iter()
                .next()
                .expect("an incomplete module analysis has an issue")
                .error),
        }
    }

    /// Loads one module program and retains enough source context to render a
    /// frontend diagnostic if construction fails.
    pub fn load_for_frontend(
        &self,
        requested: &Path,
    ) -> Result<ModuleProgram, ModuleProgramLoadError> {
        let report = self.analyze(requested);
        match report.program {
            Some(program) => Ok(program),
            None => {
                let error = report
                    .issues
                    .into_iter()
                    .next()
                    .expect("an incomplete module analysis has an issue")
                    .error;
                Err(ModuleProgramLoadError::new(error, &report.sources))
            }
        }
    }

    /// Loads one command-aware module program while retaining source context
    /// for frontend diagnostics.
    pub fn load_for_frontend_with_commands(
        &self,
        requested: &Path,
        commands: &CommandRegistry,
    ) -> Result<ModuleProgram, ModuleProgramLoadError> {
        let report = self.analyze_with_commands(requested, commands);
        match report.program {
            Some(program) => Ok(program),
            None => {
                let error = report
                    .issues
                    .into_iter()
                    .next()
                    .expect("an incomplete module analysis has an issue")
                    .error;
                Err(ModuleProgramLoadError::new(error, &report.sources))
            }
        }
    }

    /// Analyzes one root and every reachable static import without executing
    /// source. Discovery accumulates independent branch failures while
    /// retaining every decoded source available for later diagnostics. On a
    /// complete graph, name analysis accumulates independent export, import,
    /// binding, and reference failures. On clean names, signature analysis
    /// accumulates independent annotation, known-call, and result failures.
    #[must_use]
    pub fn analyze(&self, requested: &Path) -> ModuleAnalysisReport {
        self.complete_without_cancellation(
            self.analyze_controlled(requested, &AnalysisControl::never()),
        )
    }

    /// Analyzes with cooperative cancellation and never exposes a partial
    /// diagnostic report or program when cancellation wins.
    #[must_use]
    pub fn analyze_controlled(
        &self,
        requested: &Path,
        control: &AnalysisControl,
    ) -> ModuleAnalysisOutcome {
        self.analyze_with_limits_controlled(requested, control, self.default_limits())
    }

    /// Analyzes with explicit deterministic resource ceilings.
    #[must_use]
    pub fn analyze_with_limits(
        &self,
        requested: &Path,
        limits: AnalysisLimits,
    ) -> ModuleAnalysisReport {
        self.complete_without_cancellation(self.analyze_with_limits_controlled(
            requested,
            &AnalysisControl::never(),
            limits,
        ))
    }

    /// Analyzes with cooperative cancellation and explicit resource ceilings.
    #[must_use]
    pub fn analyze_with_limits_controlled(
        &self,
        requested: &Path,
        control: &AnalysisControl,
        limits: AnalysisLimits,
    ) -> ModuleAnalysisOutcome {
        self.analyze_internal(requested, None, control, limits)
    }

    /// Performs full non-executing analysis, including static pipeline carrier
    /// checking against the injected command registry.
    ///
    /// Pipeline checking walks every retained parsed source even when an earlier
    /// graph, name, or signature phase failed. It never expands a word or probes
    /// an executable. The execution loaders continue to use [`Self::analyze`]
    /// so runtime preflight retains its established error surface.
    #[must_use]
    pub fn analyze_with_commands(
        &self,
        requested: &Path,
        commands: &CommandRegistry,
    ) -> ModuleAnalysisReport {
        self.complete_without_cancellation(self.analyze_with_commands_controlled(
            requested,
            commands,
            &AnalysisControl::never(),
        ))
    }

    /// Performs full command-aware analysis with cooperative cancellation.
    #[must_use]
    pub fn analyze_with_commands_controlled(
        &self,
        requested: &Path,
        commands: &CommandRegistry,
        control: &AnalysisControl,
    ) -> ModuleAnalysisOutcome {
        self.analyze_with_commands_and_limits_controlled(
            requested,
            commands,
            control,
            self.default_limits(),
        )
    }

    /// Performs command-aware analysis with explicit deterministic ceilings.
    #[must_use]
    pub fn analyze_with_commands_and_limits(
        &self,
        requested: &Path,
        commands: &CommandRegistry,
        limits: AnalysisLimits,
    ) -> ModuleAnalysisReport {
        self.complete_without_cancellation(self.analyze_with_commands_and_limits_controlled(
            requested,
            commands,
            &AnalysisControl::never(),
            limits,
        ))
    }

    /// Performs command-aware controlled analysis with explicit ceilings.
    #[must_use]
    pub fn analyze_with_commands_and_limits_controlled(
        &self,
        requested: &Path,
        commands: &CommandRegistry,
        control: &AnalysisControl,
        limits: AnalysisLimits,
    ) -> ModuleAnalysisOutcome {
        self.analyze_internal(requested, Some(commands), control, limits)
    }

    fn default_limits(&self) -> AnalysisLimits {
        AnalysisLimits::default()
    }

    fn complete_without_cancellation(
        &self,
        outcome: ModuleAnalysisOutcome,
    ) -> ModuleAnalysisReport {
        match outcome {
            ModuleAnalysisOutcome::Complete(report) => *report,
            ModuleAnalysisOutcome::Cancelled => {
                unreachable!("a never-cancelled analysis control cannot cancel")
            }
            ModuleAnalysisOutcome::BudgetExceeded(exceeded) => ModuleAnalysisReport {
                sources: Vec::new(),
                issues: vec![ModuleAnalysisIssue::new(
                    ModuleProgramError::BudgetExceeded(exceeded),
                )],
                program: None,
                usage: AnalysisUsage::default(),
            },
        }
    }

    fn stopped_outcome(control: &AnalysisControl) -> ModuleAnalysisOutcome {
        control.limit_exceeded().map_or(
            ModuleAnalysisOutcome::Cancelled,
            ModuleAnalysisOutcome::BudgetExceeded,
        )
    }

    fn analyze_internal(
        &self,
        requested: &Path,
        commands: Option<&CommandRegistry>,
        control: &AnalysisControl,
        limits: AnalysisLimits,
    ) -> ModuleAnalysisOutcome {
        let control = control.for_run(limits);
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let root_result = self.resolver.resolve_root(requested);
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let root = match root_result {
            Ok(root) => root,
            Err(error) => {
                return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                    sources: Vec::new(),
                    issues: vec![ModuleAnalysisIssue::new(ModuleProgramError::Resolution(
                        error,
                    ))],
                    program: None,
                    usage: control.usage(),
                }));
            }
        };
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let mut graph = ModuleGraph::new(root.clone());
        let mut sources = ModuleSourceRegistry::default();
        let mut retained = Vec::new();
        let mut attempted = BTreeSet::new();
        let mut issues = Vec::new();
        self.discover_module(
            root,
            None,
            &mut graph,
            &mut sources,
            &mut retained,
            &mut attempted,
            &mut issues,
            &control,
            1,
        );
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let mut pipeline_issues = Vec::new();

        if !control.charge(
            AnalysisLimitKind::Diagnostics,
            analysis_issue_count(&issues),
        ) {
            return Self::stopped_outcome(&control);
        }

        if !issues.is_empty() {
            issues.extend(pipeline_issues);
            return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                sources: retained,
                issues,
                program: None,
                usage: control.usage(),
            }));
        }

        let aliases_result = ModuleAliasRegistry::analyze(&graph, &sources, &control);
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let aliases = match aliases_result {
            Ok(aliases) => aliases,
            Err(errors) => {
                if !control.charge(AnalysisLimitKind::Diagnostics, errors.len() as u64) {
                    return Self::stopped_outcome(&control);
                }
                let mut issues = errors
                    .into_iter()
                    .map(|error| {
                        ModuleAnalysisIssue::new(ModuleProgramError::Aliases(Box::new(error)))
                    })
                    .collect::<Vec<_>>();
                issues.extend(pipeline_issues);
                return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                    sources: retained,
                    issues,
                    program: None,
                    usage: control.usage(),
                }));
            }
        };
        let export_errors = aliases
            .by_module
            .values()
            .flat_map(|table| table.export_errors.iter())
            .cloned()
            .collect::<Vec<_>>();
        if !export_errors.is_empty() {
            let issues = export_errors
                .into_iter()
                .map(|error| ModuleAnalysisIssue::new(ModuleProgramError::Names(Box::new(error))))
                .collect();
            return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                sources: retained,
                issues,
                program: None,
                usage: control.usage(),
            }));
        }
        let default_commands;
        let name_commands = match commands {
            Some(commands) => commands,
            None => {
                default_commands = standard_registry();
                &default_commands
            }
        };
        let names_result = ModuleNameRegistry::analyze(
            &graph,
            &sources,
            &aliases,
            self.root_arguments,
            name_commands,
            &control,
        );
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let names = match names_result {
            Ok(names) => names,
            Err(errors) => {
                if !control.charge(AnalysisLimitKind::Diagnostics, errors.len() as u64) {
                    return Self::stopped_outcome(&control);
                }
                let mut issues = errors
                    .into_iter()
                    .map(|error| {
                        ModuleAnalysisIssue::new(ModuleProgramError::Names(Box::new(error)))
                    })
                    .collect::<Vec<_>>();
                issues.extend(pipeline_issues);
                return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                    sources: retained,
                    issues,
                    program: None,
                    usage: control.usage(),
                }));
            }
        };
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        if let Some(commands) = commands {
            for entry in &retained {
                if control.is_cancelled() {
                    return Self::stopped_outcome(&control);
                }
                if let Some(script) = entry.script() {
                    pipeline_issues.extend(
                        StaticPipelineAnalyzer::analyze(
                            entry.module(),
                            entry.source(),
                            script,
                            &names,
                            &aliases,
                            commands,
                            &control,
                        )
                        .into_iter()
                        .map(|error| {
                            ModuleAnalysisIssue::new(ModuleProgramError::Pipelines(Box::new(error)))
                        }),
                    );
                }
            }
            if !control.charge(
                AnalysisLimitKind::Diagnostics,
                analysis_issue_count(&pipeline_issues),
            ) {
                return Self::stopped_outcome(&control);
            }
        }
        let types_result =
            ModuleTypeRegistry::analyze(&graph, &sources, &aliases, &names, &control);
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let mut types = match types_result {
            Ok(types) => types,
            Err(errors) => {
                if !control.charge(AnalysisLimitKind::Diagnostics, errors.len() as u64) {
                    return Self::stopped_outcome(&control);
                }
                let mut issues = errors
                    .into_iter()
                    .map(|error| {
                        ModuleAnalysisIssue::new(ModuleProgramError::Signatures(Box::new(error)))
                    })
                    .collect::<Vec<_>>();
                issues.extend(pipeline_issues);
                return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                    sources: retained,
                    issues,
                    program: None,
                    usage: control.usage(),
                }));
            }
        };
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        let actions = match ModuleActionRegistry::analyze(
            &graph, &sources, &aliases, &mut types, &names, &control,
        ) {
            Ok(actions) => actions,
            Err(errors) => {
                if !control.charge(AnalysisLimitKind::Diagnostics, errors.len() as u64) {
                    return Self::stopped_outcome(&control);
                }
                let mut issues = errors
                    .into_iter()
                    .map(|error| {
                        ModuleAnalysisIssue::new(ModuleProgramError::Actions(Box::new(error)))
                    })
                    .collect::<Vec<_>>();
                issues.extend(pipeline_issues);
                return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                    sources: retained,
                    issues,
                    program: None,
                    usage: control.usage(),
                }));
            }
        };
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        if pipeline_issues
            .iter()
            .any(|issue| issue.severity() == Severity::Error)
        {
            return ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
                sources: retained,
                issues: pipeline_issues,
                program: None,
                usage: control.usage(),
            }));
        }
        let effects = ModuleEffectRegistry::analyze(
            &graph,
            &sources,
            &aliases,
            &names,
            name_commands,
            &control,
        );
        if control.is_cancelled() {
            return Self::stopped_outcome(&control);
        }
        ModuleAnalysisOutcome::Complete(Box::new(ModuleAnalysisReport {
            sources: retained,
            issues: pipeline_issues,
            program: Some(ModuleProgram {
                graph,
                root_arguments: self.root_arguments,
                sources,
                aliases,
                names,
                types,
                actions,
                effects,
            }),
            usage: control.usage(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn discover_module(
        &self,
        module: ModuleId,
        imported_by: Option<ModuleImport>,
        graph: &mut ModuleGraph,
        sources: &mut ModuleSourceRegistry,
        retained: &mut Vec<ModuleAnalysisSource>,
        attempted: &mut BTreeSet<ModuleId>,
        issues: &mut Vec<ModuleAnalysisIssue>,
        control: &AnalysisControl,
        depth: u64,
    ) {
        if control.is_cancelled() {
            return;
        }
        if !attempted.insert(module.clone()) {
            return;
        }
        if !control.observe(AnalysisLimitKind::Modules, graph.modules().len() as u64)
            || !control.observe(AnalysisLimitKind::ModuleDepth, depth)
        {
            return;
        }

        if control.is_cancelled() {
            return;
        }
        let remaining = control
            .remaining(AnalysisLimitKind::SourceBytes)
            .and_then(|remaining| usize::try_from(remaining).ok())
            .unwrap_or(usize::MAX);
        let read_limit = remaining.saturating_add(1);
        let bytes = if let Some(source) = standard_module_source(&module) {
            source.as_bytes()[..source.len().min(read_limit)].to_vec()
        } else {
            match self.source_loader.load_bounded(&module, read_limit) {
                Ok(bytes) => bytes,
                Err(cause) => {
                    issues.push(ModuleAnalysisIssue::new(ModuleProgramError::SourceRead {
                        module: module.clone(),
                        imported_by: imported_by.map(Box::new),
                        cause,
                    }));
                    return;
                }
            }
        };
        if !control.charge(AnalysisLimitKind::SourceBytes, bytes.len() as u64) {
            return;
        }
        if control.is_cancelled() {
            return;
        }
        let allocated = retained
            .iter()
            .filter(|entry| !self.source_ids.contains_key(entry.module()))
            .count();
        let source_id = match self.source_ids.get(&module).copied().or_else(|| {
            u32::try_from(allocated)
                .ok()
                .and_then(|offset| self.source_id_start.checked_add(offset))
                .map(SourceId::new)
        }) {
            Some(id) => id,
            None => {
                issues.push(ModuleAnalysisIssue::new(
                    ModuleProgramError::SourceIdentityExhausted,
                ));
                return;
            }
        };
        let source_name = module.path().to_string_lossy().into_owned();
        let source = match SourceFile::from_bytes(source_id, source_name, bytes) {
            Ok(source) => source,
            Err(error) => {
                issues.push(ModuleAnalysisIssue::new(ModuleProgramError::InvalidUtf8 {
                    module,
                    imported_by: imported_by.map(Box::new),
                    valid_up_to: error.utf8_error().valid_up_to(),
                }));
                return;
            }
        };
        let script = match parse_opaal_source(&source, &|| control.is_cancelled()) {
            ControlledParseOutcome::Cancelled => return,
            ControlledParseOutcome::Parsed(ParseOutcome::Complete(script)) => script,
            ControlledParseOutcome::Parsed(ParseOutcome::Incomplete(incomplete)) => {
                let reason = if source.slice(incomplete.span()) == Ok("@") {
                    "an `@` prefix requires a builtin name"
                } else {
                    incomplete.reason()
                };
                let diagnostic = Diagnostic::new(
                    Severity::Error,
                    "SYN002",
                    format!("incomplete input: {reason}"),
                )
                .with_primary(
                    incomplete.span(),
                    "input ends before this construct is complete",
                );
                retained.push(ModuleAnalysisSource {
                    module: module.clone(),
                    source: source.clone(),
                    script: None,
                });
                issues.push(ModuleAnalysisIssue::new(ModuleProgramError::Syntax {
                    module,
                    source: Box::new(source),
                    diagnostics: vec![diagnostic],
                }));
                return;
            }
            ControlledParseOutcome::Parsed(ParseOutcome::Invalid(diagnostics)) => {
                retained.push(ModuleAnalysisSource {
                    module: module.clone(),
                    source: source.clone(),
                    script: None,
                });
                issues.push(ModuleAnalysisIssue::new(ModuleProgramError::Syntax {
                    module,
                    source: Box::new(source),
                    diagnostics,
                }));
                return;
            }
        };
        if control.is_cancelled() {
            return;
        }
        let metrics = SyntaxMetrics::for_script(&script);
        if !control.charge(AnalysisLimitKind::AstNodes, metrics.nodes)
            || !control.observe(AnalysisLimitKind::TypeDepth, metrics.type_depth)
        {
            return;
        }

        let imports = script
            .statements()
            .iter()
            .flat_map(|statement| statement.kind().module_imports())
            .map(|import| match import.source() {
                opaal_syntax::ModuleImportSource::Local { path } => {
                    let quoted = source
                        .slice(path)
                        .expect("parsed import spans belong to their source");
                    PendingModuleImport::Local {
                        requested: PathBuf::from(&quoted[1..quoted.len() - 1]),
                        span: path,
                    }
                }
                opaal_syntax::ModuleImportSource::Standard {
                    namespace,
                    module: standard,
                    span,
                } => PendingModuleImport::Standard {
                    namespace: source
                        .slice(namespace.span())
                        .expect("standard namespace belongs to its source")
                        .to_owned(),
                    module: source
                        .slice(standard.span())
                        .expect("standard module belongs to its source")
                        .to_owned(),
                    span,
                },
                opaal_syntax::ModuleImportSource::Project {
                    namespace,
                    module: project,
                    span,
                } => PendingModuleImport::Project {
                    namespace: source
                        .slice(namespace.span())
                        .expect("project namespace belongs to its source")
                        .to_owned(),
                    module: source
                        .slice(project.span())
                        .expect("project module belongs to its source")
                        .to_owned(),
                    span,
                },
            })
            .collect::<Vec<_>>();
        sources.register(module.clone(), source.clone(), script.clone(), metrics);
        retained.push(ModuleAnalysisSource {
            module: module.clone(),
            source,
            script: Some(script),
        });

        if !self.allow_project {
            let project_span = sources.script(&module).and_then(|script| {
                script
                    .statements()
                    .iter()
                    .find_map(|statement| match statement.kind() {
                        StatementKind::Task(_) => Some(statement.span()),
                        _ => statement.kind().module_imports().find_map(|import| {
                            matches!(
                                import.source(),
                                opaal_syntax::ModuleImportSource::Project { .. }
                            )
                            .then_some(import.source().span())
                        }),
                    })
            });
            if let Some(span) = project_span {
                issues.push(ModuleAnalysisIssue::new(
                    ModuleProgramError::ProjectRequired {
                        module: module.clone(),
                        span,
                    },
                ));
                return;
            }
        }

        for pending in imports {
            if control.is_cancelled() {
                return;
            }
            let (import, recurse) = match pending {
                PendingModuleImport::Local { requested, span } => {
                    let import = match self.resolver.resolve_import(&module, &requested, span) {
                        Ok(import) => import,
                        Err(error) => {
                            issues.push(ModuleAnalysisIssue::new(ModuleProgramError::Resolution(
                                error,
                            )));
                            continue;
                        }
                    };
                    (import, true)
                }
                PendingModuleImport::Standard {
                    namespace,
                    module: standard,
                    span,
                } => {
                    if !is_standard_module(&namespace, &standard) {
                        issues.push(ModuleAnalysisIssue::new(ModuleProgramError::Aliases(
                            Box::new(ModuleAliasError::UnknownStandard {
                                module: module.clone(),
                                name: standard,
                                span,
                            }),
                        )));
                        continue;
                    }
                    let target = ModuleId::standard(&namespace, &standard);
                    let recurse = standard_module_source(&target).is_some();
                    (
                        ModuleImport {
                            importer: module.clone(),
                            requested: PathBuf::from(format!("{namespace}::{standard}")),
                            target,
                            span,
                        },
                        recurse,
                    )
                }
                PendingModuleImport::Project {
                    namespace,
                    module: project,
                    span,
                } => {
                    debug_assert!(self.allow_project);
                    let target = ModuleId::standard(&namespace, &project);
                    (
                        ModuleImport {
                            importer: module.clone(),
                            requested: PathBuf::from(format!("{namespace}::{project}")),
                            target,
                            span,
                        },
                        true,
                    )
                }
            };
            if let Err(error) = graph.add_import(import.clone()) {
                issues.push(ModuleAnalysisIssue::new(ModuleProgramError::Graph(error)));
                continue;
            }
            if !control.observe(AnalysisLimitKind::Modules, graph.modules().len() as u64) {
                return;
            }
            if !control.observe(AnalysisLimitKind::ModuleDepth, depth.saturating_add(1)) {
                return;
            }
            if recurse {
                self.discover_module(
                    import.target().clone(),
                    Some(import),
                    graph,
                    sources,
                    retained,
                    attempted,
                    issues,
                    control,
                    depth.saturating_add(1),
                );
            }
        }
    }
}

const STANDARD_OUTCOME_MODULE: &str = r#"export { Result, Option }

enum Result[T, E] {
    Ok(T),
    Err(E),
}

enum Option[T] {
    Some(T),
    None,
}
"#;

const STANDARD_PATH_MODULE: &str = r#"export { normalize, join, contained }
def normalize(input: Path) -> Path { throw "controlled operation unavailable" }
def join(root: Path, child: String) -> Path { throw "controlled operation unavailable" }
def contained(root: Path, target: Path) -> Path { throw "controlled operation unavailable" }
"#;

const STANDARD_FILESYSTEM_MODULE: &str = r#"export { read, write_atomic }
def read(target: Path, max_bytes: Int) -> Bytes { throw "controlled operation unavailable" }
def write_atomic(target: Path, bytes: Bytes) -> Null { throw "controlled operation unavailable" }
"#;

const STANDARD_TIME_MODULE: &str = r#"export { Timestamp, wall_now, monotonic_now }
type Timestamp = {}
def wall_now() -> Timestamp { throw "controlled operation unavailable" }
def monotonic_now() -> Int { throw "controlled operation unavailable" }
"#;

const STANDARD_VERSION_MODULE: &str = r#"export { Version, parse, render, matches }
type Version = {}
def parse(input: String) -> Version { throw "controlled operation unavailable" }
def render(input: Version) -> String { throw "controlled operation unavailable" }
def matches(range: String, version: Version) -> Bool { throw "controlled operation unavailable" }
"#;

const STANDARD_INTEGRITY_MODULE: &str = r#"export { sha256 }
def sha256(input: Bytes) -> String { throw "controlled operation unavailable" }
"#;

const STANDARD_URL_MODULE: &str = r#"export { Url, parse, render }
type Url = {}
def parse(input: String) -> Url { throw "controlled operation unavailable" }
def render(input: Url) -> String { throw "controlled operation unavailable" }
"#;

const STANDARD_HTTP_MODULE: &str = r#"import project::endpoints as endpoints
import project::secrets as secrets
export { SecretHeader, HttpResponse, secret_header, request }
type SecretHeader = {}
type HttpResponse = { status: Int, headers: Record, body: Bytes }
def secret_header(name: String, secret: secrets::SecretIdentity) -> SecretHeader { throw "controlled operation unavailable" }
def request(endpoint: endpoints::EndpointIdentity, method: String, headers: Record, secret: SecretHeader, body: Bytes, max_response_bytes: Int) -> HttpResponse { throw "controlled operation unavailable" }
"#;

const STANDARD_PROCESS_MODULE: &str = r#"import project::tools as tools
export { ToolResult, run }
type ToolResult = { status: Status, stdout: Bytes, stderr: Bytes }
def run(tool: tools::ToolIdentity, arguments: List[String]) -> ToolResult { throw "controlled operation unavailable" }
"#;

const STANDARD_DOCKER_MODULE: &str = r#"import std::outcome as outcome
export { Image, TargetIdentity, decode_image, inspect_image }
type Image = { id: String, os: String, architecture: String, variant: String, revision: outcome::Option[String], repo_digests: List[String] }
type TargetIdentity = {}
def decode_image(document: Record) -> Image { throw "compiled operation unavailable" }
def inspect_image(target: TargetIdentity, image: String) -> Image { throw "controlled operation unavailable" }
"#;

fn standard_module_source(module: &ModuleId) -> Option<&'static str> {
    let ModuleOrigin::Standard { namespace, module } = module.origin() else {
        return None;
    };
    if namespace != "std" {
        return None;
    }
    match module.as_str() {
        "outcome" => Some(STANDARD_OUTCOME_MODULE),
        "path" => Some(STANDARD_PATH_MODULE),
        "filesystem" => Some(STANDARD_FILESYSTEM_MODULE),
        "time" => Some(STANDARD_TIME_MODULE),
        "version" => Some(STANDARD_VERSION_MODULE),
        "integrity" => Some(STANDARD_INTEGRITY_MODULE),
        "url" => Some(STANDARD_URL_MODULE),
        "http" => Some(STANDARD_HTTP_MODULE),
        "process" => Some(STANDARD_PROCESS_MODULE),
        "docker" => Some(STANDARD_DOCKER_MODULE),
        _ => None,
    }
}

fn is_standard_module(namespace: &str, module: &str) -> bool {
    namespace == "std"
        && matches!(
            module,
            "value"
                | "math"
                | "random"
                | "io"
                | "string"
                | "list"
                | "record"
                | "outcome"
                | "data"
                | "path"
                | "filesystem"
                | "time"
                | "version"
                | "integrity"
                | "url"
                | "http"
                | "process"
                | "docker"
        )
}

fn parse_opaal_source(
    source: &SourceFile,
    is_cancelled: &dyn Fn() -> bool,
) -> ControlledParseOutcome {
    parse_opaal_with_control(source, is_cancelled)
}

fn analysis_issue_count(issues: &[ModuleAnalysisIssue]) -> u64 {
    issues
        .iter()
        .map(|issue| issue.error().diagnostics().len().max(1) as u64)
        .sum()
}

/// Deterministic syntax measurements charged before semantic analysis begins.
///
/// `nodes` counts structural AST owners (statements, expressions, patterns,
/// type references, blocks/chains/pipelines/stages, command items, word parts,
/// and redirections). Identifiers and spans are payload, not separate nodes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SyntaxMetrics {
    nodes: u64,
    type_depth: u64,
    value_selection_spans: Vec<Span>,
    loop_spans: Vec<Span>,
    comprehension_spans: Vec<Span>,
    slice_spans: Vec<Span>,
    has_inline_map_candidate: bool,
    has_numeric_literal: bool,
    has_value_binding: bool,
}

impl SyntaxMetrics {
    fn for_script(script: &Script) -> Self {
        let mut metrics = Self {
            nodes: 1,
            type_depth: 0,
            value_selection_spans: Vec::new(),
            loop_spans: Vec::new(),
            comprehension_spans: Vec::new(),
            slice_spans: Vec::new(),
            has_inline_map_candidate: false,
            has_numeric_literal: false,
            has_value_binding: false,
        };
        metrics.statements(script.statements());
        metrics
    }

    fn statements(&mut self, statements: &[Statement]) {
        for statement in statements {
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: &Statement) {
        self.nodes += 1;
        match statement.kind() {
            StatementKind::ModuleImportGroup(entries) => {
                self.nodes += entries.len() as u64;
                for entry in entries {
                    if let Some(import) = entry.as_ref().members() {
                        self.nodes += import.members.len() as u64;
                    }
                }
            }
            StatementKind::ModuleMemberImport(import) => self.nodes += import.members.len() as u64,
            StatementKind::ModuleImport(_) | StatementKind::ModuleExport(_) => {}
            StatementKind::NominalType(declaration) => {
                for field in &declaration.fields {
                    self.type_reference(&field.value_type, 1);
                }
            }
            StatementKind::VariantType(declaration) => {
                for variant in &declaration.variants {
                    for payload in &variant.payload {
                        self.type_reference(payload, 1);
                    }
                }
            }
            StatementKind::Declaration(declaration) => {
                self.has_value_binding = true;
                self.pattern(&declaration.pattern);
                if let Some(annotation) = &declaration.type_annotation {
                    self.type_reference(annotation, 1);
                }
                self.expression(&declaration.value);
            }
            StatementKind::IndexedAssignment(assignment) => {
                self.has_value_binding = true;
                self.expression(&assignment.index);
                self.expression(&assignment.value);
            }
            StatementKind::Assignment(assignment) => {
                self.has_value_binding = true;
                self.expression(&assignment.value);
            }
            StatementKind::Environment(opaal_syntax::EnvironmentStatement::Export {
                value,
                ..
            }) => {
                self.expression(value);
            }
            StatementKind::Environment(opaal_syntax::EnvironmentStatement::Unset { .. }) => {}
            StatementKind::Function(function) => {
                for parameter in &function.parameters {
                    self.pattern(&parameter.pattern);
                    if let Some(annotation) = &parameter.type_annotation {
                        self.type_reference(annotation, 1);
                    }
                }
                if let Some(result) = &function.return_type {
                    self.type_reference(result, 1);
                }
                self.block(&function.body);
            }
            StatementKind::Action(action) => {
                for parameter in &action.parameters {
                    self.pattern(&parameter.pattern);
                    if let Some(annotation) = &parameter.type_annotation {
                        self.type_reference(annotation, 1);
                    }
                }
                self.type_reference(&action.return_type, 1);
                self.nodes += action.effects.len() as u64;
                self.block(&action.body);
            }
            StatementKind::Task(_) => {}
            StatementKind::If(statement) => {
                self.chain(&statement.condition);
                self.block(&statement.then_block);
                if let Some(branch) = &statement.else_branch {
                    match branch {
                        ElseBranch::Block(block) => self.block(block),
                        ElseBranch::If(statement) => {
                            self.nodes += 1;
                            self.chain(&statement.kind().condition);
                            self.block(&statement.kind().then_block);
                            if let Some(branch) = &statement.kind().else_branch {
                                self.else_branch(branch);
                            }
                        }
                    }
                }
            }
            StatementKind::While(statement) => {
                self.chain(&statement.condition);
                self.block(&statement.body);
            }
            StatementKind::For(loop_statement) => {
                if loop_statement.index.is_some()
                    || !matches!(loop_statement.binding, Pattern::Binding(_))
                {
                    self.pattern(&loop_statement.binding);
                    let span = statement.span();
                    if self
                        .loop_spans
                        .last()
                        .is_none_or(|outer| outer.end() < span.end())
                    {
                        self.loop_spans.push(span);
                    }
                }
                self.expression(&loop_statement.iterable);
                self.block(&loop_statement.body);
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value);
                for arm in &statement.arms {
                    self.nodes += 1;
                    self.pattern(&arm.pattern);
                    if let Some(guard) = &arm.guard {
                        self.expression(guard);
                    }
                    self.block(&arm.body);
                }
            }
            StatementKind::Try(statement) => {
                self.block(&statement.try_block);
                self.block(&statement.catch_block);
            }
            StatementKind::Throw(expression) => {
                self.expression(expression);
            }
            StatementKind::Control(ControlTransfer::Return(Some(expression))) => {
                self.expression(expression);
            }
            StatementKind::Control(
                ControlTransfer::Break | ControlTransfer::Continue | ControlTransfer::Return(None),
            ) => {}
            StatementKind::Job(job) => self.chain(&job.chain),
        }
    }

    fn else_branch(&mut self, branch: &ElseBranch) {
        match branch {
            ElseBranch::Block(block) => self.block(block),
            ElseBranch::If(statement) => {
                self.nodes += 1;
                self.chain(&statement.kind().condition);
                self.block(&statement.kind().then_block);
                if let Some(branch) = &statement.kind().else_branch {
                    self.else_branch(branch);
                }
            }
        }
    }

    fn block(&mut self, block: &Block) {
        self.nodes += 1;
        self.statements(&block.statements);
    }

    fn type_reference(&mut self, reference: &TypeReference, depth: u64) {
        self.nodes += 1;
        self.type_depth = self.type_depth.max(depth);
        let arguments = match &reference.kind {
            TypeReferenceKind::Named { arguments, .. } => arguments,
            TypeReferenceKind::Tuple(tuple) => &tuple.elements,
        };
        for argument in arguments {
            self.type_reference(argument, depth.saturating_add(1));
        }
    }

    fn pattern(&mut self, pattern: &Pattern) {
        self.pattern_nodes(pattern);
        for expression in opaal_syntax::value_matches_in_pattern(pattern, &|| false) {
            self.expression(expression);
        }
    }

    fn pattern_nodes(&mut self, pattern: &Pattern) {
        self.nodes += 1;
        match pattern {
            Pattern::Tuple(pattern) => {
                for element in &pattern.elements {
                    self.pattern_nodes(element);
                }
            }
            Pattern::List(pattern) => {
                for element in &pattern.elements {
                    self.pattern_nodes(element);
                }
            }
            Pattern::NominalRecord(pattern) => {
                for field in &pattern.fields {
                    self.pattern_nodes(&field.pattern);
                }
            }
            Pattern::Variant(pattern) => {
                for payload in &pattern.payload {
                    self.pattern_nodes(payload);
                }
            }
            Pattern::Literal(literal) => {
                self.has_numeric_literal |=
                    matches!(literal.kind(), LiteralKind::Integer | LiteralKind::Float);
            }
            Pattern::Wildcard(_) | Pattern::Binding(_) => {}
        }
    }

    fn expression(&mut self, expression: &Expression) -> u64 {
        self.nodes += 1;
        match expression.kind() {
            ExpressionKind::Literal(literal) => {
                self.has_numeric_literal |=
                    matches!(literal.kind(), LiteralKind::Integer | LiteralKind::Float);
                if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
                    self.word_parts(parts);
                }
                1
            }
            ExpressionKind::Tuple(tuple) => {
                let depth = 1_u64.saturating_add(
                    tuple
                        .elements
                        .iter()
                        .map(|element| self.expression(element))
                        .max()
                        .unwrap_or(1),
                );
                self.type_depth = self.type_depth.max(depth);
                depth
            }
            ExpressionKind::List(elements) => {
                let depth = 1_u64.saturating_add(
                    elements
                        .iter()
                        .map(|element| {
                            self.nodes += 1;
                            self.expression(element.expression())
                        })
                        .max()
                        .unwrap_or(1),
                );
                self.type_depth = self.type_depth.max(depth);
                depth
            }
            ExpressionKind::ListComprehension(comprehension) => {
                let span = expression.span();
                if self
                    .comprehension_spans
                    .last()
                    .is_none_or(|outer| outer.end() < span.end())
                {
                    self.comprehension_spans.push(span);
                }
                self.pattern(&comprehension.binding);
                for operand in [&comprehension.projection, &comprehension.iterable] {
                    self.expression(operand);
                }
                if let Some((_, filter)) = &comprehension.filter {
                    self.expression(filter);
                }
                1
            }
            ExpressionKind::Record(entries) => {
                for entry in entries {
                    if let RecordKey::DoubleQuoted(part) = &entry.key {
                        self.word_part(part);
                    }
                    self.expression(&entry.value);
                }
                1
            }
            ExpressionKind::NominalRecord(record) => {
                for field in &record.fields {
                    self.expression(&field.value);
                }
                1
            }
            ExpressionKind::Closure(closure) => {
                for parameter in &closure.parameters {
                    self.pattern(&parameter.pattern);
                    if let Some(annotation) = &parameter.type_annotation {
                        self.type_reference(annotation, 1);
                    }
                }
                if let Some(result) = &closure.result_type {
                    self.type_reference(result, 1);
                }
                self.chain(&closure.body);
                1
            }
            ExpressionKind::GroupedJob(chain) => {
                self.chain(chain);
                1
            }
            ExpressionKind::If(branch) => {
                let span = expression.span();
                if self
                    .value_selection_spans
                    .last()
                    .is_none_or(|outer| outer.end() < span.end())
                {
                    self.value_selection_spans.push(span);
                }
                let mut depth = 1;
                for arm in &branch.arms {
                    self.nodes += 1;
                    self.chain(&arm.condition);
                    depth = depth.max(self.expression(&arm.value));
                }
                depth.max(self.expression(&branch.fallback))
            }
            ExpressionKind::Match(selection) => {
                let span = expression.span();
                if self
                    .value_selection_spans
                    .last()
                    .is_none_or(|outer| outer.end() < span.end())
                {
                    self.value_selection_spans.push(span);
                }
                let mut depth = self.expression(&selection.subject);
                for arm in &selection.arms {
                    self.nodes += 1;
                    self.pattern_nodes(&arm.pattern);
                    for literal in arm.pattern.literals() {
                        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
                            self.word_parts(parts);
                        }
                    }
                    if let Some(guard) = &arm.guard {
                        depth = depth.max(self.expression(guard));
                    }
                    depth = depth.max(self.expression(&arm.value));
                }
                depth
            }
            ExpressionKind::Call(call) => {
                self.has_inline_map_candidate |= call.arguments.len() == 2
                    && call.type_arguments.is_empty()
                    && inline_map_callback(&call.arguments[1]).is_some();
                self.expression(&call.callee);
                for argument in &call.type_arguments {
                    self.type_reference(argument, 1);
                }
                for argument in &call.arguments {
                    self.expression(argument);
                }
                1
            }
            ExpressionKind::Index(index) => {
                self.expression(&index.target);
                self.expression(&index.index);
                1
            }
            ExpressionKind::Slice(slice) => {
                let span = expression.span();
                if self
                    .slice_spans
                    .last()
                    .is_none_or(|outer| outer.end() < span.end())
                {
                    self.slice_spans.push(span);
                }
                for operand in slice.operands() {
                    self.expression(operand);
                }
                1
            }
            ExpressionKind::Member(member) => {
                self.expression(&member.target);
                1
            }
            ExpressionKind::Unary(unary) => {
                self.expression(&unary.operand);
                1
            }
            ExpressionKind::Binary(binary) => {
                self.expression(&binary.left);
                self.expression(&binary.right);
                1
            }
            ExpressionKind::Name(_) | ExpressionKind::Builtin(_) | ExpressionKind::Qualified(_) => {
                1
            }
        }
    }

    fn chain(&mut self, chain: &ConditionalChain) {
        self.nodes += 1;
        for and_chain in chain.or_terms() {
            self.nodes += 1;
            for pipeline in and_chain.and_terms() {
                self.nodes += 1;
                for stage in pipeline.stages() {
                    self.nodes += 1;
                    match stage.kind() {
                        StageKind::Expression(expression) => {
                            self.expression(expression);
                        }
                        StageKind::Command(command) => {
                            self.word(command.head.word());
                            for item in &command.items {
                                self.nodes += 1;
                                match item.kind() {
                                    CommandItemKind::Word(word) => self.word(word),
                                    CommandItemKind::Closure(closure) => {
                                        for parameter in &closure.parameters {
                                            self.pattern(&parameter.pattern);
                                            if let Some(annotation) = &parameter.type_annotation {
                                                self.type_reference(annotation, 1);
                                            }
                                        }
                                        if let Some(result) = &closure.result_type {
                                            self.type_reference(result, 1);
                                        }
                                        self.chain(&closure.body);
                                    }
                                    CommandItemKind::Redirection(redirection) => {
                                        self.redirection(redirection.kind())
                                    }
                                    CommandItemKind::Spread(expression) => {
                                        self.expression(expression);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn word(&mut self, word: &Word) {
        self.nodes += 1;
        self.word_parts(word.parts());
    }

    fn word_parts(&mut self, parts: &[WordPart]) {
        for part in parts {
            self.word_part(part);
        }
    }

    fn word_part(&mut self, part: &WordPart) {
        self.nodes += 1;
        match part.kind() {
            WordPartKind::DoubleQuoted(parts) => self.word_parts(parts),
            WordPartKind::Interpolation(expression) => {
                self.expression(expression);
            }
            WordPartKind::Bare
            | WordPartKind::BareEscape
            | WordPartKind::SingleQuoted
            | WordPartKind::DoubleText
            | WordPartKind::DoubleEscape
            | WordPartKind::EscapedBrace => {}
        }
    }

    fn redirection(&mut self, redirection: &RedirectionKind) {
        self.nodes += 1;
        match redirection {
            RedirectionKind::Input { target, .. } => self.word(target),
            RedirectionKind::File(file) => self.word(&file.target),
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => {}
        }
    }
}

pub(crate) fn raw_script_requires_type_analysis(script: &Script) -> bool {
    let metrics = SyntaxMetrics::for_script(script);
    metrics.has_numeric_literal
        || metrics.has_value_binding
        || metrics.type_depth != 0
        || metrics.has_inline_map_candidate
        || script.module_imports().next().is_some()
        || script.statements().iter().any(|statement| {
            matches!(
                statement.kind(),
                StatementKind::NominalType(_) | StatementKind::VariantType(_)
            )
        })
}

/// A failure in the closed opaal module-alias and re-export namespace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleAliasError {
    UnknownMember {
        module: ModuleId,
        target: ModuleId,
        name: String,
        span: Span,
        declaration_span: Option<Span>,
    },
    UnknownStandard {
        module: ModuleId,
        name: String,
        span: Span,
    },
    Conflict {
        module: ModuleId,
        name: String,
        first_span: Span,
        duplicate_span: Span,
    },
    DuplicateExport {
        module: ModuleId,
        name: String,
        first_span: Span,
        duplicate_span: Span,
    },
}

impl ModuleAliasError {
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        match self {
            Self::UnknownMember { module, .. }
            | Self::UnknownStandard { module, .. }
            | Self::Conflict { module, .. }
            | Self::DuplicateExport { module, .. } => module,
        }
    }

    #[must_use]
    pub fn diagnostic(&self) -> Diagnostic {
        match self {
            Self::UnknownMember {
                span,
                declaration_span,
                ..
            } => {
                let diagnostic = Diagnostic::new(Severity::Error, "MOD014", self.to_string())
                    .with_primary(*span, "this member is not exported by the selected module");
                if let Some(declaration) = declaration_span {
                    diagnostic.with_secondary(*declaration, "this declaration is private")
                } else {
                    diagnostic
                }
            }
            Self::UnknownStandard { span, .. } => {
                Diagnostic::new(Severity::Error, "MOD010", self.to_string()).with_primary(
                    *span,
                    "this standard module is not in the compiled manifest",
                )
            }
            Self::Conflict {
                first_span,
                duplicate_span,
                ..
            } => Diagnostic::new(Severity::Error, "MOD011", self.to_string())
                .with_primary(*duplicate_span, "this alias conflicts")
                .with_secondary(*first_span, "the name is first declared here"),
            Self::DuplicateExport {
                first_span,
                duplicate_span,
                ..
            } => Diagnostic::new(Severity::Error, "MOD012", self.to_string())
                .with_primary(*duplicate_span, "this alias is exported again")
                .with_secondary(*first_span, "the alias is first exported here"),
        }
    }
}

impl fmt::Display for ModuleAliasError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownMember { target, name, .. } => write!(
                formatter,
                "module `{}` does not export `{name}`",
                target.path().display()
            ),
            Self::UnknownStandard { name, .. } => {
                write!(formatter, "unknown standard module `std::{name}`")
            }
            Self::Conflict { name, .. } => write!(formatter, "module alias `{name}` conflicts"),
            Self::DuplicateExport { name, .. } => {
                write!(
                    formatter,
                    "module alias `{name}` is exported more than once"
                )
            }
        }
    }
}

impl std::error::Error for ModuleAliasError {}

/// A failure while building explicit module export and lexical-name tables.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleNameError {
    /// A prefixed reference or former implicit builtin spelling failed admission.
    Builtin {
        module: ModuleId,
        reference_span: Span,
        message: String,
        type_arguments: Option<Span>,
    },
    /// A lexical declaration attempts to occupy a reserved dynamic name.
    ReservedBinding {
        module: ModuleId,
        name: String,
        declaration_span: Span,
    },
    /// An export list names no top-level lexical declaration or function.
    UnknownExport {
        module: ModuleId,
        name: String,
        export_span: Span,
    },
    /// A prefix selects no source-local top-level declaration.
    UnmatchedExportPrefix {
        module: ModuleId,
        prefix: String,
        export_span: Span,
    },
    /// One module exports the same name more than once.
    DuplicateExport {
        module: ModuleId,
        name: String,
        first_span: Span,
        duplicate_span: Span,
    },
    /// A lexical read has no binding visible at its source position.
    UnknownReference {
        module: ModuleId,
        name: String,
        reference_span: Span,
    },
    /// One static lexical scope declares the same binding more than once.
    DuplicateBinding {
        module: ModuleId,
        name: String,
        first_span: Span,
        duplicate_span: Span,
    },
    /// An assignment targets a read-only lexical or dynamic binding.
    ImmutableAssignment {
        module: ModuleId,
        name: String,
        assignment_span: Span,
        declaration_span: Option<Span>,
    },
    /// An assignment crosses a callable's immutable by-value capture boundary.
    CapturedAssignment {
        module: ModuleId,
        name: String,
        assignment_span: Span,
        declaration_span: Span,
    },
}

impl ModuleNameError {
    /// The module whose declaration directly failed.
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        match self {
            Self::Builtin { module, .. }
            | Self::ReservedBinding { module, .. }
            | Self::UnknownExport { module, .. }
            | Self::UnmatchedExportPrefix { module, .. }
            | Self::DuplicateExport { module, .. }
            | Self::UnknownReference { module, .. }
            | Self::DuplicateBinding { module, .. }
            | Self::ImmutableAssignment { module, .. }
            | Self::CapturedAssignment { module, .. } => module,
        }
    }

    /// The structured source diagnostic for this name failure.
    #[must_use]
    pub fn diagnostic(&self) -> Diagnostic {
        match self {
            Self::Builtin {
                reference_span,
                message,
                type_arguments,
                ..
            } => {
                let diagnostic = Diagnostic::new(Severity::Error, "MOD027", message)
                    .with_primary(*reference_span, message);
                match type_arguments {
                    Some(span) => diagnostic.with_secondary(*span, "remove these type arguments"),
                    None => diagnostic,
                }
            }
            Self::ReservedBinding {
                declaration_span,
                name,
                ..
            } => Diagnostic::new(Severity::Error, "MOD011", self.to_string()).with_primary(
                *declaration_span,
                format!("`{name}` is a reserved dynamic binding"),
            ),
            Self::UnknownExport {
                export_span, name, ..
            } => Diagnostic::new(Severity::Error, "MOD005", self.to_string()).with_primary(
                *export_span,
                format!("no top-level declaration or function named `{name}`"),
            ),
            Self::UnmatchedExportPrefix { export_span, .. } => {
                Diagnostic::new(Severity::Error, "MOD005", self.to_string()).with_primary(
                    *export_span,
                    "prefix matches no local top-level declaration",
                )
            }
            Self::DuplicateExport {
                first_span,
                duplicate_span,
                ..
            } => Diagnostic::new(Severity::Error, "MOD006", self.to_string())
                .with_primary(*duplicate_span, "this name is exported again")
                .with_secondary(*first_span, "first exported here"),
            Self::UnknownReference {
                name,
                reference_span,
                ..
            } => Diagnostic::new(Severity::Error, "MOD009", self.to_string()).with_primary(
                *reference_span,
                format!("no lexical binding named `{name}` is visible here"),
            ),
            Self::DuplicateBinding {
                first_span,
                duplicate_span,
                ..
            } => Diagnostic::new(Severity::Error, "MOD010", self.to_string())
                .with_primary(*duplicate_span, "this binding is declared again")
                .with_secondary(*first_span, "the binding was first declared here"),
            Self::ImmutableAssignment {
                assignment_span,
                declaration_span,
                ..
            } => match declaration_span {
                Some(declaration_span) => {
                    Diagnostic::new(Severity::Error, "BND001", self.to_string())
                        .with_primary(
                            *assignment_span,
                            "this assignment targets a read-only binding",
                        )
                        .with_secondary(*declaration_span, "the immutable binding is declared here")
                }
                None => Diagnostic::new(Severity::Error, "BND001", self.to_string()).with_primary(
                    *assignment_span,
                    "this assignment targets a read-only binding",
                ),
            },
            Self::CapturedAssignment {
                assignment_span,
                declaration_span,
                ..
            } => Diagnostic::new(Severity::Error, "BND003", self.to_string())
                .with_primary(
                    *assignment_span,
                    "callables capture outer bindings as immutable values",
                )
                .with_secondary(*declaration_span, "the captured binding is declared here"),
        }
    }
}

impl fmt::Display for ModuleNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin { message, .. } => formatter.write_str(message),
            Self::ReservedBinding { module, name, .. } => write!(
                formatter,
                "module `{}` cannot declare reserved binding `{name}`",
                module.path().display()
            ),
            Self::UnknownExport { module, name, .. } => write!(
                formatter,
                "module `{}` cannot export unknown name `{name}`",
                module.path().display()
            ),
            Self::UnmatchedExportPrefix { prefix, .. } => write!(
                formatter,
                "export prefix `{prefix}*` matches no local top-level declaration"
            ),
            Self::DuplicateExport { module, name, .. } => write!(
                formatter,
                "module `{}` exports `{name}` more than once",
                module.path().display()
            ),
            Self::UnknownReference { module, name, .. } => write!(
                formatter,
                "module `{}` references unknown binding `{name}`",
                module.path().display()
            ),
            Self::DuplicateBinding { module, name, .. } => write!(
                formatter,
                "module `{}` declares binding `{name}` more than once in one scope",
                module.path().display()
            ),
            Self::ImmutableAssignment { module, name, .. } => write!(
                formatter,
                "module `{}` assigns to immutable binding `{name}`",
                module.path().display()
            ),
            Self::CapturedAssignment { module, name, .. } => write!(
                formatter,
                "module `{}` assigns to captured binding `{name}`",
                module.path().display()
            ),
        }
    }
}

impl std::error::Error for ModuleNameError {}

fn empty_list_literal(expression: &Expression, control: &AnalysisControl) -> bool {
    if control.is_cancelled() {
        return false;
    }
    match expression.kind() {
        ExpressionKind::List(items) => items.iter().all(|item| {
            matches!(item, ListItem::Spread { operand, .. } if empty_list_literal(operand, control))
        }),
        _ => false,
    }
}

fn tuple_mismatch_span(
    mut expression: &Expression,
    expected: Option<&ValueType>,
    actual: Option<&ValueType>,
) -> Span {
    let whole = expression.span();
    while let ExpressionKind::GroupedJob(chain) = expression.kind() {
        let Some(inner) = single_value_expression(chain) else {
            return whole;
        };
        expression = inner;
    }
    if let (
        ExpressionKind::Tuple(tuple),
        Some(ValueType::Tuple(expected)),
        Some(ValueType::Tuple(actual)),
    ) = (expression.kind(), expected, actual)
        && expected.len() == actual.len()
        && let Some(((expected, actual), slot)) = expected
            .iter()
            .zip(actual)
            .zip(&tuple.elements)
            .find(|((expected, actual), _)| !expected.accepts_type(actual))
    {
        return tuple_mismatch_span(slot, Some(expected), Some(actual));
    }
    whole
}

fn list_literal(mut expression: &Expression) -> Option<&[ListItem]> {
    while let ExpressionKind::GroupedJob(chain) = expression.kind() {
        expression = single_value_expression(chain)?;
    }
    match expression.kind() {
        ExpressionKind::List(items) => Some(items),
        _ => None,
    }
}

fn direct_empty_list(expression: &Expression) -> bool {
    list_literal(expression).is_some_and(<[_]>::is_empty)
}

pub(crate) fn slice_target_expectation<'a>(
    target: &Expression,
    expected: Option<&'a ValueType>,
) -> Option<&'a ValueType> {
    expected.filter(|ty| matches!(ty, ValueType::List(_)) && list_literal(target).is_some())
}

/// A failure while resolving annotations or validating a known function call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleTypeError {
    NumberLiteral {
        module: ModuleId,
        span: Span,
        reason: crate::DecimalNumberError,
    },
    UnknownType {
        module: ModuleId,
        name: String,
        span: Span,
    },
    UnknownQualifiedReference {
        module: ModuleId,
        name: String,
        span: Span,
    },
    InvalidTypeArity {
        module: ModuleId,
        name: String,
        expected: usize,
        actual: usize,
        span: Span,
    },
    CallArity {
        module: ModuleId,
        name: String,
        call_span: Span,
        expected: usize,
        actual: usize,
        declaration_span: Span,
    },
    NonCallable {
        module: ModuleId,
        call_span: Span,
        actual: ValueType,
    },
    IntrinsicCallArity {
        module: ModuleId,
        name: &'static str,
        call_span: Span,
        expected: usize,
        actual: usize,
    },
    OperationCallArity {
        module: ModuleId,
        name: String,
        call_span: Span,
        expected: usize,
        actual: usize,
    },
    OperationGenericArity {
        module: ModuleId,
        name: String,
        call_span: Span,
        expected: usize,
        actual: usize,
    },
    ArgumentMismatch {
        module: ModuleId,
        name: String,
        parameter: String,
        argument_span: Span,
        expected: ValueType,
        actual: ValueType,
        parameter_span: Span,
    },
    DuplicateNominalField {
        module: ModuleId,
        name: String,
        field: String,
        first_span: Span,
        duplicate_span: Span,
    },
    UnknownNominalField {
        module: ModuleId,
        name: String,
        field: String,
        field_span: Span,
        declaration_span: Span,
    },
    MissingNominalField {
        module: ModuleId,
        name: String,
        field: String,
        construction_span: Span,
        field_span: Span,
    },
    IntrinsicArgumentMismatch {
        module: ModuleId,
        name: &'static str,
        argument_span: Span,
        expected: &'static str,
        actual: ValueType,
    },
    OperationCallbackMismatch {
        module: ModuleId,
        name: String,
        argument_span: Span,
        message: String,
    },
    OperationArgumentMismatch {
        module: ModuleId,
        name: String,
        argument_span: Span,
        expected: ValueType,
        actual: ValueType,
    },
    InvalidOperationStage {
        module: ModuleId,
        stage_span: Span,
    },
    UnknownOperation {
        module: ModuleId,
        name: String,
        span: Span,
    },
    AmbiguousOperationGeneric {
        module: ModuleId,
        name: String,
        parameter: String,
        call_span: Span,
    },
    ResultMismatch {
        module: ModuleId,
        name: String,
        result_span: Span,
        expected: ValueType,
        actual: ValueType,
        annotation_span: Span,
    },
    IfArmMismatch {
        module: ModuleId,
        span: Span,
        related_span: Span,
        expected: String,
        actual: String,
        contextual: bool,
    },
    MatchArmMismatch {
        module: ModuleId,
        span: Span,
        related_span: Span,
        expected: String,
        actual: String,
        contextual: bool,
    },
    ListSpreadValueMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    SpreadValueMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    SpreadElementMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    ThrowMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    ComprehensionFilterMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    ComprehensionProjectionMismatch {
        module: ModuleId,
        span: Span,
        expected: ValueType,
        actual: ValueType,
        expected_span: Span,
    },
    NotIterable {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    IndexedAssignmentTargetMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
        declaration_span: Span,
    },
    IndexedAssignmentIndexMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    SliceTargetMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    SliceEndpointMismatch {
        module: ModuleId,
        span: Span,
        actual: ValueType,
    },
    AssignmentMismatch {
        module: ModuleId,
        name: String,
        assignment_span: Span,
        expected: ValueType,
        actual: ValueType,
        declaration_span: Span,
    },
    BindingMismatch {
        module: ModuleId,
        name: String,
        value_span: Span,
        expected: ValueType,
        actual: ValueType,
        annotation_span: Span,
    },
    GenericArity {
        module: ModuleId,
        name: String,
        call_span: Span,
        expected: usize,
        actual: usize,
        declaration_span: Span,
    },
    AmbiguousGeneric {
        module: ModuleId,
        name: String,
        parameter: String,
        call_span: Span,
        parameter_span: Span,
    },
    UnsatisfiedConstraint {
        module: ModuleId,
        name: String,
        parameter: String,
        constraint: TypeConstraint,
        actual: ValueType,
        call_span: Span,
        parameter_span: Span,
    },
    GuardMismatch {
        module: ModuleId,
        guard_span: Span,
        actual: ValueType,
    },
    PatternTypeMismatch {
        module: ModuleId,
        pattern_span: Span,
        value_type: ValueType,
    },
    UnreachableMatchArm {
        module: ModuleId,
        arm_span: Span,
        covering_span: Span,
    },
    NonExhaustiveMatch {
        module: ModuleId,
        match_span: Span,
        nominal: NominalTypeId,
        missing: Vec<String>,
        declaration_span: Span,
    },
    NonExhaustiveMatchExpression {
        module: ModuleId,
        subject_span: Span,
        missing: Vec<String>,
        declaration_span: Option<Span>,
    },
}

impl ModuleTypeError {
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        match self {
            Self::NumberLiteral { module, .. }
            | Self::UnknownType { module, .. }
            | Self::UnknownQualifiedReference { module, .. }
            | Self::InvalidTypeArity { module, .. }
            | Self::CallArity { module, .. }
            | Self::NonCallable { module, .. }
            | Self::IntrinsicCallArity { module, .. }
            | Self::OperationCallArity { module, .. }
            | Self::OperationGenericArity { module, .. }
            | Self::ArgumentMismatch { module, .. }
            | Self::IfArmMismatch { module, .. }
            | Self::MatchArmMismatch { module, .. }
            | Self::DuplicateNominalField { module, .. }
            | Self::UnknownNominalField { module, .. }
            | Self::MissingNominalField { module, .. }
            | Self::IntrinsicArgumentMismatch { module, .. }
            | Self::OperationCallbackMismatch { module, .. }
            | Self::OperationArgumentMismatch { module, .. }
            | Self::InvalidOperationStage { module, .. }
            | Self::UnknownOperation { module, .. }
            | Self::AmbiguousOperationGeneric { module, .. }
            | Self::ResultMismatch { module, .. }
            | Self::ListSpreadValueMismatch { module, .. }
            | Self::SpreadValueMismatch { module, .. }
            | Self::SpreadElementMismatch { module, .. }
            | Self::ThrowMismatch { module, .. }
            | Self::NotIterable { module, .. }
            | Self::ComprehensionFilterMismatch { module, .. }
            | Self::ComprehensionProjectionMismatch { module, .. }
            | Self::IndexedAssignmentTargetMismatch { module, .. }
            | Self::IndexedAssignmentIndexMismatch { module, .. }
            | Self::SliceTargetMismatch { module, .. }
            | Self::SliceEndpointMismatch { module, .. }
            | Self::AssignmentMismatch { module, .. }
            | Self::BindingMismatch { module, .. }
            | Self::GenericArity { module, .. }
            | Self::AmbiguousGeneric { module, .. }
            | Self::UnsatisfiedConstraint { module, .. }
            | Self::GuardMismatch { module, .. }
            | Self::PatternTypeMismatch { module, .. }
            | Self::UnreachableMatchArm { module, .. }
            | Self::NonExhaustiveMatch { module, .. }
            | Self::NonExhaustiveMatchExpression { module, .. } => module,
        }
    }

    const fn primary_span(&self) -> Span {
        match self {
            Self::NumberLiteral { span, .. }
            | Self::UnknownType { span, .. }
            | Self::UnknownQualifiedReference { span, .. }
            | Self::InvalidTypeArity { span, .. } => *span,
            Self::CallArity { call_span, .. }
            | Self::NonCallable { call_span, .. }
            | Self::IntrinsicCallArity { call_span, .. }
            | Self::OperationCallArity { call_span, .. }
            | Self::OperationGenericArity { call_span, .. } => *call_span,
            Self::ArgumentMismatch { argument_span, .. }
            | Self::IntrinsicArgumentMismatch { argument_span, .. }
            | Self::OperationCallbackMismatch { argument_span, .. }
            | Self::OperationArgumentMismatch { argument_span, .. } => *argument_span,
            Self::InvalidOperationStage { stage_span, .. } => *stage_span,
            Self::UnknownOperation { span, .. } => *span,
            Self::AmbiguousOperationGeneric { call_span, .. } => *call_span,
            Self::DuplicateNominalField { duplicate_span, .. } => *duplicate_span,
            Self::UnknownNominalField { field_span, .. } => *field_span,
            Self::MissingNominalField {
                construction_span, ..
            } => *construction_span,
            Self::ResultMismatch { result_span, .. } => *result_span,
            Self::IfArmMismatch { span, .. } | Self::MatchArmMismatch { span, .. } => *span,
            Self::NonExhaustiveMatchExpression { subject_span, .. } => *subject_span,
            Self::ListSpreadValueMismatch { span, .. }
            | Self::SpreadValueMismatch { span, .. }
            | Self::SpreadElementMismatch { span, .. }
            | Self::ThrowMismatch { span, .. }
            | Self::NotIterable { span, .. }
            | Self::ComprehensionFilterMismatch { span, .. }
            | Self::ComprehensionProjectionMismatch { span, .. } => *span,
            Self::IndexedAssignmentTargetMismatch { span, .. }
            | Self::IndexedAssignmentIndexMismatch { span, .. }
            | Self::SliceTargetMismatch { span, .. }
            | Self::SliceEndpointMismatch { span, .. } => *span,
            Self::AssignmentMismatch {
                assignment_span, ..
            } => *assignment_span,
            Self::BindingMismatch { value_span, .. } => *value_span,
            Self::GenericArity { call_span, .. }
            | Self::AmbiguousGeneric { call_span, .. }
            | Self::UnsatisfiedConstraint { call_span, .. } => *call_span,
            Self::GuardMismatch { guard_span, .. } => *guard_span,
            Self::PatternTypeMismatch { pattern_span, .. } => *pattern_span,
            Self::UnreachableMatchArm { arm_span, .. } => *arm_span,
            Self::NonExhaustiveMatch { match_span, .. } => *match_span,
        }
    }

    #[must_use]
    pub fn diagnostic(&self) -> Diagnostic {
        match self {
            Self::NumberLiteral { span, .. } => {
                Diagnostic::new(Severity::Error, "SIG035", self.to_string())
                    .with_primary(*span, "invalid Number literal")
            }
            Self::UnknownType { span, name, .. } => {
                Diagnostic::new(Severity::Error, "SIG001", self.to_string())
                    .with_primary(*span, format!("unknown value type `{name}`"))
            }
            Self::UnknownQualifiedReference { span, .. } => {
                Diagnostic::new(Severity::Error, "MOD009", self.to_string())
                    .with_primary(*span, "no matching export or constructor is visible here")
            }
            Self::InvalidTypeArity {
                span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG002", self.to_string()).with_primary(
                *span,
                format!("expected {expected} type arguments, found {actual}"),
            ),
            Self::CallArity {
                call_span,
                declaration_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG003", self.to_string())
                .with_primary(
                    *call_span,
                    format!("expected {expected} arguments, found {actual}"),
                )
                .with_secondary(*declaration_span, "function declared here"),
            Self::NonCallable {
                call_span, actual, ..
            } => Diagnostic::new(Severity::Error, "SIG022", self.to_string()).with_primary(
                *call_span,
                format!("this value is `{actual}` and cannot be called"),
            ),
            Self::IntrinsicCallArity {
                call_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG003", self.to_string()).with_primary(
                *call_span,
                format!("expected {expected} arguments, found {actual}"),
            ),
            Self::OperationCallArity {
                call_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG003", self.to_string()).with_primary(
                *call_span,
                format!("expected {expected} arguments, found {actual}"),
            ),
            Self::OperationGenericArity {
                call_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG009", self.to_string()).with_primary(
                *call_span,
                format!("expected {expected} type arguments, found {actual}"),
            ),
            Self::ArgumentMismatch {
                argument_span,
                parameter_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG004", self.to_string())
                .with_primary(
                    *argument_span,
                    format!("this argument is `{actual}`, expected `{expected}`"),
                )
                .with_secondary(*parameter_span, "parameter type declared here"),
            Self::DuplicateNominalField {
                duplicate_span,
                first_span,
                field,
                ..
            } => Diagnostic::new(Severity::Error, "SIG014", self.to_string())
                .with_primary(*duplicate_span, format!("field `{field}` is repeated"))
                .with_secondary(*first_span, "field first supplied here"),
            Self::UnknownNominalField {
                field_span,
                declaration_span,
                field,
                ..
            } => Diagnostic::new(Severity::Error, "SIG015", self.to_string())
                .with_primary(*field_span, format!("unknown field `{field}`"))
                .with_secondary(*declaration_span, "nominal record declared here"),
            Self::MissingNominalField {
                construction_span,
                field_span,
                field,
                ..
            } => Diagnostic::new(Severity::Error, "SIG016", self.to_string())
                .with_primary(
                    *construction_span,
                    format!("required field `{field}` is missing"),
                )
                .with_secondary(*field_span, "field declared here"),
            Self::IntrinsicArgumentMismatch {
                argument_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG004", self.to_string()).with_primary(
                *argument_span,
                format!("this argument is `{actual}`, expected `{expected}`"),
            ),
            Self::OperationCallbackMismatch {
                argument_span,
                message,
                ..
            } => Diagnostic::new(Severity::Error, "OPR003", self.to_string())
                .with_primary(*argument_span, message),
            Self::OperationArgumentMismatch {
                argument_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG004", self.to_string()).with_primary(
                *argument_span,
                format!("this argument is `{actual}`, expected `{expected}`"),
            ),
            Self::InvalidOperationStage { stage_span, .. } => {
                Diagnostic::new(Severity::Error, "OPR001", self.to_string()).with_primary(
                    *stage_span,
                    "a pure value pipeline stage must resolve to a compiled operation",
                )
            }
            Self::UnknownOperation { span, name, .. } => {
                Diagnostic::new(Severity::Error, "OPR002", self.to_string()).with_primary(
                    *span,
                    format!("`{name}` is not exported by this compiled module"),
                )
            }
            Self::AmbiguousOperationGeneric {
                call_span,
                parameter,
                ..
            } => Diagnostic::new(Severity::Error, "SIG010", self.to_string()).with_primary(
                *call_span,
                format!("type parameter `{parameter}` is not uniquely inferred"),
            ),
            Self::ResultMismatch {
                result_span,
                annotation_span,
                expected,
                actual,
                ..
            } => Diagnostic::new(Severity::Error, "SIG005", self.to_string())
                .with_primary(
                    *result_span,
                    format!("this result is `{actual}`, expected `{expected}`"),
                )
                .with_secondary(*annotation_span, "function result type declared here"),
            Self::IfArmMismatch {
                span,
                related_span,
                expected,
                actual,
                contextual,
                ..
            }
            | Self::MatchArmMismatch {
                span,
                related_span,
                expected,
                actual,
                contextual,
                ..
            } => Diagnostic::new(
                Severity::Error,
                if matches!(self, Self::IfArmMismatch { .. }) {
                    "SIG025"
                } else {
                    "SIG034"
                },
                self.to_string(),
            )
            .with_primary(*span, format!("this arm supplies `{actual}`"))
            .with_secondary(
                *related_span,
                if *contextual {
                    format!("this context expects `{expected}`")
                } else {
                    format!("this arm supplies `{expected}`")
                },
            ),
            Self::ListSpreadValueMismatch { span, actual, .. }
            | Self::SpreadValueMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG020", self.to_string()).with_primary(
                    *span,
                    format!("this spread is `{actual}`; expected `List[T]`"),
                )
            }
            Self::SpreadElementMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG021", self.to_string()).with_primary(
                    *span,
                    format!("list elements are `{actual}` and cannot become command arguments"),
                )
            }
            Self::ThrowMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG007", self.to_string()).with_primary(
                    *span,
                    format!("this value is `{actual}`; throw requires `String` or `Error`"),
                )
            }
            Self::ComprehensionFilterMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG029", self.to_string())
                    .with_primary(*span, format!("this filter is `{actual}`, expected `Bool`"))
            }
            Self::ComprehensionProjectionMismatch {
                span,
                expected,
                actual,
                expected_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG030", self.to_string())
                .with_primary(
                    *span,
                    format!("this projection is `{actual}`, expected `{expected}`"),
                )
                .with_secondary(*expected_span, "expected list type comes from here"),
            Self::NotIterable { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG026", self.to_string()).with_primary(
                    *span,
                    format!("this value is `{actual}`; iteration requires `List` or `Range`"),
                )
            }
            Self::IndexedAssignmentTargetMismatch {
                span,
                actual,
                declaration_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG023", self.to_string())
                .with_primary(*span, format!("this target is `{actual}`, expected a List"))
                .with_secondary(*declaration_span, "binding type declared here"),
            Self::IndexedAssignmentIndexMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG024", self.to_string()).with_primary(
                    *span,
                    format!("this index is `{actual}`, expected Int or an integral Number"),
                )
            }
            Self::SliceTargetMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG031", self.to_string()).with_primary(
                    *span,
                    format!("this receiver is `{actual}`, expected List or String"),
                )
            }
            Self::SliceEndpointMismatch { span, actual, .. } => {
                Diagnostic::new(Severity::Error, "SIG032", self.to_string()).with_primary(
                    *span,
                    format!("this endpoint is `{actual}`, expected Int or an integral Number"),
                )
            }
            Self::AssignmentMismatch {
                assignment_span,
                expected,
                actual,
                declaration_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG008", self.to_string())
                .with_primary(
                    *assignment_span,
                    format!("this value is `{actual}`, expected `{expected}`"),
                )
                .with_secondary(*declaration_span, "binding type declared here"),
            Self::BindingMismatch {
                value_span,
                expected,
                actual,
                annotation_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG019", self.to_string())
                .with_primary(
                    *value_span,
                    format!("this value is `{actual}`, expected `{expected}`"),
                )
                .with_secondary(*annotation_span, "binding type declared here"),
            Self::GenericArity {
                call_span,
                expected,
                actual,
                declaration_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG009", self.to_string())
                .with_primary(
                    *call_span,
                    format!("expected {expected} type arguments, found {actual}"),
                )
                .with_secondary(*declaration_span, "generic callable declared here"),
            Self::AmbiguousGeneric {
                call_span,
                parameter,
                parameter_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG010", self.to_string())
                .with_primary(
                    *call_span,
                    format!("type parameter `{parameter}` is not uniquely inferred"),
                )
                .with_secondary(*parameter_span, "type parameter declared here"),
            Self::UnsatisfiedConstraint {
                call_span,
                constraint,
                actual,
                parameter_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG011", self.to_string())
                .with_primary(
                    *call_span,
                    format!("type `{actual}` does not satisfy `{constraint:?}`"),
                )
                .with_secondary(*parameter_span, "constraint declared here"),
            Self::GuardMismatch {
                guard_span, actual, ..
            } => Diagnostic::new(Severity::Error, "SIG012", self.to_string()).with_primary(
                *guard_span,
                format!("match guard is `{actual}`; expected `Bool`"),
            ),
            Self::PatternTypeMismatch {
                pattern_span,
                value_type,
                ..
            } => Diagnostic::new(Severity::Error, "SIG017", self.to_string()).with_primary(
                *pattern_span,
                format!("this pattern cannot match `{value_type}`"),
            ),
            Self::UnreachableMatchArm {
                arm_span,
                covering_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG018", self.to_string())
                .with_primary(*arm_span, "this match arm is unreachable")
                .with_secondary(*covering_span, "an earlier unguarded arm covers it"),
            Self::NonExhaustiveMatch {
                match_span,
                missing,
                declaration_span,
                ..
            } => Diagnostic::new(Severity::Error, "SIG013", self.to_string())
                .with_primary(
                    *match_span,
                    format!("missing unguarded variants: {}", missing.join(", ")),
                )
                .with_secondary(*declaration_span, "closed variant type declared here"),
            Self::NonExhaustiveMatchExpression {
                subject_span,
                missing,
                declaration_span,
                ..
            } => {
                let label = if missing.is_empty() {
                    "add an unguarded wildcard or binding arm".to_owned()
                } else {
                    format!("missing unguarded cases: {}", missing.join(", "))
                };
                let diagnostic = Diagnostic::new(Severity::Error, "SIG033", self.to_string())
                    .with_primary(*subject_span, label);
                if let Some(span) = declaration_span {
                    diagnostic.with_secondary(*span, "closed variant type declared here")
                } else {
                    diagnostic
                }
            }
        }
    }
}

impl fmt::Display for ModuleTypeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NumberLiteral { reason, .. } => {
                write!(formatter, "invalid Number literal: {reason}")
            }
            Self::IfArmMismatch {
                expected, actual, ..
            } => {
                write!(
                    formatter,
                    "if expression arm supplies `{actual}`, expected `{expected}`"
                )
            }
            Self::MatchArmMismatch {
                expected, actual, ..
            } => write!(
                formatter,
                "match expression arm supplies `{actual}`, expected `{expected}`"
            ),
            Self::NonExhaustiveMatchExpression { .. } => {
                formatter.write_str("match expression is not exhaustive")
            }
            Self::UnknownType { module, name, .. } => write!(
                formatter,
                "module `{}` uses unknown value type `{name}`",
                module.path().display()
            ),
            Self::UnknownQualifiedReference { module, name, .. } => write!(
                formatter,
                "module `{}` references unknown qualified name `{name}`",
                module.path().display()
            ),
            Self::InvalidTypeArity {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` gives type `{name}` {actual} arguments; expected {expected}",
                module.path().display()
            ),
            Self::CallArity {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` calls `{name}` with {actual} arguments; expected {expected}",
                module.path().display()
            ),
            Self::NonCallable { module, actual, .. } => write!(
                formatter,
                "module `{}` calls a non-callable `{actual}` value",
                module.path().display()
            ),
            Self::IntrinsicCallArity {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` calls intrinsic `{name}` with {actual} arguments; expected {expected}",
                module.path().display()
            ),
            Self::OperationCallArity {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` calls operation `{name}` with {actual} arguments; expected {expected}",
                module.path().display()
            ),
            Self::OperationGenericArity {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` supplies operation `{name}` {actual} type arguments; expected {expected}",
                module.path().display()
            ),
            Self::ArgumentMismatch {
                module,
                name,
                parameter,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` passes `{actual}` to `{name}` parameter `{parameter}`; expected `{expected}`",
                module.path().display()
            ),
            Self::DuplicateNominalField {
                module,
                name,
                field,
                ..
            } => write!(
                formatter,
                "module `{}` repeats field `{field}` while constructing `{name}`",
                module.path().display()
            ),
            Self::UnknownNominalField {
                module,
                name,
                field,
                ..
            } => write!(
                formatter,
                "module `{}` supplies unknown field `{field}` while constructing `{name}`",
                module.path().display()
            ),
            Self::MissingNominalField {
                module,
                name,
                field,
                ..
            } => write!(
                formatter,
                "module `{}` omits required field `{field}` while constructing `{name}`",
                module.path().display()
            ),
            Self::IntrinsicArgumentMismatch {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` passes `{actual}` to intrinsic `{name}`; expected `{expected}`",
                module.path().display()
            ),
            Self::OperationCallbackMismatch {
                module,
                name,
                message,
                ..
            } => write!(
                formatter,
                "module `{}` passes an invalid callback to `{name}`: {message}",
                module.path().display()
            ),
            Self::OperationArgumentMismatch {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` passes `{actual}` to operation `{name}`; expected `{expected}`",
                module.path().display()
            ),
            Self::InvalidOperationStage { module, .. } => write!(
                formatter,
                "module `{}` uses a non-operation in a pure value pipeline",
                module.path().display()
            ),
            Self::UnknownOperation { module, name, .. } => write!(
                formatter,
                "module `{}` calls unknown compiled operation `{name}`",
                module.path().display()
            ),
            Self::AmbiguousOperationGeneric {
                module,
                name,
                parameter,
                ..
            } => write!(
                formatter,
                "module `{}` cannot infer operation `{name}` type parameter `{parameter}`",
                module.path().display()
            ),
            Self::ResultMismatch {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` returns `{actual}` from `{name}`; expected `{expected}`",
                module.path().display()
            ),
            Self::ListSpreadValueMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` spreads `{actual}` inside a list literal; expected `List[T]`",
                module.path().display()
            ),
            Self::SpreadValueMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` spreads `{actual}` as command arguments; expected `List[T]`",
                module.path().display()
            ),
            Self::SpreadElementMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` spreads `{actual}` list elements that cannot become command arguments",
                module.path().display()
            ),
            Self::ThrowMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` throws `{actual}`; expected `String` or `Error`",
                module.path().display()
            ),
            Self::ComprehensionFilterMismatch { actual, .. } => write!(
                formatter,
                "list comprehension filter requires Bool, got `{actual}`"
            ),
            Self::ComprehensionProjectionMismatch {
                expected, actual, ..
            } => write!(
                formatter,
                "list comprehension projects `{actual}`, expected `{expected}`"
            ),
            Self::NotIterable { module, actual, .. } => write!(
                formatter,
                "module `{}` iterates `{actual}`; expected `List` or `Range`",
                module.path().display()
            ),
            Self::IndexedAssignmentTargetMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` uses indexed assignment on `{actual}`; expected a List target",
                module.path().display()
            ),
            Self::IndexedAssignmentIndexMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` uses index `{actual}`; indexed assignment requires Int or an integral Number",
                module.path().display()
            ),
            Self::SliceTargetMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` slices `{actual}`; a slice requires a List or String receiver",
                module.path().display()
            ),
            Self::SliceEndpointMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` uses `{actual}` as a slice endpoint; a slice requires Int or integral Number endpoints",
                module.path().display()
            ),
            Self::AssignmentMismatch {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` assigns `{actual}` to `{name}`; expected `{expected}`",
                module.path().display()
            ),
            Self::BindingMismatch {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` binds `{actual}` to `{name}`; expected `{expected}`",
                module.path().display()
            ),
            Self::GenericArity {
                module,
                name,
                expected,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` calls generic `{name}` with {actual} type arguments; expected {expected}",
                module.path().display()
            ),
            Self::AmbiguousGeneric {
                module,
                name,
                parameter,
                ..
            } => write!(
                formatter,
                "module `{}` cannot infer generic `{name}` parameter `{parameter}` exactly",
                module.path().display()
            ),
            Self::UnsatisfiedConstraint {
                module,
                name,
                parameter,
                constraint,
                actual,
                ..
            } => write!(
                formatter,
                "module `{}` instantiates `{name}` parameter `{parameter}` as `{actual}`, which does not satisfy `{constraint:?}`",
                module.path().display()
            ),
            Self::GuardMismatch { module, actual, .. } => write!(
                formatter,
                "module `{}` uses `{actual}` as a match guard; expected `Bool`",
                module.path().display()
            ),
            Self::PatternTypeMismatch {
                module, value_type, ..
            } => write!(
                formatter,
                "module `{}` uses a pattern that cannot match `{value_type}`",
                module.path().display()
            ),
            Self::UnreachableMatchArm { module, .. } => write!(
                formatter,
                "module `{}` contains an unreachable match arm",
                module.path().display()
            ),
            Self::NonExhaustiveMatch {
                module,
                nominal,
                missing,
                ..
            } => write!(
                formatter,
                "module `{}` has a non-exhaustive match on `{}`; missing {}",
                module.path().display(),
                nominal.name(),
                missing.join(", ")
            ),
        }
    }
}

impl std::error::Error for ModuleTypeError {}

/// A failure while constructing a recursively parsed module program.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleProgramError {
    /// A root or import request could not be canonicalized.
    Resolution(ModuleResolutionError),
    /// Canonical source bytes could not be read.
    SourceRead {
        module: ModuleId,
        imported_by: Option<Box<ModuleImport>>,
        cause: ModuleSourceError,
    },
    /// A source module was not valid UTF-8.
    InvalidUtf8 {
        module: ModuleId,
        imported_by: Option<Box<ModuleImport>>,
        valid_up_to: usize,
    },
    /// A loaded module was incomplete or invalid OPAAL syntax.
    Syntax {
        module: ModuleId,
        source: Box<SourceFile>,
        diagnostics: Vec<Diagnostic>,
    },
    /// An import violated the canonical graph contract.
    Graph(ModuleGraphError),
    /// A opaal alias, standard module, or explicit alias re-export was invalid.
    Aliases(Box<ModuleAliasError>),
    /// Static module export/import-name analysis failed.
    Names(Box<ModuleNameError>),
    /// Static type resolution or known-call validation failed.
    Signatures(Box<ModuleTypeError>),
    /// A typed action contract was invalid.
    Actions(Box<ModuleActionError>),
    /// Static command-pipeline carrier analysis failed.
    Pipelines(Box<ModulePipelineError>),
    /// Deterministic OPAAL analysis resource exhaustion.
    BudgetExceeded(AnalysisLimitExceeded),
    /// Project-only syntax appeared without an explicitly selected manifest.
    ProjectRequired { module: ModuleId, span: Span },
    /// More source identities were required than `SourceId` can represent.
    SourceIdentityExhausted,
}

impl ModuleProgramError {
    /// The source diagnostics represented by this failure.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        match self {
            Self::Resolution(error) => error.diagnostic().into_iter().collect(),
            Self::SourceRead { imported_by, .. } => imported_by
                .as_ref()
                .map(|import| {
                    Diagnostic::new(Severity::Error, "MOD003", self.to_string())
                        .with_primary(import.span(), "this module source could not be read")
                })
                .into_iter()
                .collect(),
            Self::InvalidUtf8 { imported_by, .. } => imported_by
                .as_ref()
                .map(|import| {
                    Diagnostic::new(Severity::Error, "MOD004", self.to_string())
                        .with_primary(import.span(), "this module source is not valid UTF-8")
                })
                .into_iter()
                .collect(),
            Self::Syntax { diagnostics, .. } => diagnostics.clone(),
            Self::Graph(ModuleGraphError::Cycle(cycle)) => vec![cycle.diagnostic()],
            Self::Aliases(error) => vec![error.diagnostic()],
            Self::Names(error) => vec![error.diagnostic()],
            Self::Signatures(error) => vec![error.diagnostic()],
            Self::Actions(error) => vec![error.diagnostic()],
            Self::ProjectRequired { span, .. } => vec![
                Diagnostic::new(
                    Severity::Error,
                    "PROJECT001",
                    "project syntax requires an explicitly selected opaal.toml",
                )
                .with_primary(*span, "use an explicit project operation"),
            ],
            Self::Pipelines(error) => vec![error.diagnostic().clone()],
            Self::Graph(ModuleGraphError::UnknownImporter(_))
            | Self::BudgetExceeded(_)
            | Self::SourceIdentityExhausted => Vec::new(),
        }
    }

    /// The canonical module directly associated with the failure, when one is
    /// available.
    #[must_use]
    pub const fn module(&self) -> Option<&ModuleId> {
        match self {
            Self::SourceRead { module, .. }
            | Self::InvalidUtf8 { module, .. }
            | Self::Syntax { module, .. }
            | Self::ProjectRequired { module, .. } => Some(module),
            Self::Aliases(error) => Some(error.module()),
            Self::Names(error) => Some(error.module()),
            Self::Signatures(error) => Some(error.module()),
            Self::Actions(error) => Some(error.module()),
            Self::Pipelines(error) => Some(error.module()),
            Self::Resolution(_)
            | Self::Graph(_)
            | Self::BudgetExceeded(_)
            | Self::SourceIdentityExhausted => None,
        }
    }
}

impl fmt::Display for ModuleProgramError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolution(error) => error.fmt(formatter),
            Self::SourceRead { module, cause, .. } => write!(
                formatter,
                "cannot read module `{}`: {cause}",
                module.path().display()
            ),
            Self::InvalidUtf8 {
                module,
                valid_up_to,
                ..
            } => write!(
                formatter,
                "module `{}` is not UTF-8 at byte {valid_up_to}",
                module.path().display()
            ),
            Self::Syntax { module, .. } => write!(
                formatter,
                "module `{}` contains invalid OPAAL syntax",
                module.path().display()
            ),
            Self::Graph(error) => error.fmt(formatter),
            Self::Aliases(error) => error.fmt(formatter),
            Self::Names(error) => error.fmt(formatter),
            Self::Signatures(error) => error.fmt(formatter),
            Self::Actions(error) => error.fmt(formatter),
            Self::Pipelines(error) => error.fmt(formatter),
            Self::BudgetExceeded(error) => error.fmt(formatter),
            Self::ProjectRequired { module, .. } => write!(
                formatter,
                "module `{}` requires an explicit project manifest",
                module.path().display()
            ),
            Self::SourceIdentityExhausted => {
                formatter.write_str("module program exhausted stable source identities")
            }
        }
    }
}

impl std::error::Error for ModuleProgramError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Resolution(error) => Some(error),
            Self::SourceRead { cause, .. } => Some(cause),
            Self::Graph(error) => Some(error),
            Self::Aliases(error) => Some(error.as_ref()),
            Self::Names(error) => Some(error),
            Self::Signatures(error) => Some(error),
            Self::Actions(error) => Some(error),
            Self::Pipelines(error) => Some(error),
            Self::InvalidUtf8 { .. }
            | Self::Syntax { .. }
            | Self::ProjectRequired { .. }
            | Self::BudgetExceeded(_)
            | Self::SourceIdentityExhausted => None,
        }
    }
}

/// A canonically identified, source-ordered module dependency graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleGraph {
    root: ModuleId,
    modules: BTreeSet<ModuleId>,
    imports: Vec<ModuleImport>,
    outgoing: BTreeMap<ModuleId, Vec<usize>>,
}

impl ModuleGraph {
    /// Starts a graph with one canonical root module.
    #[must_use]
    pub fn new(root: ModuleId) -> Self {
        Self {
            modules: BTreeSet::from([root.clone()]),
            root,
            imports: Vec::new(),
            outgoing: BTreeMap::new(),
        }
    }

    /// The graph's entry module.
    #[must_use]
    pub const fn root(&self) -> &ModuleId {
        &self.root
    }

    /// Every unique canonical module in stable identity order.
    pub fn modules(&self) -> impl ExactSizeIterator<Item = &ModuleId> {
        self.modules.iter()
    }

    /// Every accepted explicit import in insertion/source traversal order.
    #[must_use]
    pub fn imports(&self) -> &[ModuleImport] {
        &self.imports
    }

    fn dependency_order(&self, control: &AnalysisControl) -> Vec<ModuleId> {
        fn visit(
            graph: &ModuleGraph,
            module: &ModuleId,
            control: &AnalysisControl,
            visited: &mut BTreeSet<ModuleId>,
            order: &mut Vec<ModuleId>,
        ) {
            if control.is_cancelled() || !visited.insert(module.clone()) {
                return;
            }
            for index in graph.outgoing.get(module).into_iter().flatten() {
                visit(
                    graph,
                    graph.imports[*index].target(),
                    control,
                    visited,
                    order,
                );
            }
            order.push(module.clone());
        }
        let mut order = Vec::new();
        visit(self, self.root(), control, &mut BTreeSet::new(), &mut order);
        order
    }

    /// Adds one resolved import if its importer is known and it does not close a
    /// cycle. A rejected edge leaves the graph unchanged.
    pub fn add_import(&mut self, import: ModuleImport) -> Result<(), ModuleGraphError> {
        if !self.modules.contains(import.importer()) {
            return Err(ModuleGraphError::UnknownImporter(import.importer().clone()));
        }

        if let Some(path) = self.path_between(import.target(), import.importer()) {
            let mut imports = Vec::with_capacity(path.len() + 1);
            imports.push(import);
            imports.extend(path);
            return Err(ModuleGraphError::Cycle(ModuleCycle { imports }));
        }

        let importer = import.importer().clone();
        let target = import.target().clone();
        let index = self.imports.len();
        self.imports.push(import);
        self.outgoing.entry(importer).or_default().push(index);
        self.modules.insert(target);
        Ok(())
    }

    fn path_between(&self, start: &ModuleId, target: &ModuleId) -> Option<Vec<ModuleImport>> {
        let mut visited = BTreeSet::new();
        self.path_between_inner(start, target, &mut visited)
    }

    fn path_between_inner(
        &self,
        current: &ModuleId,
        target: &ModuleId,
        visited: &mut BTreeSet<ModuleId>,
    ) -> Option<Vec<ModuleImport>> {
        if current == target {
            return Some(Vec::new());
        }
        if !visited.insert(current.clone()) {
            return None;
        }

        for index in self.outgoing.get(current).into_iter().flatten() {
            let import = &self.imports[*index];
            if let Some(mut remainder) = self.path_between_inner(import.target(), target, visited) {
                let mut path = Vec::with_capacity(remainder.len() + 1);
                path.push(import.clone());
                path.append(&mut remainder);
                return Some(path);
            }
        }
        None
    }
}

/// A failure to add an import edge to a [`ModuleGraph`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleGraphError {
    /// The edge's importing module has not been reached by this graph.
    UnknownImporter(ModuleId),
    /// The edge would close an import cycle.
    Cycle(ModuleCycle),
}

impl fmt::Display for ModuleGraphError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownImporter(importer) => write!(
                formatter,
                "module graph does not contain importer `{}`",
                importer.path().display()
            ),
            Self::Cycle(cycle) => cycle.fmt(formatter),
        }
    }
}

impl std::error::Error for ModuleGraphError {}

/// The ordered import edges that close one cycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleCycle {
    imports: Vec<ModuleImport>,
}

impl ModuleCycle {
    /// The newly rejected edge first, followed by the existing path back to its
    /// importer.
    #[must_use]
    pub fn imports(&self) -> &[ModuleImport] {
        &self.imports
    }

    /// Builds a multi-source structured cycle diagnostic.
    ///
    /// The rejected edge is primary and the existing cycle edges are secondary.
    /// Rendering clients may group the labels by [`Span::source_id`].
    #[must_use]
    pub fn diagnostic(&self) -> Diagnostic {
        let first = self
            .imports
            .first()
            .expect("a module cycle always contains its rejected edge");
        let mut diagnostic = Diagnostic::new(Severity::Error, "MOD002", self.to_string())
            .with_primary(first.span(), "this import closes the cycle");
        for import in &self.imports[1..] {
            diagnostic = diagnostic.with_secondary(import.span(), "cycle continues here");
        }
        diagnostic
    }
}

impl fmt::Display for ModuleCycle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("module import cycle: ")?;
        let first = self
            .imports
            .first()
            .expect("a module cycle always contains its rejected edge");
        write!(formatter, "{}", first.importer().path().display())?;
        for import in &self.imports {
            write!(formatter, " -> {}", import.target().path().display())?;
        }
        Ok(())
    }
}
