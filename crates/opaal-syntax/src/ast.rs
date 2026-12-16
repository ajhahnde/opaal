use std::{borrow::Cow, fmt};

use crate::{SourceFile, Span};

/// A syntax value paired with the exact source range that produced it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AstNode<T> {
    kind: T,
    span: Span,
}

impl<T> AstNode<T> {
    #[must_use]
    pub const fn new(kind: T, span: Span) -> Self {
        Self { kind, span }
    }

    #[must_use]
    pub const fn kind(&self) -> &T {
        &self.kind
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    #[must_use]
    pub fn into_kind(self) -> T {
        self.kind
    }
}

/// A complete source file after parsing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Script {
    statements: Vec<Statement>,
    span: Span,
    inline_exports: Vec<(usize, Span)>,
}

impl Script {
    #[must_use]
    pub const fn new(statements: Vec<Statement>, span: Span) -> Self {
        Self {
            statements,
            span,
            inline_exports: Vec::new(),
        }
    }

    pub(crate) fn with_inline_exports(mut self, inline_exports: Vec<(usize, Span)>) -> Self {
        self.inline_exports = inline_exports;
        self
    }

    /// Returns the `export` keyword range for a marked top-level declaration.
    #[must_use]
    pub fn inline_export_span(&self, statement: &Statement) -> Option<Span> {
        if statement.span().source_id() != self.span.source_id() {
            return None;
        }
        let index = self
            .inline_exports
            .binary_search_by_key(&statement.span().start(), |&(start, _)| start)
            .ok()?;
        Some(self.inline_exports[index].1)
    }

    #[must_use]
    pub fn statements(&self) -> &[Statement] {
        &self.statements
    }

    /// Every individual import, without introducing a group binding or identity.
    pub fn module_imports(&self) -> impl Iterator<Item = ModuleImportRef<'_>> {
        self.statements
            .iter()
            .flat_map(|statement| statement.kind().module_imports())
    }

    /// Publication/retention units: one ordinary statement or one import entry.
    pub fn semantic_statements<'a>(
        &'a self,
        source: &'a SourceFile,
    ) -> impl Iterator<Item = Cow<'a, Statement>> {
        self.statements.iter().flat_map(move |statement| {
            let entries = match statement.kind() {
                StatementKind::ModuleImportGroup(entries) => Some(entries.as_slice()),
                _ => None,
            };
            (0..entries.map_or(1, <[_]>::len)).map(move |index| {
                if let Some(entries) = entries {
                    let entry = &entries[index];
                    let span = source
                        .span(entry.source().span().start()..entry.end())
                        .expect("import entries retain original source spans");
                    Cow::Owned(Statement::new(entry.statement_kind(), span))
                } else {
                    Cow::Borrowed(statement)
                }
            })
        })
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// An identifier spelling. Its text remains in the originating source file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Identifier {
    span: Span,
}

impl Identifier {
    #[must_use]
    pub const fn new(span: Span) -> Self {
        Self { span }
    }

    #[must_use]
    pub const fn span(self) -> Span {
        self.span
    }
}

pub type Statement = AstNode<StatementKind>;

/// The statement forms ratified for the initial grammar.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StatementKind {
    ModuleImport(ModuleAliasImport),
    ModuleMemberImport(ModuleMemberImport),
    /// A nonempty ordered list of the same entries as single imports.
    ModuleImportGroup(Vec<ModuleImportEntry>),
    ModuleExport(ModuleExportStatement),
    NominalType(NominalTypeDeclaration),
    VariantType(VariantTypeDeclaration),
    Declaration(Declaration),
    Assignment(Assignment),
    IndexedAssignment(IndexedAssignment),
    Environment(EnvironmentStatement),
    Function(FunctionDefinition),
    Action(ActionDefinition),
    Task(TaskDefinition),
    If(IfStatement),
    While(WhileStatement),
    For(ForStatement),
    Match(MatchStatement),
    Try(TryStatement),
    Throw(Expression),
    Control(ControlTransfer),
    Job(JobStatement),
}

