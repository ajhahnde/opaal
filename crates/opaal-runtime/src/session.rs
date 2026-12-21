//! Persistent interactive session driver.
//!
//! A [`Session`] evaluates independently submitted edit buffers against one
//! retained scope, environment, logical working directory, and last status, so
//! an interactive client observes the same accumulated state a script would.
//! Each submitted buffer runs its statements in source order: pure statements
//! and `export`/`unset` reuse the shared scope and environment, an all-internal
//! pipeline moves owned structured carriers through the internal executor, and
//! an external foreground pipeline runs through the ordinary byte executor,
//! and maximal internal segments stream concurrently through owned process
//! pipes.
//! Parse and runtime failures are recoverable and leave the accumulated state
//! untouched; only a failure to write built-in output to the caller's sink is
//! fatal.
//!
//! Human presentation is selected only for a final structured carrier at an
//! unredirected interactive output terminal. An all-external pipeline retains
//! the existing process executor.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use opaal_platform::{
    DescriptorEndpoint, DescriptorReadError, DescriptorWriteError, DirectoryReadRequest,
    DirectoryStream, FileOpenMode, FileOpenRequest, JobSignal, Platform, ProcessGroupId,
};
#[cfg(test)]
use opaal_syntax::parse_opaal;
use opaal_syntax::{
    CommandHeadKind, CommandItemKind, ConditionalChain, Diagnostic, OutputMode, ParseOutcome,
    Script, Severity, SourceFile, SourceId, Span, StageKind, StatementKind, Word, WordPartKind,
    render_diagnostic,
};

use crate::background::{BackgroundJobs, ForegroundJobOutcome, QuarantinePolicy, escape_job_label};
use crate::builtin::{SessionState, standard_registry};
use crate::closure::OwnedClosureContext;
use crate::command::{CommandClassification, CommandRegistry};
use crate::eval::{
    Abort, CancellationToken, Clock, EvalLimits, EvaluationContext, EvaluationHost,
    EvaluationPolicy, ExpandedWord, HostedEvaluationFailure, HostedEvaluationOutcome,
    ReservedCommandDetails, ResourceBudget, RuntimeError, RuntimeErrorKind,
    evaluate_with_host_and_budget, expand_word_with_environment,
};
use crate::execute::{
    MixedPipelineControl, MixedSegment, aggregate_statuses, attach_secondary,
    execute_foreground_status, start_mixed_pipeline,
};
use crate::help::render_module_operation_help;
use crate::interactive_modules::{
    InteractiveModules, MAX_RETAINED_BYTES, MAX_RETAINED_ITEMS, MAX_RETAINED_SOURCE_BYTES,
    MAX_RETAINED_SOURCES, PrepareError, PreparedImports,
};
use crate::internal::{
    DEFAULT_MATERIALIZATION_LIMIT, InternalPayload, InternalPipelineOutcome, StageOutcome,
    execute_internal_pipeline_with_policy, execute_internal_suffix_with_policy, execute_stage,
};
use crate::job::JobPlacement;
use crate::module::{
    ModuleAliasRegistry, ModuleCanonicalizer, ModuleSourceLoader, RuntimeBindingTypes,
};
use crate::operation::OperationDescriptor;
use crate::operational::standard_source::StandardBinding;
use crate::outcome::{Refusal, RefusalReason};
use crate::plan::{
    ChildStartBudget, ExecutionPlan, InternalStdoutRoute, PlannedResolution, PlannedStage,
    SessionOptions, internal_stdout_route, plan_pipeline_with_options_and_binding_types, preflight,
};
use crate::presentation::{
    OutputDestination, TerminalPresentation, render_value, select_terminal_presentation,
    try_render_table,
};
use crate::resolve::ExecutableProbe;
use crate::script::declare_qualified_alias_values;
use crate::stream::{BytePull, ByteStream, StreamPull, ValueStream};
use crate::{
    Duration, Environment, NativeSessionSnapshot, Record, ScopeStack, Status, Table, Value,
};

pub use crate::background::{
    BackgroundFailure, BackgroundFailureReason, JobCommandError, JobNotice, JobNoticeError,
    JobNoticeId, JobNoticeKind, JobSnapshot, JobSnapshotState, LiveJob, LiveJobState,
};

/// The control decision produced by one submitted edit buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitOutcome {
    /// The session should keep reading; `current_status` holds the last result.
    Continued,
    /// `exit` requested session termination with this host exit code.
    Exit(u8),
    /// Evaluation was cooperatively cancelled and cannot be caught by source.
    Cancelled(crate::eval::Cancellation),
    /// An effectful operation was refused before host access or execution.
    Refused(Refusal),
}

/// A failure raised while submitting one edit buffer.
#[derive(Debug)]
pub enum SubmitError {
    /// A recoverable source diagnostic; the session state is unchanged.
    Diagnostic(String),
    /// A structured runtime failure plus its retained-source rendering. Module
    /// execution may re-render it with its complete program registry.
    Runtime {
        /// The source-spanned runtime failure.
        error: Box<RuntimeError>,
        /// The complete rendering over every retained evaluation source.
        rendered: String,
    },
    /// A fatal failure to write built-in output to the caller's sink.
    Output(io::Error),
}

impl SubmitError {
    /// The rendered recoverable diagnostic, or an empty string for a fatal
    /// output failure.
    #[must_use]
    pub fn render(&self) -> &str {
        match self {
            Self::Diagnostic(rendered) => rendered,
            Self::Runtime { rendered, .. } => rendered,
            Self::Output(_) => "",
        }
    }

    /// Whether this failure ends the session rather than being recoverable.
    #[must_use]
    pub const fn is_fatal(&self) -> bool {
        matches!(self, Self::Output(_))
    }
}

/// Persistent interactive session state and standard command registry.
pub struct Session {
    scope: ScopeStack,
    state: SessionState,
    options: SessionOptions,
    registry: CommandRegistry,
    policy: EvaluationPolicy,
    next_source: u64,
    jobs: Option<BackgroundJobs>,
    opaal_aliases: ModuleAliasRegistry,
    interactive_modules: InteractiveModules,
}

