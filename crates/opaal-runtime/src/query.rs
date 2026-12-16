//! URI-free semantic queries over one complete canonical module program.

use std::collections::BTreeMap;

use opaal_syntax::{
    Block, CommandItemKind, CompletionContext, ConditionalChain, ControlTransfer, ElseBranch,
    Expression, ExpressionKind, LiteralKind, MatchArm, Pattern, QualifiedName, RecordKey,
    RedirectionKind, SourceFile, Span, StageKind, Statement, StatementKind, Word, WordPart,
    WordPartKind, completion_target,
};

use crate::command::{CommandClassification, CommandRegistry, CommandSignature, NamespaceClass};
use crate::intrinsic::{Builtin, DynamicBinding, ExpressionIntrinsic};
use crate::module::{
    DeclaredEffect, FunctionSignature, ModuleEffectSummary, ModuleId, ModuleProgram,
    ModuleReferenceTarget, NominalType, ValueType,
};
use crate::operation::{OperationDescriptor, standard_operations};

/// One canonical source location without an editor URI or protocol position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceLocation {
    module: ModuleId,
    span: Span,
}

impl SourceLocation {
    #[must_use]
    pub const fn module(&self) -> &ModuleId {
        &self.module
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// The semantic class of one visible lexical or intrinsic name.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum NameKind {
    Intrinsic,
    DynamicBinding,
    ScriptArguments,
    Binding,
    Function,
    ImportedBinding,
    ImportedFunction,
}

/// Hover data for one reserved value supplied by the active evaluation host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DynamicBindingHover {
    binding: DynamicBinding,
}

impl DynamicBindingHover {
    #[must_use]
    pub const fn binding(self) -> DynamicBinding {
        self.binding
    }
}

/// Hover data for one explicit expression intrinsic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrinsicHover {
    intrinsic: ExpressionIntrinsic,
}

impl IntrinsicHover {
    #[must_use]
    pub const fn intrinsic(self) -> ExpressionIntrinsic {
        self.intrinsic
    }
}

/// One deterministically ordered name visible at a source byte cursor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisibleName {
    name: String,
    kind: NameKind,
    definition: Option<SourceLocation>,
    value_type: ValueType,
}

impl VisibleName {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn kind(&self) -> NameKind {
        self.kind
    }

    #[must_use]
    pub const fn definition(&self) -> Option<&SourceLocation> {
        self.definition.as_ref()
    }

    #[must_use]
    pub const fn value_type(&self) -> &ValueType {
        &self.value_type
    }
}

/// Registry-owned metadata for one invocable command spelling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandMetadata {
    name: String,
    canonical_name: String,
    class: NamespaceClass,
    signature: CommandSignature,
}

/// Shared built-in signature metadata and active source argument at one cursor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandSignatureContext {
    command: CommandMetadata,
    active_parameter: usize,
}

impl CommandSignatureContext {
    #[must_use]
    pub const fn command(&self) -> &CommandMetadata {
        &self.command
    }

    #[must_use]
    pub const fn active_parameter(&self) -> usize {
        self.active_parameter
    }
}

impl CommandMetadata {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn canonical_name(&self) -> &str {
        &self.canonical_name
    }

    #[must_use]
    pub const fn class(&self) -> NamespaceClass {
        self.class
    }

    #[must_use]
    pub const fn signature(&self) -> &CommandSignature {
        &self.signature
    }
}

/// Hover data for one resolved non-function binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingHover {
    name: String,
    definition: Option<SourceLocation>,
    value_type: ValueType,
}

impl BindingHover {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn definition(&self) -> Option<&SourceLocation> {
        self.definition.as_ref()
    }

    #[must_use]
    pub const fn value_type(&self) -> &ValueType {
        &self.value_type
    }
}

/// Hover data for one resolved named callable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionHover {
    definition: SourceLocation,
    signature: FunctionSignature,
}

impl FunctionHover {
    #[must_use]
    pub const fn definition(&self) -> &SourceLocation {
        &self.definition
    }

    #[must_use]
    pub const fn signature(&self) -> &FunctionSignature {
        &self.signature
    }

    /// Exact source-ordered requests for an action; empty for a function.
    #[must_use]
    pub fn effects(&self) -> &[DeclaredEffect] {
        self.signature.declared_effects()
    }
}