impl StatementKind {
    /// Import entries in source order, including terminal member selectors.
    pub fn module_imports(&self) -> impl Iterator<Item = ModuleImportRef<'_>> {
        let (single, group) = match self {
            Self::ModuleImport(entry) => (Some(ModuleImportRef::Alias(entry)), &[][..]),
            Self::ModuleMemberImport(entry) => (Some(ModuleImportRef::Members(entry)), &[][..]),
            Self::ModuleImportGroup(entries) => (None, entries.as_slice()),
            _ => (None, &[][..]),
        };
        single
            .into_iter()
            .chain(group.iter().map(ModuleImportEntry::as_ref))
    }
}

/// One terminal entry in a flat import group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModuleImportEntry {
    Alias(ModuleAliasImport),
    Members(ModuleMemberImport),
}

impl ModuleImportEntry {
    #[must_use]
    pub fn as_ref(&self) -> ModuleImportRef<'_> {
        match self {
            Self::Alias(entry) => ModuleImportRef::Alias(entry),
            Self::Members(entry) => ModuleImportRef::Members(entry),
        }
    }

    #[must_use]
    pub fn source(&self) -> ModuleImportSource {
        self.as_ref().source()
    }

    #[must_use]
    pub fn end(&self) -> usize {
        self.as_ref().end()
    }

    #[must_use]
    pub fn statement_kind(&self) -> StatementKind {
        self.as_ref().statement_kind()
    }
}

/// A borrowed module declaration, with no implicit alias for member selections.
#[derive(Clone, Copy, Debug)]
pub enum ModuleImportRef<'a> {
    Alias(&'a ModuleAliasImport),
    Members(&'a ModuleMemberImport),
}

impl<'a> ModuleImportRef<'a> {
    #[must_use]
    pub fn source(self) -> ModuleImportSource {
        match self {
            Self::Alias(entry) => entry.source,
            Self::Members(entry) => entry.source,
        }
    }

    #[must_use]
    pub fn alias(self) -> Option<&'a ModuleAliasImport> {
        match self {
            Self::Alias(entry) => Some(entry),
            Self::Members(_) => None,
        }
    }

    #[must_use]
    pub fn members(self) -> Option<&'a ModuleMemberImport> {
        match self {
            Self::Members(entry) => Some(entry),
            Self::Alias(_) => None,
        }
    }

    #[must_use]
    pub fn end(self) -> usize {
        match self {
            Self::Alias(entry) => entry.source.span().end().max(entry.alias.span().end()),
            Self::Members(entry) => entry.span.end(),
        }
    }

    #[must_use]
    pub fn statement_kind(self) -> StatementKind {
        match self {
            Self::Alias(entry) => StatementKind::ModuleImport(entry.clone()),
            Self::Members(entry) => StatementKind::ModuleMemberImport(entry.clone()),
        }
    }
}

/// One origin and a nonempty list of selected exports, published together.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleMemberImport {
    pub source: ModuleImportSource,
    pub members: Vec<ModuleMemberSelector>,
    /// Original selector braces, including comments and optional trailing comma.
    pub span: Span,
}

/// An exported name and its explicit or inferred immutable local spelling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleMemberSelector {
    pub member: Identifier,
    pub local: Identifier,
    pub span: Span,
}

/// One OPAAL module with an explicit or parser-inferred local alias.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleAliasImport {
    pub source: ModuleImportSource,
    pub alias: Identifier,
}

/// The closed module origins constructible by the OPAAL foundation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModuleImportSource {
    /// A statically named source path resolved through the injected canonicalizer.
    Local { path: Span },
    /// A compiled standard module descriptor; it is never source-loaded.
    Standard {
        namespace: Identifier,
        module: Identifier,
        span: Span,
    },
    /// Declarative metadata from one explicitly selected project manifest.
    Project {
        namespace: Identifier,
        module: Identifier,
        span: Span,
    },
}

impl ModuleImportSource {
    #[must_use]
    pub const fn span(self) -> Span {
        match self {
            Self::Local { path }
            | Self::Standard { span: path, .. }
            | Self::Project { span: path, .. } => path,
        }
    }
}