impl Session {
    /// Build a session from its initial logical cwd, environment, and options.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>, environment: Environment, options: SessionOptions) -> Self {
        Self::with_scope(ScopeStack::new(), cwd, environment, options)
    }

    /// Build a foreground-only CLI session from a complete native snapshot.
    /// Existing constructors remain deny by default.
    #[must_use]
    pub fn from_ambient_snapshot(snapshot: NativeSessionSnapshot, options: SessionOptions) -> Self {
        let (cwd, environment) = snapshot.into_parts();
        let mut session = Self::new(cwd, environment, options);
        session.enable_ambient_process_policy();
        session
    }

    /// Build a session seeded with an already-established scope.
    ///
    /// Startup configuration commits its bindings into `scope`, so an
    /// interactive client seeds the session with the config transaction result.
    #[must_use]
    pub fn with_scope(
        scope: ScopeStack,
        cwd: impl Into<PathBuf>,
        environment: Environment,
        options: SessionOptions,
    ) -> Self {
        Self::with_scope_and_registry(scope, cwd, environment, options, standard_registry())
    }

    /// Build a session with an explicit command registry.
    ///
    /// Script execution uses the same persistent driver as interactive input
    /// while retaining the registry selected by its caller.
    #[must_use]
    pub fn with_scope_and_registry(
        scope: ScopeStack,
        cwd: impl Into<PathBuf>,
        environment: Environment,
        options: SessionOptions,
        registry: CommandRegistry,
    ) -> Self {
        Self {
            scope,
            state: SessionState::new(cwd, environment),
            options,
            registry,
            policy: EvaluationPolicy::PureOpaal,
            next_source: 1,
            jobs: None,
            opaal_aliases: ModuleAliasRegistry::default(),
            interactive_modules: InteractiveModules::default(),
        }
    }

    /// The retained logical working directory.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        self.state.cwd()
    }

    /// The retained child-process environment.
    #[must_use]
    pub const fn environment(&self) -> &Environment {
        self.state.environment()
    }

    /// The live lexical scope used by later interactive submissions.
    #[must_use]
    pub const fn scope(&self) -> &ScopeStack {
        &self.scope
    }

    /// The command namespace used for planning and interactive discovery.
    #[must_use]
    pub const fn registry(&self) -> &CommandRegistry {
        &self.registry
    }

    /// Select the narrow foreground ambient-process admission policy.
    ///
    /// Existing public session constructors remain deny by default; the CLI
    /// reaches this only through an explicit native snapshot constructor.
    pub(crate) fn enable_ambient_process_policy(&mut self) {
        self.policy = EvaluationPolicy::AmbientProcess;
    }

    /// Qualified compiled operations visible to the current interactive session.
    #[must_use]
    pub fn visible_operation_names(&self) -> Vec<String> {
        self.opaal_aliases.operation_spellings()
    }

    /// The most recent normally completed status, if a job has run.
    #[must_use]
    pub const fn current_status(&self) -> Option<&Status> {
        self.state.current_status()
    }

    /// Enable the interactive background-job coordinator with one owned clock.
    pub fn enable_interactive_job_control(&mut self, clock: Arc<dyn Clock>) {
        if self.jobs.is_none() {
            self.jobs = Some(BackgroundJobs::new(clock, true));
        }
    }

    /// Enable the background-job coordinator for a non-interactive session.
    ///
    /// The coordinator is identical; only the rendering boundary differs. A
    /// script has no prompt, so it drains notices once, at its join.
    pub fn enable_script_job_control(&mut self, clock: Arc<dyn Clock>) {
        if self.jobs.is_none() {
            self.jobs = Some(BackgroundJobs::new(clock, false));
        }
    }

    /// Apply every background observation already queued, without blocking.
    ///
    /// Call before asking which jobs are live: an observation that has arrived
    /// but not been applied still reads as a running job.
    pub fn refresh_background_jobs(&mut self) {
        if let Some(jobs) = self.jobs.as_mut() {
            jobs.apply_pending_observations();
        }
    }

    /// Every background job that has not reached a terminal aggregate.
    #[must_use]
    pub fn live_background_jobs(&self) -> Vec<LiveJob> {
        self.jobs
            .as_ref()
            .map(BackgroundJobs::live_jobs)
            .unwrap_or_default()
    }

    /// Resume, wait, and drain every background job this session started.
    ///
    /// Returns one entry per failing job in job-identity order. A successful
    /// job produces no entry and no output.
    pub fn join_background_jobs(&mut self, platform: &dyn Platform) -> Vec<BackgroundFailure> {
        let Some(jobs) = self.jobs.as_mut() else {
            return Vec::new();
        };
        let failures = jobs.wait_for_quiescence(platform);
        // Draining moves every completion through `Notified` and `Reaped`, so a
        // mode that never reaches a prompt still runs the whole lifecycle.
        jobs.drain_notices();
        failures
    }

    /// Resume, hang up, wait, and drain every background job before exit.
    ///
    /// The asymmetry with the join is deliberate: an interactive loop has
    /// already rendered its pending notices through the editor, so the drain
    /// here only clears what the hang-up itself produced.
    pub fn hang_up_background_jobs(&mut self, platform: &dyn Platform) -> Vec<BackgroundFailure> {
        let Some(jobs) = self.jobs.as_mut() else {
            return Vec::new();
        };
        let failures = jobs.hang_up_all(platform);
        jobs.drain_notices();
        failures
    }

    /// Peek the next structured job notice without acknowledging it.
    pub fn next_job_notice(&mut self) -> Option<JobNotice> {
        self.jobs.as_mut().and_then(BackgroundJobs::next_notice)
    }

    /// Acknowledge one successfully rendered job notice.
    pub fn acknowledge_job_notice(&mut self, notice: JobNoticeId) -> Result<(), JobNoticeError> {
        self.jobs
            .as_mut()
            .ok_or(JobNoticeError::NotPending { notice })?
            .acknowledge(notice)
    }

    /// Inspect one addressable background job.
    #[must_use]
    pub fn background_job(&self, job: crate::job::JobId) -> Option<&crate::job::Job> {
        self.jobs.as_ref().and_then(|jobs| jobs.job(job))
    }

    /// Inspect one completed aggregate while its notice remains unacknowledged.
    #[must_use]
    pub fn background_completion(&self, job: crate::job::JobId) -> Option<&Status> {
        self.jobs.as_ref().and_then(|jobs| jobs.completion(job))
    }

    /// Inspect the process group retained for one addressable background job.
    #[must_use]
    pub fn background_group(&self, job: crate::job::JobId) -> Option<ProcessGroupId> {
        self.jobs.as_ref().and_then(|jobs| jobs.group(job))
    }

    /// Evaluate one submitted edit buffer against the retained session state.
    ///
    /// Statements run in source order; built-in textual output is written to
    /// `output`. On a recoverable [`SubmitError`] the accumulated
    /// scope, environment, cwd, and status remain exactly as they were before
    /// the failing statement.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
    ) -> Result<SubmitOutcome, SubmitError> {
        self.submit_with_value(name, text, probe, platform, clock, output)
            .map(|(outcome, _)| outcome)
    }

    /// Evaluates one submission and retains its exact final language value for
    /// non-interactive embedding boundaries.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_value(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
    ) -> Result<(SubmitOutcome, Value), SubmitError> {
        let limits = EvalLimits::pure_opaal(CancellationToken::never(), ResourceBudget::opaal());
        self.submit_interactive(
            name.into(),
            text.into(),
            None,
            &limits,
            probe,
            platform,
            clock,
            output,
            None,
        )
    }

    /// Submits interactive source with an explicit capability to resolve and read
    /// local modules. Imports use the logical cwd and retain immutable snapshots
    /// for the lifetime of this session. Initialization is always host-free.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_source_loader(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
        canonicalizer: &dyn ModuleCanonicalizer,
        source_loader: &dyn ModuleSourceLoader,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
    ) -> Result<(SubmitOutcome, Value), SubmitError> {
        let limits = EvalLimits::pure_opaal(CancellationToken::never(), ResourceBudget::opaal());
        self.submit_with_source_loader_and_limits(
            name,
            text,
            canonicalizer,
            source_loader,
            &limits,
            probe,
            platform,
            clock,
            output,
        )
    }

    /// Submits with one explicit evaluation budget and cancellation token shared
    /// by module initialization and the importing cell. Source access remains
    /// bounded analysis; caller limits never grant initialization authority.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_source_loader_and_limits(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
        canonicalizer: &dyn ModuleCanonicalizer,
        source_loader: &dyn ModuleSourceLoader,
        limits: &EvalLimits,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
    ) -> Result<(SubmitOutcome, Value), SubmitError> {
        self.submit_interactive(
            name.into(),
            text.into(),
            Some((canonicalizer, source_loader)),
            limits,
            probe,
            platform,
            clock,
            output,
            None,
        )
    }

    /// Submit one cell with an explicit evaluation-owned standard host binding.
    /// Initializers remain pure; the worker is closed before this returns.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_source_loader_and_standard_host(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
        canonicalizer: &dyn ModuleCanonicalizer,
        source_loader: &dyn ModuleSourceLoader,
        random: &mut StandardBinding,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
    ) -> Result<(SubmitOutcome, Value), SubmitError> {
        let limits = if self.policy == EvaluationPolicy::AmbientProcess {
            EvalLimits::ambient_process(random.cancellation.clone(), ResourceBudget::opaal())
        } else {
            EvalLimits::pure_opaal(random.cancellation.clone(), ResourceBudget::opaal())
        };
        let result = self.submit_interactive(
            name.into(),
            text.into(),
            Some((canonicalizer, source_loader)),
            &limits,
            probe,
            platform,
            clock,
            output,
            Some(random),
        );
        random.finish();
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_interactive(
        &mut self,
        name: String,
        text: String,
        capabilities: Option<(&dyn ModuleCanonicalizer, &dyn ModuleSourceLoader)>,
        limits: &EvalLimits,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
        random: Option<&mut StandardBinding>,
    ) -> Result<(SubmitOutcome, Value), SubmitError> {
        let id = u32::try_from(self.next_source)
            .ok()
            .filter(|id| *id != u32::MAX)
            .ok_or_else(|| SubmitError::Diagnostic("source identity exhausted\n".to_owned()))?;
        self.next_source += 1;
        if text.len()
            + self.interactive_modules.cell_bytes
            + self
                .interactive_modules
                .programs
                .iter()
                .flat_map(|program| program.sources().entries())
                .map(|entry| entry.source().text().len())
                .sum::<usize>()
            > MAX_RETAINED_SOURCE_BYTES
            || self.interactive_modules.cell_count
                + self
                    .interactive_modules
                    .programs
                    .iter()
                    .map(|program| program.sources().entries().count())
                    .sum::<usize>()
                + 1
                > MAX_RETAINED_SOURCES
        {
            return Err(SubmitError::Diagnostic(
                "interactive retained source limit exceeded\n".to_owned(),
            ));
        }
        let source = Arc::new(SourceFile::new(SourceId::new(id), name, text));
        let cancellation = limits.cancellation_token();
        let cancelled = || {
            (
                SubmitOutcome::Cancelled(crate::eval::Cancellation::new(
                    cancellation.reason(),
                    source.span(0..0).unwrap(),
                )),
                Value::Null,
            )
        };
        if cancellation.is_cancelled() {
            return Ok(cancelled());
        }

        let parsed = match opaal_syntax::parse_opaal_with_control(&source, &|| {
            cancellation.is_cancelled()
        }) {
            opaal_syntax::ControlledParseOutcome::Parsed(parsed) => parsed,
            opaal_syntax::ControlledParseOutcome::Cancelled => return Ok(cancelled()),
        };
        let script = match parsed {
            ParseOutcome::Complete(script) => script,
            ParseOutcome::Incomplete(input) => {
                let diagnostic = Diagnostic::new(
                    Severity::Error,
                    "SYN002",
                    format!("incomplete input: {}", input.reason()),
                )
                .with_primary(input.span(), "input ends before this construct is complete");
                return Err(render(&source, &[diagnostic]));
            }
            ParseOutcome::Invalid(diagnostics) => return Err(render(&source, &diagnostics)),
        };

        let cwd = self.cwd().to_path_buf();
        let analysis_cancellation = cancellation.clone();
        let control = crate::module::AnalysisControl::cooperative(move || {
            analysis_cancellation.is_cancelled()
        });
        let imports = Some(if let Some((canonicalizer, loader)) = capabilities {
            match self.interactive_modules.prepare(
                &cwd,
                &source,
                &script,
                canonicalizer,
                loader,
                &mut self.next_source,
                &control,
            ) {
                Ok(imports) => imports,
                Err(PrepareError::Diagnostic(message)) => {
                    return Err(SubmitError::Diagnostic(message));
                }
                Err(PrepareError::Cancelled) => return Ok(cancelled()),
            }
        } else {
            PreparedImports {
                programs: self.interactive_modules.programs.clone(),
                imports: BTreeMap::new(),
                resolutions: BTreeMap::new(),
            }
        });
        let local_imports = imports.as_ref().map_or_else(BTreeMap::new, |prepared| {
            prepared
                .imports
                .iter()
                .map(|(offset, program)| (*offset, program.graph().root().clone()))
                .collect()
        });
        let programs = imports
            .as_ref()
            .map_or(self.interactive_modules.programs.as_slice(), |prepared| {
                prepared.programs.as_slice()
            });
        for identifier in script.module_imports().flat_map(|import| {
            import.alias().map(|entry| entry.alias).into_iter().chain(
                import
                    .members()
                    .into_iter()
                    .flat_map(|entry| entry.members.iter().map(|member| member.local)),
            )
        }) {
            let name = source.slice(identifier.span()).unwrap();
            if self.scope.get(name).is_some() {
                return Err(render(
                    &source,
                    &[Diagnostic::new(
                        Severity::Error,
                        "MOD011",
                        format!("module alias `{name}` conflicts"),
                    )
                    .with_primary(identifier.span(), "this name is already bound")],
                ));
            }
        }
        let inherited_types = self.interactive_modules.binding_types.clone();
        let analyzed = RuntimeBindingTypes::analyze_interactive_with_control(
            &source,
            &script,
            &self.opaal_aliases,
            programs,
            &local_imports,
            (
                self.interactive_modules.binding_types.as_deref(),
                Some(crate::module::InteractiveScope::Live(&self.scope)),
            ),
            &control.for_run(crate::module::AnalysisLimits::OPAAL),
        );
        if cancellation.is_cancelled() {
            return Ok(cancelled());
        }
        let binding_types = Arc::new(analyzed.map_err(|diagnostic| {
            SubmitError::Diagnostic(RuntimeBindingTypes::render_interactive_diagnostic(
                &source,
                &diagnostic,
                programs,
                self.interactive_modules.binding_types.as_deref(),
            ))
        })?);
        let imports_analyzed = true;
        let mut budget = limits.resource_budget();
        let mut child_starts = ChildStartBudget::per_submission();

        self.interactive_modules.admitted_statements = 0;
        let result = self.submit_parsed(
            Arc::clone(&source),
            &script,
            imports_analyzed,
            Some(Arc::clone(&binding_types)),
            limits,
            &mut budget,
            &mut child_starts,
            probe,
            platform,
            clock,
            output,
            imports.as_ref(),
            random,
        );
        if self.interactive_modules.admitted_statements > 0 {
            let retained = binding_types.retain_interactive_prefix(
                &source,
                &script,
                self.interactive_modules.admitted_statements,
                &self.opaal_aliases,
                &self.interactive_modules.programs,
                inherited_types.as_deref(),
            );
            self.interactive_modules.binding_types = Some(Arc::new(retained));
            // Earlier callables can retain the complete analysis of this cell.
            // Charge unpublished graphs conservatively without caching their
            // sources or exposing their aliases after a later import failure.
            if let Some(prepared) = &imports {
                for program in &prepared.programs {
                    if !self
                        .interactive_modules
                        .programs
                        .iter()
                        .any(|published| published.graph().root() == program.graph().root())
                    {
                        self.interactive_modules.cell_bytes += program
                            .sources()
                            .entries()
                            .map(|entry| entry.source().text().len())
                            .sum::<usize>();
                        self.interactive_modules.cell_count += program.sources().entries().count();
                    }
                }
            }
        }
        result
    }

    /// Executes one source from a fully analyzed module program in an isolated
    /// lexical root while retaining the session's shared execution state.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit_module_source(
        &mut self,
        source: &SourceFile,
        script: &Script,
        mut scope: ScopeStack,
        binding_types: Arc<RuntimeBindingTypes>,
        limits: &EvalLimits,
        budget: &mut ResourceBudget,
        child_starts: &mut ChildStartBudget,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
        random: Option<&mut StandardBinding>,
    ) -> Result<(SubmitOutcome, ScopeStack, Value), SubmitError> {
        std::mem::swap(&mut self.scope, &mut scope);
        let outcome = self.submit_parsed(
            Arc::new(source.clone()),
            script,
            true,
            Some(binding_types),
            limits,
            budget,
            child_starts,
            probe,
            platform,
            clock,
            output,
            None,
            random,
        );
        std::mem::swap(&mut self.scope, &mut scope);
        outcome.map(|(outcome, value)| (outcome, scope, value))
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_parsed(
        &mut self,
        source: Arc<SourceFile>,
        script: &Script,
        imports_analyzed: bool,
        binding_types: Option<Arc<RuntimeBindingTypes>>,
        limits: &EvalLimits,
        budget: &mut ResourceBudget,
        child_starts: &mut ChildStartBudget,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
        clock: &dyn Clock,
        output: &mut dyn Write,
        imports: Option<&PreparedImports>,
        mut random: Option<&mut StandardBinding>,
    ) -> Result<(SubmitOutcome, Value), SubmitError> {
        let source_file = source.as_ref();
        let binding_types =
            binding_types.unwrap_or_else(|| Arc::new(RuntimeBindingTypes::default()));
        let policy = self.policy;
        let Session {
            scope,
            state,
            options,
            registry,
            jobs,
            opaal_aliases,
            interactive_modules,
            ..
        } = self;

        let mut last_value = Value::Null;
        let mut admitted = 0;
        let mut previous_items = budget.collection_items();
        let mut previous_bytes = budget.collection_bytes();
        let admission_token = limits.cancellation_token();
        let admission_control =
            crate::module::AnalysisControl::cooperative(move || admission_token.is_cancelled())
                .for_run(crate::module::AnalysisLimits::OPAAL);
        for unit in script.semantic_statements(source_file) {
            let statement = unit.as_ref();
            let cancellation = limits.cancellation_token();
            if imports.is_some() && cancellation.is_cancelled() {
                return Ok((
                    SubmitOutcome::Cancelled(crate::eval::Cancellation::new(
                        cancellation.reason(),
                        statement.span(),
                    )),
                    last_value,
                ));
            }
            if imports.is_some()
                && let Some(diagnostic) = binding_types.uninitialized_interactive_type(
                    statement.span(),
                    &interactive_modules.instances,
                    &admission_control,
                )
            {
                if cancellation.is_cancelled() {
                    return Ok((
                        SubmitOutcome::Cancelled(crate::eval::Cancellation::new(
                            cancellation.reason(),
                            statement.span(),
                        )),
                        last_value,
                    ));
                }
                return Err(render(source_file, &[diagnostic]));
            }
            match statement.kind() {
                StatementKind::ModuleImport(import) if imports_analyzed => {
                    let alias_name = source_file
                        .slice(import.alias.span())
                        .expect("a parsed module alias belongs to its source");
                    if let Some(alias) = binding_types
                        .module_alias(source_file.id(), alias_name)
                        .cloned()
                    {
                        if let Some(prepared) = imports
                            && let Some(program) =
                                prepared.imports.get(&import.source.span().start())
                        {
                            match interactive_modules.initialize(
                                program,
                                limits,
                                budget,
                                previous_items,
                                previous_bytes,
                            ) {
                                Ok(HostedEvaluationOutcome::Value(_)) => {}
                                Ok(HostedEvaluationOutcome::Cancelled(cancelled)) => {
                                    return Ok((SubmitOutcome::Cancelled(cancelled), last_value));
                                }
                                Ok(HostedEvaluationOutcome::Refused(refusal)) => {
                                    return Ok((SubmitOutcome::Refused(refusal), last_value));
                                }
                                Ok(_) => unreachable!("a pure initializer cannot exit or stop"),
                                Err(HostedEvaluationFailure::Runtime(error)) => {
                                    return Err(runtime(source_file, &error));
                                }
                                Err(HostedEvaluationFailure::Output(error)) => {
                                    return Err(SubmitError::Output(error));
                                }
                            }
                            declare_qualified_alias_values(
                                scope,
                                program,
                                &interactive_modules.instances,
                                alias.name(),
                                alias.target(),
                            );
                            interactive_modules.resolutions.extend(
                                prepared
                                    .resolutions
                                    .iter()
                                    .filter(|(_, target)| {
                                        interactive_modules
                                            .sources
                                            .keys()
                                            .any(|module| module.path() == target.as_path())
                                    })
                                    .map(|(requested, target)| (requested.clone(), target.clone())),
                            );
                        }
                        opaal_aliases.retain_alias(alias);
                    }
                }
                StatementKind::ModuleMemberImport(import) if imports_analyzed => {
                    if imports.is_some() {
                        for selection in binding_types
                            .module_selections(source_file.id())
                            .filter(|selection| selection.declaration_span == import.span)
                        {
                            if cancellation.is_cancelled() {
                                return Ok((
                                    SubmitOutcome::Cancelled(crate::eval::Cancellation::new(
                                        cancellation.reason(),
                                        selection.local_span,
                                    )),
                                    last_value,
                                ));
                            }
                            if !selection.charge(budget)
                                || interactive_modules
                                    .items
                                    .saturating_add(budget.collection_items() - previous_items)
                                    > MAX_RETAINED_ITEMS
                                || interactive_modules
                                    .bytes
                                    .saturating_add(budget.collection_bytes() - previous_bytes)
                                    > MAX_RETAINED_BYTES
                            {
                                return Err(runtime(
                                    source_file,
                                    &RuntimeError::new(
                                        RuntimeErrorKind::ResourceBudgetExceeded,
                                        selection.local_span,
                                    ),
                                ));
                            }
                        }
                    }

                    if let Some(prepared) = imports
                        && let Some(program) = prepared.imports.get(&import.source.span().start())
                    {
                        match interactive_modules.initialize(
                            program,
                            limits,
                            budget,
                            previous_items,
                            previous_bytes,
                        ) {
                            Ok(HostedEvaluationOutcome::Value(_)) => {}
                            Ok(HostedEvaluationOutcome::Cancelled(cancelled)) => {
                                return Ok((SubmitOutcome::Cancelled(cancelled), last_value));
                            }
                            Ok(HostedEvaluationOutcome::Refused(refusal)) => {
                                return Ok((SubmitOutcome::Refused(refusal), last_value));
                            }
                            Ok(_) => unreachable!("a pure initializer cannot exit or stop"),
                            Err(HostedEvaluationFailure::Runtime(error)) => {
                                return Err(runtime(source_file, &error));
                            }
                            Err(HostedEvaluationFailure::Output(error)) => {
                                return Err(SubmitError::Output(error));
                            }
                        }
                    }
                    if let Some(prepared) = imports {
                        interactive_modules.resolutions.extend(
                            prepared
                                .resolutions
                                .iter()
                                .filter(|(_, target)| {
                                    interactive_modules
                                        .sources
                                        .keys()
                                        .any(|module| module.path() == target.as_path())
                                })
                                .map(|(requested, target)| (requested.clone(), target.clone())),
                        );
                    }
                    let selections = binding_types
                        .module_selections(source_file.id())
                        .filter(|selection| selection.declaration_span == import.span)
                        .cloned()
                        .collect::<Vec<_>>();
                    let mut pending_scope = scope.clone();
                    let mut pending_aliases = opaal_aliases.clone();
                    for selection in selections {
                        if cancellation.is_cancelled() {
                            return Ok((
                                SubmitOutcome::Cancelled(crate::eval::Cancellation::new(
                                    cancellation.reason(),
                                    selection.local_span,
                                )),
                                last_value,
                            ));
                        }
                        if let Some((owner, name)) =
                            binding_types.selected_entity(source_file.id(), &selection.name)
                            && let Some(value) = interactive_modules
                                .instances
                                .get(&owner)
                                .and_then(|exports| exports.get(&name))
                        {
                            pending_scope
                                .declare_admitted(
                                    selection.name.clone(),
                                    crate::BindingMutability::Immutable,
                                    value.clone(),
                                )
                                .expect("member analysis rejects conflicts");
                        }
                        if let Some(alias) = binding_types
                            .module_alias(source_file.id(), &selection.name)
                            .cloned()
                        {
                            if let Some(prepared) = imports
                                && let Some(program) =
                                    prepared.imports.get(&import.source.span().start())
                            {
                                declare_qualified_alias_values(
                                    &mut pending_scope,
                                    program,
                                    &interactive_modules.instances,
                                    alias.name(),
                                    alias.target(),
                                );
                            }
                            pending_aliases.retain_alias(alias);
                        }
                        pending_aliases
                            .retain_selection(crate::module::ModuleId::interactive(), selection);
                    }
                    *scope = pending_scope;
                    *opaal_aliases = pending_aliases;
                }
                StatementKind::ModuleExport(_) if imports_analyzed => {}
                StatementKind::Job(job)
                    if job.background_span.is_none()
                        && let Some(operation) = standalone_opaal_operation_help(
                            &job.chain,
                            source_file,
                            &binding_types,
                        )
                        && (policy == EvaluationPolicy::PureOpaal
                            || operation.implementation().is_math()
                            || !operation.downstream().effects().is_empty()) =>
                {
                    output
                        .write_all(&render_module_operation_help(&operation))
                        .map_err(SubmitError::Output)?;
                    last_value = Value::Null;
                }
                StatementKind::Job(job) if job.background_span.is_some() => {
                    let background_span = job
                        .background_span
                        .expect("the guarded background statement has a marker");
                    if !policy.permits_background_processes() {
                        return Ok((
                            SubmitOutcome::Refused(Refusal::new(
                                RefusalReason::Unsupported,
                                "background process execution",
                                background_span,
                            )),
                            last_value,
                        ));
                    }
                    let Some(jobs) = jobs.as_mut() else {
                        let error = RuntimeError::new(
                            // opaal-foundation-boundary(embedding-refusal): Background launch requires an opted-in job coordinator.
                            RuntimeErrorKind::Unsupported {
                                feature: "background execution in a session without job control",
                            },
                            background_span,
                        );
                        return Err(runtime(source_file, &error));
                    };
                    let mut child_scope = scope.clone();
                    let direct_pipeline = one_background_pipeline(&job.chain).filter(|pipeline| {
                        pipeline_is_all_external(
                            pipeline,
                            source_file,
                            &mut child_scope,
                            state.environment(),
                            registry,
                        )
                    });
                    let plan = if let Some(pipeline) = direct_pipeline {
                        plan_pipeline_with_options_and_binding_types(
                            pipeline,
                            state.cwd(),
                            source_file,
                            &mut child_scope,
                            state.environment(),
                            registry,
                            probe,
                            options,
                            Arc::clone(&binding_types),
                            policy,
                            child_starts,
                        )
                        .map_err(|error| runtime(source_file, &error))?
                    } else {
                        background_shell_plan(
                            &job.chain,
                            source_file,
                            state.cwd(),
                            state.environment(),
                            state.current_status(),
                            scope,
                            options,
                            platform,
                        )
                        .map_err(|error| runtime(source_file, &error))?
                    };
                    let command = source_file
                        .slice(job.chain.span())
                        .map(escape_job_label)
                        .expect("a parsed chain span belongs to its source");
                    jobs.start(&plan, platform, command)
                        .map_err(|error| runtime(source_file, &error))?;
                    let status = Status::exit(0, crate::Duration::ZERO)
                        .expect("zero is a valid launch status");
                    state.set_current_status(Some(status.clone()));
                    last_value = Value::Status(status);
                }
                _ => {
                    let mut pending_scope = scope.clone();
                    let mut pending_state = state.clone();
                    let one = Script::new(vec![statement.clone()], statement.span());
                    let evaluated = {
                        let mut host = SessionEvaluationHost {
                            state: &mut pending_state,
                            options,
                            registry,
                            probe,
                            platform,
                            clock,
                            jobs,
                            output,
                            policy,
                            child_starts,
                            random: random.as_deref_mut(),
                        };
                        evaluate_with_host_and_budget(
                            &one,
                            Arc::clone(&source),
                            &mut pending_scope,
                            limits,
                            budget,
                            Arc::clone(&binding_types),
                            &mut host,
                        )
                    };
                    match evaluated {
                        Ok(HostedEvaluationOutcome::Value(value)) => {
                            if imports.is_some() {
                                let items = budget.collection_items() - previous_items;
                                let bytes = budget.collection_bytes() - previous_bytes;
                                if interactive_modules.items.saturating_add(items)
                                    > MAX_RETAINED_ITEMS
                                    || interactive_modules.bytes.saturating_add(bytes)
                                        > MAX_RETAINED_BYTES
                                {
                                    return Err(runtime(
                                        source_file,
                                        &RuntimeError::new(
                                            RuntimeErrorKind::ResourceBudgetExceeded,
                                            statement.span(),
                                        ),
                                    ));
                                }
                            }
                            *scope = pending_scope;
                            *state = pending_state;
                            last_value = value;
                        }
                        Ok(HostedEvaluationOutcome::Exit(code)) => {
                            *scope = pending_scope;
                            *state = pending_state;
                            return Ok((SubmitOutcome::Exit(code), last_value));
                        }
                        Ok(HostedEvaluationOutcome::Stopped(job)) => {
                            debug_assert!(
                                jobs.as_ref().and_then(|jobs| jobs.job(job)).is_some(),
                                "a stopped managed outcome retains its coordinator record"
                            );
                        }
                        Ok(HostedEvaluationOutcome::Cancelled(cancellation)) => {
                            return Ok((SubmitOutcome::Cancelled(cancellation), last_value));
                        }
                        Ok(HostedEvaluationOutcome::Refused(refusal)) => {
                            return Ok((SubmitOutcome::Refused(refusal), last_value));
                        }
                        Err(HostedEvaluationFailure::Runtime(error)) => {
                            return Err(runtime(source_file, &error));
                        }
                        Err(HostedEvaluationFailure::Output(error)) => {
                            return Err(SubmitError::Output(error));
                        }
                    }
                }
            }
            if imports.is_some() {
                admitted += 1;
                interactive_modules.admitted_statements = admitted;
                if admitted == 1 {
                    interactive_modules.cell_bytes += source_file.text().len();
                    interactive_modules.cell_count += 1;
                }
                interactive_modules.items += budget.collection_items() - previous_items;
                interactive_modules.bytes += budget.collection_bytes() - previous_bytes;
                previous_items = budget.collection_items();
                previous_bytes = budget.collection_bytes();
            }
        }

        Ok((SubmitOutcome::Continued, last_value))
    }
}