/// Module-import alias target and its shared direct/transitive initializer effects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleImportEffects {
    target: ModuleId,
    direct: ModuleEffectSummary,
    transitive: ModuleEffectSummary,
}

/// Shared hover/provenance data for one local or standard module alias.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAliasHover {
    name: String,
    target: ModuleId,
    requested: Option<std::path::PathBuf>,
    definition: SourceLocation,
}

impl ModuleAliasHover {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn target(&self) -> &ModuleId {
        &self.target
    }

    #[must_use]
    pub fn requested(&self) -> Option<&std::path::Path> {
        self.requested.as_deref()
    }

    #[must_use]
    pub const fn definition(&self) -> &SourceLocation {
        &self.definition
    }
}

/// Shared hover data for one singular nominal type declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalTypeHover {
    nominal: NominalType,
}

/// Shared hover data for one compiled operation descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationHover {
    operation: OperationDescriptor,
}

impl OperationHover {
    #[must_use]
    pub const fn operation(&self) -> &OperationDescriptor {
        &self.operation
    }
}

/// One qualified operation spelling backed by its canonical descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationCompletion {
    spelling: String,
    operation: OperationDescriptor,
}

impl OperationCompletion {
    #[must_use]
    pub fn spelling(&self) -> &str {
        &self.spelling
    }

    #[must_use]
    pub const fn operation(&self) -> &OperationDescriptor {
        &self.operation
    }
}

impl NominalTypeHover {
    #[must_use]
    pub const fn nominal(&self) -> &NominalType {
        &self.nominal
    }
}

impl ModuleImportEffects {
    #[must_use]
    pub const fn target(&self) -> &ModuleId {
        &self.target
    }

    #[must_use]
    pub const fn direct(&self) -> &ModuleEffectSummary {
        &self.direct
    }

    #[must_use]
    pub const fn transitive(&self) -> &ModuleEffectSummary {
        &self.transitive
    }
}

/// The protocol-neutral hover variants owned by shared semantic data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SemanticHover {
    Module(ModuleAliasHover),
    NominalType(NominalTypeHover),
    Operation(OperationHover),
    Intrinsic(IntrinsicHover),
    DynamicBinding(DynamicBindingHover),
    ScriptArguments,
    Binding(BindingHover),
    Function(FunctionHover),
    Command(CommandMetadata),
}

/// One enclosing intrinsic call and its active argument.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrinsicSignatureContext {
    call_span: Span,
    active_parameter: usize,
    intrinsic: ExpressionIntrinsic,
}

impl IntrinsicSignatureContext {
    #[must_use]
    pub const fn call_span(self) -> Span {
        self.call_span
    }

    #[must_use]
    pub const fn active_parameter(self) -> usize {
        self.active_parameter
    }

    #[must_use]
    pub const fn intrinsic(self) -> ExpressionIntrinsic {
        self.intrinsic
    }
}

/// One enclosing resolved function call and its active argument.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignatureContext {
    call_span: Span,
    active_parameter: usize,
    definition: SourceLocation,
    signature: FunctionSignature,
}

/// One enclosing compiled-operation call and its active input parameter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationSignatureContext {
    call_span: Span,
    active_parameter: usize,
    operation: OperationDescriptor,
}

impl OperationSignatureContext {
    #[must_use]
    pub const fn call_span(&self) -> Span {
        self.call_span
    }

    #[must_use]
    pub const fn active_parameter(&self) -> usize {
        self.active_parameter
    }

    #[must_use]
    pub const fn operation(&self) -> &OperationDescriptor {
        &self.operation
    }
}

impl SignatureContext {
    #[must_use]
    pub const fn call_span(&self) -> Span {
        self.call_span
    }

    #[must_use]
    pub const fn active_parameter(&self) -> usize {
        self.active_parameter
    }

    #[must_use]
    pub const fn definition(&self) -> &SourceLocation {
        &self.definition
    }

    #[must_use]
    pub const fn signature(&self) -> &FunctionSignature {
        &self.signature
    }
}

/// Shared semantic queries over immutable program and command metadata only.
pub struct SemanticQueries<'a> {
    program: &'a ModuleProgram,
    commands: &'a CommandRegistry,
}