/// One explicit module export list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleExportStatement {
    pub names: Vec<ModuleExportSelector>,
}

/// One exact name or source-local trailing-star prefix in an export list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModuleExportSelector {
    Name(Identifier),
    Prefix { prefix: Identifier, marker: Span },
}

impl ModuleExportSelector {
    #[must_use]
    pub fn span(self) -> Span {
        match self {
            Self::Name(name) => name.span(),
            Self::Prefix { prefix, marker } => prefix.span().cover(marker),
        }
    }
}

/// The first nominal OPAAL record type form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalTypeDeclaration {
    pub name: Identifier,
    pub type_parameters: Vec<TypeParameter>,
    pub fields: Vec<NominalTypeField>,
}

/// One closed nominal OPAAL variant type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VariantTypeDeclaration {
    pub name: Identifier,
    pub type_parameters: Vec<TypeParameter>,
    pub variants: Vec<VariantDeclaration>,
}

/// One constructor in a closed nominal variant declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VariantDeclaration {
    pub name: Identifier,
    pub payload: Vec<TypeReference>,
    pub span: Span,
}

/// One invariant generic parameter and its closed constraint set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypeParameter {
    pub name: Identifier,
    pub constraints: Vec<TypeConstraint>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TypeConstraint {
    Equal,
    Ordered,
}

/// One exact field in a nominal record declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalTypeField {
    pub name: Identifier,
    pub value_type: TypeReference,
    pub span: Span,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Declaration {
    pub mutable: bool,
    /// The complete binding or destructuring pattern.
    pub pattern: Pattern,
    /// The first binding retained for source observers.
    pub name: Identifier,
    pub type_annotation: Option<TypeReference>,
    pub value: Expression,
}

impl fmt::Debug for Declaration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Declaration");
        debug.field("mutable", &self.mutable);
        if !matches!(self.pattern, Pattern::Binding(identifier) if identifier == self.name) {
            debug.field("pattern", &self.pattern);
        }
        debug
            .field("name", &self.name)
            .field("type_annotation", &self.type_annotation)
            .field("value", &self.value)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Assignment {
    pub target: NameReference,
    /// Compound assignments retain a binary value with the target as its left
    /// operand and the original two-character operator span.
    pub value: Expression,
}

/// Replacement of one slot in an existing mutable list binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexedAssignment {
    pub target: NameReference,
    pub index: Expression,
    pub brackets: Span,
    pub operator: Span,
    pub value: Expression,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EnvironmentStatement {
    Export { name: Identifier, value: Expression },
    Unset { name: Identifier },
}

#[derive(Clone, Eq, PartialEq)]
pub struct FunctionDefinition {
    pub documentation: Option<DocumentationBlock>,
    pub name: Identifier,
    pub type_parameters: Vec<TypeParameter>,
    pub parameters: Vec<Parameter>,
    pub return_type: Option<TypeReference>,
    pub body: Block,
}

/// One top-level effect-aware callable declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionDefinition {
    pub documentation: Option<DocumentationBlock>,
    pub name: Identifier,
    pub type_parameters: Vec<TypeParameter>,
    pub parameters: Vec<Parameter>,
    pub return_type: TypeReference,
    pub effects: Vec<EffectRequest>,
    pub effects_span: Span,
    pub body: Block,
}

impl ActionDefinition {
    /// Projects the shared callable portion for existing type/evaluation machinery.
    #[must_use]
    pub fn as_function(&self) -> FunctionDefinition {
        FunctionDefinition {
            documentation: self.documentation.clone(),
            name: self.name,
            type_parameters: self.type_parameters.clone(),
            parameters: self.parameters.clone(),
            return_type: Some(self.return_type.clone()),
            body: self.body.clone(),
        }
    }
}

/// One source-order static request in an action contract.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectRequest {
    pub capability: CapabilityName,
    pub arguments: Vec<StaticEffectArgument>,
    pub span: Span,
}

/// A two-segment capability spelling such as `filesystem.read`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapabilityName {
    pub family: Identifier,
    pub operation: Identifier,
    pub span: Span,
}