fn chain_is_standalone_help(chain: &ConditionalChain, source: &SourceFile) -> bool {
    chain_is_standalone_bare_command(chain, source, "help")
}

fn standalone_opaal_operation_help(
    chain: &ConditionalChain,
    source: &SourceFile,
    binding_types: &RuntimeBindingTypes,
) -> Option<OperationDescriptor> {
    if !chain_is_standalone_help(chain, source) {
        return None;
    }
    let [and_chain] = chain.or_terms() else {
        return None;
    };
    let [pipeline] = and_chain.and_terms() else {
        return None;
    };
    let [stage] = pipeline.stages() else {
        return None;
    };
    let StageKind::Command(command) = stage.kind() else {
        return None;
    };
    let [item] = command.items.as_slice() else {
        return None;
    };
    let CommandItemKind::Word(word) = item.kind() else {
        return None;
    };
    if !word_has_effect_free_parts(word) {
        return None;
    }
    let qualified = source.slice(word.span()).ok()?;
    let segments = qualified.split("::").collect::<Vec<_>>();
    binding_types.qualified_operation(source.id(), &segments)
}

fn chain_is_standalone_exit(chain: &ConditionalChain, source: &SourceFile) -> bool {
    chain_is_standalone_bare_command(chain, source, "exit")
}

fn chain_is_pure_opaal_host_control(chain: &ConditionalChain, source: &SourceFile) -> bool {
    (chain_is_standalone_help(chain, source) || chain_is_standalone_exit(chain, source))
        && chain_standalone_command_has_effect_free_arguments(chain)
}

const AMBIENT_PROCESS_TRANSFORMS: [&str; 16] = [
    "check", "decode", "from", "encode", "to", "first", "last", "collect", "length", "lines",
    "each", "where", "select", "get", "update", "sort",
];

fn chain_is_ambient_process_admitted(
    chain: &ConditionalChain,
    source: &SourceFile,
    scope: &ScopeStack,
    environment: &Environment,
    registry: &CommandRegistry,
) -> bool {
    chain.or_terms().iter().all(|and_chain| {
        and_chain.and_terms().iter().all(|pipeline| {
            if let [stage] = pipeline.stages()
                && let StageKind::Command(command) = stage.kind()
                && command.head.kind() == CommandHeadKind::Bare
                && ambient_process_core_name(command, source, scope, environment, registry)
                    .is_some_and(|name| matches!(name, "cd" | "pwd" | "help" | "exit"))
            {
                return true;
            }
            let mut contains_external = false;
            let admitted = pipeline.stages().iter().all(|stage| {
                let StageKind::Command(command) = stage.kind() else {
                    return false;
                };
                if command.head.kind() == CommandHeadKind::ForcedExternal {
                    contains_external = true;
                    return true;
                }
                ambient_process_core_name(command, source, scope, environment, registry)
                    .is_some_and(|name| AMBIENT_PROCESS_TRANSFORMS.contains(&name))
            });
            admitted && contains_external
        })
    })
}

fn ambient_process_core_name<'registry>(
    command: &opaal_syntax::CommandStage,
    source: &SourceFile,
    scope: &ScopeStack,
    environment: &Environment,
    registry: &'registry CommandRegistry,
) -> Option<&'registry str> {
    if !word_has_effect_free_parts(command.head.word()) {
        return None;
    }
    let mut head_scope = scope.clone();
    let expanded =
        expand_word_with_environment(command.head.word(), source, &mut head_scope, environment)
            .ok()?;
    let name = expanded.value().to_str()?;
    if scope.get(name).is_some() {
        return None;
    }
    match registry.classify(name) {
        CommandClassification::Core { signature, .. } => Some(signature.name()),
        CommandClassification::Unknown
        | CommandClassification::Alias { .. }
        | CommandClassification::Reserved { .. } => None,
    }
}

fn validate_bare_command_heads(
    chain: &ConditionalChain,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
    registry: &CommandRegistry,
) -> Result<(), RuntimeError> {
    for and_chain in chain.or_terms() {
        for pipeline in and_chain.and_terms() {
            for stage in pipeline.stages() {
                let StageKind::Command(command) = stage.kind() else {
                    continue;
                };
                if command.head.kind() == CommandHeadKind::ForcedExternal {
                    continue;
                }
                let word = command.head.word();
                if !word_has_effect_free_parts(word) {
                    let name = source
                        .slice(word.span())
                        .unwrap_or("<non-static command head>")
                        .to_owned();
                    return Err(RuntimeError::new(
                        RuntimeErrorKind::ReservedCommand(Box::new(ReservedCommandDetails::new(
                            name,
                            "a bare command head must resolve statically".to_owned(),
                            None,
                        ))),
                        command.head.span(),
                    ));
                }
                let expanded = expand_word_with_environment(word, source, scope, environment)?;
                let Some(name) = expanded.value().to_str() else {
                    return Err(RuntimeError::new(
                        RuntimeErrorKind::ReservedCommand(Box::new(ReservedCommandDetails::new(
                            expanded.value().to_string_lossy().into_owned(),
                            "a bare command head must be a UTF-8 registered name".to_owned(),
                            None,
                        ))),
                        command.head.span(),
                    ));
                };
                if scope.get(name).is_some() {
                    continue;
                }
                match registry.classify(name) {
                    CommandClassification::Unknown => {
                        return Err(RuntimeError::new(
                            RuntimeErrorKind::ReservedCommand(Box::new(
                                ReservedCommandDetails::new(
                                    name.to_owned(),
                                    "unknown bare name cannot start an external process".to_owned(),
                                    Some(format!("^{name}")),
                                ),
                            )),
                            command.head.span(),
                        ));
                    }
                    CommandClassification::Reserved {
                        purpose,
                        replacement,
                        ..
                    } => {
                        return Err(RuntimeError::new(
                            RuntimeErrorKind::ReservedCommand(Box::new(
                                ReservedCommandDetails::new(
                                    name.to_owned(),
                                    purpose.to_owned(),
                                    replacement.map(str::to_owned),
                                ),
                            )),
                            command.head.span(),
                        ));
                    }
                    CommandClassification::Core { .. } | CommandClassification::Alias { .. } => {}
                }
            }
        }
    }
    Ok(())
}

fn chain_is_standalone_bare_command(
    chain: &ConditionalChain,
    source: &SourceFile,
    expected: &str,
) -> bool {
    let [and_chain] = chain.or_terms() else {
        return false;
    };
    let [pipeline] = and_chain.and_terms() else {
        return false;
    };
    let [stage] = pipeline.stages() else {
        return false;
    };
    let StageKind::Command(command) = stage.kind() else {
        return false;
    };
    command.head.kind() == CommandHeadKind::Bare
        && source.slice(command.head.word().span()).ok() == Some(expected)
}

fn chain_standalone_command_has_effect_free_arguments(chain: &ConditionalChain) -> bool {
    let [and_chain] = chain.or_terms() else {
        return false;
    };
    let [pipeline] = and_chain.and_terms() else {
        return false;
    };
    let [stage] = pipeline.stages() else {
        return false;
    };
    let StageKind::Command(command) = stage.kind() else {
        return false;
    };
    command.items.iter().all(|item| match item.kind() {
        CommandItemKind::Word(word) => word_has_effect_free_parts(word),
        CommandItemKind::Spread(_) => false,
        CommandItemKind::Closure(_) | CommandItemKind::Redirection(_) => false,
    })
}

fn word_has_effect_free_parts(word: &Word) -> bool {
    word.parts().iter().all(|part| match part.kind() {
        WordPartKind::Bare
        | WordPartKind::BareEscape
        | WordPartKind::SingleQuoted
        | WordPartKind::DoubleText
        | WordPartKind::DoubleEscape
        | WordPartKind::EscapedBrace => true,
        WordPartKind::DoubleQuoted(parts) => parts.iter().all(|part| {
            matches!(
                part.kind(),
                WordPartKind::DoubleText | WordPartKind::DoubleEscape | WordPartKind::EscapedBrace
            )
        }),
        WordPartKind::Interpolation(_) => false,
    })
}

/// One pipeline's control result inside a conditional chain.
enum ChainStep {
    Status(Status),
    Stopped(crate::job::JobId),
    Exit(u8),
}

/// A runtime failure or a fatal output-write failure raised while executing a job.
enum Interrupt {
    Runtime(RuntimeError),
    Output(io::Error),
}

#[derive(Debug)]
struct OutputCleanupError {
    output: io::Error,
    cleanup: RuntimeError,
}

impl std::fmt::Display for OutputCleanupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "output write failed: {}; process cleanup also failed: {}",
            self.output, self.cleanup
        )
    }
}

impl std::error::Error for OutputCleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.output)
    }
}

/// Final stdout selected for every reached pipeline in one chain.
enum ChainOutput<'output> {
    Session(&'output mut dyn Write),
}

/// Session-owned evaluator host for reached command pipelines.
///
/// Language-owned state is transactional outside this boundary. The ordinary
/// session executor retains ownership of planning, process activity, job
/// transitions, status, and output for every reached chain.
struct SessionEvaluationHost<'session> {
    state: &'session mut SessionState,
    options: &'session SessionOptions,
    registry: &'session CommandRegistry,
    probe: &'session dyn ExecutableProbe,
    platform: &'session dyn Platform,
    clock: &'session dyn Clock,
    jobs: &'session mut Option<BackgroundJobs>,
    output: &'session mut dyn Write,
    policy: EvaluationPolicy,
    child_starts: &'session mut ChildStartBudget,
    random: Option<&'session mut StandardBinding>,
}

impl EvaluationHost for SessionEvaluationHost<'_> {
    fn environment(&mut self) -> &mut Environment {
        self.state.environment_mut()
    }

    fn current_status(&self) -> Option<&Status> {
        self.state.current_status()
    }

    fn policy(&self) -> EvaluationPolicy {
        self.policy
    }

    fn permits_standard_action(&self) -> bool {
        self.random.is_some() && self.policy == EvaluationPolicy::AmbientProcess
    }

    fn invoke_operational(
        &mut self,
        module: &crate::module::ModuleId,
        operation: &str,
        arguments: Vec<Value>,
        budget: &mut ResourceBudget,
        _cancel: CancellationToken,
    ) -> Option<Result<Value, crate::operational::ModuleError>> {
        self.random
            .as_deref_mut()?
            .invoke(module, operation, &arguments, budget, self.platform)
    }

    fn resolves_bare_commands(&self) -> bool {
        true
    }

    fn has_bare_command(&self, name: &str) -> bool {
        !matches!(
            self.registry.classify(name),
            crate::command::CommandClassification::Unknown
        )
    }

    fn manages_foreground_jobs(&self) -> bool {
        self.jobs
            .as_ref()
            .is_some_and(BackgroundJobs::manages_foreground)
    }

    fn language_state_checkpoint(&mut self) -> Box<dyn std::any::Any> {
        Box::new(self.state.clone())
    }

    fn restore_language_state(&mut self, checkpoint: Box<dyn std::any::Any>) {
        *self.state = *checkpoint
            .downcast::<SessionState>()
            .expect("a session evaluation checkpoint is session state");
    }

    fn read_directory(
        &mut self,
        path: &Path,
    ) -> Result<Box<dyn DirectoryStream>, crate::eval::RuntimeErrorKind> {
        self.platform
            .read_directory(DirectoryReadRequest::new(path, self.state.cwd()))
            .map_err(crate::eval::RuntimeErrorKind::DirectoryRead)
    }

    fn execute_chain(
        &mut self,
        chain: &ConditionalChain,
        scope: &mut ScopeStack,
        context: EvaluationContext,
    ) -> Result<Status, Abort> {
        let inspection_only = chain_is_standalone_help(chain, &context.source);
        let error_source = Arc::clone(&context.source);
        validate_bare_command_heads(
            chain,
            &context.source,
            scope,
            self.state.environment(),
            self.registry,
        )
        .map_err(|error| Abort::Error(error.with_source(Arc::clone(&error_source))))?;
        let admitted = match self.policy {
            EvaluationPolicy::PureOpaal => chain_is_pure_opaal_host_control(chain, &context.source),
            EvaluationPolicy::AmbientProcess => chain_is_ambient_process_admitted(
                chain,
                &context.source,
                scope,
                self.state.environment(),
                self.registry,
            ),
            _ => true,
        };
        if !admitted {
            return Err(Abort::Refused(Refusal::new(
                RefusalReason::Unsupported,
                "process execution",
                chain.span(),
            )));
        }
        let _ = &context.cancel;
        let use_supervisor = if context.manage_foreground
            && self
                .jobs
                .as_ref()
                .is_some_and(BackgroundJobs::manages_foreground)
        {
            foreground_chain_requires_supervisor(
                chain,
                &context.source,
                scope,
                self.state,
                self.options,
                self.registry,
                self.probe,
                &context.binding_types,
                self.policy,
                self.child_starts,
            )
            .map_err(|error| runtime_error_abort(error, Arc::clone(&error_source)))?
        } else {
            false
        };
        if use_supervisor {
            let plan = supervisor_plan(
                chain,
                &context.source,
                self.state.cwd(),
                self.state.environment(),
                self.state.current_status(),
                scope,
                self.options,
                self.platform,
                true,
            )
            .map_err(|error| Abort::Error(error.with_source(Arc::clone(&error_source))))?;
            let command = context
                .source
                .slice(chain.span())
                .map(escape_job_label)
                .expect("a parsed chain span belongs to its source");
            let outcome = self
                .jobs
                .as_mut()
                .expect("managed foreground execution retains a coordinator")
                .start_foreground(&plan, self.platform, command)
                .map_err(|error| Abort::Error(error.with_source(Arc::clone(&error_source))))?;
            let step = apply_foreground_completion(outcome, scope, self.state, chain.span(), true)
                .map_err(|error| Abort::Error(error.with_source(Arc::clone(&error_source))))?;
            return match step {
                ChainStep::Status(status) => Ok(status),
                ChainStep::Exit(code) => Err(Abort::Exit(code)),
                ChainStep::Stopped(job) => Err(Abort::Stopped(job)),
            };
        }
        let mut output = ChainOutput::Session(self.output);
        let step = run_chain(
            chain,
            self.state,
            scope,
            self.options,
            self.registry,
            &context.source,
            &context.binding_types,
            self.probe,
            self.platform,
            self.clock,
            self.jobs,
            context.manage_foreground,
            self.policy,
            self.child_starts,
            &mut output,
        )
        .map_err(|interrupt| interrupt.into_abort(error_source))?;
        match step {
            ChainStep::Status(status) => {
                if !inspection_only {
                    self.state.set_current_status(Some(status.clone()));
                }
                Ok(status)
            }
            ChainStep::Exit(code) => Err(Abort::Exit(code)),
            ChainStep::Stopped(job) => Err(Abort::Stopped(job)),
        }
    }
}

fn one_background_pipeline(
    chain: &opaal_syntax::ConditionalChain,
) -> Option<&opaal_syntax::Pipeline> {
    if !chain.operators().is_empty() {
        return None;
    }
    let and_chain = chain
        .or_terms()
        .first()
        .expect("a parsed conditional chain contains an operand");
    if !and_chain.operators().is_empty() {
        return None;
    }
    Some(
        and_chain
            .and_terms()
            .first()
            .expect("a parsed and-chain contains an operand"),
    )
}