impl ModuleProgram {
    /// Creates a host-free query facade over this complete program.
    #[must_use]
    pub const fn semantic_queries<'a>(
        &'a self,
        commands: &'a CommandRegistry,
    ) -> SemanticQueries<'a> {
        SemanticQueries {
            program: self,
            commands,
        }
    }
}

impl SemanticQueries<'_> {
    /// Completes one qualified compiled-operation path through current aliases.
    #[must_use]
    pub fn operation_candidates(
        &self,
        module: &ModuleId,
        qualified_prefix: &str,
    ) -> Vec<OperationCompletion> {
        let segments = qualified_prefix.split("::").collect::<Vec<_>>();
        let Some((name_prefix, modules)) = segments.split_last() else {
            return Vec::new();
        };
        if modules.is_empty() || modules.iter().any(|segment| segment.is_empty()) {
            return Vec::new();
        }
        let Some(owner) = self.program.aliases().resolve(module, modules) else {
            return Vec::new();
        };
        let qualifier = modules.join("::");
        standard_operations(owner)
            .into_iter()
            .filter(|operation| operation.id().name().starts_with(name_prefix))
            .map(|operation| OperationCompletion {
                spelling: format!("{qualifier}::{}", operation.id().name()),
                operation,
            })
            .collect()
    }

    /// Completes exported values and functions through a qualified local module alias.
    #[must_use]
    pub fn qualified_name_candidates(
        &self,
        module: &ModuleId,
        qualified_prefix: &str,
    ) -> Vec<VisibleName> {
        let segments = qualified_prefix.split("::").collect::<Vec<_>>();
        let Some((name_prefix, modules)) = segments.split_last() else {
            return Vec::new();
        };
        if modules.is_empty() || modules.iter().any(|segment| segment.is_empty()) {
            return Vec::new();
        }
        let Some(owner) = self.program.aliases().resolve(module, modules) else {
            return Vec::new();
        };
        let qualifier = modules.join("::");
        self.program
            .names()
            .exports(owner)
            .filter(|export| export.name().starts_with(name_prefix))
            .map(|export| {
                let definition = SourceLocation {
                    module: export.target_module().clone(),
                    span: export.declaration_span(),
                };
                let function = self
                    .program
                    .types()
                    .function(export.target_module(), export.declaration_span())
                    .is_some();
                let value_type = if function {
                    ValueType::Function
                } else {
                    self.program
                        .types()
                        .binding_type(export.target_module(), export.declaration_span())
                        .cloned()
                        .unwrap_or(ValueType::Any)
                };
                VisibleName {
                    name: format!("{qualifier}::{}", export.name()),
                    kind: if function {
                        NameKind::ImportedFunction
                    } else {
                        NameKind::ImportedBinding
                    },
                    definition: Some(definition),
                    value_type,
                }
            })
            .collect()
    }

    /// Returns visible lexical names and available builtins in exact name order.
    #[must_use]
    pub fn visible_names(&self, module: &ModuleId, cursor: usize) -> Option<Vec<VisibleName>> {
        let source = self.program.sources().source(module)?;
        if cursor > source.len() || !source.text().is_char_boundary(cursor) {
            return None;
        }
        let mut visible = self
            .program
            .names()
            .visible_bindings(module, cursor)
            .into_iter()
            .map(|binding| {
                let (mut definition, mut value_type, mut function, imported) =
                    self.target_metadata(binding.target());
                if let ModuleReferenceTarget::Imported { alias_span, .. } = binding.target()
                    && self
                        .program
                        .aliases()
                        .selection(module, binding.name())
                        .is_some_and(|selection| selection.local_span == *alias_span)
                    && self
                        .program
                        .resolve_operation(module, &[binding.name()])
                        .is_some()
                {
                    definition = None;
                    value_type = ValueType::Function;
                    function = true;
                }
                let kind = match (binding.target(), function, imported) {
                    (ModuleReferenceTarget::DynamicStatus, _, _) => NameKind::DynamicBinding,
                    (ModuleReferenceTarget::ScriptArguments, _, _) => NameKind::ScriptArguments,
                    (_, true, true) => NameKind::ImportedFunction,
                    (_, false, true) => NameKind::ImportedBinding,
                    (_, true, false) => NameKind::Function,
                    (_, false, false) => NameKind::Binding,
                };
                VisibleName {
                    name: binding.name().to_owned(),
                    kind,
                    definition,
                    value_type,
                }
            })
            .map(|name| (name.name.clone(), name))
            .collect::<BTreeMap<_, _>>();
        for builtin in Builtin::ALL {
            let kind = match builtin {
                Builtin::Intrinsic(_) => NameKind::Intrinsic,
                Builtin::Status => NameKind::DynamicBinding,
                Builtin::Args if self.program.has_script_arguments(module) => {
                    NameKind::ScriptArguments
                }
                Builtin::Args => continue,
            };
            let name = builtin.spelling().to_owned();
            let value_type = builtin.value_type().unwrap_or(ValueType::Function);
            visible.insert(
                name.clone(),
                VisibleName {
                    name,
                    kind,
                    definition: None,
                    value_type,
                },
            );
        }
        Some(visible.into_values().collect())
    }

    /// Resolves a lexical read, import, export, or declaration to its definition.
    #[must_use]
    pub fn definition_at(&self, module: &ModuleId, offset: usize) -> Option<SourceLocation> {
        if let Some(alias) = self.program.aliases().target_at(module, offset) {
            return Some(SourceLocation {
                module: module.clone(),
                span: alias.declaration_span(),
            });
        }
        if let Some(nominal) = self.program.types().nominal_at(module, offset) {
            return Some(SourceLocation {
                module: module.clone(),
                span: nominal.declaration_span(),
            });
        }
        if let Some(nominal) = self.program.types().nominal_reference_at(module, offset) {
            return Some(SourceLocation {
                module: nominal.id().module().clone(),
                span: nominal.declaration_span(),
            });
        }
        self.program
            .names()
            .target_at(module, offset)
            .and_then(|(_, target)| target_location(&target))
    }

    /// Returns deterministic inverse references for one canonical definition.
    #[must_use]
    pub fn references_to(
        &self,
        definition: &SourceLocation,
        include_declaration: bool,
    ) -> Vec<SourceLocation> {
        let mut locations = Vec::new();
        if include_declaration {
            locations.push(definition.clone());
        }
        for entry in self.program.sources().entries() {
            for export in self.program.names().exports(entry.module()) {
                if export.is_exact_selector()
                    && export.target_module() == definition.module()
                    && export.declaration_span() == definition.span()
                {
                    locations.push(SourceLocation {
                        module: entry.module().clone(),
                        span: export.export_span(),
                    });
                }
            }
            for reference in self.program.names().references(entry.module()) {
                if target_location(reference.target()).as_ref() == Some(definition) {
                    locations.push(SourceLocation {
                        module: entry.module().clone(),
                        span: reference.reference_span(),
                    });
                }
            }
        }
        let source_order = self
            .program
            .sources()
            .entries()
            .enumerate()
            .map(|(index, entry)| (entry.module(), index))
            .collect::<BTreeMap<_, _>>();
        locations.sort_by_key(|location| {
            (
                source_order[location.module()],
                location.span.start(),
                location.span.end(),
            )
        });
        locations.dedup();
        locations
    }

    /// Returns shared binding, callable, or command hover data at one byte.
    #[must_use]
    pub fn hover_at(&self, module: &ModuleId, offset: usize) -> Option<SemanticHover> {
        if let Some(alias) = self.program.aliases().target_at(module, offset) {
            return Some(SemanticHover::Module(ModuleAliasHover {
                name: alias.name().to_owned(),
                target: alias.target().clone(),
                requested: alias.requested().map(std::path::Path::to_path_buf),
                definition: SourceLocation {
                    module: module.clone(),
                    span: alias.declaration_span(),
                },
            }));
        }
        if let Some(nominal) = self.program.types().nominal_at(module, offset) {
            return Some(SemanticHover::NominalType(NominalTypeHover {
                nominal: nominal.clone(),
            }));
        }
        if let Some(nominal) = self.program.types().nominal_reference_at(module, offset) {
            return Some(SemanticHover::NominalType(NominalTypeHover {
                nominal: nominal.clone(),
            }));
        }
        if let Some(operation) = self.operation_at(module, offset) {
            return Some(SemanticHover::Operation(OperationHover { operation }));
        }
        if let Some((name, target)) = self.program.names().target_at(module, offset) {
            if matches!(target, ModuleReferenceTarget::DynamicStatus) {
                return Some(SemanticHover::DynamicBinding(DynamicBindingHover {
                    binding: DynamicBinding::CurrentStatus,
                }));
            }
            let (definition, value_type, function, _) = self.target_metadata(&target);
            if let Some(definition) = &definition
                && let Some(nominal) = self
                    .program
                    .types()
                    .nominal_at(definition.module(), definition.span().start())
            {
                return Some(SemanticHover::NominalType(NominalTypeHover {
                    nominal: nominal.clone(),
                }));
            }
            if function {
                let definition = definition?;
                let signature = self
                    .program
                    .types()
                    .function(definition.module(), definition.span())?
                    .clone();
                return Some(SemanticHover::Function(FunctionHover {
                    definition,
                    signature,
                }));
            }
            return Some(SemanticHover::Binding(BindingHover {
                name,
                definition,
                value_type,
            }));
        }
        let script = self.program.sources().script(module)?;
        let source = self.program.sources().source(module)?;
        if let Some(expression) = CallFinder::new(offset).find_builtin(script.statements())
            && let Some(builtin) = Builtin::at(source, expression)
        {
            return Some(match builtin {
                Builtin::Intrinsic(intrinsic) => {
                    SemanticHover::Intrinsic(IntrinsicHover { intrinsic })
                }
                Builtin::Status => SemanticHover::DynamicBinding(DynamicBindingHover {
                    binding: DynamicBinding::CurrentStatus,
                }),
                Builtin::Args => SemanticHover::ScriptArguments,
            });
        }
        self.command_at(module, offset).map(SemanticHover::Command)
    }

    /// Finds the smallest enclosing resolved function call and active argument.
    #[must_use]
    pub fn signature_at(&self, module: &ModuleId, offset: usize) -> Option<SignatureContext> {
        if self.operation_signature_at(module, offset).is_some() {
            return None;
        }
        let script = self.program.sources().script(module)?;
        let (call, call_span) = CallFinder::new(offset).find(script.statements())?;
        let reference = self.program.names().reference(module, call.callee.span())?;
        let definition = target_location(reference.target())?;
        let signature = self
            .program
            .types()
            .function(definition.module(), definition.span())?
            .clone();
        let active_parameter = call
            .arguments
            .iter()
            .position(|argument| offset <= argument.span().end())
            .unwrap_or(call.arguments.len());
        Some(SignatureContext {
            call_span,
            active_parameter,
            definition,
            signature,
        })
    }

    /// Finds the smallest enclosing compiled-operation call and active input.
    #[must_use]
    pub fn operation_signature_at(
        &self,
        module: &ModuleId,
        offset: usize,
    ) -> Option<OperationSignatureContext> {
        let script = self.program.sources().script(module)?;
        let source = self.program.sources().source(module)?;
        let (call, call_span) = CallFinder::new(offset).find(script.statements())?;
        let operation = match call.callee.kind() {
            ExpressionKind::Qualified(name) => self
                .program
                .resolve_operation(module, &qualified_segments(source, name)?),
            ExpressionKind::Name(_) => self.operation_at(module, call.callee.span().start()),
            _ => None,
        }?;
        let active_parameter = call
            .arguments
            .iter()
            .position(|argument| offset <= argument.span().end())
            .unwrap_or(call.arguments.len());
        Some(OperationSignatureContext {
            call_span,
            active_parameter,
            operation,
        })
    }

    /// Finds the smallest enclosing explicit intrinsic call and active argument.
    #[must_use]
    pub fn intrinsic_signature_at(
        &self,
        module: &ModuleId,
        offset: usize,
    ) -> Option<IntrinsicSignatureContext> {
        let script = self.program.sources().script(module)?;
        let (call, call_span) = CallFinder::new(offset).find(script.statements())?;
        let source = self.program.sources().source(module)?;
        let Builtin::Intrinsic(intrinsic) = Builtin::at(source, &call.callee)? else {
            return None;
        };
        let active_parameter = call
            .arguments
            .iter()
            .position(|argument| offset <= argument.span().end())
            .unwrap_or(call.arguments.len());
        Some(IntrinsicSignatureContext {
            call_span,
            active_parameter,
            intrinsic,
        })
    }

    /// Finds the smallest enclosing statically named built-in command stage.
    #[must_use]
    pub fn command_signature_at(
        &self,
        module: &ModuleId,
        offset: usize,
    ) -> Option<CommandSignatureContext> {
        let script = self.program.sources().script(module)?;
        let (command, _) = CallFinder::new(offset).find_command(script.statements())?;
        if command.head.kind() != opaal_syntax::CommandHeadKind::Bare {
            return None;
        }
        let source = self.program.sources().source(module)?;
        let name = static_command_word(command.head.word(), source)?;
        let command_metadata = self.command_metadata(&name)?;
        let active_parameter = command
            .items
            .iter()
            .filter(|item| !matches!(item.kind(), CommandItemKind::Redirection(_)))
            .position(|item| offset <= item.span().end())
            .unwrap_or_else(|| {
                command
                    .items
                    .iter()
                    .filter(|item| !matches!(item.kind(), CommandItemKind::Redirection(_)))
                    .count()
            });
        Some(CommandSignatureContext {
            command: command_metadata,
            active_parameter,
        })
    }

    /// Returns shared effects for a module-import alias identifier.
    #[must_use]
    pub fn import_effects_at(
        &self,
        module: &ModuleId,
        offset: usize,
    ) -> Option<ModuleImportEffects> {
        let target = self
            .program
            .aliases()
            .aliases(module)
            .find(|alias| contains(alias.declaration_span(), offset))
            .map(|alias| alias.target())
            .or_else(|| {
                self.program
                    .aliases()
                    .selections(module)
                    .find(|selection| {
                        contains(selection.member_span, offset)
                            || contains(selection.local_span, offset)
                    })
                    .map(|selection| &selection.target)
            })?;
        Some(ModuleImportEffects {
            target: target.clone(),
            direct: self.program.effects().direct(target).clone(),
            transitive: self.program.effects().transitive(target).clone(),
        })
    }

    /// Returns invocable command spellings with the requested prefix.
    #[must_use]
    pub fn command_candidates(&self, prefix: &str) -> Vec<CommandMetadata> {
        self.commands
            .namespace_entries()
            .filter(|entry| entry.name().starts_with(prefix))
            .filter_map(|entry| self.command_metadata(entry.name()))
            .collect()
    }

    /// Returns registry-owned flags in exact spelling order.
    #[must_use]
    pub fn command_flags<'a>(&'a self, name: &str) -> Vec<&'a str> {
        self.commands
            .lookup(name)
            .into_iter()
            .flat_map(CommandSignature::flags)
            .collect()
    }

    fn operation_at(&self, module: &ModuleId, offset: usize) -> Option<OperationDescriptor> {
        let script = self.program.sources().script(module)?;
        let source = self.program.sources().source(module)?;
        if let Some((name, ModuleReferenceTarget::Imported { alias_span, .. })) =
            self.program.names().target_at(module, offset)
            && let Some(selection) = self.program.aliases().selection(module, &name)
            && selection.local_span == alias_span
            && let Some(operation) = self.program.resolve_operation(module, &[&name])
        {
            return Some(operation);
        }
        let qualified = CallFinder::new(offset).find_qualified(script.statements())?;
        let segments = qualified_segments(source, qualified)?;
        self.program.resolve_operation(module, &segments)
    }

    fn target_metadata(
        &self,
        target: &ModuleReferenceTarget,
    ) -> (Option<SourceLocation>, ValueType, bool, bool) {
        if matches!(target, ModuleReferenceTarget::DynamicStatus) {
            return (
                None,
                DynamicBinding::CurrentStatus.result_type(),
                false,
                false,
            );
        }
        let Some(definition) = target_location(target) else {
            return (
                None,
                ValueType::List(Box::new(ValueType::String)),
                false,
                false,
            );
        };
        if self
            .program
            .types()
            .function(definition.module(), definition.span())
            .is_some()
        {
            return (
                Some(definition),
                ValueType::Function,
                true,
                matches!(target, ModuleReferenceTarget::Imported { .. }),
            );
        }
        let value_type = self
            .program
            .types()
            .observed_binding_type(definition.module(), definition.span())
            .cloned()
            .unwrap_or(ValueType::Any);
        (
            Some(definition),
            value_type,
            false,
            matches!(target, ModuleReferenceTarget::Imported { .. }),
        )
    }

    fn command_at(&self, module: &ModuleId, offset: usize) -> Option<CommandMetadata> {
        let source = self.program.sources().source(module)?;
        let target = completion_target(source.text(), offset)?;
        if !matches!(
            target.context(),
            CompletionContext::Command {
                forced_external: false
            }
        ) {
            return None;
        }
        let name = source.text().get(target.replacement())?;
        self.command_metadata(name)
    }

    fn command_metadata(&self, name: &str) -> Option<CommandMetadata> {
        match self.commands.classify(name) {
            CommandClassification::Core { signature, .. } => Some(CommandMetadata {
                name: name.to_owned(),
                canonical_name: signature.name().to_owned(),
                class: NamespaceClass::Core,
                signature: signature.clone(),
            }),
            CommandClassification::Alias {
                canonical_name,
                signature,
                ..
            } => Some(CommandMetadata {
                name: name.to_owned(),
                canonical_name: canonical_name.to_owned(),
                class: NamespaceClass::Alias,
                signature: signature.clone(),
            }),
            CommandClassification::Unknown | CommandClassification::Reserved { .. } => None,
        }
    }
}