/// The only expressions admitted in a static effect request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StaticEffectArgument {
    Literal(Literal),
    Qualified(QualifiedName),
}

impl StaticEffectArgument {
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Literal(literal) => literal.span(),
            Self::Qualified(name) => name.span,
        }
    }
}

/// One root-module export of exactly one qualified action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskDefinition {
    pub documentation: Option<DocumentationBlock>,
    pub name: Identifier,
    pub action: QualifiedName,
}

impl fmt::Debug for FunctionDefinition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("FunctionDefinition");
        debug
            .field("documentation", &self.documentation)
            .field("name", &self.name);
        if !self.type_parameters.is_empty() {
            debug.field("type_parameters", &self.type_parameters);
        }
        debug
            .field("parameters", &self.parameters)
            .field("return_type", &self.return_type)
            .field("body", &self.body)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DocumentationBlock {
    pub lines: Vec<Span>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct Parameter {
    pub pattern: Pattern,
    /// The first binding retained for source observers.
    pub name: Identifier,
    pub type_annotation: Option<TypeReference>,
    pub span: Span,
}

impl fmt::Debug for Parameter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Parameter");
        if !matches!(self.pattern, Pattern::Binding(identifier) if identifier == self.name) {
            debug.field("pattern", &self.pattern);
        }
        debug
            .field("name", &self.name)
            .field("type_annotation", &self.type_annotation)
            .field("span", &self.span)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypeReference {
    pub kind: TypeReferenceKind,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TypeReferenceKind {
    Named {
        name: QualifiedName,
        arguments: Vec<TypeReference>,
    },
    Tuple(Box<TupleSyntax<TypeReference>>),
}

/// A tuple retains its slots, delimiters, and optional trailing separator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TupleSyntax<T> {
    pub elements: Vec<T>,
    pub open: Span,
    pub commas: Vec<Span>,
    pub close: Span,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Block {
    pub statements: Vec<Statement>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IfStatement {
    pub condition: ConditionalChain,
    pub then_block: Block,
    pub else_branch: Option<ElseBranch>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ElseBranch {
    Block(Block),
    If(Box<AstNode<IfStatement>>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WhileStatement {
    pub condition: ConditionalChain,
    pub body: Block,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForStatement {
    pub index: Option<Identifier>,
    pub binding: Pattern,
    pub iterable: Expression,
    pub body: Block,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchStatement {
    pub value: Expression,
    pub arms: Vec<MatchArm>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expression>,
    pub body: Block,
    pub span: Span,
}

/// One runtime-error handler. The catch binding is immutable and visible only
/// while evaluating `catch_block`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TryStatement {
    pub try_block: Block,
    pub catch_binding: Identifier,
    pub catch_block: Block,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Pattern {
    Wildcard(Span),
    Literal(Literal),
    Binding(Identifier),
    List(ListPattern),
    Tuple(TupleSyntax<Pattern>),
    NominalRecord(NominalRecordPattern),
    Variant(VariantPattern),
}

impl Pattern {
    /// Visits literal operands in the order in which the pattern can evaluate them.
    pub fn literals(&self) -> impl Iterator<Item = &Literal> {
        let mut pending = vec![self];
        std::iter::from_fn(move || {
            while let Some(pattern) = pending.pop() {
                match pattern {
                    Self::Literal(literal) => return Some(literal),
                    Self::List(list) => pending.extend(list.elements.iter().rev()),
                    Self::Tuple(tuple) => pending.extend(tuple.elements.iter().rev()),
                    Self::NominalRecord(record) => {
                        pending.extend(record.fields.iter().rev().map(|field| &field.pattern));
                    }
                    Self::Variant(variant) => pending.extend(variant.payload.iter().rev()),
                    Self::Wildcard(_) | Self::Binding(_) => {}
                }
            }
            None
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListPattern {
    pub elements: Vec<Pattern>,
    pub rest: Option<Identifier>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalRecordPattern {
    pub name: QualifiedName,
    pub fields: Vec<PatternField>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PatternField {
    pub name: Identifier,
    /// Shorthand binds at the field token's own span.
    pub pattern: Pattern,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VariantPattern {
    pub constructor: QualifiedName,
    pub payload: Vec<Pattern>,
    pub span: Span,
}

/// A statically qualified `name` or `name::member` path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QualifiedName {
    pub segments: Vec<Identifier>,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlTransfer {
    Break,
    Continue,
    Return(Option<Expression>),
}

/// A conditional chain and its optional statement-level background marker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobStatement {
    pub chain: ConditionalChain,
    pub background_span: Option<Span>,
}

/// One bare name reference. The wrapper keeps reference sites distinct from
/// declarations even though both spans are identical in the canonical syntax.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct NameReference {
    pub name: Identifier,
    pub span: Span,
}

pub type Expression = AstNode<ExpressionKind>;

/// Expression syntax before name resolution or evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExpressionKind {
    Literal(Literal),
    Name(NameReference),
    /// A prefixed builtin reference. The identifier excludes the leading `@`.
    Builtin(Identifier),
    Qualified(QualifiedName),
    List(Vec<ListItem>),
    ListComprehension(Box<ListComprehension>),
    Tuple(TupleSyntax<Expression>),
    Record(Vec<RecordEntry>),
    NominalRecord(NominalRecordExpression),
    Closure(Closure),
    GroupedJob(Box<ConditionalChain>),
    If(Box<IfExpression>),
    Match(Box<MatchExpression>),
    Call(CallExpression),
    Index(IndexExpression),
    Slice(Box<SliceExpression>),
    Member(MemberExpression),
    Unary(UnaryExpression),
    Binary(BinaryExpression),
}

/// An eager list projection over one generator and an optional Bool filter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListComprehension {
    pub open: Span,
    pub projection: Expression,
    pub for_span: Span,
    pub index: Option<Identifier>,
    pub binding: Pattern,
    pub in_span: Span,
    pub iterable: Expression,
    pub filter: Option<(Span, Expression)>,
    pub close: Span,
}

impl ListComprehension {
    /// The operands in evaluation order. Scope-aware visitors bind after the iterable.
    pub fn operands(&self) -> impl DoubleEndedIterator<Item = &Expression> {
        std::iter::once(&self.iterable)
            .chain(self.filter.iter().map(|(_, filter)| filter))
            .chain(std::iter::once(&self.projection))
    }
}

/// Ordered value arms and the required fallback of an `if` expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IfExpression {
    pub arms: Vec<IfExpressionArm>,
    pub fallback: Expression,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IfExpressionArm {
    pub condition: ConditionalChain,
    pub value: Expression,
}

/// A subject and its ordered single-value arms.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchExpression {
    pub subject: Expression,
    pub arms: Vec<MatchExpressionArm>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchExpressionArm {
    pub pattern: Pattern,
    pub guard: Option<Expression>,
    pub value: Expression,
    pub span: Span,
}

/// One list-literal slot, retaining the explicit spread marker separately.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ListItem {
    Element(Expression),
    Spread { marker: Span, operand: Expression },
}

impl ListItem {
    #[must_use]
    pub const fn expression(&self) -> &Expression {
        match self {
            Self::Element(expression)
            | Self::Spread {
                operand: expression,
                ..
            } => expression,
        }
    }
}

impl From<Expression> for ListItem {
    fn from(expression: Expression) -> Self {
        Self::Element(expression)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Literal {
    kind: LiteralKind,
    span: Span,
}

impl Literal {
    #[must_use]
    pub const fn new(kind: LiteralKind, span: Span) -> Self {
        Self { kind, span }
    }

    #[must_use]
    pub const fn kind(&self) -> &LiteralKind {
        &self.kind
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

/// Literal source forms. Numeric decoding is deliberately left to evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LiteralKind {
    Null,
    Boolean(bool),
    Integer,
    Float,
    SingleQuoted,
    DoubleQuoted(Vec<WordPart>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordEntry {
    pub key: RecordKey,
    /// Shorthand is an ordinary name reference at the identifier key's span.
    pub value: Expression,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalRecordExpression {
    pub name: QualifiedName,
    pub fields: Vec<NominalRecordFieldExpression>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NominalRecordFieldExpression {
    pub name: Identifier,
    /// Shorthand is an ordinary name reference at the field token's span.
    pub value: Expression,
    pub span: Span,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordKey {
    Identifier(Identifier),
    SingleQuoted(Span),
    DoubleQuoted(WordPart),
}

#[derive(Clone, Eq, PartialEq)]
pub struct Closure {
    pub parameters: Vec<Parameter>,
    pub result_type: Option<TypeReference>,
    pub body: Box<ConditionalChain>,
    pub span: Span,
}

impl fmt::Debug for Closure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Closure");
        debug.field("parameters", &self.parameters);
        if self.result_type.is_some() {
            debug.field("result_type", &self.result_type);
        }
        debug
            .field("body", &self.body)
            .field("span", &self.span)
            .finish()
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct CallExpression {
    pub callee: Box<Expression>,
    pub type_arguments: Vec<TypeReference>,
    pub arguments: Vec<Expression>,
}

impl fmt::Debug for CallExpression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("CallExpression");
        debug.field("callee", &self.callee);
        if !self.type_arguments.is_empty() {
            debug.field("type_arguments", &self.type_arguments);
        }
        debug.field("arguments", &self.arguments).finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexExpression {
    pub target: Box<Expression>,
    pub index: Box<Expression>,
}

/// A postfix slice with two explicit endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SliceExpression {
    pub target: Expression,
    pub open: Span,
    pub start: Expression,
    pub separator: Span,
    pub end: Expression,
    pub close: Span,
}

impl SliceExpression {
    /// Visits the receiver and endpoints in source and evaluation order.
    pub fn operands(&self) -> impl DoubleEndedIterator<Item = &Expression> {
        [&self.target, &self.start, &self.end].into_iter()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MemberExpression {
    pub target: Box<Expression>,
    pub member: Identifier,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnaryExpression {
    pub operator: AstNode<UnaryOperator>,
    pub operand: Box<Expression>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum UnaryOperator {
    Not,
    Positive,
    Negative,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BinaryExpression {
    pub left: Box<Expression>,
    pub operator: AstNode<BinaryOperator>,
    pub right: Box<Expression>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BinaryOperator {
    Multiply,
    Divide,
    Remainder,
    Add,
    Subtract,
    Range,
    RangeInclusive,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    In,
    Equal,
    NotEqual,
}

/// An `||` chain, whose terms are `&&` chains in source order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConditionalChain {
    or_terms: Vec<AndChain>,
    operators: Vec<AstNode<ConditionalOperator>>,
    span: Span,
}

impl ConditionalChain {
    #[must_use]
    pub fn new(
        or_terms: Vec<AndChain>,
        operators: Vec<AstNode<ConditionalOperator>>,
        span: Span,
    ) -> Self {
        Self {
            or_terms,
            operators,
            span,
        }
    }

    #[must_use]
    pub fn from_pipeline(pipeline: Pipeline) -> Self {
        let span = pipeline.span();
        Self {
            or_terms: vec![AndChain::from_pipeline(pipeline)],
            operators: Vec::new(),
            span,
        }
    }

    #[must_use]
    pub fn or_terms(&self) -> &[AndChain] {
        &self.or_terms
    }

    #[must_use]
    pub fn operators(&self) -> &[AstNode<ConditionalOperator>] {
        &self.operators
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ConditionalOperator {
    Or,
}

/// One `&&` chain, whose terms are pipelines in source order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AndChain {
    and_terms: Vec<Pipeline>,
    operators: Vec<AstNode<AndOperator>>,
    span: Span,
}

impl AndChain {
    #[must_use]
    pub fn new(and_terms: Vec<Pipeline>, operators: Vec<AstNode<AndOperator>>, span: Span) -> Self {
        Self {
            and_terms,
            operators,
            span,
        }
    }

    #[must_use]
    pub fn from_pipeline(pipeline: Pipeline) -> Self {
        let span = pipeline.span();
        Self {
            and_terms: vec![pipeline],
            operators: Vec::new(),
            span,
        }
    }

    #[must_use]
    pub fn and_terms(&self) -> &[Pipeline] {
        &self.and_terms
    }

    #[must_use]
    pub fn operators(&self) -> &[AstNode<AndOperator>] {
        &self.operators
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AndOperator {
    And,
}

/// Pipeline stages and the operators between adjacent stages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pipeline {
    stages: Vec<Stage>,
    operators: Vec<AstNode<PipeOperator>>,
    span: Span,
}

impl Pipeline {
    #[must_use]
    pub fn new(stages: Vec<Stage>, operators: Vec<AstNode<PipeOperator>>, span: Span) -> Self {
        Self {
            stages,
            operators,
            span,
        }
    }

    #[must_use]
    pub fn from_stage(stage: Stage) -> Self {
        let span = stage.span();
        Self {
            stages: vec![stage],
            operators: Vec::new(),
            span,
        }
    }

    #[must_use]
    pub fn stages(&self) -> &[Stage] {
        &self.stages
    }

    #[must_use]
    pub fn operators(&self) -> &[AstNode<PipeOperator>] {
        &self.operators
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PipeOperator {
    Stdout,
    StdoutAndStderr,
}

pub type Stage = AstNode<StageKind>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StageKind {
    Command(CommandStage),
    Expression(Expression),
}

/// A command head followed by its complete source-order item sequence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandStage {
    pub head: CommandHead,
    pub items: Vec<CommandItem>,
}

impl CommandStage {
    /// Visits command-local redirections in the same order as the source items.
    pub fn redirections(&self) -> impl Iterator<Item = &Redirection> {
        self.items.iter().filter_map(|item| match item.kind() {
            CommandItemKind::Redirection(redirection) => Some(redirection),
            CommandItemKind::Word(_) | CommandItemKind::Spread(_) | CommandItemKind::Closure(_) => {
                None
            }
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandHead {
    kind: CommandHeadKind,
    word: Word,
    span: Span,
}

impl CommandHead {
    #[must_use]
    pub const fn new(kind: CommandHeadKind, word: Word, span: Span) -> Self {
        Self { kind, word, span }
    }

    #[must_use]
    pub const fn kind(&self) -> CommandHeadKind {
        self.kind
    }

    #[must_use]
    pub const fn word(&self) -> &Word {
        &self.word
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CommandHeadKind {
    Bare,
    ForcedExternal,
}

pub type CommandItem = AstNode<CommandItemKind>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandItemKind {
    Word(Word),
    Spread(Expression),
    Closure(Closure),
    Redirection(Redirection),
}

/// One command word and its adjacent source parts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Word {
    parts: Vec<WordPart>,
    span: Span,
}

impl Word {
    #[must_use]
    pub const fn new(parts: Vec<WordPart>, span: Span) -> Self {
        Self { parts, span }
    }

    #[must_use]
    pub fn parts(&self) -> &[WordPart] {
        &self.parts
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }
}

pub type WordPart = AstNode<WordPartKind>;

/// A source part contributing to exactly one ordinary command word.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WordPartKind {
    Bare,
    BareEscape,
    SingleQuoted,
    DoubleQuoted(Vec<WordPart>),
    DoubleText,
    DoubleEscape,
    EscapedBrace,
    Interpolation(Box<Expression>),
}

pub type Redirection = AstNode<RedirectionKind>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RedirectionKind {
    Input {
        descriptor: Option<IoNumber>,
        operator_span: Span,
        target: Word,
    },
    File(FileRedirection),
    Duplicate {
        descriptor: IoNumber,
        operator_span: Span,
        target: IoNumber,
    },
    Close {
        descriptor: IoNumber,
        operator_span: Span,
        target_span: Span,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRedirection {
    pub descriptor: Option<IoNumber>,
    pub mode: OutputMode,
    pub operator_span: Span,
    pub target: Word,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OutputMode {
    Truncate,
    Append,
}

/// A parsed decimal descriptor spelling and its exact source range.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IoNumber {
    span: Span,
}

impl IoNumber {
    #[must_use]
    pub const fn new(span: Span) -> Self {
        Self { span }
    }

    #[must_use]
    pub const fn span(self) -> Span {
        self.span
    }
}