fn pipeline_is_all_external(
    pipeline: &opaal_syntax::Pipeline,
    source: &SourceFile,
    scope: &mut ScopeStack,
    environment: &Environment,
    registry: &CommandRegistry,
) -> bool {
    pipeline.stages().iter().all(|stage| {
        let StageKind::Command(command) = stage.kind() else {
            return false;
        };
        if command.head.kind() == CommandHeadKind::ForcedExternal {
            return true;
        }
        let Ok(head) =
            expand_word_with_environment(command.head.word(), source, scope, environment)
        else {
            return false;
        };
        let Some(name) = head.value().to_str() else {
            return true;
        };
        if matches!(
            scope.get(name),
            Some(Value::Callable(callable)) if callable.family() == "function"
        ) {
            return false;
        }
        matches!(
            registry.classify(name),
            crate::command::CommandClassification::Unknown
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn foreground_chain_requires_supervisor(
    chain: &ConditionalChain,
    source: &SourceFile,
    scope: &ScopeStack,
    state: &SessionState,
    options: &SessionOptions,
    registry: &CommandRegistry,
    probe: &dyn ExecutableProbe,
    binding_types: &Arc<RuntimeBindingTypes>,
    policy: EvaluationPolicy,
    child_starts: &mut ChildStartBudget,
) -> Result<bool, RuntimeError> {
    if chain_contains_static_job_command(chain, source) {
        return Ok(false);
    }

    let mut planned_scope = scope.clone();
    let mut planned_child_starts = *child_starts;
    let pipeline_total = chain
        .or_terms()
        .iter()
        .map(|and_chain| and_chain.and_terms().len())
        .sum::<usize>();
    let mut pipeline_count = 0_usize;
    let mut has_internal = false;
    let mut has_external = false;
    for and_chain in chain.or_terms() {
        for pipeline in and_chain.and_terms() {
            pipeline_count += 1;
            let plan = match plan_pipeline_with_options_and_binding_types(
                pipeline,
                state.cwd(),
                source,
                &mut planned_scope,
                state.environment(),
                registry,
                probe,
                options,
                Arc::clone(binding_types),
                policy,
                &mut planned_child_starts,
            ) {
                Ok(plan) => plan,
                Err(error)
                    if matches!(
                        error.kind(),
                        RuntimeErrorKind::ChildStartLimitExceeded { .. }
                    ) =>
                {
                    return Err(error);
                }
                Err(_) => return Ok(pipeline_total > 1),
            };
            for stage in plan.stages() {
                match stage.resolution() {
                    PlannedResolution::Internal { .. } => has_internal = true,
                    PlannedResolution::External { .. } => has_external = true,
                }
            }
        }
    }

    let required = has_external && (has_internal || pipeline_count > 1);
    if required {
        *child_starts = planned_child_starts;
    }
    Ok(required)
}

fn chain_contains_static_job_command(chain: &ConditionalChain, source: &SourceFile) -> bool {
    chain.or_terms().iter().any(|and_chain| {
        and_chain.and_terms().iter().any(|pipeline| {
            pipeline.stages().iter().any(|stage| {
                let StageKind::Command(command) = stage.kind() else {
                    return false;
                };
                command.head.kind() == CommandHeadKind::Bare
                    && source
                        .slice(command.head.word().span())
                        .ok()
                        .and_then(job_command_name)
                        .is_some()
            })
        })
    })
}

#[allow(clippy::too_many_arguments)]
fn background_shell_plan(
    chain: &ConditionalChain,
    source: &SourceFile,
    cwd: &Path,
    environment: &Environment,
    current_status: Option<&Status>,
    scope: &ScopeStack,
    options: &SessionOptions,
    platform: &dyn Platform,
) -> Result<ExecutionPlan, RuntimeError> {
    supervisor_plan(
        chain,
        source,
        cwd,
        environment,
        current_status,
        scope,
        options,
        platform,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn supervisor_plan(
    chain: &ConditionalChain,
    source: &SourceFile,
    cwd: &Path,
    environment: &Environment,
    current_status: Option<&Status>,
    scope: &ScopeStack,
    options: &SessionOptions,
    platform: &dyn Platform,
    completion: bool,
) -> Result<ExecutionPlan, RuntimeError> {
    let span = chain.span();
    let executable = platform
        .shell_executable()
        .map_err(|error| RuntimeError::new(RuntimeErrorKind::ShellExecutable(error), span))?;
    let text = source
        .slice(span)
        .expect("a parsed chain span belongs to its source");

    let capsule = crate::capsule::encode_background_capsule(
        if completion {
            "<foreground-chain>"
        } else {
            "<background-chain>"
        },
        text,
        cwd,
        environment,
        current_status,
        scope,
        *options,
    )
    .map_err(|error| {
        RuntimeError::new(
            RuntimeErrorKind::ExecutionCapsule {
                message: error.to_string(),
            },
            span,
        )
    })?;

    let mut argv = vec![
        ExpandedWord::synthetic(executable.as_os_str().to_os_string(), span),
        ExpandedWord::synthetic(OsString::from("--async-capsule"), span),
        ExpandedWord::synthetic(
            OsString::from(crate::capsule::CAPSULE_DESCRIPTOR.to_string()),
            span,
        ),
    ];
    if completion {
        argv.push(ExpandedWord::synthetic(
            OsString::from("--async-completion"),
            span,
        ));
        argv.push(ExpandedWord::synthetic(
            OsString::from(crate::capsule::COMPLETION_DESCRIPTOR.to_string()),
            span,
        ));
    }

    let plan = ExecutionPlan::single_external(
        executable,
        argv,
        cwd.to_owned(),
        environment.clone(),
        options.pipefail(),
        options.capture_limit(),
        span,
    )
    .with_supervisor_input(capsule);
    Ok(if completion {
        plan.with_supervisor_completion()
    } else {
        plan
    })
}

impl Interrupt {
    fn into_abort(self, source: Arc<SourceFile>) -> Abort {
        match self {
            Self::Runtime(error)
                if matches!(error.kind(), RuntimeErrorKind::StreamCancelled { .. }) =>
            {
                let RuntimeErrorKind::StreamCancelled { reason } = error.kind() else {
                    unreachable!("guard selected stream cancellation")
                };
                Abort::Cancelled(crate::eval::Cancellation::new(*reason, error.span()))
            }
            Self::Runtime(error) => runtime_error_abort(error, source),
            Self::Output(error) => Abort::Output(error),
        }
    }
}

fn runtime_error_abort(error: RuntimeError, source: Arc<SourceFile>) -> Abort {
    if let RuntimeErrorKind::PolicyRefused { reason, operation } = error.kind() {
        return Abort::Refused(Refusal::new(*reason, operation, error.span()));
    }
    if error.source().is_some() {
        Abort::Error(error)
    } else {
        Abort::Error(error.with_source(source))
    }
}

impl From<RuntimeError> for Interrupt {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_chain(
    chain: &opaal_syntax::ConditionalChain,
    state: &mut SessionState,
    scope: &mut ScopeStack,
    options: &SessionOptions,
    registry: &CommandRegistry,
    source: &SourceFile,
    binding_types: &Arc<RuntimeBindingTypes>,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    clock: &dyn Clock,
    jobs: &mut Option<BackgroundJobs>,
    manage_foreground: bool,
    policy: EvaluationPolicy,
    child_starts: &mut ChildStartBudget,
    output: &mut ChainOutput<'_>,
) -> Result<ChainStep, Interrupt> {
    if let [and_chain] = chain.or_terms()
        && let [pipeline] = and_chain.and_terms()
    {
        return run_pipeline_checked(
            pipeline,
            state,
            scope,
            options,
            registry,
            source,
            binding_types,
            probe,
            platform,
            clock,
            jobs,
            manage_foreground,
            policy,
            child_starts,
            output,
        );
    }

    let mut or_terms = chain.or_terms().iter();
    let first = or_terms
        .next()
        .expect("a parsed conditional chain contains an operand");
    let mut step = run_and_chain(
        first,
        state,
        scope,
        options,
        registry,
        source,
        binding_types,
        probe,
        platform,
        clock,
        jobs,
        policy,
        child_starts,
        output,
    )?;
    for and_chain in or_terms {
        match &step {
            ChainStep::Exit(_) => return Ok(step),
            ChainStep::Stopped(_) => return Ok(step),
            // `||` runs the next operand only when the current one succeeded not.
            ChainStep::Status(status) if status.is_ok() => break,
            ChainStep::Status(_) => {}
        }
        step = run_and_chain(
            and_chain,
            state,
            scope,
            options,
            registry,
            source,
            binding_types,
            probe,
            platform,
            clock,
            jobs,
            policy,
            child_starts,
            output,
        )?;
    }
    Ok(step)
}

#[allow(clippy::too_many_arguments)]
fn run_and_chain(
    chain: &opaal_syntax::AndChain,
    state: &mut SessionState,
    scope: &mut ScopeStack,
    options: &SessionOptions,
    registry: &CommandRegistry,
    source: &SourceFile,
    binding_types: &Arc<RuntimeBindingTypes>,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    clock: &dyn Clock,
    jobs: &mut Option<BackgroundJobs>,
    policy: EvaluationPolicy,
    child_starts: &mut ChildStartBudget,
    output: &mut ChainOutput<'_>,
) -> Result<ChainStep, Interrupt> {
    let mut pipelines = chain.and_terms().iter();
    let first = pipelines
        .next()
        .expect("a parsed and-chain contains an operand");
    let mut step = run_pipeline_checked(
        first,
        state,
        scope,
        options,
        registry,
        source,
        binding_types,
        probe,
        platform,
        clock,
        jobs,
        false,
        policy,
        child_starts,
        output,
    )?;
    for pipeline in pipelines {
        match &step {
            ChainStep::Exit(_) => return Ok(step),
            ChainStep::Stopped(_) => return Ok(step),
            // `&&` runs the next operand only while the current one succeeds.
            ChainStep::Status(status) if !status.is_ok() => break,
            ChainStep::Status(_) => {}
        }
        step = run_pipeline_checked(
            pipeline,
            state,
            scope,
            options,
            registry,
            source,
            binding_types,
            probe,
            platform,
            clock,
            jobs,
            false,
            policy,
            child_starts,
            output,
        )?;
    }
    Ok(step)
}

#[allow(clippy::too_many_arguments)]
fn run_pipeline_checked(
    pipeline: &opaal_syntax::Pipeline,
    state: &mut SessionState,
    scope: &mut ScopeStack,
    options: &SessionOptions,
    registry: &CommandRegistry,
    source: &SourceFile,
    binding_types: &Arc<RuntimeBindingTypes>,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    clock: &dyn Clock,
    jobs: &mut Option<BackgroundJobs>,
    manage_foreground: bool,
    policy: EvaluationPolicy,
    child_starts: &mut ChildStartBudget,
    output: &mut ChainOutput<'_>,
) -> Result<ChainStep, Interrupt> {
    run_pipeline(
        pipeline,
        state,
        scope,
        options,
        registry,
        source,
        binding_types,
        probe,
        platform,
        clock,
        jobs,
        manage_foreground,
        policy,
        child_starts,
        output,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_pipeline(
    pipeline: &opaal_syntax::Pipeline,
    state: &mut SessionState,
    scope: &mut ScopeStack,
    options: &SessionOptions,
    registry: &CommandRegistry,
    source: &SourceFile,
    binding_types: &Arc<RuntimeBindingTypes>,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    clock: &dyn Clock,
    jobs: &mut Option<BackgroundJobs>,
    manage_foreground: bool,
    policy: EvaluationPolicy,
    child_starts: &mut ChildStartBudget,
    output: &mut ChainOutput<'_>,
) -> Result<ChainStep, Interrupt> {
    let plan = plan_pipeline_with_options_and_binding_types(
        pipeline,
        state.cwd(),
        source,
        scope,
        state.environment(),
        registry,
        probe,
        options,
        Arc::clone(binding_types),
        policy,
        child_starts,
    )?;
    validate_job_builtin_arguments(&plan)?;

    if let Some((command, stage)) = sole_job_command(&plan) {
        return execute_job_builtin(command, stage, scope, state, jobs, platform)
            .map_err(Interrupt::from);
    }

    if plan
        .stages()
        .iter()
        .all(|stage| matches!(stage.resolution(), PlannedResolution::Internal { .. }))
    {
        let final_stage = plan
            .stages()
            .last()
            .expect("a parsed pipeline contains at least one stage");
        let destination = output_destination(final_stage, platform)?;
        let presentation = select_terminal_presentation(final_stage.output_carrier(), destination)
            .map_err(|error| {
                RuntimeError::new(RuntimeErrorKind::Presentation(error), final_stage.span())
            })?;
        // Internal execution is transactional through final lazy rendering. A
        // producer can fail only when the sink pulls it, so committing session
        // state before presentation would leave a successful status behind a
        // failed pipeline.
        let mut pending_state = state.clone();
        let closure_environment = pending_state.environment().clone();
        let outcome = if is_job_table_head(&plan) {
            execute_job_table_pipeline(
                &plan,
                &mut pending_state,
                registry,
                probe,
                platform,
                source,
                jobs,
                policy,
            )?
        } else {
            execute_internal_pipeline_with_policy(
                &plan,
                &mut pending_state,
                registry,
                probe,
                platform,
                source,
                policy,
            )?
        };
        return match outcome {
            InternalPipelineOutcome::Exit(code) => {
                *state = pending_state;
                Ok(ChainStep::Exit(code))
            }
            InternalPipelineOutcome::Completed {
                payload,
                status,
                closure_context,
            } => {
                route_final_payload(
                    payload,
                    presentation.as_ref(),
                    final_stage,
                    plan.cwd(),
                    platform,
                    output,
                )?;
                pending_state.environment_mut().apply_delta(
                    &closure_environment,
                    &closure_context.environment_snapshot(),
                );
                *state = pending_state;
                Ok(ChainStep::Status(status))
            }
        };
    }

    if plan
        .stages()
        .iter()
        .any(|stage| matches!(stage.resolution(), PlannedResolution::Internal { .. }))
    {
        return run_mixed_pipeline(
            &plan, state, registry, source, probe, platform, clock, policy, output,
        );
    }

    if manage_foreground
        && jobs
            .as_ref()
            .is_some_and(BackgroundJobs::manages_foreground)
    {
        let command = source
            .slice(plan.span())
            .map(escape_job_label)
            .expect("a planned pipeline span belongs to its source");
        let outcome = jobs
            .as_mut()
            .expect("foreground management requires a coordinator")
            .start_foreground(&plan, platform, command)?;
        return apply_foreground_completion(outcome, scope, state, plan.span(), false)
            .map_err(Interrupt::from);
    }

    let status = execute_foreground_status(&plan, platform, clock)?;
    Ok(ChainStep::Status(status))
}

fn validate_job_builtin_arguments(plan: &ExecutionPlan) -> Result<(), RuntimeError> {
    let has_external = plan
        .stages()
        .iter()
        .any(|stage| !matches!(stage.resolution(), PlannedResolution::Internal { .. }));
    for stage in plan.stages() {
        let PlannedResolution::Internal { canonical_name, .. } = stage.resolution() else {
            continue;
        };
        let Some(command) = job_command_name(canonical_name.as_str()) else {
            continue;
        };
        // Job commands run against the session-owned coordinator, which the
        // mixed executor cannot reach. Refusing the plan keeps the boundary a
        // diagnostic instead of a half-executed pipeline.
        if has_external {
            return Err(RuntimeError::new(
                RuntimeErrorKind::JobControlNotInternal { command },
                stage.span(),
            ));
        }
        // The read-only table may head a structured pipeline; the four commands
        // with process or terminal effects may not be composed at all.
        if command != "jobs" && plan.stages().len() > 1 {
            return Err(RuntimeError::new(
                RuntimeErrorKind::JobControlNotSoleStage { command },
                stage.span(),
            ));
        }
        match command {
            "jobs" => validate_jobs_arguments(stage)?,
            "fg" | "bg" => {
                parse_optional_job_target(stage, command)?;
            }
            "wait" => {
                parse_job_targets(stage, command)?;
            }
            _ => {
                parse_kill_arguments(stage)?;
            }
        }
    }
    Ok(())
}

/// The job-control command spelled by this internal stage name.
fn job_command_name(name: &str) -> Option<&'static str> {
    match name {
        "jobs" => Some("jobs"),
        "fg" => Some("fg"),
        "bg" => Some("bg"),
        "wait" => Some("wait"),
        "kill" => Some("kill"),
        _ => None,
    }
}

/// The state-changing job command this plan consists of, if any.
///
/// Validation has already refused these commands as a pipeline member, so a
/// match here is the complete pipeline.
fn sole_job_command(plan: &ExecutionPlan) -> Option<(&'static str, &PlannedStage)> {
    let [stage] = plan.stages() else {
        return None;
    };
    let PlannedResolution::Internal { canonical_name, .. } = stage.resolution() else {
        return None;
    };
    match job_command_name(canonical_name.as_str()) {
        Some("jobs") | None => None,
        Some(command) => Some((command, stage)),
    }
}

/// Run one job command against the session-owned coordinator.
///
/// These commands never produce a payload; their result is the stage status.
fn execute_job_builtin(
    command: &'static str,
    stage: &PlannedStage,
    scope: &mut ScopeStack,
    state: &mut SessionState,
    jobs: &mut Option<BackgroundJobs>,
    platform: &dyn Platform,
) -> Result<ChainStep, RuntimeError> {
    let Some(coordinator) = jobs.as_mut() else {
        return Err(RuntimeError::new(
            RuntimeErrorKind::JobControlUnavailable { command },
            stage.span(),
        ));
    };
    let operation = |message: String| {
        RuntimeError::new(
            RuntimeErrorKind::JobOperation { command, message },
            stage.span(),
        )
    };
    match command {
        "fg" => {
            let target = match parse_optional_job_target(stage, command)? {
                Some(target) => target,
                None => coordinator.newest_foreground_eligible().ok_or_else(|| {
                    operation("no stopped or running background job to foreground".to_owned())
                })?,
            };
            let outcome = coordinator
                .foreground_job(target, platform)
                .map_err(|error| operation(error.to_string()))?;
            return apply_foreground_completion(outcome, scope, state, stage.span(), false);
        }
        "bg" => {
            let target = match parse_optional_job_target(stage, command)? {
                Some(target) => target,
                None => coordinator
                    .newest_stopped()
                    .ok_or_else(|| operation("no stopped job to continue".to_owned()))?,
            };
            coordinator
                .signal_job(
                    target,
                    JobSignal::Continue,
                    QuarantinePolicy::Reject,
                    platform,
                )
                .map_err(|error| operation(error.to_string()))?;
        }
        "kill" => {
            let (signal, targets) = parse_kill_arguments(stage)?;
            for target in targets {
                // Source order, and a refusal ends the operation: a later
                // delivery must not be reported as if the earlier one happened.
                coordinator
                    .signal_job(target, signal, QuarantinePolicy::Deliver, platform)
                    .map_err(|error| operation(error.to_string()))?;
            }
        }
        "wait" => {
            let targets = parse_job_targets(stage, command)?;
            return coordinator
                .wait_for_jobs(&targets, platform)
                .map(ChainStep::Status)
                .map_err(|error| operation(error.to_string()));
        }
        _ => {
            return Err(RuntimeError::new(
                // opaal-foundation-boundary(executor-invariant): Only registered job-control commands reach this dispatcher.
                RuntimeErrorKind::Unsupported {
                    feature: "this job-control command in the live session",
                },
                stage.span(),
            ));
        }
    }
    Ok(ChainStep::Status(
        Status::exit(0, Duration::ZERO).expect("zero is a valid job-command status"),
    ))
}

fn apply_foreground_completion(
    outcome: ForegroundJobOutcome,
    scope: &mut ScopeStack,
    state: &mut SessionState,
    span: Span,
    completion_required: bool,
) -> Result<ChainStep, RuntimeError> {
    let ForegroundJobOutcome::Completed {
        status,
        supervisor_completion,
    } = outcome
    else {
        let ForegroundJobOutcome::Stopped(job) = outcome else {
            unreachable!("foreground outcomes are completed or stopped")
        };
        return Ok(ChainStep::Stopped(job));
    };
    let Some(bytes) = supervisor_completion.filter(|bytes| !bytes.is_empty()) else {
        if completion_required {
            return Err(RuntimeError::new(
                RuntimeErrorKind::ExecutionCapsule {
                    message: "the foreground supervisor returned no completion".to_owned(),
                },
                span,
            ));
        }
        return Ok(ChainStep::Status(status));
    };
    let completion = crate::capsule::decode_supervisor_completion(&bytes).map_err(|error| {
        RuntimeError::new(
            RuntimeErrorKind::ExecutionCapsule {
                message: format!("invalid supervisor completion: {error}"),
            },
            span,
        )
    })?;
    let outcome = completion.outcome();
    let returned_status = completion.status().cloned();
    if matches!(outcome, crate::capsule::SupervisorOutcome::Continued) && returned_status.is_none()
    {
        return Err(RuntimeError::new(
            RuntimeErrorKind::ExecutionCapsule {
                message: "the foreground supervisor completion has no status".to_owned(),
            },
            span,
        ));
    }
    let mut pending_scope = scope.clone();
    let mut pending_state = state.clone();
    completion
        .apply(&mut pending_scope, &mut pending_state)
        .map_err(|error| {
            RuntimeError::new(
                RuntimeErrorKind::ExecutionCapsule {
                    message: error.to_string(),
                },
                span,
            )
        })?;
    *scope = pending_scope;
    *state = pending_state;
    match outcome {
        crate::capsule::SupervisorOutcome::Continued => Ok(ChainStep::Status(
            returned_status.expect("continued completion status was validated"),
        )),
        crate::capsule::SupervisorOutcome::Exit(code) => Ok(ChainStep::Exit(code)),
    }
}

/// Whether this all-internal plan begins with the read-only job table.
fn is_job_table_head(plan: &ExecutionPlan) -> bool {
    plan.stages().first().is_some_and(|stage| {
        matches!(
            stage.resolution(),
            PlannedResolution::Internal { canonical_name, .. } if canonical_name == "jobs"
        )
    })
}

/// Execute a `jobs` head and hand its snapshot to the ordinary internal suffix.
///
/// The snapshot is produced here rather than in the built-in executor because
/// the coordinator is deliberately outside the clonable [`SessionState`] that
/// ordinary lazy built-ins roll back.
#[allow(clippy::too_many_arguments)]
fn execute_job_table_pipeline(
    plan: &ExecutionPlan,
    state: &mut SessionState,
    registry: &CommandRegistry,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    source: &SourceFile,
    jobs: &mut Option<BackgroundJobs>,
    policy: EvaluationPolicy,
) -> Result<InternalPipelineOutcome, RuntimeError> {
    let head = plan
        .stages()
        .first()
        .expect("a job-table head was just observed");
    preflight(plan)?;
    let Some(coordinator) = jobs.as_mut() else {
        return Err(RuntimeError::new(
            RuntimeErrorKind::JobControlUnavailable { command: "jobs" },
            head.span(),
        ));
    };
    let rows = coordinator
        .snapshot()
        .iter()
        .map(job_table_row)
        .collect::<Vec<_>>();
    let status = Status::exit(0, Duration::ZERO).expect("zero is a valid snapshot status");
    execute_internal_suffix_with_policy(
        plan,
        1,
        InternalPayload::ValueStream(ValueStream::from_admitted_values(rows)),
        vec![status],
        state,
        registry,
        probe,
        platform,
        source,
        policy,
    )
}

/// Render one addressable job as its stable seven-field record.
///
/// Host identities stay strings: the platform's widened unsigned identifiers do
/// not fit the language's signed `Int` without narrowing them.
fn job_table_row(snapshot: &JobSnapshot) -> Value {
    let entries = vec![
        (
            "job".to_owned(),
            Value::string(format!("%{}", snapshot.job().get())),
        ),
        ("state".to_owned(), Value::string(snapshot.state().label())),
        (
            "placement".to_owned(),
            Value::string(match snapshot.placement() {
                JobPlacement::Foreground => "foreground",
                JobPlacement::Background => "background",
            }),
        ),
        (
            "group".to_owned(),
            Value::string(snapshot.group().get().to_string()),
        ),
        ("command".to_owned(), Value::string(snapshot.command())),
        (
            "status".to_owned(),
            snapshot
                .status()
                .map_or(Value::Null, |status| Value::Status(status.clone())),
        ),
        (
            "signal".to_owned(),
            snapshot
                .signal()
                .map_or(Value::Null, |signal| Value::Int(i64::from(signal))),
        ),
    ];
    Value::Record(Record::new(entries).expect("the job row keys are distinct"))
}

fn validate_jobs_arguments(stage: &PlannedStage) -> Result<(), RuntimeError> {
    if let Some(argument) = stage.arguments().first() {
        return Err(job_argument_error(
            "jobs",
            "jobs accepts no job arguments",
            argument.span(),
        ));
    }
    Ok(())
}

fn parse_optional_job_target(
    stage: &PlannedStage,
    command: &'static str,
) -> Result<Option<crate::job::JobId>, RuntimeError> {
    if let Some(argument) = stage.arguments().get(1) {
        return Err(job_argument_error(
            command,
            format!("{command} accepts at most one job argument"),
            argument.span(),
        ));
    }
    Ok(parse_job_targets(stage, command)?.first().copied())
}

/// The written targets in source order, rejecting a repeated identity.
fn parse_job_targets(
    stage: &PlannedStage,
    command: &'static str,
) -> Result<Vec<crate::job::JobId>, RuntimeError> {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::with_capacity(stage.arguments().len());
    for argument in stage.arguments() {
        let job = parse_job_target(command, argument)?;
        if !seen.insert(job) {
            return Err(job_argument_error(
                command,
                format!("job `%{}` is repeated", job.get()),
                argument.span(),
            ));
        }
        targets.push(job);
    }
    Ok(targets)
}

/// The selected signal and the written targets in source order.
fn parse_kill_arguments(
    stage: &PlannedStage,
) -> Result<(JobSignal, Vec<crate::job::JobId>), RuntimeError> {
    let mut selector = None;
    let mut targets_started = false;
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();

    for argument in stage.arguments() {
        let word = job_word("kill", argument)?;
        let bytes = word.value().as_bytes();
        if bytes.starts_with(b"--") {
            let rendered = String::from_utf8_lossy(bytes);
            if targets_started {
                return Err(job_argument_error(
                    "kill",
                    "a signal selector must precede every job argument",
                    argument.span(),
                ));
            }
            if !matches!(
                bytes,
                b"--hangup"
                    | b"--interrupt"
                    | b"--terminate"
                    | b"--kill"
                    | b"--stop"
                    | b"--continue"
            ) {
                return Err(job_argument_error(
                    "kill",
                    format!("unknown signal selector `{rendered}`"),
                    argument.span(),
                ));
            }
            if selector.replace(bytes).is_some() {
                return Err(job_argument_error(
                    "kill",
                    "kill accepts only one signal selector",
                    argument.span(),
                ));
            }
            continue;
        }

        targets_started = true;
        let job = parse_job_target_word("kill", word)?;
        if !seen.insert(job) {
            return Err(job_argument_error(
                "kill",
                format!("job `%{}` is repeated", job.get()),
                argument.span(),
            ));
        }
        targets.push(job);
    }

    if targets.is_empty() {
        return Err(job_argument_error(
            "kill",
            "kill requires at least one explicit `%n` target",
            stage.span(),
        ));
    }
    let signal = match selector {
        Some(b"--hangup") => JobSignal::Hangup,
        Some(b"--interrupt") => JobSignal::Interrupt,
        Some(b"--kill") => JobSignal::Kill,
        Some(b"--stop") => JobSignal::Stop,
        Some(b"--continue") => JobSignal::Continue,
        // An omitted selector terminates: the accepted set was already checked.
        _ => JobSignal::Terminate,
    };
    Ok((signal, targets))
}

fn parse_job_target(
    command: &'static str,
    argument: &crate::plan::PlannedArgument,
) -> Result<crate::job::JobId, RuntimeError> {
    parse_job_target_word(command, job_word(command, argument)?)
}

fn parse_job_target_word(
    command: &'static str,
    word: &ExpandedWord,
) -> Result<crate::job::JobId, RuntimeError> {
    let bytes = word.value().as_bytes();
    if !bytes.starts_with(b"%") {
        return Err(job_argument_error(
            command,
            "job arguments use `%n`, not a bare process or job number",
            word.span(),
        ));
    }
    let digits = &bytes[1..];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Err(job_argument_error(
            command,
            "job identity must contain only ASCII decimal digits",
            word.span(),
        ));
    }
    let value = std::str::from_utf8(digits)
        .expect("ASCII digits are valid UTF-8")
        .parse::<u64>()
        .map_err(|_| {
            job_argument_error(
                command,
                "job identity exceeds the supported range",
                word.span(),
            )
        })?;
    crate::job::JobId::new(value).ok_or_else(|| {
        job_argument_error(
            command,
            "job identity must be a nonzero decimal number",
            word.span(),
        )
    })
}

fn job_word<'a>(
    command: &'static str,
    argument: &'a crate::plan::PlannedArgument,
) -> Result<&'a ExpandedWord, RuntimeError> {
    argument.as_word().ok_or_else(|| {
        job_argument_error(
            command,
            "expected a word job argument, found a typed value",
            argument.span(),
        )
    })
}

fn job_argument_error(
    command: &'static str,
    message: impl Into<String>,
    span: Span,
) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorKind::BuiltinArgument {
            command,
            message: message.into(),
        },
        span,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_mixed_pipeline(
    plan: &crate::plan::ExecutionPlan,
    state: &mut SessionState,
    registry: &CommandRegistry,
    source: &SourceFile,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    clock: &dyn Clock,
    policy: EvaluationPolicy,
    output: &mut ChainOutput<'_>,
) -> Result<ChainStep, Interrupt> {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    let topology = plan
        .mixed_topology()
        .expect("the caller found a mixed pipeline topology");
    let last_internal = topology
        .internal_segments()
        .last()
        .expect("a mixed topology has an internal segment")
        .stages()
        .end
        .checked_sub(1)
        .expect("an internal segment is nonempty");

    let final_is_internal = last_internal + 1 == plan.stages().len();
    let presentation = if final_is_internal {
        let final_stage = &plan.stages()[last_internal];
        let destination = output_destination(final_stage, platform)?;
        select_terminal_presentation(final_stage.output_carrier(), destination).map_err(
            |error| RuntimeError::new(RuntimeErrorKind::Presentation(error), final_stage.span()),
        )?
    } else {
        None
    };

    let closure_environment = state.environment().clone();
    let preparation = Arc::new(MixedPreparation::new(state.clone()));
    let mut mixed = start_mixed_pipeline(plan, platform, clock, false)?;
    let control = mixed.control();
    let mut segments = mixed.take_segments();
    let final_segment = final_is_internal.then(|| {
        segments
            .pop()
            .expect("the final internal segment has resources")
    });

    assert!(
        mixed.take_captured_output().is_none(),
        "ordinary session execution does not capture mixed-pipeline output"
    );
    let mut segment_results = thread::scope(|scope| {
        let mut workers = Vec::with_capacity(segments.len());
        for segment in segments {
            let preparation = Arc::clone(&preparation);
            let closure_environment = closure_environment.clone();
            let control = control.clone();
            workers.push(scope.spawn(move || {
                let result = match catch_unwind(AssertUnwindSafe(|| {
                    run_mixed_segment(
                        segment,
                        plan,
                        registry,
                        source,
                        probe,
                        platform,
                        preparation,
                        closure_environment,
                        control.clone(),
                        policy,
                        None,
                        None,
                    )
                })) {
                    Ok(result) => result,
                    Err(panic) => {
                        control.cancel_and_reap(platform);
                        resume_unwind(panic);
                    }
                };
                if result.as_ref().is_err_and(|failure| !failure.triggered) {
                    control.cancel_and_reap(platform);
                }
                result
            }));
        }

        let final_result = final_segment.map(|segment| {
            let result = match catch_unwind(AssertUnwindSafe(|| {
                run_mixed_segment(
                    segment,
                    plan,
                    registry,
                    source,
                    probe,
                    platform,
                    Arc::clone(&preparation),
                    closure_environment.clone(),
                    control.clone(),
                    policy,
                    presentation.as_ref(),
                    Some(output),
                )
            })) {
                Ok(result) => result,
                Err(panic) => {
                    control.cancel_and_reap(platform);
                    resume_unwind(panic);
                }
            };
            if result.as_ref().is_err_and(|failure| !failure.triggered) {
                control.cancel_and_reap(platform);
            }
            result
        });

        let mut results = workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .expect("a mixed segment worker must not panic")
            })
            .collect::<Vec<_>>();
        if let Some(result) = final_result {
            results.push(result);
        }
        results
    });

    segment_results.sort_by_key(|result| match result {
        Ok(result) => result.ordinal(),
        Err(failure) => failure.stage_index,
    });
    let requested_exit_stage = segment_results.iter().find_map(|result| match result {
        Ok(MixedSegmentResult::Exit { stage_index, .. }) => Some(*stage_index),
        _ => None,
    });
    let failure_index = segment_results
        .iter()
        .position(|result| {
            matches!(
                result,
                Err(failure)
                    if !failure.triggered
                        && requested_exit_stage
                            .is_none_or(|exit_stage| failure.stage_index < exit_stage)
            )
        })
        .or_else(|| {
            requested_exit_stage
                .is_none()
                .then(|| segment_results.iter().position(Result::is_err))
                .flatten()
        });
    if let Some(failure_index) = failure_index {
        let Err(failure) = segment_results.remove(failure_index) else {
            unreachable!("the selected mixed segment result is a failure");
        };
        let cleanup = mixed.terminate(platform, plan);
        let interrupt = *failure.interrupt;
        return Err(attach_mixed_cleanup(interrupt, cleanup));
    }

    let mut pending_state = preparation
        .state
        .lock()
        .expect("mixed preparation state must not be poisoned")
        .pending_state
        .clone();
    let mut status_slots = StageStatusSlots::new(plan.stages().len());
    let mut deferred_checks = Vec::new();
    let mut requested_exit = None;
    for result in segment_results.into_iter().flatten() {
        match result {
            MixedSegmentResult::Completed {
                statuses,
                deferred_checks: segment_checks,
                closure_environment: updated,
                ..
            } => {
                for (index, status) in statuses {
                    status_slots.complete(index, status);
                }
                deferred_checks.extend(segment_checks);
                pending_state
                    .environment_mut()
                    .apply_delta(&closure_environment, &updated);
            }
            MixedSegmentResult::Exit {
                code,
                closure_environment: updated,
                ..
            } => {
                pending_state
                    .environment_mut()
                    .apply_delta(&closure_environment, &updated);
                requested_exit = Some(code);
            }
            MixedSegmentResult::StoppedByExit {
                closure_environment: updated,
                ..
            } => {
                pending_state
                    .environment_mut()
                    .apply_delta(&closure_environment, &updated);
            }
            MixedSegmentResult::Skipped { .. } => {}
        }
    }
    if let Some(code) = requested_exit {
        mixed.terminate(platform, plan)?;
        *state = pending_state;
        return Ok(ChainStep::Exit(code));
    }

    let (external_statuses, pipeline_duration) = mixed.wait(plan, platform, clock)?;
    for (index, status) in external_statuses {
        status_slots.complete(index, status);
    }
    deferred_checks.sort_by_key(|check| check.check_stage);
    for check in deferred_checks {
        let upstream = status_slots.completed(check.upstream_stage);
        if !upstream.is_ok() {
            return Err(Interrupt::Runtime(RuntimeError::new(
                RuntimeErrorKind::UnsuccessfulStatus {
                    status: Box::new(upstream.clone()),
                },
                plan.stages()[check.check_stage].span(),
            )));
        }
    }
    let status = aggregate_statuses(
        status_slots.into_statuses(),
        plan.pipefail(),
        pipeline_duration,
    );
    pending_state.set_current_status(Some(status.clone()));
    *state = pending_state;
    Ok(ChainStep::Status(status))
}

fn attach_mixed_cleanup(interrupt: Interrupt, cleanup: Result<(), RuntimeError>) -> Interrupt {
    match (interrupt, cleanup) {
        (Interrupt::Runtime(primary), Err(cleanup)) => {
            Interrupt::Runtime(attach_secondary(primary, Some(cleanup)))
        }
        (Interrupt::Output(output), Err(cleanup)) => Interrupt::Output(io::Error::new(
            output.kind(),
            OutputCleanupError { output, cleanup },
        )),
        (interrupt, _) => interrupt,
    }
}

enum StageStatusSlot {
    Pending,
    Completed(Status),
}

struct StageStatusSlots {
    slots: Vec<StageStatusSlot>,
}

impl StageStatusSlots {
    fn new(stage_count: usize) -> Self {
        Self {
            slots: std::iter::repeat_with(|| StageStatusSlot::Pending)
                .take(stage_count)
                .collect(),
        }
    }

    fn complete(&mut self, index: usize, status: Status) {
        let slot = self
            .slots
            .get_mut(index)
            .expect("a mixed status index belongs to the source plan");
        assert!(
            matches!(slot, StageStatusSlot::Pending),
            "a mixed source stage completes exactly once"
        );
        *slot = StageStatusSlot::Completed(status);
    }

    fn completed(&self, index: usize) -> &Status {
        match self
            .slots
            .get(index)
            .expect("a deferred check names a source stage")
        {
            StageStatusSlot::Completed(status) => status,
            StageStatusSlot::Pending => {
                panic!("a deferred check runs only after its upstream status completes")
            }
        }
    }

    fn into_statuses(self) -> Vec<Status> {
        self.slots
            .into_iter()
            .map(|slot| match slot {
                StageStatusSlot::Completed(status) => status,
                StageStatusSlot::Pending => {
                    panic!("a mixed pipeline aggregates only complete status slots")
                }
            })
            .collect()
    }
}

struct DeferredCheck {
    check_stage: usize,
    upstream_stage: usize,
}

struct MixedPreparation {
    state: Mutex<MixedPreparationState>,
    ready: Condvar,
}

impl MixedPreparation {
    fn new(pending_state: SessionState) -> Self {
        Self {
            state: Mutex::new(MixedPreparationState {
                next_segment: 0,
                stopped: false,
                requested_exit: None,
                pending_state,
            }),
            ready: Condvar::new(),
        }
    }
}

struct MixedPreparationState {
    next_segment: usize,
    stopped: bool,
    requested_exit: Option<MixedExit>,
    pending_state: SessionState,
}

#[derive(Clone, Copy)]
struct MixedExit {
    ordinal: usize,
}

struct MixedSegmentFailure {
    stage_index: usize,
    triggered: bool,
    interrupt: Box<Interrupt>,
}

impl MixedSegmentFailure {
    fn runtime(
        stage_index: usize,
        error: RuntimeError,
        cancellation_was_active: bool,
        control: &MixedPipelineControl,
    ) -> Self {
        let triggered = cancellation_was_active
            || (control.is_cancelled()
                && matches!(error.kind(), RuntimeErrorKind::StreamCancelled { .. }));
        Self {
            stage_index,
            triggered,
            interrupt: Box::new(Interrupt::Runtime(error)),
        }
    }

    fn interrupt(
        stage_index: usize,
        interrupt: Interrupt,
        cancellation_was_active: bool,
        control: &MixedPipelineControl,
    ) -> Self {
        let triggered = cancellation_was_active
            || (control.is_cancelled()
                && matches!(
                    &interrupt,
                    Interrupt::Runtime(error)
                        if matches!(error.kind(), RuntimeErrorKind::StreamCancelled { .. })
                ));
        Self {
            stage_index,
            triggered,
            interrupt: Box::new(interrupt),
        }
    }
}

enum MixedSegmentResult {
    Completed {
        ordinal: usize,
        statuses: Vec<(usize, Status)>,
        deferred_checks: Vec<DeferredCheck>,
        closure_environment: Environment,
    },
    Exit {
        ordinal: usize,
        stage_index: usize,
        code: u8,
        closure_environment: Environment,
    },
    StoppedByExit {
        ordinal: usize,
        closure_environment: Environment,
    },
    Skipped {
        ordinal: usize,
    },
}

impl MixedSegmentResult {
    const fn ordinal(&self) -> usize {
        match self {
            Self::Completed { ordinal, .. }
            | Self::Exit { ordinal, .. }
            | Self::StoppedByExit { ordinal, .. }
            | Self::Skipped { ordinal } => *ordinal,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_mixed_segment(
    mut resource: MixedSegment,
    plan: &ExecutionPlan,
    registry: &CommandRegistry,
    source: &SourceFile,
    probe: &dyn ExecutableProbe,
    platform: &dyn Platform,
    preparation: Arc<MixedPreparation>,
    closure_environment: Environment,
    control: MixedPipelineControl,
    policy: EvaluationPolicy,
    presentation: Option<&TerminalPresentation>,
    output: Option<&mut ChainOutput<'_>>,
) -> Result<MixedSegmentResult, MixedSegmentFailure> {
    let ordinal = resource.segment().ordinal();
    let stages = resource.segment().stages();
    let first_stage = stages.start;
    let last_stage = stages
        .end
        .checked_sub(1)
        .expect("an internal segment is nonempty");
    let mut payload = resource
        .take_input()
        .map_or(InternalPayload::Empty, |reader| {
            InternalPayload::ByteStream(pipe_byte_stream(reader, plan.stages()[first_stage].span()))
        });
    let cancellation_control = control.clone();
    let closure_limits = if policy == EvaluationPolicy::AmbientProcess {
        EvalLimits::ambient_process(
            CancellationToken::from_fn(move || cancellation_control.is_cancelled()),
            ResourceBudget::unlimited(),
        )
    } else {
        EvalLimits::new(
            CancellationToken::from_fn(move || cancellation_control.is_cancelled()),
            ResourceBudget::unlimited(),
        )
    };
    let closure_context =
        OwnedClosureContext::new(source.clone(), closure_environment, closure_limits);
    let mut statuses = Vec::with_capacity(stages.len());
    let mut deferred_checks = Vec::new();

    let mut prepared = preparation
        .state
        .lock()
        .expect("mixed preparation state must not be poisoned");
    while !prepared.stopped && prepared.next_segment != ordinal {
        prepared = preparation
            .ready
            .wait(prepared)
            .expect("mixed preparation state must not be poisoned");
    }
    if prepared.stopped {
        return Ok(MixedSegmentResult::Skipped { ordinal });
    }

    for index in stages {
        let cancellation_was_active = control.is_cancelled();
        if cancellation_was_active {
            prepared.stopped = true;
            preparation.ready.notify_all();
            return Ok(MixedSegmentResult::Skipped { ordinal });
        }
        let stage = &plan.stages()[index];
        let PlannedResolution::Internal { canonical_name, .. } = stage.resolution() else {
            unreachable!("mixed topology contains only internal segment stages");
        };
        let deferred_check = canonical_name == "check"
            && index == first_stage
            && index > 0
            && matches!(
                plan.stages()[index - 1].resolution(),
                PlannedResolution::External { .. }
            );
        // The ordinary check path still validates its carrier and arity and
        // creates its zero-valued leaf. This provisional status is never used
        // as evidence: the coordinator retains the exact external dependency
        // below and must validate it after the child has been waited.
        let provisional_upstream = deferred_check.then(|| {
            Status::exit(0, Duration::ZERO).expect("a deferred check placeholder is valid")
        });
        let upstream = provisional_upstream
            .as_ref()
            .or_else(|| statuses.last().map(|(_, status)| status));
        match execute_stage(
            canonical_name,
            stage,
            payload,
            upstream,
            &mut prepared.pending_state,
            registry,
            probe,
            platform,
            plan.cwd(),
            &closure_context,
        ) {
            Ok(StageOutcome::Completed {
                payload: output_payload,
                status,
            }) => {
                payload = output_payload;
                statuses.push((index, status));
                if deferred_check {
                    deferred_checks.push(DeferredCheck {
                        check_stage: index,
                        upstream_stage: index - 1,
                    });
                }
            }
            Ok(StageOutcome::Exit(code)) => {
                prepared.stopped = true;
                prepared.requested_exit = Some(MixedExit { ordinal });
                preparation.ready.notify_all();
                let result = MixedSegmentResult::Exit {
                    ordinal,
                    stage_index: index,
                    code,
                    closure_environment: closure_context.environment_snapshot(),
                };
                drop(prepared);
                drop(resource);
                control.cancel_and_reap(platform);
                return Ok(result);
            }
            Err(error) => {
                prepared.stopped = true;
                preparation.ready.notify_all();
                return Err(MixedSegmentFailure::runtime(
                    index,
                    error,
                    cancellation_was_active,
                    &control,
                ));
            }
        }
    }
    prepared.next_segment += 1;
    preparation.ready.notify_all();
    drop(prepared);

    if control.is_cancelled() {
        let requested_exit = preparation
            .state
            .lock()
            .expect("mixed preparation state must not be poisoned")
            .requested_exit;
        if requested_exit.is_some_and(|exit| ordinal < exit.ordinal) {
            return Ok(MixedSegmentResult::StoppedByExit {
                ordinal,
                closure_environment: closure_context.environment_snapshot(),
            });
        }
        return Ok(MixedSegmentResult::Skipped { ordinal });
    }
    let cancellation_was_active = false;
    let drained = if let Some(writer) = resource.take_output() {
        drain_payload_to_pipe(payload, writer, plan.stages()[last_stage].span())
    } else {
        route_final_payload(
            payload,
            presentation,
            &plan.stages()[last_stage],
            plan.cwd(),
            platform,
            output.expect("a final internal segment owns the session output"),
        )
    };
    if let Err(interrupt) = drained {
        let mut prepared = preparation
            .state
            .lock()
            .expect("mixed preparation state must not be poisoned");
        prepared.stopped = true;
        preparation.ready.notify_all();
        if prepared
            .requested_exit
            .is_some_and(|exit| ordinal < exit.ordinal)
            && matches!(
                &interrupt,
                Interrupt::Runtime(error)
                    if matches!(error.kind(), RuntimeErrorKind::StreamCancelled { .. })
            )
        {
            return Ok(MixedSegmentResult::StoppedByExit {
                ordinal,
                closure_environment: closure_context.environment_snapshot(),
            });
        }
        return Err(MixedSegmentFailure::interrupt(
            last_stage,
            interrupt,
            cancellation_was_active,
            &control,
        ));
    }

    Ok(MixedSegmentResult::Completed {
        ordinal,
        statuses,
        deferred_checks,
        closure_environment: closure_context.environment_snapshot(),
    })
}

fn pipe_byte_stream(
    mut reader: Box<dyn DescriptorEndpoint>,
    span: opaal_syntax::Span,
) -> ByteStream {
    const CHUNK_SIZE: usize = 64 * 1024;
    ByteStream::from_pull_fn(move || {
        let mut chunk = vec![0; CHUNK_SIZE];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => return BytePull::End,
                Ok(amount) => {
                    chunk.truncate(amount);
                    return BytePull::Chunk(chunk);
                }
                Err(DescriptorReadError::Operation {
                    kind: io::ErrorKind::Interrupted,
                    ..
                }) => {}
                Err(error) => {
                    return BytePull::Failed(RuntimeError::new(
                        RuntimeErrorKind::PipelineRead(error),
                        span,
                    ));
                }
            }
        }
    })
}

fn drain_payload_to_pipe(
    payload: InternalPayload,
    mut writer: Box<dyn DescriptorEndpoint>,
    span: opaal_syntax::Span,
) -> Result<(), Interrupt> {
    let mut bytes = match payload {
        InternalPayload::Empty => return Ok(()),
        InternalPayload::ByteStream(bytes) => bytes,
        InternalPayload::Value(_) | InternalPayload::ValueStream(_) => {
            return Err(Interrupt::Runtime(RuntimeError::new(
                // opaal-foundation-boundary(carrier-refusal): Structured values require an explicit encoding before external bytes.
                RuntimeErrorKind::Unsupported {
                    feature: "an implicit structured-to-external conversion",
                },
                span,
            )));
        }
    };
    loop {
        match bytes.pull() {
            BytePull::Chunk(chunk) => {
                let mut remaining = chunk.as_slice();
                while !remaining.is_empty() {
                    match writer.write(remaining) {
                        Ok(0) => {
                            return Err(Interrupt::Runtime(RuntimeError::new(
                                RuntimeErrorKind::PipelineWrite(DescriptorWriteError::Operation {
                                    kind: io::ErrorKind::WriteZero,
                                    message: "pipe writer accepted zero bytes".to_owned(),
                                }),
                                span,
                            )));
                        }
                        Ok(amount) if amount <= remaining.len() => {
                            remaining = &remaining[amount..];
                        }
                        Ok(amount) => {
                            return Err(Interrupt::Runtime(RuntimeError::new(
                                RuntimeErrorKind::PipelineWrite(DescriptorWriteError::Operation {
                                    kind: io::ErrorKind::InvalidData,
                                    message: format!(
                                        "pipe writer reported {amount} bytes for a {}-byte remainder",
                                        remaining.len()
                                    ),
                                }),
                                span,
                            )));
                        }
                        Err(DescriptorWriteError::Operation {
                            kind: io::ErrorKind::Interrupted,
                            ..
                        }) => {}
                        Err(DescriptorWriteError::Operation {
                            kind: io::ErrorKind::BrokenPipe,
                            ..
                        }) => return Ok(()),
                        Err(error) => {
                            return Err(Interrupt::Runtime(RuntimeError::new(
                                RuntimeErrorKind::PipelineWrite(error),
                                span,
                            )));
                        }
                    }
                }
            }
            BytePull::End => return Ok(()),
            BytePull::Failed(error) => return Err(Interrupt::Runtime(error)),
            BytePull::Cancelled(reason) => {
                return Err(Interrupt::Runtime(RuntimeError::new(
                    RuntimeErrorKind::StreamCancelled { reason },
                    span,
                )));
            }
        }
    }
}

fn output_destination(
    stage: &PlannedStage,
    platform: &dyn Platform,
) -> Result<OutputDestination, RuntimeError> {
    if !matches!(
        internal_stdout_route(stage, false),
        InternalStdoutRoute::Default
    ) {
        return Ok(OutputDestination::Redirected);
    }
    if !platform.is_output_terminal() {
        return Ok(OutputDestination::NonInteractive);
    }
    let size = platform.terminal_size().map_err(|error| {
        RuntimeError::new(RuntimeErrorKind::TerminalPresentation(error), stage.span())
    })?;
    Ok(OutputDestination::InteractiveTerminal {
        columns: usize::from(size.columns()),
    })
}

/// Write a completed internal pipeline's human output after destination
/// selection.
fn render_payload(
    output: InternalPayload,
    presentation: Option<&TerminalPresentation>,
    span: opaal_syntax::Span,
    sink: &mut dyn Write,
) -> Result<(), Interrupt> {
    let render_error = |error: io::Error| {
        if error
            .get_ref()
            .is_some_and(|cause| cause.is::<crate::ValueAdmissionError>())
        {
            Interrupt::Runtime(RuntimeError::new(
                RuntimeErrorKind::ResourceBudgetExceeded,
                span,
            ))
        } else {
            Interrupt::Output(error)
        }
    };
    match output {
        InternalPayload::Empty => Ok(()),
        InternalPayload::Value(value) => write_value(
            &value,
            presentation.expect("a Value carrier has terminal-presentation proof"),
            sink,
        )
        .map_err(render_error),
        InternalPayload::ValueStream(mut values) => {
            let presentation =
                presentation.expect("a ValueStream carrier has terminal-presentation proof");
            let mut records = Vec::new();
            loop {
                match values.pull() {
                    StreamPull::Item(Value::Record(record)) => {
                        if records.len() == DEFAULT_MATERIALIZATION_LIMIT {
                            return Err(Interrupt::Runtime(RuntimeError::new(
                                RuntimeErrorKind::StructuredCommand {
                                    command: "presentation",
                                    message: format!(
                                        "record table exceeds the {}-item materialization limit",
                                        DEFAULT_MATERIALIZATION_LIMIT
                                    ),
                                },
                                span,
                            )));
                        }
                        records.push(record);
                    }
                    StreamPull::Item(value) => {
                        write_record_table(&mut records, presentation, sink)
                            .map_err(render_error)?;
                        write_value(&value, presentation, sink).map_err(render_error)?;
                    }
                    StreamPull::End => {
                        write_record_table(&mut records, presentation, sink)
                            .map_err(render_error)?;
                        return Ok(());
                    }
                    StreamPull::Failed(error) => {
                        write_record_table(&mut records, presentation, sink)
                            .map_err(render_error)?;
                        return Err(Interrupt::Runtime(error));
                    }
                    StreamPull::Cancelled(reason) => {
                        write_record_table(&mut records, presentation, sink)
                            .map_err(render_error)?;
                        return Err(Interrupt::Runtime(RuntimeError::new(
                            RuntimeErrorKind::StreamCancelled { reason },
                            span,
                        )));
                    }
                }
            }
        }
        InternalPayload::ByteStream(mut bytes) => loop {
            match bytes.pull() {
                BytePull::Chunk(chunk) => sink.write_all(&chunk).map_err(Interrupt::Output)?,
                BytePull::End => return Ok(()),
                BytePull::Failed(error) => return Err(Interrupt::Runtime(error)),
                BytePull::Cancelled(reason) => {
                    return Err(Interrupt::Runtime(RuntimeError::new(
                        RuntimeErrorKind::StreamCancelled { reason },
                        span,
                    )));
                }
            }
        },
    }
}

fn route_final_payload(
    payload: InternalPayload,
    presentation: Option<&TerminalPresentation>,
    stage: &PlannedStage,
    cwd: &Path,
    platform: &dyn Platform,
    output: &mut ChainOutput<'_>,
) -> Result<(), Interrupt> {
    let ChainOutput::Session(sink) = output;
    render_payload_with_redirection(payload, presentation, stage, cwd, platform, *sink)
}

fn render_payload_with_redirection(
    payload: InternalPayload,
    presentation: Option<&TerminalPresentation>,
    stage: &PlannedStage,
    cwd: &Path,
    platform: &dyn Platform,
    sink: &mut dyn Write,
) -> Result<(), Interrupt> {
    match internal_stdout_route(stage, false) {
        InternalStdoutRoute::Default => render_payload(payload, presentation, stage.span(), sink),
        InternalStdoutRoute::File { target, mode } => {
            drain_payload_to_redirected_file(payload, target, mode, stage, cwd, platform)
        }
        InternalStdoutRoute::Unsupported => Err(Interrupt::Runtime(RuntimeError::new(
            // opaal-foundation-boundary(carrier-refusal): Structured stdout requires an explicit byte conversion.
            RuntimeErrorKind::Unsupported {
                feature: "this resolved stdout route on an internal byte stream",
            },
            stage.span(),
        ))),
    }
}

fn drain_payload_to_redirected_file(
    payload: InternalPayload,
    target: &ExpandedWord,
    mode: OutputMode,
    stage: &PlannedStage,
    cwd: &Path,
    platform: &dyn Platform,
) -> Result<(), Interrupt> {
    let mode = match mode {
        OutputMode::Truncate => FileOpenMode::WriteTruncate,
        OutputMode::Append => FileOpenMode::WriteAppend,
    };
    let endpoint = platform
        .open_file(FileOpenRequest::new(Path::new(target.value()), cwd, mode))
        .map_err(|error| {
            Interrupt::Runtime(RuntimeError::new(
                RuntimeErrorKind::RedirectionSetup(error),
                target.span(),
            ))
        })?;
    drain_payload_to_pipe(payload, endpoint, stage.span())
}

/// Present one consecutive run of records as a single width-aware table.
///
/// Record streams remain lazy throughout the pipeline. Only their final human
/// presentation materializes a bounded run, because column widths and the
/// first-seen union of record keys cannot be known before the run is complete.
fn write_record_table(
    records: &mut Vec<Record>,
    presentation: &TerminalPresentation,
    sink: &mut dyn Write,
) -> io::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let table = Table::from_records(std::mem::take(records));
    writeln!(
        sink,
        "{}",
        try_render_table(&table, presentation.columns())?
    )
}

fn write_value(
    value: &Value,
    presentation: &TerminalPresentation,
    sink: &mut dyn Write,
) -> io::Result<()> {
    match value {
        Value::Table(table) => {
            writeln!(sink, "{}", try_render_table(table, presentation.columns())?)
        }
        _ => writeln!(sink, "{}", render_value(value)?),
    }
}

fn render(source: &SourceFile, diagnostics: &[Diagnostic]) -> SubmitError {
    let rendered = diagnostics
        .iter()
        .map(|diagnostic| {
            render_diagnostic(source, diagnostic)
                .expect("diagnostics always carry source-local primary spans")
        })
        .collect::<String>();
    SubmitError::Diagnostic(rendered)
}

fn runtime(source: &SourceFile, error: &RuntimeError) -> SubmitError {
    let rendered = render_runtime_diagnostic(source, error, std::iter::empty());
    SubmitError::Runtime {
        error: Box::new(error.clone()),
        rendered,
    }
}

pub(crate) fn render_runtime_diagnostic(
    submitting_source: &SourceFile,
    error: &RuntimeError,
    additional_sources: impl IntoIterator<Item = SourceFile>,
) -> String {
    let mut diagnostic = Diagnostic::new(Severity::Error, "RUN001", error.to_string())
        .with_primary(error.span(), "runtime failure");
    for label in error.labels() {
        diagnostic = diagnostic.with_secondary(label.span(), label.message());
    }
    for frame in error.frames() {
        diagnostic = diagnostic.with_secondary(frame.call_site(), "called from here");
    }
    let mut sources = Vec::<SourceFile>::new();
    if let Some(primary) = error.source() {
        sources.push(primary.clone());
    }
    for label in error.labels() {
        if !sources
            .iter()
            .any(|candidate| candidate.id() == label.source().id())
        {
            sources.push(label.source().clone());
        }
    }
    for frame in error.frames() {
        if !sources
            .iter()
            .any(|candidate| candidate.id() == frame.source().id())
        {
            sources.push(frame.source().clone());
        }
    }
    if !sources
        .iter()
        .any(|candidate| candidate.id() == submitting_source.id())
    {
        sources.push(submitting_source.clone());
    }
    for additional in additional_sources {
        if !sources
            .iter()
            .any(|candidate| candidate.id() == additional.id())
        {
            sources.push(additional);
        }
    }
    opaal_syntax::render_diagnostic_sources(sources.iter(), &diagnostic)
        .expect("runtime diagnostics retain every referenced evaluation source")
}

#[cfg(test)]
mod mixed_output_cleanup_tests {
    use super::*;
    use crate::command::Carrier;

    #[test]
    fn terminal_refuses_over_depth_tuples_and_table_rows_before_writing() {
        let source = SourceFile::new(SourceId::new(1), "terminal.opaal", "");
        let span = source.span(0..0).unwrap();
        let presentation = select_terminal_presentation(
            Carrier::Value,
            OutputDestination::InteractiveTerminal { columns: 80 },
        )
        .unwrap();
        let mut value = Value::Tuple(Arc::from([Value::Int(1), Value::Int(2)]));
        for _ in 0..31 {
            value = Value::list(vec![value]);
        }
        let mut sink = Vec::new();
        assert!(
            render_payload(
                InternalPayload::Value(value.clone()),
                presentation.as_ref(),
                span,
                &mut sink
            )
            .is_ok()
        );
        assert!(!sink.is_empty());
        let record = Value::Record(Record::new(vec![("value".to_owned(), value.clone())]).unwrap());
        for payload in [
            InternalPayload::Value(Value::list(vec![value])),
            InternalPayload::ValueStream(ValueStream::once_admitted(record)),
        ] {
            sink.clear();
            assert!(matches!(
                render_payload(payload, presentation.as_ref(), span, &mut sink),
                Err(Interrupt::Runtime(error)) if matches!(error.kind(), RuntimeErrorKind::ResourceBudgetExceeded)
            ));
            assert!(sink.is_empty());
        }
    }

    #[test]
    fn fatal_output_failure_retains_cleanup_failure_and_original_output_error() {
        let source = SourceFile::new(SourceId::new(1), "mixed-output.opaal", "");
        let cleanup = RuntimeError::new(
            RuntimeErrorKind::ProcessCleanup {
                message: "group termination failed".to_owned(),
            },
            source.span(0..0).expect("empty source has an empty span"),
        );
        let output = io::Error::new(io::ErrorKind::BrokenPipe, "sink closed");
        let Interrupt::Output(error) =
            attach_mixed_cleanup(Interrupt::Output(output), Err(cleanup))
        else {
            panic!("an output failure must remain fatal");
        };
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("sink closed"));
        assert!(error.to_string().contains("group termination failed"));
        let detail = error
            .get_ref()
            .and_then(|error| error.downcast_ref::<OutputCleanupError>())
            .expect("both failures remain available through the error source");
        assert_eq!(detail.output.kind(), io::ErrorKind::BrokenPipe);
        assert!(matches!(
            detail.cleanup.kind(),
            RuntimeErrorKind::ProcessCleanup { message }
                if message == "group termination failed"
        ));
    }
}

#[cfg(test)]
mod core_command_usage_tests {
    use super::*;
    use std::ffi::OsStr;

    struct NoExecutables;

    impl ExecutableProbe for NoExecutables {
        fn is_executable(&self, _path: &OsStr) -> bool {
            false
        }
    }

    fn plan_job_command(text: &str) -> ExecutionPlan {
        let source = SourceFile::new(SourceId::new(1), "job-command-usage.opaal", text);
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("test command must parse");
        };
        let StatementKind::Job(job) = script.statements()[0].kind() else {
            panic!("test source must contain one command job");
        };
        let pipeline = &job.chain.or_terms()[0].and_terms()[0];
        crate::plan::plan_pipeline(
            pipeline,
            Path::new("/core-command-usage"),
            &source,
            &mut ScopeStack::new(),
            &Environment::new(),
            &standard_registry(),
            &NoExecutables,
        )
        .unwrap_or_else(|error| {
            panic!("the registry must accept documented form {text:?}: {error}")
        })
    }

    #[test]
    fn optional_and_variadic_job_forms_pass_session_runtime_validation() {
        for source in [
            "fg\n",
            "fg '%1'\n",
            "bg\n",
            "bg '%1'\n",
            "wait\n",
            "wait '%1' '%2'\n",
            "kill '%1' '%2'\n",
            "kill --kill %1 %2\n",
        ] {
            validate_job_builtin_arguments(&plan_job_command(source))
                .unwrap_or_else(|error| panic!("{source:?} must be accepted: {error}"));
        }
    }
}

#[cfg(test)]
mod ambient_process_policy_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use opaal_platform::{
        Capabilities, ChildProcess, DescriptorEndpoint, DirectoryReadError, DirectoryReadRequest,
        DirectoryStream, FakePlatform, FileActionError, FileIoEndpoint, FileOpenRequest,
        PipeEndpoints, PipeError, RecordingPlatform, SpawnError, SpawnRequest,
    };

    use crate::eval::FakeClock;

    #[derive(Default)]
    struct CountingExecutableProbe {
        calls: AtomicUsize,
        executable: bool,
    }

    impl CountingExecutableProbe {
        const fn accepting() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                executable: true,
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl ExecutableProbe for CountingExecutableProbe {
        fn is_executable(&self, _path: &OsStr) -> bool {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.executable
        }
    }

    #[derive(Default)]
    struct ForbiddenHostCalls {
        file: AtomicUsize,
        directory: AtomicUsize,
        spawn: AtomicUsize,
    }

    struct CountingPlatform {
        inner: FakePlatform,
        calls: Arc<ForbiddenHostCalls>,
    }

    impl CountingPlatform {
        fn full() -> (Self, Arc<ForbiddenHostCalls>) {
            let calls = Arc::new(ForbiddenHostCalls::default());
            (
                Self {
                    inner: FakePlatform::full(),
                    calls: Arc::clone(&calls),
                },
                calls,
            )
        }
    }

    impl Platform for CountingPlatform {
        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }

        fn pipe(&self) -> Result<PipeEndpoints, PipeError> {
            self.inner.pipe()
        }

        fn open_file(
            &self,
            request: FileOpenRequest<'_>,
        ) -> Result<Box<dyn DescriptorEndpoint>, FileActionError> {
            self.calls.file.fetch_add(1, Ordering::Relaxed);
            self.inner.open_file(request)
        }

        fn open_file_io(
            &self,
            request: FileOpenRequest<'_>,
        ) -> Result<Box<dyn FileIoEndpoint>, FileActionError> {
            self.calls.file.fetch_add(1, Ordering::Relaxed);
            self.inner.open_file_io(request)
        }

        fn inherit_descriptor(
            &self,
            descriptor: u32,
        ) -> Result<Box<dyn DescriptorEndpoint>, FileActionError> {
            self.inner.inherit_descriptor(descriptor)
        }

        fn read_directory(
            &self,
            request: DirectoryReadRequest<'_>,
        ) -> Result<Box<dyn DirectoryStream>, DirectoryReadError> {
            self.calls.directory.fetch_add(1, Ordering::Relaxed);
            self.inner.read_directory(request)
        }

        fn spawn(&self, request: &SpawnRequest<'_>) -> Result<Box<dyn ChildProcess>, SpawnError> {
            self.calls.spawn.fetch_add(1, Ordering::Relaxed);
            self.inner.spawn(request)
        }
    }

    fn assert_no_forbidden_host_calls(
        source: &str,
        probe: &CountingExecutableProbe,
        calls: &ForbiddenHostCalls,
    ) {
        assert_eq!(probe.calls(), 0, "{source:?} reached executable probing");
        assert_eq!(
            calls.file.load(Ordering::Relaxed),
            0,
            "{source:?} opened a file"
        );
        assert_eq!(
            calls.directory.load(Ordering::Relaxed),
            0,
            "{source:?} read a directory"
        );
        assert_eq!(
            calls.spawn.load(Ordering::Relaxed),
            0,
            "{source:?} reached process spawn"
        );
    }

    fn ambient_admits(text: &str) -> bool {
        let source = SourceFile::new(SourceId::new(1), "ambient-policy.opaal", text);
        let ParseOutcome::Complete(script) = parse_opaal(&source) else {
            panic!("ambient policy fixture must parse: {text:?}");
        };
        let StatementKind::Job(job) = script.statements()[0].kind() else {
            panic!("ambient policy fixture must contain one command job: {text:?}");
        };
        chain_is_ambient_process_admitted(
            &job.chain,
            &source,
            &ScopeStack::new(),
            &Environment::new(),
            &standard_registry(),
        )
    }

    fn ambient_session() -> Session {
        let snapshot = NativeSessionSnapshot::from_snapshot(
            "/ambient",
            [
                ("PATH", "/tools"),
                ("OPAAL_POLICY_SECRET", "not-readable"),
                ("PWD", "/ambient"),
            ],
            crate::HostEnvironmentLimits::OPAAL,
        )
        .expect("the ambient fixture has a valid native snapshot");
        Session::from_ambient_snapshot(snapshot, SessionOptions::default())
    }

    fn submit_ambient(
        session: &mut Session,
        source: &str,
        probe: &dyn ExecutableProbe,
        platform: &dyn Platform,
    ) -> Result<SubmitOutcome, SubmitError> {
        session.submit(
            "ambient-policy.opaal",
            source,
            probe,
            platform,
            &FakeClock::new(),
            &mut Vec::new(),
        )
    }

    #[test]
    fn ambient_process_admission_matrix_is_exact() {
        for source in [
            "^tool\n",
            "^tool > output\n",
            "^tool | check\n",
            "^tool | decode utf8\n",
            "^tool | from json\n",
            "^tool | encode utf8\n",
            "^tool | to json\n",
            "^tool | first\n",
            "^tool | last\n",
            "^tool | collect\n",
            "^tool | length\n",
            "^tool | lines\n",
            "^tool | each {|value| value}\n",
            "^tool | where {|value| true}\n",
            "^tool | select field\n",
            "^tool | get field\n",
            "^tool | update field value\n",
            "^tool | sort\n",
            "^first | decode utf8 | collect\n",
            "^first && ^second\n",
            "cd child && ^tool\n",
            "^tool && pwd\n",
            "cd {path}\n",
            "pwd\n",
            "help\n",
            "exit 0\n",
        ] {
            assert!(ambient_admits(source), "expected admission for {source:?}");
        }

        for source in [
            "tool\n",
            "check\n",
            "decode utf8\n",
            "which tool\n",
            "ls\n",
            "open file\n",
            "save file\n",
            "jobs\n",
            "fg\n",
            "bg\n",
            "wait\n",
            "kill '%1'\n",
            "^tool | ls\n",
        ] {
            assert!(!ambient_admits(source), "expected refusal for {source:?}");
        }
    }

    #[test]
    fn ambient_process_policy_starts_only_explicit_foreground_programs() {
        let probe = CountingExecutableProbe::accepting();
        let platform = RecordingPlatform::new(FakePlatform::full());
        let spawns = platform.spawn_log();
        let outcome = submit_ambient(&mut ambient_session(), "^tool\n", &probe, &platform)
            .expect("an admitted fake program must complete");

        assert_eq!(outcome, SubmitOutcome::Continued);
        assert_eq!(probe.calls(), 1);
        assert_eq!(spawns.records().len(), 1);
    }

    #[test]
    fn ambient_process_policy_refuses_every_other_command_route_before_host_access() {
        for source in [
            "check\n",
            "decode utf8\n",
            "which tool\n",
            "ls\n",
            "open file\n",
            "save file\n",
            "jobs\n",
            "fg\n",
            "bg\n",
            "wait\n",
            "kill '%1'\n",
            "^tool | ls\n",
        ] {
            let probe = CountingExecutableProbe::accepting();
            let (platform, calls) = CountingPlatform::full();
            let outcome = submit_ambient(&mut ambient_session(), source, &probe, &platform)
                .unwrap_or_else(|error| panic!("{source:?} must refuse, not fail: {error:?}"));

            assert!(
                matches!(
                    outcome,
                    SubmitOutcome::Refused(refusal)
                        if refusal.reason() == RefusalReason::Unsupported
                            && refusal.operation() == "process execution"
                ),
                "unexpected outcome for {source:?}: {outcome:?}",
            );
            assert_no_forbidden_host_calls(source, &probe, &calls);
        }
    }

    #[test]
    fn ambient_process_policy_refuses_background_environment_reads_and_globbing() {
        for (source, operation) in [
            ("^tool &\n", "background process execution"),
            (
                "let value = @env('OPAAL_POLICY_SECRET')\n",
                "environment read",
            ),
            ("let files = @glob('*')\n", "filesystem read"),
        ] {
            let probe = CountingExecutableProbe::accepting();
            let (platform, calls) = CountingPlatform::full();
            let outcome = submit_ambient(&mut ambient_session(), source, &probe, &platform)
                .unwrap_or_else(|error| panic!("{source:?} must refuse, not fail: {error:?}"));

            assert!(
                matches!(
                    outcome,
                    SubmitOutcome::Refused(refusal)
                        if refusal.reason() == RefusalReason::Unsupported
                            && refusal.operation() == operation
                ),
                "unexpected outcome for {source:?}: {outcome:?}",
            );
            assert_no_forbidden_host_calls(source, &probe, &calls);
        }
    }

    #[test]
    fn default_embedding_refuses_external_execution_before_probe_or_spawn() {
        let probe = CountingExecutableProbe::accepting();
        let (platform, calls) = CountingPlatform::full();
        let mut session = Session::new(
            "/embedding",
            Environment::from_snapshot([("PATH", "/tools")]),
            SessionOptions::default(),
        );
        let outcome = session
            .submit(
                "default-embedding.opaal",
                "^tool\n",
                &probe,
                &platform,
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .expect("the default embedding must return a structured refusal");

        assert!(matches!(
            outcome,
            SubmitOutcome::Refused(refusal)
                if refusal.reason() == RefusalReason::Unsupported
                    && refusal.operation() == "process execution"
        ));
        assert_no_forbidden_host_calls("^tool\n", &probe, &calls);
    }

    #[test]
    fn ambient_process_policy_reaches_argument_expansion_but_never_process_spawn() {
        for (source, operation) in [
            (
                "^tool \"{@env('OPAAL_POLICY_SECRET')}\"\n",
                "environment read",
            ),
            (
                "^tool ...{[@env('OPAAL_POLICY_SECRET')]}\n",
                "environment read",
            ),
            (
                "^tool > \"{@env('OPAAL_POLICY_SECRET')}\"\n",
                "environment read",
            ),
            (
                "import std::time as time\n^tool \"{time::wall_now()}\"\n",
                "operational standard module",
            ),
            (
                "action effect() -> String { effects { clock.wall, }  return 'done' }\n^tool \"{effect()}\"\n",
                "effectful action execution",
            ),
        ] {
            let probe = CountingExecutableProbe::accepting();
            let (platform, calls) = CountingPlatform::full();
            let outcome = submit_ambient(&mut ambient_session(), source, &probe, &platform)
                .unwrap_or_else(|error| panic!("{source:?} must refuse, not fail: {error:?}"));

            assert!(
                matches!(
                    outcome,
                    SubmitOutcome::Refused(refusal)
                        if refusal.reason() == RefusalReason::Unsupported
                            && refusal.operation() == operation
                ),
                "unexpected outcome for {source:?}: {outcome:?}",
            );
            assert_eq!(
                probe.calls(),
                1,
                "{source:?} did not reach direct resolution"
            );
            assert_eq!(
                calls.file.load(Ordering::Relaxed),
                0,
                "{source:?} opened a file"
            );
            assert_eq!(
                calls.directory.load(Ordering::Relaxed),
                0,
                "{source:?} read a directory"
            );
            assert_eq!(
                calls.spawn.load(Ordering::Relaxed),
                0,
                "{source:?} reached process spawn"
            );
        }
    }

    #[test]
    fn ambient_process_policy_admits_only_named_session_context_controls() {
        let probe = CountingExecutableProbe::default();
        let platform = RecordingPlatform::new(FakePlatform::full());
        let mut session = ambient_session();

        assert_eq!(
            submit_ambient(
                &mut session,
                "export let path = 'child'\ncd {path}\nif true { export SAMPLE = 'value' }\n",
                &probe,
                &platform,
            )
            .expect("named ambient context controls must complete"),
            SubmitOutcome::Continued,
        );
        assert_eq!(session.cwd(), Path::new("/ambient/child"));
        assert_eq!(
            session.environment().get("SAMPLE"),
            Some(OsStr::new("value"))
        );
        assert_eq!(probe.calls(), 0);
        assert!(platform.spawn_log().records().is_empty());

        assert_eq!(
            submit_ambient(&mut session, "unset SAMPLE\n", &probe, &platform)
                .expect("unset is a named ambient context control"),
            SubmitOutcome::Continued,
        );
        assert!(!session.environment().contains("SAMPLE"));
    }
}

#[cfg(test)]
mod interactive_retention_tests {
    use super::*;
    use crate::eval::FakeClock;
    use opaal_platform::FakePlatform;
    use opaal_platform_posix::PosixPlatform;

    fn submit(session: &mut Session, text: &str) -> Result<(SubmitOutcome, Value), SubmitError> {
        session.submit_with_value(
            "cell",
            text,
            &PosixPlatform,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
    }

    #[test]
    fn inline_map_retains_admitted_empty_types_and_restores_callables() {
        use crate::capsule::{decode_background_capsule, encode_background_capsule};
        use crate::eval::{Completion, EvalLimits, apply_callable};

        let mut session = Session::new("/work", Environment::new(), SessionOptions::default());
        submit(
            &mut session,
            "import std::list::{map as transform, reverse}",
        )
        .unwrap();
        submit(
            &mut session,
            "let rows: List[List[Int]] = [[]]\nlet counts: List[Int] = []",
        )
        .unwrap();
        assert_eq!(
            submit(&mut session, "transform(rows, {|row| reverse(row)})")
                .unwrap()
                .1,
            Value::list(vec![Value::list(vec![])]),
        );
        assert_eq!(
            submit(
                &mut session,
                "let marks = transform(counts, {|x| x + 1})\ntransform(marks, {|x| x * 2})"
            )
            .unwrap()
            .1,
            Value::list(vec![]),
        );
        assert_eq!(
            submit(&mut session, "transform(marks, {|x| x})").unwrap().1,
            Value::list(vec![]),
        );
        let failure = submit(&mut session, "def saved() -> Any { return transform(marks, {|x| x + 1}) }\ntransform([], {|x| x})\nlet rejected = transform(counts, {|x| x})").unwrap_err();
        assert!(matches!(failure, SubmitError::Runtime { .. }));
        assert!(failure.render().contains("cannot infer type argument `T`"));
        assert!(session.scope().get("rejected").is_none());
        assert_eq!(
            submit(&mut session, "saved()").unwrap().1,
            Value::list(vec![])
        );

        let wire = encode_background_capsule(
            "next",
            "",
            session.cwd(),
            session.environment(),
            None,
            session.scope(),
            SessionOptions::default(),
        )
        .unwrap();
        let decoded = decode_background_capsule(&wire).unwrap();
        let caller = SourceFile::new(SourceId::new(50_000), "caller", "saved()");
        let restored = apply_callable(
            decoded.scope().get("saved").unwrap(),
            &[],
            &caller,
            caller.span(0..caller.len()).unwrap(),
            &mut Environment::new(),
            &EvalLimits::default(),
        )
        .unwrap();
        assert!(matches!(restored, Completion::Value(value) if value == Value::list(vec![])));
    }

    #[test]
    fn prompt_map_keeps_contextual_runtime_errors_and_requires_source_evidence() {
        let mut session = Session::new("/work", Environment::new(), SessionOptions::default());
        submit(&mut session, "import std::list as list").unwrap();
        submit(&mut session, "let observed = [1, 2]").unwrap();
        submit(&mut session, "let captured = 1").unwrap();
        for (text, expected) in [
            ("list::map(observed, {|x| x + 1})", vec!["2", "3"]),
            ("list::map([1], {|x| captured})", vec!["1"]),
            (
                "let copied = observed\nlist::map(copied, {|x| x + 1})",
                vec!["2", "3"],
            ),
            (
                "let prior = captured\nlist::map([1], {|x| prior})",
                vec!["1"],
            ),
        ] {
            let Value::List(items) = submit(&mut session, text).unwrap().1 else {
                panic!("expected numeric list");
            };
            assert_eq!(items.len(), expected.len());
            for (item, expected) in items.iter().zip(expected) {
                assert!(matches!(item, Value::Number(n) if n.to_string() == expected));
            }
        }
        submit(&mut session, "let erased: Any = captured").unwrap();
        let failure = submit(&mut session, "list::map([1], {|x| erased})").unwrap_err();
        assert!(matches!(failure, SubmitError::Runtime { .. }));
        assert!(failure.render().contains("cannot infer type argument `U`"));
        submit(
            &mut session,
            "def fixed(ignored: Any) -> List[Int] { return [1] }",
        )
        .unwrap();
        assert_eq!(
            submit(&mut session, "list::map(fixed(observed), {|x| x})")
                .unwrap()
                .1,
            Value::list(vec![Value::Int(1)]),
        );
        assert_eq!(
            submit(
                &mut session,
                "list::map([{ value: observed }], {|x| x == x})",
            )
            .unwrap()
            .1,
            Value::list(vec![Value::Bool(true)]),
        );
        let failure = submit(
            &mut session,
            "let mismatch: List[String] = list::map([1], {|x| x + 1})",
        )
        .unwrap_err();
        assert!(matches!(failure, SubmitError::Runtime { .. }));
        assert!(failure.render().contains("String"));
        assert!(session.scope().get("mismatch").is_none());
    }

    #[test]
    fn capsule_restores_conditional_evidence_from_prior_cells() {
        use crate::capsule::{decode_background_capsule, encode_background_capsule};
        use crate::eval::{Completion, EvalLimits, apply_callable};

        let mut session = Session::new("/work", Environment::new(), SessionOptions::default());
        for text in [
            "let earlier = [1]",
            "let dynamic: Any = 8",
            "let selected = if true { 1 } else { dynamic }",
            "def accept_any(value: Any) -> Any { return value }",
            "let saved = accept_any(if false { 1 } else { 'two' })",
            "type Box[T] = { value: T }",
            "def make() -> Any { return Box { value: if true { [] } else { earlier } } }",
            "def wrap() -> Any { return Box { value: selected } }",
            "def read_saved() -> Any { return saved }",
        ] {
            submit(&mut session, text).unwrap();
        }
        let wire = encode_background_capsule(
            "next",
            "",
            session.cwd(),
            session.environment(),
            None,
            session.scope(),
            SessionOptions::default(),
        )
        .unwrap();
        let decoded = decode_background_capsule(&wire).unwrap();
        for name in ["make", "wrap", "read_saved"] {
            let text = format!("{name}()");
            let live = submit(&mut session, &text).unwrap().1;
            let caller = SourceFile::new(SourceId::new(50_000), "caller", text);
            let restored = apply_callable(
                decoded.scope().get(name).unwrap(),
                &[],
                &caller,
                caller.span(0..caller.len()).unwrap(),
                &mut Environment::new(),
                &EvalLimits::default(),
            )
            .unwrap();
            assert!(
                matches!(restored, Completion::Value(ref value) if value == &live),
                "{name}: {restored:?}"
            );
        }
    }

    #[test]
    fn capsule_restores_inline_exported_callbacks_with_their_original_source_context() {
        use crate::capsule::{decode_background_capsule, encode_background_capsule};
        use crate::eval::{Completion, EvalLimits, apply_callable};
        use crate::module::{
            ModuleCanonicalizer, ModulePathError, ModuleSourceError, ModuleSourceLoader,
        };
        use opaal_syntax::{SourceFile, SourceId};
        struct Modules(&'static [u8]);
        impl ModuleCanonicalizer for Modules {
            fn canonicalize(
                &self,
                candidate: &Path,
            ) -> Result<std::path::PathBuf, ModulePathError> {
                Ok(candidate.components().collect())
            }
        }
        impl ModuleSourceLoader for Modules {
            fn load(&self, module: &crate::module::ModuleId) -> Result<Vec<u8>, ModuleSourceError> {
                assert_eq!(module.path(), Path::new("/work/model.opaal"));
                Ok(self.0.to_vec())
            }
        }
        let mut session = Session::new("/work", Environment::new(), SessionOptions::default());
        let argv_source = Modules(b"export def argv() -> List[String] { return @args }\n");
        let error = session
            .submit_with_source_loader(
                "cell",
                "import './model.opaal' as model",
                &argv_source,
                &argv_source,
                &PosixPlatform,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert!(error.render().contains("model.opaal:1:"), "{error:?}");
        assert!(
            error
                .render()
                .contains("`@args` is available only in the invoked script root"),
            "{error:?}"
        );

        let sources = Modules(
            b"export { code }\nlet code = @int(-7.5)\nexport def identity(value: Int) -> Int {return value}\n",
        );
        let submit = |session: &mut Session, sources: &Modules, text: &str| {
            session
                .submit_with_source_loader(
                    "cell",
                    text,
                    sources,
                    sources,
                    &PosixPlatform,
                    &FakePlatform::full(),
                    &FakeClock::new(),
                    &mut Vec::new(),
                )
                .unwrap()
                .1
        };
        submit(
            &mut session,
            &sources,
            "import './model.opaal'::{code, identity as original}",
        );
        submit(
            &mut session,
            &sources,
            "import std::math::{abs as magnitude_of}",
        );
        submit(
            &mut session,
            &sources,
            "def process() -> Int {return magnitude_of(original(code))}",
        );
        let wire = encode_background_capsule(
            "next",
            "",
            Path::new("/work"),
            &Environment::new(),
            None,
            session.scope(),
            SessionOptions::default(),
        )
        .unwrap();
        let decoded = decode_background_capsule(&wire).unwrap();
        let caller = SourceFile::new(SourceId::new(500), "caller", "process()");
        let value = apply_callable(
            decoded.scope().get("process").unwrap(),
            &[],
            &caller,
            caller.span(0..9).unwrap(),
            &mut Environment::new(),
            &EvalLimits::default(),
        )
        .unwrap();
        assert!(matches!(value, Completion::Value(Value::Int(7))));
    }

    #[test]
    fn source_ids_fail_closed_instead_of_wrapping_or_using_the_standard_id() {
        let mut session = Session::new("/project", Environment::new(), SessionOptions::default());
        session.next_source = u64::from(u32::MAX) - 1;
        submit(&mut session, "let marker = {|| 1}").unwrap();
        let Some(Value::Callable(callable)) = session.scope().get("marker") else {
            panic!("marker is callable")
        };
        assert_eq!(
            crate::eval::snapshot_callable(callable)
                .unwrap()
                .source
                .id(),
            SourceId::new(u32::MAX - 1)
        );
        let failure = submit(&mut session, "let excess = 2").unwrap_err();
        assert!(failure.render().contains("source identity exhausted"));
        assert!(session.scope().get("marker").is_some());
        assert!(session.scope().get("excess").is_none());
        assert_eq!(session.next_source, u64::from(u32::MAX));
    }

    #[test]
    fn retained_collection_items_accept_the_boundary_before_refusing_a_later_statement() {
        let mut session = Session::new("/project", Environment::new(), SessionOptions::default());
        session.interactive_modules.items = MAX_RETAINED_ITEMS - 1;
        submit(&mut session, "let first = [1]").unwrap();
        assert_eq!(session.interactive_modules.items, MAX_RETAINED_ITEMS);
        let failure = submit(&mut session, "let excess = [2]").unwrap_err();
        assert!(
            matches!(failure, SubmitError::Runtime { ref error, .. } if matches!(error.kind(), RuntimeErrorKind::ResourceBudgetExceeded))
        );
        assert!(session.scope().get("first").is_some());
        assert!(session.scope().get("excess").is_none());
        assert_eq!(
            submit(&mut session, "first").unwrap().1,
            Value::list(vec![Value::Int(1)])
        );
    }

    #[test]
    fn retained_nominal_schemas_and_forward_standard_aliases_restore_after_failure() {
        let mut session = Session::new("/project", Environment::new(), SessionOptions::default());
        submit(
            &mut session,
            "type Check = { value: outcome::Option[Int] }\n1 / 0\nimport std::outcome as outcome",
        )
        .unwrap_err();
        submit(&mut session, "import std::outcome as outcome").unwrap();
        submit(
            &mut session,
            "let checked = Check {value: outcome::Option::Some(7)}",
        )
        .unwrap();
        submit(&mut session, "def get(item: Check) -> Int { match item.value { outcome::Option::Some(x) => { x }; outcome::Option::None => { 0 } } }").unwrap();
        let Value::Callable(callable) = session.scope().get("get").unwrap() else {
            panic!("callable")
        };
        let snapshot = crate::eval::snapshot_callable(callable).unwrap();
        let restored = crate::eval::restore_callable(snapshot, &mut 5_000_000).unwrap();
        let caller = SourceFile::new(SourceId::new(50_000), "caller", "get(checked)");
        let value = crate::eval::apply_callable(
            &Value::Callable(restored),
            &[session.scope().get("checked").unwrap().clone()],
            &caller,
            caller.span(0..caller.len()).unwrap(),
            &mut Environment::new(),
            &crate::eval::EvalLimits::default(),
        )
        .unwrap();
        assert!(matches!(
            value,
            crate::eval::Completion::Value(Value::Int(7))
        ));
        let wire = crate::capsule::encode_background_capsule(
            "next",
            "",
            session.cwd(),
            session.environment(),
            None,
            session.scope(),
            SessionOptions::default(),
        )
        .unwrap();
        let decoded = crate::capsule::decode_background_capsule(&wire).unwrap();
        assert_eq!(
            decoded.scope().get("checked"),
            session.scope().get("checked")
        );
    }

    #[test]
    fn forward_interactive_type_dependencies_survive_a_failed_cell_without_unrelated_types() {
        let mut session = Session::new("/project", Environment::new(), SessionOptions::default());
        submit(&mut session, "type Wrapper = { item: Item }\n1 / 0\ntype Item = { value: Int }\ntype Unused = { wrong: String }").unwrap_err();
        submit(&mut session, "type Unused = { value: Int }").unwrap();
        submit(
            &mut session,
            "let wrapped = Wrapper {item: Item {value: 7}}",
        )
        .unwrap();
        submit(
            &mut session,
            "def get(value: Wrapper) -> Int { value.item.value }",
        )
        .unwrap();
        let wire = crate::capsule::encode_background_capsule(
            "next",
            "",
            session.cwd(),
            session.environment(),
            None,
            session.scope(),
            SessionOptions::default(),
        )
        .unwrap();
        let decoded = crate::capsule::decode_background_capsule(&wire).unwrap();
        let caller = SourceFile::new(SourceId::new(50_000), "caller", "get(wrapped)");
        let value = crate::eval::apply_callable(
            decoded.scope().get("get").unwrap(),
            &[decoded.scope().get("wrapped").unwrap().clone()],
            &caller,
            caller.span(0..caller.len()).unwrap(),
            &mut Environment::new(),
            &crate::eval::EvalLimits::default(),
        )
        .unwrap();
        assert!(matches!(
            value,
            crate::eval::Completion::Value(Value::Int(7))
        ));
    }
}