fn target_location(target: &ModuleReferenceTarget) -> Option<SourceLocation> {
    match target {
        ModuleReferenceTarget::DynamicStatus | ModuleReferenceTarget::ScriptArguments => None,
        ModuleReferenceTarget::Local {
            module,
            declaration_span,
        } => Some(SourceLocation {
            module: module.clone(),
            span: *declaration_span,
        }),
        ModuleReferenceTarget::Imported {
            target_module,
            declaration_span,
            ..
        } => Some(SourceLocation {
            module: target_module.clone(),
            span: *declaration_span,
        }),
    }
}

fn contains(span: Span, offset: usize) -> bool {
    span.start() <= offset && offset < span.end()
}

fn qualified_segments<'source>(
    source: &'source SourceFile,
    name: &QualifiedName,
) -> Option<Vec<&'source str>> {
    name.segments
        .iter()
        .map(|segment| source.slice(segment.span()).ok())
        .collect()
}

struct CallFinder<'a> {
    offset: usize,
    best: Option<(&'a opaal_syntax::CallExpression, Span)>,
    best_command: Option<(&'a opaal_syntax::CommandStage, Span)>,
    best_qualified: Option<&'a QualifiedName>,
    builtin: Option<&'a Expression>,
}

impl<'a> CallFinder<'a> {
    const fn new(offset: usize) -> Self {
        Self {
            offset,
            best: None,
            best_command: None,
            best_qualified: None,
            builtin: None,
        }
    }

    fn find(
        mut self,
        statements: &'a [Statement],
    ) -> Option<(&'a opaal_syntax::CallExpression, Span)> {
        self.statements(statements);
        self.best
    }

    fn find_command(
        mut self,
        statements: &'a [Statement],
    ) -> Option<(&'a opaal_syntax::CommandStage, Span)> {
        self.statements(statements);
        self.best_command
    }

    fn find_qualified(mut self, statements: &'a [Statement]) -> Option<&'a QualifiedName> {
        self.statements(statements);
        self.best_qualified
    }

    fn find_builtin(mut self, statements: &'a [Statement]) -> Option<&'a Expression> {
        self.statements(statements);
        self.builtin
    }

    fn statements(&mut self, statements: &'a [Statement]) {
        for statement in statements {
            if contains(statement.span(), self.offset) {
                self.statement(statement);
            }
        }
    }

    fn statement(&mut self, statement: &'a Statement) {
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
                self.block(&function.body);
            }
            StatementKind::Action(action) => {
                for parameter in &action.parameters {
                    self.pattern_selections(&parameter.pattern);
                }
                self.block(&action.body);
            }
            StatementKind::Task(_) => {}
            StatementKind::If(statement) => {
                self.chain(&statement.condition);
                self.block(&statement.then_block);
                match &statement.else_branch {
                    Some(ElseBranch::Block(block)) => self.block(block),
                    Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
                    None => {}
                }
            }
            StatementKind::While(statement) => {
                self.chain(&statement.condition);
                self.block(&statement.body);
            }
            StatementKind::For(statement) => {
                self.expression(&statement.iterable);
                self.block(&statement.body);
            }
            StatementKind::Match(statement) => {
                self.expression(&statement.value);
                for arm in &statement.arms {
                    self.match_arm(arm);
                }
            }
            StatementKind::Try(statement) => {
                self.block(&statement.try_block);
                self.block(&statement.catch_block);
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

    fn if_statement(&mut self, statement: &'a opaal_syntax::IfStatement) {
        self.chain(&statement.condition);
        self.block(&statement.then_block);
        match &statement.else_branch {
            Some(ElseBranch::Block(block)) => self.block(block),
            Some(ElseBranch::If(nested)) => self.if_statement(nested.kind()),
            None => {}
        }
    }

    fn match_arm(&mut self, arm: &'a MatchArm) {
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

    fn pattern_selections(&mut self, pattern: &'a Pattern) {
        for expression in opaal_syntax::value_matches_in_pattern(pattern, &|| false) {
            self.expression(expression);
        }
    }

    fn block(&mut self, block: &'a Block) {
        if contains(block.span, self.offset) {
            self.statements(&block.statements);
        }
    }

    fn chain(&mut self, chain: &'a ConditionalChain) {
        if !contains(chain.span(), self.offset) {
            return;
        }
        for and_chain in chain.or_terms() {
            for pipeline in and_chain.and_terms() {
                for stage in pipeline.stages() {
                    if !contains(stage.span(), self.offset) {
                        continue;
                    }
                    match stage.kind() {
                        StageKind::Expression(expression) => self.expression(expression),
                        StageKind::Command(command) => {
                            if self
                                .best_command
                                .is_none_or(|(_, best)| stage.span().len() < best.len())
                            {
                                self.best_command = Some((command, stage.span()));
                            }
                            self.word(command.head.word());
                            for item in &command.items {
                                match item.kind() {
                                    CommandItemKind::Word(word) => self.word(word),
                                    CommandItemKind::Closure(closure) => self.chain(&closure.body),
                                    CommandItemKind::Redirection(redirection) => {
                                        self.redirection(redirection.kind());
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

    fn expression(&mut self, expression: &'a Expression) {
        if !contains(expression.span(), self.offset) {
            return;
        }
        match expression.kind() {
            ExpressionKind::Literal(literal) => self.literal(literal),
            ExpressionKind::Name(_) => {}
            ExpressionKind::Builtin(_) => self.builtin = Some(expression),
            ExpressionKind::Qualified(name) => {
                if contains(name.span, self.offset)
                    && self
                        .best_qualified
                        .is_none_or(|best| name.span.len() < best.span.len())
                {
                    self.best_qualified = Some(name);
                }
            }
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
                    if contains(arm.span, self.offset) {
                        for literal in arm.pattern.literals() {
                            self.literal(literal);
                        }
                        if let Some(guard) = &arm.guard {
                            self.expression(guard);
                        }
                        self.expression(&arm.value);
                    }
                }
            }
            ExpressionKind::Call(call) => {
                self.expression(&call.callee);
                for argument in &call.arguments {
                    self.expression(argument);
                }
                if self
                    .best
                    .is_none_or(|(_, best)| expression.span().len() < best.len())
                {
                    self.best = Some((call, expression.span()));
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

    fn literal(&mut self, literal: &'a opaal_syntax::Literal) {
        if let LiteralKind::DoubleQuoted(parts) = literal.kind() {
            for part in parts {
                self.word_part(part);
            }
        }
    }

    fn word(&mut self, word: &'a Word) {
        for part in word.parts() {
            self.word_part(part);
        }
    }

    fn word_part(&mut self, part: &'a WordPart) {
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

    fn redirection(&mut self, redirection: &'a RedirectionKind) {
        match redirection {
            RedirectionKind::Input { target, .. } => self.word(target),
            RedirectionKind::File(file) => self.word(&file.target),
            RedirectionKind::Duplicate { .. } | RedirectionKind::Close { .. } => {}
        }
    }
}

fn static_command_word(word: &Word, source: &SourceFile) -> Option<String> {
    let [part] = word.parts() else {
        return None;
    };
    match part.kind() {
        WordPartKind::Bare => source.slice(part.span()).ok().map(str::to_owned),
        _ => None,
    }
}
