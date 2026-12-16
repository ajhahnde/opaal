use crate::classification::classify_opaal_structure;
use crate::lexer::{is_identifier, lex_opaal_with_control};
use crate::tuple_depth::{
    BoundedExpression, MAX_COMPREHENSION_DEPTH, MAX_TUPLE_DEPTH, TupleDepthError, check_tuple_depth,
};
use crate::{
    ActionDefinition, AndChain, AndOperator, Assignment, AstNode, BinaryExpression, BinaryOperator,
    Block, CallExpression, CapabilityName, Closure, CommandHead, CommandHeadKind, CommandItem,
    CommandItemKind, CommandStage, ConditionalChain, ConditionalOperator, ControlTransfer,
    Declaration, Delimiter, Diagnostic, DocumentationBlock, EffectRequest, ElseBranch,
    EnvironmentStatement, Expression, ExpressionKind, FileRedirection, ForStatement,
    FunctionDefinition, Identifier, IfExpression, IfExpressionArm, IfStatement, IncompleteInput,
    IncompleteReason, IndexExpression, IndexedAssignment, IoNumber, JobStatement, Keyword,
    ListComprehension, ListItem, ListPattern, Literal, LiteralKind, MatchArm, MatchExpression,
    MatchExpressionArm, MatchStatement, MemberExpression, ModuleAliasImport, ModuleExportStatement,
    ModuleImportSource, NameReference, NominalRecordExpression, NominalRecordFieldExpression,
    NominalRecordPattern, NominalTypeDeclaration, NominalTypeField, NumberKind, Operator,
    OutputMode, Parameter, Pattern, PatternField, PipeOperator, Pipeline, QualifiedName,
    RecordEntry, RecordKey, Redirection, RedirectionKind, Script, Severity, SliceExpression,
    SourceFile, Span, Stage, StageKind, Statement, StatementKind, StaticEffectArgument,
    SyntaxClassification, TaskDefinition, Token, TokenKind, TryStatement, TupleSyntax,
    TypeConstraint, TypeParameter, TypeReference, TypeReferenceKind, UnaryExpression,
    UnaryOperator, VariantDeclaration, VariantPattern, VariantTypeDeclaration, WhileStatement,
    Word, WordPart, WordPartKind,
};

/// The result of parsing one source file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseOutcome {
    Complete(Script),
    Incomplete(IncompleteInput),
    Invalid(Vec<Diagnostic>),
}

/// A controlled parse either completes with the ordinary result or is
/// cancelled without exposing partial syntax or diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlledParseOutcome {
    Parsed(ParseOutcome),
    Cancelled,
}

/// Parses one OPAAL source file through the shared lexer and structural classifier.
#[must_use]
pub fn parse_opaal(source: &SourceFile) -> ParseOutcome {
    match parse_opaal_with_control(source, &|| false) {
        ControlledParseOutcome::Parsed(outcome) => outcome,
        ControlledParseOutcome::Cancelled => {
            unreachable!("the default opaal parser never cancels")
        }
    }
}

/// Parses OPAAL with cooperative cancellation across lexing and parsing. The
/// predicate must remain `true` after it first requests cancellation.
#[must_use]
pub fn parse_opaal_with_control(
    source: &SourceFile,
    is_cancelled: &dyn Fn() -> bool,
) -> ControlledParseOutcome {
    let Some(tokens) = lex_opaal_with_control(source, is_cancelled) else {
        return ControlledParseOutcome::Cancelled;
    };
    parse_tokens(source, tokens, is_cancelled, None)
}

#[derive(Default)]
pub(crate) struct FormatSpans {
    builtin_atoms: Vec<Span>,
    pub(crate) interpolations: Vec<Span>,
    pub(crate) if_arms: Vec<IfArmSpans>,
    pub(crate) match_lists: Vec<(Span, Span, Span)>,
    pub(crate) match_arms: Vec<MatchArmSpans>,
    pub(crate) spaced_commas: Vec<Span>,
    pub(crate) comprehension_keywords: Vec<Span>,
    pub(crate) slice_brackets: Vec<(Span, Span, Span)>,
    pub(crate) tuple_trailing_commas: Vec<Span>,
}

/// Locates builtin expression prefixes in an editor buffer, including a prefix
/// whose name is incomplete. Literal command words are excluded by the parser.
#[must_use]
pub fn builtin_expression_spans(source: &SourceFile) -> Vec<Span> {
    let tokens = crate::lex_opaal(source);
    builtin_spans_in_tokens(source, &tokens)
}

pub(crate) fn builtin_spans_in_tokens(source: &SourceFile, tokens: &[Token]) -> Vec<Span> {
    if !tokens.iter().any(|token| token.kind() == TokenKind::AtWord) {
        return Vec::new();
    }
    let mut spans = FormatSpans::default();
    // Let the parser reach expression sites before missing closing delimiters
    // are reported. This uses the same bounds as a source parse.
    let mut parser = Parser::new(source, tokens.to_vec(), &|| false, Some(&mut spans));
    let _ = parser
        .index_delimiters()
        .and_then(|()| parser.parse_script());
    spans.builtin_atoms
}

pub(crate) struct IfArmSpans {
    pub(crate) conditional: Span,
    pub(crate) open: Span,
    pub(crate) close: Span,
    pub(crate) next_else: Option<Span>,
}

pub(crate) struct MatchArmSpans {
    pub(crate) list_open: Span,
    pub(crate) header: Span,
    pub(crate) arrow: Span,
    pub(crate) open: Span,
    pub(crate) close: Span,
}

pub(crate) fn parse_opaal_for_formatting(source: &SourceFile) -> (ParseOutcome, FormatSpans) {
    let is_cancelled = || false;
    let tokens = lex_opaal_with_control(source, &is_cancelled)
        .expect("the formatting parser never cancels during lexing");
    let mut spans = FormatSpans::default();
    let outcome = match parse_tokens(source, tokens, &is_cancelled, Some(&mut spans)) {
        ControlledParseOutcome::Parsed(outcome) => outcome,
        ControlledParseOutcome::Cancelled => {
            unreachable!("the formatting parser never cancels")
        }
    };
    (outcome, spans)
}

fn parse_tokens(
    source: &SourceFile,
    tokens: Vec<Token>,
    is_cancelled: &dyn Fn() -> bool,
    spans: Option<&mut FormatSpans>,
) -> ControlledParseOutcome {
    if is_cancelled() {
        return ControlledParseOutcome::Cancelled;
    }
    let classification = classify_opaal_structure(source, &tokens)
        .expect("tokens produced from a source file have source-local spans");
    if is_cancelled() {
        return ControlledParseOutcome::Cancelled;
    }
    let incomplete = match classification {
        SyntaxClassification::Incomplete(incomplete) => Some(incomplete),
        SyntaxClassification::Invalid(diagnostic) => {
            return ControlledParseOutcome::Parsed(ParseOutcome::Invalid(vec![diagnostic]));
        }
        SyntaxClassification::Complete => None,
    };
    let may_have_match = has_match_keyword(&tokens);
    if let Some(incomplete) = incomplete
        && (!can_recover_bracket_expression(incomplete)
            || !(may_have_match || has_bracket_expression_marker(&tokens)))
    {
        return ControlledParseOutcome::Parsed(ParseOutcome::Incomplete(incomplete));
    }
    let mut parser = Parser::new(source, tokens, is_cancelled, spans);
    let parsed = parser.index_delimiters().and_then(|()| {
        if let Some(incomplete) = incomplete {
            let has_bounded_bracket = !parser.bounded_opens.is_empty();
            if !has_bounded_bracket && !may_have_match {
                return Err(ParseError::Incomplete(incomplete));
            }
            let parsed = parser.parse_script();
            if !has_bounded_bracket && !parser.saw_match_expression {
                return Err(ParseError::Incomplete(incomplete));
            }
            return parsed;
        }
        parser.parse_script()
    });
    if is_cancelled() {
        return ControlledParseOutcome::Cancelled;
    }
    match parsed {
        Ok(script) => ControlledParseOutcome::Parsed(ParseOutcome::Complete(script)),
        Err(ParseError::Incomplete(incomplete)) => {
            ControlledParseOutcome::Parsed(ParseOutcome::Incomplete(incomplete))
        }
        Err(ParseError::Invalid(diagnostic)) => {
            ControlledParseOutcome::Parsed(ParseOutcome::Invalid(vec![*diagnostic]))
        }
        Err(ParseError::InvalidMany(diagnostics)) => {
            ControlledParseOutcome::Parsed(ParseOutcome::Invalid(diagnostics))
        }
        Err(ParseError::Cancelled) => ControlledParseOutcome::Cancelled,
    }
}

fn has_bracket_expression_marker(tokens: &[Token]) -> bool {
    tokens.iter().any(|token| {
        matches!(
            token.kind(),
            TokenKind::Keyword(Keyword::For) | TokenKind::Operator(Operator::Colon)
        )
    })
}

fn has_match_keyword(tokens: &[Token]) -> bool {
    tokens
        .iter()
        .any(|token| token.kind() == TokenKind::Keyword(Keyword::Match))
}

fn can_recover_bracket_expression(incomplete: IncompleteInput) -> bool {
    !matches!(
        incomplete.kind(),
        IncompleteReason::UnmatchedSingleQuote
            | IncompleteReason::UnmatchedDoubleQuote
            | IncompleteReason::TrailingBackslash
    )
}

pub(crate) fn classify_bracket_expressions(
    source: &SourceFile,
    tokens: &[Token],
    structural: SyntaxClassification,
) -> SyntaxClassification {
    let may_have_match = has_match_keyword(tokens);
    if !(may_have_match || has_bracket_expression_marker(tokens))
        || matches!(structural, SyntaxClassification::Invalid(_))
        || matches!(structural, SyntaxClassification::Incomplete(input) if !can_recover_bracket_expression(input))
    {
        return structural;
    }
    let mut parser = Parser::new(source, tokens.to_vec(), &|| false, None);
    parser
        .index_delimiters()
        .expect("classification never cancels");
    let has_bounded_bracket = !parser.bounded_opens.is_empty();
    if !has_bounded_bracket && !may_have_match {
        return structural;
    }
    let parsed = parser.parse_script();
    if !has_bounded_bracket && !parser.saw_match_expression {
        return structural;
    }
    match parsed {
        Ok(_) => SyntaxClassification::Complete,
        Err(ParseError::Incomplete(input)) => SyntaxClassification::Incomplete(input),
        Err(ParseError::Invalid(diagnostic)) => SyntaxClassification::Invalid(*diagnostic),
        Err(ParseError::InvalidMany(diagnostics)) => {
            SyntaxClassification::Invalid(diagnostics.into_iter().next().unwrap())
        }
        Err(ParseError::Cancelled) => unreachable!("classification never cancels"),
    }
}

pub(crate) fn bracket_operand_context(
    source: &SourceFile,
    tokens: &[Token],
    cursor: usize,
) -> (bool, Option<Span>) {
    if !has_bracket_expression_marker(tokens) {
        return (false, None);
    }
    let mut parser = Parser::new(source, tokens.to_vec(), &|| false, None);
    parser.projection_commands = Some(Vec::new());
    parser.index_delimiters().expect("completion never cancels");
    let Some((open, kind)) = parser
        .bounded_opens
        .iter()
        .rev()
        .copied()
        .find(|&(open, _)| {
            let end = parser.delimiter_ends[open];
            tokens[open].span().end() <= cursor
                && (end == 0 || cursor <= tokens[end].span().start())
        })
    else {
        return (false, None);
    };
    if parser.projection_commands.as_ref().is_some_and(|commands| {
        commands.iter().any(|span| {
            tokens[open].span().start() < span.start()
                && span.start() <= cursor
                && cursor <= span.end()
        })
    }) {
        return (false, None);
    }
    match kind {
        BoundedExpression::Slice => (true, Some(tokens[parser.slice_separators[open]].span())),
        BoundedExpression::Match => unreachable!("a match does not open a bracket"),
        BoundedExpression::Comprehension => {
            let generator = parser.comprehension_brackets[open].expect("confirmed comprehension");
            let end = parser.delimiter_ends[open];
            let in_operand = cursor <= tokens[generator].span().start()
                || tokens[generator + 1..if end == 0 { tokens.len() } else { end }]
                    .iter()
                    .find(|token| token.kind() == TokenKind::Keyword(Keyword::In))
                    .is_some_and(|keyword| keyword.span().end() <= cursor);
            (in_operand, None)
        }
    }
}

pub(crate) fn match_operand_context(
    source: &SourceFile,
    tokens: &[Token],
    cursor: usize,
) -> Option<bool> {
    if !has_match_keyword(tokens) {
        return None;
    }
    let mut parser = Parser::new(source, tokens.to_vec(), &|| false, None);
    parser.match_completion = Some(MatchCompletion {
        cursor,
        region: None,
    });
    let _ = parser
        .index_delimiters()
        .and_then(|()| parser.parse_script());
    parser
        .match_completion?
        .region
        .map(|(_, is_expression)| is_expression)
}

struct MatchCompletion {
    cursor: usize,
    region: Option<(usize, bool)>,
}

impl MatchCompletion {
    fn visit(&mut self, start: usize, end: usize, is_expression: bool) {
        if (start..=end).contains(&self.cursor)
            && self.region.is_none_or(|(previous, _)| start >= previous)
        {
            self.region = Some((start, is_expression));
        }
    }
}

#[derive(Debug)]
enum ParseError {
    Incomplete(IncompleteInput),
    Invalid(Box<Diagnostic>),
    InvalidMany(Vec<Diagnostic>),
    Cancelled,
}

type ParseResult<T> = Result<T, ParseError>;

pub(crate) const MAX_IF_EXPRESSION_DEPTH: usize = 32;
pub(crate) const IF_EXPRESSION_DEPTH_ERROR: &str = "if expressions can nest at most 32 levels";
const TUPLE_DEPTH_ERROR: &str = "a path containing a tuple can nest at most 32 levels";
pub(crate) const COMPREHENSION_DEPTH_ERROR: &str =
    "a path containing a list comprehension can nest at most 32 levels";
const SLICE_DEPTH_ERROR: &str = "a path containing a slice can nest at most 32 levels";
pub(crate) const MATCH_DEPTH_ERROR: &str =
    "a path containing a match expression can nest at most 32 levels";

impl BoundedExpression {
    fn depth_error(self) -> &'static str {
        match self {
            Self::Comprehension => COMPREHENSION_DEPTH_ERROR,
            Self::Slice => SLICE_DEPTH_ERROR,
            Self::Match => MATCH_DEPTH_ERROR,
        }
    }
}

struct Parser<'source, 'control, 'metadata> {
    source: &'source SourceFile,
    tokens: Vec<Token>,
    position: usize,
    delimiter_ends: Vec<usize>,
    comprehension_brackets: Vec<Option<usize>>,
    slice_separators: Vec<usize>,
    bounded_opens: Vec<(usize, BoundedExpression)>,
    delimited_match_starts: Vec<usize>,
    depth_frames: Vec<(usize, Span)>,
    probing_projection: bool,
    projection_commands: Option<Vec<Span>>,
    active_bounded_expression: Option<BoundedExpression>,
    last_bounded_expression: Option<BoundedExpression>,
    completed_bounded_expressions: usize,
    group_commas: Vec<Option<usize>>,
    group_has_chain: Vec<bool>,
    tuple_groups: usize,
    completed_tuples: usize,
    continuation_depth: usize,
    control_condition_depth: usize,
    block_header_depth: Option<usize>,
    if_expression_header_depth: Option<usize>,
    match_expression_header_depth: Option<usize>,
    match_arm_depth: Option<usize>,
    match_expression_spans: Vec<Span>,
    may_have_match: bool,
    saw_match_expression: bool,
    invalid_match_arm: bool,
    match_completion: Option<MatchCompletion>,
    loop_header_depth: Option<usize>,
    value_chain_depth: usize,
    if_expression_spans: Vec<Span>,
    loop_pattern_depth: usize,
    diagnostics: Vec<Diagnostic>,
    inline_exports: Vec<(usize, Span)>,
    is_cancelled: &'control dyn Fn() -> bool,
    format_spans: Option<&'metadata mut FormatSpans>,
}

impl<'source, 'control, 'metadata> Parser<'source, 'control, 'metadata> {
    fn new(
        source: &'source SourceFile,
        tokens: Vec<Token>,
        is_cancelled: &'control dyn Fn() -> bool,
        format_spans: Option<&'metadata mut FormatSpans>,
    ) -> Self {
        let may_have_match = has_match_keyword(&tokens);
        Self {
            source,
            delimiter_ends: vec![0; tokens.len()],
            comprehension_brackets: vec![None; tokens.len()],
            slice_separators: vec![0; tokens.len()],
            bounded_opens: Vec::new(),
            delimited_match_starts: Vec::new(),
            depth_frames: Vec::new(),
            probing_projection: false,
            projection_commands: None,
            active_bounded_expression: None,
            last_bounded_expression: None,
            completed_bounded_expressions: 0,
            group_commas: vec![None; tokens.len()],
            group_has_chain: vec![false; tokens.len()],
            tuple_groups: 0,
            completed_tuples: 0,
            tokens,
            position: 0,
            continuation_depth: 0,
            control_condition_depth: 0,
            block_header_depth: None,
            if_expression_header_depth: None,
            match_expression_header_depth: None,
            match_arm_depth: None,
            match_expression_spans: Vec::new(),
            may_have_match,
            saw_match_expression: false,
            invalid_match_arm: false,
            match_completion: None,
            loop_header_depth: None,
            value_chain_depth: 0,
            if_expression_spans: Vec::new(),
            loop_pattern_depth: 0,
            diagnostics: Vec::new(),
            inline_exports: Vec::new(),
            is_cancelled,
            format_spans,
        }
    }

    fn parse_script(&mut self) -> ParseResult<Script> {
        let has_tuple_candidate = self.group_commas.iter().any(Option::is_some);
        if has_tuple_candidate {
            self.preflight_tuple_depth()?;
        }
        let statements = match self.parse_statement_list(None) {
            Err(ParseError::Incomplete(_)) if self.invalid_match_arm => {
                return Err(ParseError::InvalidMany(std::mem::take(
                    &mut self.diagnostics,
                )));
            }
            result => result?,
        };
        self.skip_separators();
        if !self.is_end() {
            let ParseError::Invalid(diagnostic) =
                self.invalid_here("unexpected syntax after statement")
            else {
                unreachable!("invalid syntax helper always returns one diagnostic")
            };
            self.diagnostics.push(*diagnostic);
        }
        if !self.diagnostics.is_empty() {
            return Err(ParseError::InvalidMany(std::mem::take(
                &mut self.diagnostics,
            )));
        }
        let script = Script::new(
            statements,
            self.source
                .span(0..self.source.len())
                .expect("the complete source range is valid"),
        );
        if has_tuple_candidate || self.completed_bounded_expressions != 0 {
            match check_tuple_depth(&script, self.is_cancelled) {
                Ok(()) => {}
                Err(TupleDepthError::Cancelled) => return Err(ParseError::Cancelled),
                Err(TupleDepthError::Exceeded(span)) => {
                    return Err(self.invalid_at(span, TUPLE_DEPTH_ERROR));
                }
                Err(TupleDepthError::ComprehensionExceeded(span)) => {
                    return Err(self.invalid_at(span, COMPREHENSION_DEPTH_ERROR));
                }
                Err(TupleDepthError::SliceExceeded(span)) => {
                    return Err(self.invalid_at(span, SLICE_DEPTH_ERROR));
                }
                Err(TupleDepthError::MatchExceeded(span)) => {
                    return Err(self.invalid_at(span, MATCH_DEPTH_ERROR));
                }
            }
        }
        Ok(script.with_inline_exports(std::mem::take(&mut self.inline_exports)))
    }

    fn index_delimiters(&mut self) -> ParseResult<()> {
        #[derive(Default)]
        struct Frame {
            open: Option<usize>,
            chain: bool,
            match_start: Option<usize>,
            possible_match_list: Option<usize>,
            value_if: bool,
            value_block: bool,
            value_statement: bool,
            closure: bool,
            record: bool,
        }

        // Index, generic-call, and tuple lookahead share one delimiter census.
        let mut delimiters = vec![Frame::default()];
        let mut previous = None;
        let mut previous_on_line = false;
        let mut closed_value_block = false;
        for (position, token) in self.tokens.iter().enumerate() {
            self.check_cancelled()?;
            let frame = delimiters
                .last_mut()
                .expect("there is always a source frame");
            let continues_operand = frame.value_statement
                && matches!(
                    previous,
                    Some(
                        TokenKind::Operator(
                            Operator::Assign
                                | Operator::Plus
                                | Operator::Minus
                                | Operator::Star
                                | Operator::Slash
                                | Operator::Percent
                                | Operator::Bang
                                | Operator::Equal
                                | Operator::NotEqual
                                | Operator::Less
                                | Operator::LessEqual
                                | Operator::Greater
                                | Operator::GreaterEqual
                                | Operator::Range
                                | Operator::RangeInclusive
                        ) | TokenKind::Keyword(Keyword::In)
                    )
                );
            let mut closes_value_block = false;
            match token.kind() {
                TokenKind::Delimiter(
                    Delimiter::LeftParenthesis | Delimiter::LeftBracket | Delimiter::LeftBrace,
                )
                | TokenKind::DoubleQuoteStart
                | TokenKind::InterpolationStart => {
                    let brace = token.kind() == TokenKind::Delimiter(Delimiter::LeftBrace);
                    let possible_match_list = if brace { frame.match_start } else { None };
                    let record = brace
                        && self.may_have_match
                        && self
                            .next_non_layout_position(position + 1)
                            .is_some_and(|field| {
                                self.tokens[field].kind() == TokenKind::Identifier
                                    && self.next_non_layout_position(field + 1).is_some_and(
                                        |colon| {
                                            self.tokens[colon].kind()
                                                == TokenKind::Operator(Operator::Colon)
                                                && !self.tokens.get(colon + 1).is_some_and(
                                                    |second| {
                                                        second.kind()
                                                            == TokenKind::Operator(Operator::Colon)
                                                            && self.tokens[colon]
                                                                .is_adjacent_to(second)
                                                    },
                                                )
                                        },
                                    )
                            });
                    // A record in the condition leaves the value block ahead of us.
                    let value_block = brace && frame.value_if && !record;
                    if value_block {
                        frame.value_if = false;
                    }
                    delimiters.push(Frame {
                        open: Some(position),
                        possible_match_list,
                        value_block,
                        closure: brace
                            && self.tokens.get(position + 1).is_some_and(|marker| {
                                token.is_adjacent_to(marker)
                                    && matches!(
                                        marker.kind(),
                                        TokenKind::Operator(Operator::Pipe | Operator::Or)
                                    )
                            }),
                        record,
                        ..Frame::default()
                    });
                }
                TokenKind::Delimiter(
                    Delimiter::RightParenthesis | Delimiter::RightBracket | Delimiter::RightBrace,
                )
                | TokenKind::DoubleQuoteEnd => {
                    if delimiters.len() > 1 {
                        let frame = delimiters.pop().expect("a delimited frame is open");
                        let open = frame.open.expect("only the source frame has no opener");
                        self.delimiter_ends[open] = position;
                        closes_value_block = frame.value_block;
                    }
                }
                TokenKind::Operator(Operator::Comma) => {
                    if let Some(open) = frame.open
                        && self.tokens[open].kind()
                            == TokenKind::Delimiter(Delimiter::LeftParenthesis)
                        && self.group_commas[open].is_none()
                    {
                        self.group_commas[open] = Some(position);
                        self.group_has_chain[open] = frame.chain;
                    }
                }
                TokenKind::Operator(
                    Operator::Pipe | Operator::PipeBoth | Operator::Or | Operator::And,
                ) => {
                    frame.chain = true;
                }
                TokenKind::Operator(Operator::Semicolon) => {
                    frame.match_start = None;
                    frame.value_if = false;
                    frame.value_statement = false;
                }
                TokenKind::Newline if !continues_operand => frame.value_statement = false,
                TokenKind::Keyword(
                    Keyword::Let | Keyword::Mut | Keyword::Return | Keyword::Throw,
                ) if !previous_on_line
                    || matches!(
                        previous,
                        Some(
                            TokenKind::Delimiter(Delimiter::LeftBrace)
                                | TokenKind::Operator(Operator::Semicolon)
                        )
                    ) =>
                {
                    frame.value_statement = true;
                }
                TokenKind::Operator(Operator::MatchArrow) => {
                    if let Some(start) = frame.possible_match_list.take() {
                        self.delimited_match_starts.push(start);
                    }
                }
                TokenKind::Keyword(Keyword::For) => {
                    if let Some(open) = frame.open
                        && self.tokens[open].kind() == TokenKind::Delimiter(Delimiter::LeftBracket)
                    {
                        self.comprehension_brackets[open].get_or_insert(position);
                    }
                }
                TokenKind::Keyword(Keyword::Match) => {
                    frame.match_start = None;
                    let follows_delimited_item = previous
                        == Some(TokenKind::Operator(Operator::Comma))
                        && frame.open.is_some_and(|open| {
                            matches!(
                                self.tokens[open].kind(),
                                TokenKind::Delimiter(
                                    Delimiter::LeftBracket | Delimiter::LeftParenthesis
                                )
                            )
                        });
                    if matches!(
                        previous,
                        Some(
                            TokenKind::Delimiter(
                                Delimiter::LeftParenthesis | Delimiter::LeftBracket
                            ) | TokenKind::InterpolationStart
                        )
                    ) || (frame.value_block
                        && previous == Some(TokenKind::Delimiter(Delimiter::LeftBrace)))
                        || (frame.value_statement
                            && previous == Some(TokenKind::Operator(Operator::Assign)))
                    {
                        self.delimited_match_starts.push(position);
                    } else if frame.closure
                        || ((previous_on_line
                            || continues_operand
                            || follows_delimited_item
                            || (frame.record
                                && previous == Some(TokenKind::Operator(Operator::Colon))))
                            && matches!(
                                previous,
                                Some(
                                    TokenKind::Keyword(
                                        Keyword::Return
                                            | Keyword::Throw
                                            | Keyword::If
                                            | Keyword::While
                                            | Keyword::Match
                                            | Keyword::In
                                    ) | TokenKind::Operator(
                                        Operator::Assign
                                            | Operator::AddAssign
                                            | Operator::SubtractAssign
                                            | Operator::MultiplyAssign
                                            | Operator::DivideAssign
                                            | Operator::RemainderAssign
                                            | Operator::Comma
                                            | Operator::Colon
                                            | Operator::And
                                            | Operator::Or
                                            | Operator::Pipe
                                            | Operator::PipeBoth
                                            | Operator::Equal
                                            | Operator::NotEqual
                                            | Operator::Less
                                            | Operator::LessEqual
                                            | Operator::Greater
                                            | Operator::GreaterEqual
                                            | Operator::Plus
                                            | Operator::Minus
                                            | Operator::Star
                                            | Operator::Slash
                                            | Operator::Percent
                                            | Operator::Bang
                                            | Operator::Range
                                            | Operator::RangeInclusive
                                            | Operator::Spread
                                    )
                                )
                            ))
                    {
                        // Confirm the arm arrow before turning a possible command word
                        // into a depth marker for all its ancestors.
                        frame.match_start = Some(position);
                    }
                }
                TokenKind::Keyword(Keyword::If) => {
                    frame.value_if = (previous_on_line || continues_operand)
                        && matches!(
                            previous,
                            Some(
                                TokenKind::Operator(
                                    Operator::Assign | Operator::Colon | Operator::Comma
                                ) | TokenKind::Keyword(Keyword::Return | Keyword::Throw)
                                    | TokenKind::Delimiter(
                                        Delimiter::LeftParenthesis | Delimiter::LeftBracket
                                    )
                                    | TokenKind::InterpolationStart
                            )
                        )
                        || frame.value_if && previous == Some(TokenKind::Keyword(Keyword::Else));
                }
                TokenKind::Keyword(Keyword::Else) if closed_value_block => frame.value_if = true,
                TokenKind::Operator(Operator::Colon) => {
                    if let Some(open) = frame.open
                        && self.tokens[open].kind() == TokenKind::Delimiter(Delimiter::LeftBracket)
                    {
                        self.slice_separators[open] = position;
                    }
                }
                _ => {}
            }
            if !matches!(
                token.kind(),
                TokenKind::Whitespace
                    | TokenKind::Newline
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
            ) {
                previous = Some(token.kind());
                previous_on_line = true;
                closed_value_block = closes_value_block;
            } else if token.kind() == TokenKind::Newline {
                previous_on_line = false;
            }
        }
        self.delimited_match_starts.sort_unstable();
        self.delimited_match_starts.dedup();
        self.confirm_bounded_brackets()
    }

    fn confirm_bounded_brackets(&mut self) -> ParseResult<()> {
        // A command can consume a same-level `for` or `:`. Probe the operand
        // boundary with the grammar, skipping nested delimiter payloads.
        let spans = self.format_spans.take();
        self.probing_projection = true;
        for open in 0..self.comprehension_brackets.len() {
            if self.comprehension_brackets[open].is_none() && self.slice_separators[open] == 0 {
                continue;
            }
            self.position = open + 1;
            self.continuation_depth = 1;
            self.skip_layout();
            let boundary = if self.current_kind() == Some(TokenKind::Operator(Operator::Colon)) {
                self.current_kind()
            } else if self.parse_expression().is_ok() {
                self.skip_layout();
                self.current_kind()
            } else {
                None
            };
            self.comprehension_brackets[open] =
                (boundary == Some(TokenKind::Keyword(Keyword::For))).then_some(self.position);
            self.slice_separators[open] = if boundary == Some(TokenKind::Operator(Operator::Colon))
            {
                self.position
            } else {
                0
            };
            if self.comprehension_brackets[open].is_some() {
                self.bounded_opens
                    .push((open, BoundedExpression::Comprehension));
            } else if self.slice_separators[open] != 0 {
                self.bounded_opens.push((open, BoundedExpression::Slice));
                if self.projection_commands.is_some() {
                    self.position += 1;
                    self.skip_layout();
                    let _ = self.parse_expression();
                }
            }
            self.check_cancelled()?;
        }
        self.position = 0;
        self.continuation_depth = 0;
        self.probing_projection = false;
        self.format_spans = spans;
        Ok(())
    }

    fn skip_probe_payload(&mut self) -> ParseResult<(Span, Span)> {
        let open = self.current_span()?;
        let close = self.delimiter_ends[self.position];
        if close == 0 {
            return Err(self.invalid_here("unclosed expression payload"));
        }
        self.position = close + 1;
        Ok((open, self.tokens[close].span()))
    }

    fn probe_placeholder(&self, span: Span) -> Expression {
        Expression::new(
            ExpressionKind::Literal(Literal::new(LiteralKind::Null, span)),
            span,
        )
    }

    fn enter_payload(&mut self, unless_empty: Option<Delimiter>) -> ParseResult<()> {
        if (self.may_have_match || !self.bounded_opens.is_empty())
            && !self.probing_projection
            && !unless_empty.is_some_and(|close| self.followed_by_delimiter(self.position, close))
        {
            self.enter_payload_at(self.position)?;
        }
        Ok(())
    }

    fn enter_payload_at(&mut self, open: usize) -> ParseResult<()> {
        let close = self.delimiter_ends[open];
        let end = if close == 0 { self.tokens.len() } else { close };
        self.check_bounded_path(open, end)?;
        self.depth_frames.push((end, self.tokens[open].span()));
        Ok(())
    }

    fn check_bounded_path(&mut self, open: usize, end: usize) -> ParseResult<()> {
        // Only grammar-selected constructors contribute here. The AST walk
        // accounts for the remaining, non-delimited structural edges.
        while self
            .depth_frames
            .last()
            .is_some_and(|(end, _)| *end <= open)
        {
            self.depth_frames.pop();
        }
        if self.depth_frames.len()
            + self.if_expression_spans.len()
            + self.match_expression_spans.len()
            >= MAX_COMPREHENSION_DEPTH
        {
            let next = self
                .bounded_opens
                .partition_point(|&(candidate, _)| candidate < open);
            let bounded = self.active_bounded_expression.or_else(|| {
                self.bounded_opens
                    .get(next)
                    .filter(|&&(candidate, _)| candidate < end)
                    .map(|&(_, kind)| kind)
            });
            let bounded = bounded.or_else(|| {
                let next_match = self
                    .delimited_match_starts
                    .partition_point(|&start| start < open);
                self.delimited_match_starts
                    .get(next_match)
                    .is_some_and(|&start| start < end)
                    .then_some(BoundedExpression::Match)
            });
            if let Some(kind) = bounded {
                let mut levels: Vec<_> = self.depth_frames.iter().map(|&(_, span)| span).collect();
                levels.extend(self.if_expression_spans.iter().copied());
                levels.extend(self.match_expression_spans.iter().copied());
                levels.push(self.tokens[open].span());
                levels.sort_unstable_by_key(|span| span.start());
                return Err(self.invalid_at(levels[MAX_COMPREHENSION_DEPTH], kind.depth_error()));
            }
        }
        Ok(())
    }
    fn preflight_tuple_depth(&mut self) -> ParseResult<()> {
        #[derive(Clone, Copy, Default)]
        struct Frame {
            depth: usize,
            tuple: bool,
            excess: Option<Span>,
            receiver: bool,
        }
        let mut frames = Vec::<Frame>::new();
        let mut previous = None;
        for position in 0..self.tokens.len() {
            self.check_cancelled()?;
            let token = self.tokens[position];
            match token.kind() {
                TokenKind::Delimiter(
                    Delimiter::LeftParenthesis | Delimiter::LeftBracket | Delimiter::LeftBrace,
                )
                | TokenKind::DoubleQuoteStart
                | TokenKind::InterpolationStart => {
                    let mut frame = frames.last().copied().unwrap_or_default();
                    let receiver = matches!(
                        previous,
                        Some(
                            TokenKind::Identifier
                                | TokenKind::Number(_)
                                | TokenKind::SingleQuoted
                                | TokenKind::DoubleQuoteEnd
                                | TokenKind::Keyword(
                                    Keyword::Null | Keyword::True | Keyword::False
                                )
                                | TokenKind::Delimiter(
                                    Delimiter::RightParenthesis
                                        | Delimiter::RightBracket
                                        | Delimiter::RightBrace
                                )
                        )
                    );
                    self.position = position;
                    let closure = self.starts_closure();
                    let record = token.kind() == TokenKind::Delimiter(Delimiter::LeftBrace)
                        && self.is_record_opener(position, previous);
                    let parentheses =
                        token.kind() == TokenKind::Delimiter(Delimiter::LeftParenthesis);
                    if parentheses
                        && !receiver
                        && !self.group_has_chain[position]
                        && let Some(comma) = self.group_commas[position]
                        && let Some(first) = self.next_non_layout_position(position + 1)
                    {
                        self.position = first;
                        frame.tuple |= self.starts_tuple_head(comma);
                    }
                    // A first receiver delimiter can be a parameter or assignment header.
                    // Leave that ambiguous level for the AST check.
                    let brackets = token.kind() == TokenKind::Delimiter(Delimiter::LeftBracket)
                        && !self.followed_by_delimiter(position, Delimiter::RightBracket);
                    if closure
                        || record && !self.followed_by_delimiter(position, Delimiter::RightBrace)
                        || (parentheses || brackets)
                            && (!receiver || frame.receiver || frame.depth != 0)
                    {
                        frame.depth += 1;
                        if frame.depth > MAX_TUPLE_DEPTH {
                            frame.excess.get_or_insert(token.span());
                        }
                    }
                    frame.receiver |= receiver && (parentheses || brackets);
                    if frame.tuple
                        && let Some(span) = frame.excess
                    {
                        return Err(self.invalid_at(span, TUPLE_DEPTH_ERROR));
                    }
                    frames.push(frame);
                }
                TokenKind::Delimiter(
                    Delimiter::RightParenthesis | Delimiter::RightBracket | Delimiter::RightBrace,
                )
                | TokenKind::DoubleQuoteEnd => {
                    frames.pop();
                }
                TokenKind::Whitespace
                | TokenKind::Comment
                | TokenKind::DocumentationComment
                | TokenKind::LineContinuation => continue,
                _ => {}
            }
            previous = Some(token.kind());
        }
        self.position = 0;
        Ok(())
    }

    fn is_record_opener(&self, position: usize, previous: Option<TokenKind>) -> bool {
        if matches!(
            previous,
            Some(
                TokenKind::Operator(Operator::Assign | Operator::Colon | Operator::Comma)
                    | TokenKind::Delimiter(Delimiter::LeftParenthesis | Delimiter::LeftBracket)
                    | TokenKind::Keyword(Keyword::Return | Keyword::Throw)
                    | TokenKind::InterpolationStart
            )
        ) {
            return true;
        }
        let Some(first) = self.next_non_layout_position(position + 1) else {
            return false;
        };
        self.tokens[first].kind() == TokenKind::Identifier
            && self
                .next_non_layout_position(first + 1)
                .is_some_and(|colon| {
                    self.tokens[colon].kind() == TokenKind::Operator(Operator::Colon)
                        && self.tokens.get(colon + 1).is_none_or(|next| {
                            next.kind() != TokenKind::Operator(Operator::Colon)
                                || !self.tokens[colon].is_adjacent_to(next)
                        })
                })
    }

    fn followed_by_delimiter(&self, position: usize, delimiter: Delimiter) -> bool {
        self.next_non_layout_position(position + 1)
            .is_some_and(|next| self.tokens[next].kind() == TokenKind::Delimiter(delimiter))
    }

    fn parse_statement_list(&mut self, closing: Option<Delimiter>) -> ParseResult<Vec<Statement>> {
        self.check_cancelled()?;
        let mut statements = Vec::new();
        let mut documentation = self.skip_separators_with_documentation();
        while !self.is_end() && !self.at_delimiter(closing) {
            self.check_cancelled()?;
            let statement = match self.parse_statement(closing.is_none(), documentation.take()) {
                Ok(statement) => statement,
                Err(ParseError::Invalid(diagnostic)) => {
                    self.diagnostics.push(*diagnostic);
                    self.synchronize(closing);
                    documentation = self.skip_separators_with_documentation();
                    continue;
                }
                Err(error) => return Err(error),
            };
            let backgrounded = matches!(
                statement.kind(),
                StatementKind::Job(JobStatement {
                    background_span: Some(_),
                    ..
                })
            );
            statements.push(statement);
            self.skip_inline();

            if backgrounded {
                documentation = self.skip_separators_with_documentation();
                continue;
            }
            if self.at_delimiter(closing) || self.is_end() {
                break;
            }
            if self.current_kind() == Some(TokenKind::Operator(Operator::Background)) {
                let ParseError::Invalid(diagnostic) =
                    self.invalid_here("background marker can terminate only a job statement")
                else {
                    unreachable!("invalid syntax helper always returns one diagnostic")
                };
                self.diagnostics.push(*diagnostic);
                self.synchronize(closing);
                documentation = self.skip_separators_with_documentation();
                continue;
            }
            if !self.at_statement_separator() {
                let ParseError::Invalid(diagnostic) =
                    self.invalid_here("expected a statement boundary")
                else {
                    unreachable!("invalid syntax helper always returns one diagnostic")
                };
                self.diagnostics.push(*diagnostic);
                self.synchronize(closing);
                documentation = self.skip_separators_with_documentation();
                continue;
            }
            documentation = self.skip_separators_with_documentation();
        }
        Ok(statements)
    }

    fn parse_statement(
        &mut self,
        top_level: bool,
        documentation: Option<DocumentationBlock>,
    ) -> ParseResult<Statement> {
        self.check_cancelled()?;
        self.skip_inline();
        if self.current().is_some_and(|token| {
            token.kind() == TokenKind::Identifier
                && self.source.slice(token.span()).ok() == Some("effects")
        }) {
            let position = self.position;
            self.position += 1;
            self.skip_layout();
            let block = self.at_delimiter(Some(Delimiter::LeftBrace));
            self.position = position;
            if block {
                return Err(
                    self.invalid_here("effects block is allowed only as the first action prologue")
                );
            }
        }
        match self.current_kind() {
            Some(TokenKind::Keyword(Keyword::Import)) if top_level => self.parse_module_import(),
            Some(TokenKind::Keyword(Keyword::Import)) => {
                Err(self.invalid_here("imports are allowed only at module top level"))
            }
            Some(TokenKind::Keyword(Keyword::Let)) => self.parse_declaration(false),
            Some(TokenKind::Keyword(Keyword::Mut)) => self.parse_declaration(true),
            Some(TokenKind::Keyword(Keyword::Export)) => {
                self.parse_export(top_level, documentation)
            }
            Some(TokenKind::Keyword(Keyword::Unset)) => self.parse_unset(),
            Some(TokenKind::Keyword(Keyword::Def)) => self.parse_function(documentation),
            Some(TokenKind::Keyword(Keyword::Action)) => {
                self.parse_action(top_level, documentation)
            }
            Some(TokenKind::Keyword(Keyword::Task)) => self.parse_task(top_level, documentation),
            Some(TokenKind::Keyword(Keyword::Type)) => self.parse_nominal_type(top_level),
            Some(TokenKind::Keyword(Keyword::Enum)) => self.parse_variant_type(top_level),
            Some(TokenKind::Keyword(Keyword::If)) => {
                let node = self.parse_if_node()?;
                let span = node.span();
                Ok(Statement::new(StatementKind::If(node.into_kind()), span))
            }
            Some(TokenKind::Keyword(Keyword::While)) => self.parse_while(),
            Some(TokenKind::Keyword(Keyword::For)) => self.parse_for(),
            Some(TokenKind::Keyword(Keyword::Match)) => self.parse_match(),
            Some(TokenKind::Keyword(Keyword::Try)) => self.parse_try(),
            Some(TokenKind::Keyword(Keyword::Throw)) => self.parse_throw(),
            Some(TokenKind::Keyword(Keyword::Break)) => self.parse_control(ControlTransfer::Break),
            Some(TokenKind::Keyword(Keyword::Continue)) => {
                self.parse_control(ControlTransfer::Continue)
            }
            Some(TokenKind::Keyword(Keyword::Return)) => self.parse_return(),
            Some(TokenKind::Keyword(Keyword::Else)) => {
                Err(self.invalid_here("else requires a preceding if statement"))
            }
            Some(TokenKind::Keyword(Keyword::Catch)) => {
                Err(self.invalid_here("catch requires a preceding try statement"))
            }
            Some(TokenKind::Identifier) if self.name_is_assignment() => self.parse_assignment(),
            Some(TokenKind::Identifier) if self.name_is_indexed_assignment() => {
                self.parse_indexed_assignment()
            }
            Some(_) => self.parse_job_statement(),
            None => Err(self.incomplete_here(IncompleteReason::Expression)),
        }
    }

    fn parse_module_import(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("import keyword is current").span();
        self.skip_inline();
        if self.take_delimiter(Delimiter::LeftBrace).is_some() {
            self.continuation_depth += 1;
            let result = self.parse_module_import_group(start);
            self.continuation_depth -= 1;
            return result;
        }
        let entry = self.parse_module_import_entry()?;
        let span = self.span(start.start(), entry.end());
        Ok(Statement::new(entry.statement_kind(), span))
    }

    fn parse_module_import_group(&mut self, start: Span) -> ParseResult<Statement> {
        self.skip_layout();
        let mut entries = vec![self.parse_module_import_entry()?];
        loop {
            self.skip_layout();
            if let Some(close) = self.take_delimiter(Delimiter::RightBrace) {
                return Ok(Statement::new(
                    StatementKind::ModuleImportGroup(entries),
                    self.span(start.start(), close.span().end()),
                ));
            }
            self.expect_operator(Operator::Comma, "import entries require `,`")?;
            self.skip_layout();
            if let Some(close) = self.take_delimiter(Delimiter::RightBrace) {
                return Ok(Statement::new(
                    StatementKind::ModuleImportGroup(entries),
                    self.span(start.start(), close.span().end()),
                ));
            }
            entries.push(self.parse_module_import_entry()?);
        }
    }

    fn parse_module_import_entry(&mut self) -> ParseResult<crate::ModuleImportEntry> {
        self.check_cancelled()?;
        let source = match self.current_kind() {
            Some(TokenKind::SingleQuoted) => {
                let path = self.take().expect("local import path is current").span();
                if path.len() == 2 {
                    return Err(self.invalid_at(path, "module import path cannot be empty"));
                }
                ModuleImportSource::Local { path }
            }
            Some(TokenKind::Identifier) => {
                let namespace = self.parse_identifier()?;
                let namespace_text = self.source.slice(namespace.span()).ok();
                if !matches!(namespace_text, Some("std" | "project")) {
                    return Err(self.invalid_at(
                        namespace.span(),
                        "opaal module imports require a local path, `std::name`, or `project::name`",
                    ));
                }
                self.expect_operator(Operator::Colon, "qualified module requires `::`")?;
                self.expect_operator(Operator::Colon, "qualified module requires `::`")?;
                let module = self.parse_identifier()?;
                let span = self.span(namespace.span().start(), module.span().end());
                if namespace_text == Some("project") {
                    let module_text = self.source.slice(module.span()).ok();
                    if !matches!(
                        module_text,
                        Some("context" | "tools" | "endpoints" | "secrets" | "targets")
                    ) {
                        return Err(self.invalid_at(
                            module.span(),
                            "project module must be `context`, `tools`, `endpoints`, `secrets`, or `targets`",
                        ));
                    }
                    ModuleImportSource::Project {
                        namespace,
                        module,
                        span,
                    }
                } else {
                    ModuleImportSource::Standard {
                        namespace,
                        module,
                        span,
                    }
                }
            }
            _ => {
                return Err(self.expected(
                    "opaal import requires a local path or qualified standard module",
                    IncompleteReason::Expression,
                ));
            }
        };
        self.skip_inline();
        if self.take_operator(Operator::Colon).is_some() {
            self.expect_operator(Operator::Colon, "member selector requires `::`")?;
            self.skip_inline();
            let open =
                self.expect_delimiter(Delimiter::LeftBrace, "member selector requires `{`")?;
            self.continuation_depth += 1;
            let result = self.parse_module_members(source, open.span());
            self.continuation_depth -= 1;
            return result;
        }
        let alias = if self.current().is_some_and(|token| {
            token.kind() == TokenKind::Identifier
                && self.source.slice(token.span()).ok() == Some("as")
        }) {
            self.take();
            self.skip_inline();
            self.parse_identifier()?
        } else {
            match source {
                ModuleImportSource::Standard { module, .. }
                | ModuleImportSource::Project { module, .. } => module,
                ModuleImportSource::Local { path } => {
                    let literal = self.source.slice(path).expect("parsed local path");
                    let component = literal[1..literal.len() - 1].rsplit('/').next().unwrap();
                    let stem = component.strip_suffix(".opaal").unwrap_or(component);
                    let start = path.end() - 1 - component.len();
                    let span = self.span(start, start + stem.len());
                    if !crate::lexer::is_identifier(stem) {
                        return Err(self.invalid_at(
                            span,
                            "local module name requires an explicit `as alias`",
                        ));
                    }
                    Identifier::new(span)
                }
            }
        };
        Ok(crate::ModuleImportEntry::Alias(ModuleAliasImport {
            source,
            alias,
        }))
    }

    fn parse_module_members(
        &mut self,
        source: ModuleImportSource,
        open: Span,
    ) -> ParseResult<crate::ModuleImportEntry> {
        self.skip_layout();
        let mut members = Vec::new();
        loop {
            self.check_cancelled()?;
            let member = self.parse_identifier()?;
            self.skip_layout();
            let local = if self.current().is_some_and(|token| {
                token.kind() == TokenKind::Identifier
                    && self.source.slice(token.span()).ok() == Some("as")
            }) {
                self.take();
                self.skip_layout();
                self.parse_identifier()?
            } else {
                member
            };
            let span = self.span(member.span().start(), local.span().end());
            members.push(crate::ModuleMemberSelector {
                member,
                local,
                span,
            });
            self.skip_layout();
            if let Some(close) = self.take_delimiter(Delimiter::RightBrace) {
                return Ok(crate::ModuleImportEntry::Members(
                    crate::ModuleMemberImport {
                        source,
                        members,
                        span: self.span(open.start(), close.span().end()),
                    },
                ));
            }
            self.expect_operator(Operator::Comma, "member selectors require `,`")?;
            self.skip_layout();
            if let Some(close) = self.take_delimiter(Delimiter::RightBrace) {
                return Ok(crate::ModuleImportEntry::Members(
                    crate::ModuleMemberImport {
                        source,
                        members,
                        span: self.span(open.start(), close.span().end()),
                    },
                ));
            }
        }
    }

    fn parse_nominal_type(&mut self, top_level: bool) -> ParseResult<Statement> {
        if !top_level {
            return Err(self.invalid_here("nominal types are allowed only at module top level"));
        }
        let start = self.take().expect("type keyword is current").span();
        self.skip_inline();
        let name = self.parse_identifier()?;
        let type_parameters = self.parse_type_parameters()?;
        self.skip_inline();
        self.expect_operator(Operator::Assign, "type declaration requires `=`")?;
        self.skip_layout();
        self.expect_delimiter(
            Delimiter::LeftBrace,
            "nominal record declaration requires `{`",
        )?;
        self.skip_layout();
        let mut fields = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBrace)) {
            let field_name = self.parse_identifier()?;
            let field_start = field_name.span().start();
            self.skip_inline();
            self.expect_operator(Operator::Colon, "nominal field requires `:`")?;
            self.skip_inline();
            let value_type = self.parse_type_reference()?;
            let field_span = self.span(field_start, value_type.span.end());
            fields.push(NominalTypeField {
                name: field_name,
                value_type,
                span: field_span,
            });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
        }
        let close = self.expect_delimiter(
            Delimiter::RightBrace,
            "nominal record declaration is not closed",
        )?;
        let span = self.span(start.start(), close.span().end());
        Ok(Statement::new(
            StatementKind::NominalType(NominalTypeDeclaration {
                name,
                type_parameters,
                fields,
            }),
            span,
        ))
    }

    fn parse_variant_type(&mut self, top_level: bool) -> ParseResult<Statement> {
        if !top_level {
            return Err(self.invalid_here("variant types are allowed only at module top level"));
        }
        let start = self.take().expect("enum keyword is current").span();
        self.skip_inline();
        let name = self.parse_identifier()?;
        let type_parameters = self.parse_type_parameters()?;
        self.skip_layout();
        self.expect_delimiter(Delimiter::LeftBrace, "variant declaration requires `{`")?;
        self.skip_layout();
        let mut variants = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBrace)) {
            let variant_name = self.parse_identifier()?;
            let variant_start = variant_name.span().start();
            self.skip_inline();
            let mut payload = Vec::new();
            let mut end = variant_name.span().end();
            if self.take_delimiter(Delimiter::LeftParenthesis).is_some() {
                self.skip_layout();
                while !self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                    payload.push(self.parse_type_reference()?);
                    self.skip_layout();
                    if self.take_operator(Operator::Comma).is_none() {
                        break;
                    }
                    self.skip_layout();
                }
                let close = self.expect_delimiter(
                    Delimiter::RightParenthesis,
                    "variant payload is not closed",
                )?;
                end = close.span().end();
            }
            variants.push(VariantDeclaration {
                name: variant_name,
                payload,
                span: self.span(variant_start, end),
            });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
        }
        if variants.is_empty() {
            return Err(self.invalid_here("variant declaration cannot be empty"));
        }
        let close =
            self.expect_delimiter(Delimiter::RightBrace, "variant declaration is not closed")?;
        Ok(Statement::new(
            StatementKind::VariantType(VariantTypeDeclaration {
                name,
                type_parameters,
                variants,
            }),
            self.span(start.start(), close.span().end()),
        ))
    }

    fn parse_declaration(&mut self, mutable: bool) -> ParseResult<Statement> {
        let start = self.take().expect("declaration starts on a keyword").span();
        self.skip_inline();
        let pattern = self.parse_pattern()?;
        let name = self.pattern_primary_binding(&pattern).ok_or_else(|| {
            self.invalid_at(
                self.pattern_span(&pattern),
                "declaration pattern must bind a name",
            )
        })?;
        self.skip_inline();
        let type_annotation = if self.take_operator(Operator::Colon).is_some() {
            self.skip_inline();
            Some(self.parse_type_reference()?)
        } else {
            None
        };
        self.skip_inline();
        self.expect_operator(Operator::Assign, "declaration requires `=`")?;
        self.skip_layout();
        let value = self.parse_expression()?;
        let span = self.span(start.start(), value.span().end());
        Ok(Statement::new(
            StatementKind::Declaration(Declaration {
                mutable,
                pattern,
                name,
                type_annotation,
                value,
            }),
            span,
        ))
    }

    fn parse_assignment(&mut self) -> ParseResult<Statement> {
        let target = self.parse_name_reference()?;
        let start = target.span;
        self.skip_inline();
        let token = self.take().expect("assignment lookahead found an operator");
        let operator = match token.kind() {
            TokenKind::Operator(Operator::Assign) => None,
            TokenKind::Operator(Operator::AddAssign) => Some(BinaryOperator::Add),
            TokenKind::Operator(Operator::SubtractAssign) => Some(BinaryOperator::Subtract),
            TokenKind::Operator(Operator::MultiplyAssign) => Some(BinaryOperator::Multiply),
            TokenKind::Operator(Operator::DivideAssign) => Some(BinaryOperator::Divide),
            TokenKind::Operator(Operator::RemainderAssign) => Some(BinaryOperator::Remainder),
            _ => unreachable!("assignment lookahead found an operator"),
        };
        self.skip_layout();
        let value = self.parse_expression()?;
        let value = if let Some(operator) = operator {
            self.binary(
                Expression::new(ExpressionKind::Name(target), target.span),
                operator,
                token.span(),
                value,
            )
        } else {
            value
        };
        let span = self.span(start.start(), value.span().end());
        Ok(Statement::new(
            StatementKind::Assignment(Assignment { target, value }),
            span,
        ))
    }

    fn parse_indexed_assignment(&mut self) -> ParseResult<Statement> {
        let target = self.parse_name_reference()?;
        self.skip_inline();
        let open = self.expect_delimiter(Delimiter::LeftBracket, "index requires `[` ")?;
        self.continuation_depth += 1;
        self.skip_layout();
        let index = self.parse_expression()?;
        self.skip_layout();
        if let Some(separator) = self.take_operator(Operator::Colon) {
            return Err(self.invalid_at(separator.span(), "a slice cannot be assigned to"));
        }
        let close = self.expect_delimiter(Delimiter::RightBracket, "index is not closed")?;
        self.continuation_depth -= 1;
        self.skip_inline();
        let operator = self.expect_operator(Operator::Assign, "indexed assignment requires `=`")?;
        self.skip_layout();
        let value = self.parse_expression()?;
        let span = self.span(target.span.start(), value.span().end());
        Ok(Statement::new(
            StatementKind::IndexedAssignment(IndexedAssignment {
                target,
                index,
                brackets: self.span(open.span().start(), close.span().end()),
                operator: operator.span(),
                value,
            }),
            span,
        ))
    }

    fn parse_export(
        &mut self,
        top_level: bool,
        documentation: Option<DocumentationBlock>,
    ) -> ParseResult<Statement> {
        let start = self.take().expect("export keyword is current").span();
        self.skip_inline();
        if matches!(
            self.current_kind(),
            Some(TokenKind::Keyword(
                Keyword::Def
                    | Keyword::Let
                    | Keyword::Mut
                    | Keyword::Action
                    | Keyword::Type
                    | Keyword::Enum
            ))
        ) {
            if !top_level {
                return Err(
                    self.invalid_here("module exports are allowed only at module top level")
                );
            }
            let declaration = self.parse_statement(top_level, documentation)?;
            self.inline_exports
                .push((declaration.span().start(), start));
            return Ok(declaration);
        }
        if self.at_delimiter(Some(Delimiter::LeftBrace)) {
            if !top_level {
                return Err(
                    self.invalid_here("module exports are allowed only at module top level")
                );
            }
            let (names, close) =
                self.parse_module_name_list("module export list cannot be empty")?;
            let span = self.span(start.start(), close.span().end());
            return Ok(Statement::new(
                StatementKind::ModuleExport(ModuleExportStatement { names }),
                span,
            ));
        }
        let name = self.parse_identifier()?;
        self.skip_inline();
        self.expect_operator(Operator::Assign, "export requires `=`")?;
        self.skip_layout();
        let value = self.parse_expression()?;
        let span = self.span(start.start(), value.span().end());
        Ok(Statement::new(
            StatementKind::Environment(EnvironmentStatement::Export { name, value }),
            span,
        ))
    }

    fn parse_module_name_list(
        &mut self,
        empty_message: &str,
    ) -> ParseResult<(Vec<crate::ModuleExportSelector>, Token)> {
        self.expect_delimiter(Delimiter::LeftBrace, "module name list requires `{`")?;
        self.skip_layout();
        if self.at_delimiter(Some(Delimiter::RightBrace)) {
            return Err(self.invalid_here(empty_message));
        }
        let mut names = Vec::new();
        loop {
            let name = self.parse_identifier()?;
            while self.current_kind() == Some(TokenKind::Whitespace) {
                if (self.is_cancelled)() {
                    break;
                }
                self.position += 1;
            }
            names.push(if let Some(star) = self.take_operator(Operator::Star) {
                crate::ModuleExportSelector::Prefix {
                    prefix: name,
                    marker: star.span(),
                }
            } else {
                crate::ModuleExportSelector::Name(name)
            });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
            if self.at_delimiter(Some(Delimiter::RightBrace)) {
                break;
            }
        }
        let close =
            self.expect_delimiter(Delimiter::RightBrace, "module name list is not closed")?;
        Ok((names, close))
    }

    fn parse_unset(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("unset keyword is current").span();
        self.skip_inline();
        let name = self.parse_identifier()?;
        let span = self.span(start.start(), name.span().end());
        Ok(Statement::new(
            StatementKind::Environment(EnvironmentStatement::Unset { name }),
            span,
        ))
    }

    fn parse_function(
        &mut self,
        documentation: Option<DocumentationBlock>,
    ) -> ParseResult<Statement> {
        let start = self.take().expect("def keyword is current").span();
        self.skip_inline();
        let name = self.parse_identifier()?;
        let type_parameters = self.parse_type_parameters()?;
        self.skip_inline();
        self.expect_delimiter(Delimiter::LeftParenthesis, "function requires parameters")?;
        let parameters = self.parse_parameters(Delimiter::RightParenthesis)?;
        self.expect_delimiter(
            Delimiter::RightParenthesis,
            "function parameters are not closed",
        )?;
        self.skip_inline();
        let return_type = if self.take_operator(Operator::Arrow).is_some() {
            self.skip_layout();
            Some(self.parse_type_reference()?)
        } else {
            None
        };
        self.skip_layout();
        let body = self.parse_block()?;
        let span = self.span(start.start(), body.span.end());
        Ok(Statement::new(
            StatementKind::Function(FunctionDefinition {
                documentation,
                name,
                type_parameters,
                parameters,
                return_type,
                body,
            }),
            span,
        ))
    }

    fn parse_action(
        &mut self,
        top_level: bool,
        documentation: Option<DocumentationBlock>,
    ) -> ParseResult<Statement> {
        if !top_level {
            return Err(self.invalid_here("actions are allowed only at module top level"));
        }
        let start = self.take().expect("action keyword is current").span();
        self.skip_inline();
        let name = self.parse_identifier()?;
        let type_parameters = self.parse_type_parameters()?;
        self.skip_inline();
        self.expect_delimiter(Delimiter::LeftParenthesis, "action requires parameters")?;
        let parameters = self.parse_parameters(Delimiter::RightParenthesis)?;
        self.expect_delimiter(
            Delimiter::RightParenthesis,
            "action parameters are not closed",
        )?;
        self.skip_inline();
        self.expect_operator(Operator::Arrow, "action requires an explicit result type")?;
        self.skip_layout();
        let return_type = self.parse_type_reference()?;
        self.skip_layout();
        let open = self.expect_delimiter(
            Delimiter::LeftBrace,
            "action requires `{` before its `effects {}` prologue; move effects inside the action block",
        )?;
        self.skip_layout();
        let effects_keyword = self.expect_contextual_identifier(
            "effects",
            "action requires a first `effects {}` prologue",
        )?;
        self.skip_layout();
        let (effects, effects_block_span) = self.parse_effect_block()?;
        let effects_span = self.span(effects_keyword.span().start(), effects_block_span.end());
        let statements = self.parse_statement_list(Some(Delimiter::RightBrace))?;
        let close = self.expect_delimiter(Delimiter::RightBrace, "action block is not closed")?;
        let body = Block {
            statements,
            span: self.span(open.span().start(), close.span().end()),
        };
        let span = self.span(start.start(), body.span.end());
        Ok(Statement::new(
            StatementKind::Action(ActionDefinition {
                documentation,
                name,
                type_parameters,
                parameters,
                return_type,
                effects,
                effects_span,
                body,
            }),
            span,
        ))
    }

    fn parse_effect_block(&mut self) -> ParseResult<(Vec<EffectRequest>, Span)> {
        let left = self.expect_delimiter(Delimiter::LeftBrace, "effects block requires `{`")?;
        self.skip_layout();
        let mut requests = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBrace)) {
            let family = self.parse_identifier()?;
            let start = family.span().start();
            self.expect_operator(Operator::Dot, "capability requires `family.operation`")?;
            let operation = self.parse_identifier()?;
            let capability_span = self.span(start, operation.span().end());
            let mut end = capability_span.end();
            self.skip_inline();
            let mut arguments = Vec::new();
            if self.take_delimiter(Delimiter::LeftParenthesis).is_some() {
                self.skip_layout();
                while !self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                    let argument = match self.current_kind() {
                        Some(TokenKind::Identifier) => {
                            StaticEffectArgument::Qualified(self.parse_qualified_name()?)
                        }
                        Some(TokenKind::Keyword(
                            Keyword::Null | Keyword::True | Keyword::False,
                        ))
                        | Some(TokenKind::Number(_))
                        | Some(TokenKind::SingleQuoted)
                        | Some(TokenKind::DoubleQuoteStart) => {
                            StaticEffectArgument::Literal(self.parse_literal(false)?)
                        }
                        _ => {
                            return Err(self.invalid_here(
                                "effect arguments must be literals or qualified project identities",
                            ));
                        }
                    };
                    arguments.push(argument);
                    self.skip_layout();
                    if self.take_operator(Operator::Comma).is_none() {
                        break;
                    }
                    self.skip_layout();
                }
                end = self
                    .expect_delimiter(
                        Delimiter::RightParenthesis,
                        "effect arguments are not closed",
                    )?
                    .span()
                    .end();
                self.skip_inline();
            }
            requests.push(EffectRequest {
                capability: CapabilityName {
                    family,
                    operation,
                    span: capability_span,
                },
                arguments,
                span: self.span(start, end),
            });
            self.skip_layout();
            if self.at_delimiter(Some(Delimiter::RightBrace)) {
                break;
            }
            self.expect_operator(
                Operator::Comma,
                "effect requests require `,` instead of `;`",
            )?;
            self.skip_layout();
        }
        let right = self.expect_delimiter(Delimiter::RightBrace, "effects block is not closed")?;
        Ok((requests, self.span(left.span().start(), right.span().end())))
    }

    fn parse_task(
        &mut self,
        top_level: bool,
        documentation: Option<DocumentationBlock>,
    ) -> ParseResult<Statement> {
        if !top_level {
            return Err(self.invalid_here("tasks are allowed only at module top level"));
        }
        let start = self.take().expect("task keyword is current").span();
        self.skip_inline();
        let name = self.parse_identifier()?;
        self.skip_inline();
        self.expect_operator(Operator::Assign, "task requires `=`")?;
        self.skip_layout();
        let action = self.parse_qualified_name()?;
        let span = self.span(start.start(), action.span.end());
        Ok(Statement::new(
            StatementKind::Task(TaskDefinition {
                documentation,
                name,
                action,
            }),
            span,
        ))
    }

    fn parse_try(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("try keyword is current").span();
        self.skip_inline();
        let try_block = self.parse_block()?;
        self.skip_inline();
        self.expect_keyword(Keyword::Catch, "try statement requires `catch`")?;
        self.skip_inline();
        let catch_binding = self.parse_identifier()?;
        self.skip_inline();
        let catch_block = self.parse_block()?;
        let span = self.span(start.start(), catch_block.span.end());
        Ok(Statement::new(
            StatementKind::Try(TryStatement {
                try_block,
                catch_binding,
                catch_block,
            }),
            span,
        ))
    }

    fn parse_throw(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("throw keyword is current").span();
        self.skip_layout();
        let expression = self.parse_expression()?;
        let span = self.span(start.start(), expression.span().end());
        Ok(Statement::new(StatementKind::Throw(expression), span))
    }

    fn parse_if_node(&mut self) -> ParseResult<AstNode<IfStatement>> {
        let mut arms = Vec::new();
        let mut else_branch = loop {
            let start = self.take().expect("if keyword is current").span();
            self.skip_inline();
            let before = self.completed_bounded_expressions;
            let condition = self.parse_control_condition()?;
            self.skip_inline();
            let then_block = self.parse_block()?;
            self.skip_inline();
            let has_else = self.take_keyword(Keyword::Else).is_some();
            self.skip_inline();
            let next_if = has_else && self.at_keyword(Keyword::If);
            let fallback = if has_else && !next_if {
                Some(self.parse_block()?)
            } else {
                None
            };
            arms.push((start, condition, then_block));
            if self.completed_bounded_expressions > before
                && let Some((excess, _, _)) = arms.get(MAX_COMPREHENSION_DEPTH + 1)
            {
                let kind = self
                    .last_bounded_expression
                    .expect("a bounded expression completed");
                return Err(self.invalid_at(*excess, kind.depth_error()));
            }
            if !next_if {
                break fallback.map(ElseBranch::Block);
            }
        };
        while let Some((start, condition, then_block)) = arms.pop() {
            let end = else_branch
                .as_ref()
                .map_or(then_block.span.end(), |branch| match branch {
                    ElseBranch::Block(block) => block.span.end(),
                    ElseBranch::If(nested) => nested.span().end(),
                });
            let node = AstNode::new(
                IfStatement {
                    condition,
                    then_block,
                    else_branch,
                },
                self.span(start.start(), end),
            );
            if arms.is_empty() {
                return Ok(node);
            }
            else_branch = Some(ElseBranch::If(Box::new(node)));
        }
        unreachable!("an if statement starts with an arm")
    }

    fn parse_if_expression(&mut self) -> ParseResult<Expression> {
        if self.if_expression_spans.len() == MAX_IF_EXPRESSION_DEPTH {
            return Err(self.invalid_here(IF_EXPRESSION_DEPTH_ERROR));
        }
        if self.active_bounded_expression.is_some() {
            self.check_bounded_path(self.position, self.position)?;
        }
        self.if_expression_spans.push(self.current_span()?);
        let result = self.parse_if_expression_arms();
        self.if_expression_spans.pop();
        result
    }

    fn parse_if_expression_arms(&mut self) -> ParseResult<Expression> {
        let start = self.current().expect("if keyword is current").span();
        let mut arms = Vec::new();
        loop {
            self.check_cancelled()?;
            self.take().expect("if keyword is current");
            self.skip_inline();
            let previous = self
                .if_expression_header_depth
                .replace(self.continuation_depth);
            let condition = self.parse_control_condition();
            self.if_expression_header_depth = previous;
            let condition = condition?;
            self.skip_inline();
            let (value, open, close) = self.parse_braced_value(
                "if expression arm requires `{`",
                "if expression arm requires exactly one expression",
            )?;
            arms.push(IfExpressionArm { condition, value });
            self.skip_layout();
            if self.is_end() {
                return Err(self.incomplete_at(IncompleteReason::IfExpressionElse, close));
            }
            let next_else = self
                .expect_keyword(Keyword::Else, IncompleteReason::IfExpressionElse.message())?
                .span();
            if let Some(spans) = &mut self.format_spans {
                spans.if_arms.push(IfArmSpans {
                    conditional: start,
                    open,
                    close,
                    next_else: Some(next_else),
                });
            }
            self.skip_inline();
            if !self.at_keyword(Keyword::If) {
                break;
            }
        }
        let (fallback, open, close) = self.parse_braced_value(
            "if expression arm requires `{`",
            "if expression arm requires exactly one expression",
        )?;
        if let Some(spans) = &mut self.format_spans {
            spans.if_arms.push(IfArmSpans {
                conditional: start,
                open,
                close,
                next_else: None,
            });
        }
        Ok(Expression::new(
            ExpressionKind::If(Box::new(IfExpression { arms, fallback })),
            self.span(start.start(), close.end()),
        ))
    }

    fn parse_braced_value(
        &mut self,
        missing_open: &str,
        missing_close: &str,
    ) -> ParseResult<(Expression, Span, Span)> {
        if self.probing_projection && self.at_delimiter(Some(Delimiter::LeftBrace)) {
            let (open, close) = self.skip_probe_payload()?;
            return Ok((self.probe_placeholder(open), open, close));
        }
        let open = self.expect_delimiter(Delimiter::LeftBrace, missing_open)?;
        let previous = self.continuation_depth;
        self.continuation_depth += 1;
        self.skip_layout();
        let value = self.parse_expression();
        self.continuation_depth = previous;
        let value = value?;
        self.skip_layout();
        let close = self.expect_delimiter(Delimiter::RightBrace, missing_close)?;
        Ok((value, open.span(), close.span()))
    }

    fn parse_while(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("while keyword is current").span();
        self.skip_inline();
        let condition = self.parse_control_condition()?;
        self.skip_inline();
        let body = self.parse_block()?;
        let span = self.span(start.start(), body.span.end());
        Ok(Statement::new(
            StatementKind::While(WhileStatement { condition, body }),
            span,
        ))
    }

    fn parse_for(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("for keyword is current").span();
        self.skip_inline();
        let (index, binding) = self.parse_for_binders()?;
        self.skip_inline();
        self.expect_keyword(Keyword::In, "for binding requires `in`")?;
        self.skip_layout();
        let previous = self.loop_header_depth;
        self.loop_header_depth = (index.is_some() || matches!(binding, Pattern::Tuple(_)))
            .then_some(self.continuation_depth);
        let iterable = self.parse_block_header_expression();
        self.loop_header_depth = previous;
        let iterable = iterable?;
        self.skip_inline();
        let body = self.parse_block()?;
        let span = self.span(start.start(), body.span.end());
        Ok(Statement::new(
            StatementKind::For(ForStatement {
                index,
                binding,
                iterable,
                body,
            }),
            span,
        ))
    }

    fn parse_for_binders(&mut self) -> ParseResult<(Option<Identifier>, Pattern)> {
        Ok(if self.at_delimiter(Some(Delimiter::LeftParenthesis)) {
            (None, self.parse_loop_pattern()?)
        } else {
            let first = self.parse_identifier()?;
            if !matches!(
                self.active_bounded_expression,
                Some(BoundedExpression::Comprehension)
            ) {
                self.skip_inline();
            } else {
                self.skip_layout();
            }
            if let Some(comma) = self.take_operator(Operator::Comma) {
                if let Some(spans) = &mut self.format_spans {
                    spans.spaced_commas.push(comma.span());
                }
                self.skip_layout();
                let item = if self.at_delimiter(Some(Delimiter::LeftParenthesis)) {
                    self.parse_loop_pattern()?
                } else {
                    Pattern::Binding(self.parse_identifier()?)
                };
                (Some(first), item)
            } else {
                (None, Pattern::Binding(first))
            }
        })
    }

    fn parse_loop_pattern(&mut self) -> ParseResult<Pattern> {
        if self.at_delimiter(Some(Delimiter::LeftParenthesis)) {
            if self.loop_pattern_depth == MAX_TUPLE_DEPTH {
                return Err(self.invalid_here(TUPLE_DEPTH_ERROR));
            }
            self.loop_pattern_depth += 1;
            let pattern = self.parse_tuple(Self::parse_loop_pattern);
            self.loop_pattern_depth -= 1;
            return pattern.map(Pattern::Tuple);
        }
        let name = self.parse_identifier()?;
        Ok(if self.source.slice(name.span()).ok() == Some("_") {
            Pattern::Wildcard(name.span())
        } else {
            Pattern::Binding(name)
        })
    }

    fn parse_match(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("match keyword is current").span();
        self.skip_inline();
        let value = self.parse_block_header_expression()?;
        self.skip_inline();
        self.expect_delimiter(Delimiter::LeftBrace, "match requires an arm block")?;
        self.skip_separators();
        let mut arms = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBrace)) {
            match self.parse_match_arm() {
                Ok(arm) => arms.push(arm),
                Err(ParseError::Invalid(diagnostic)) => {
                    self.diagnostics.push(*diagnostic);
                    self.synchronize(Some(Delimiter::RightBrace));
                    self.skip_separators();
                    continue;
                }
                Err(error) => return Err(error),
            }
            self.skip_inline();
            if self.at_delimiter(Some(Delimiter::RightBrace)) {
                break;
            }
            if !self.at_statement_separator() {
                let ParseError::Invalid(diagnostic) =
                    self.invalid_here("match arms require a separator")
                else {
                    unreachable!("invalid syntax helper always returns one diagnostic")
                };
                self.diagnostics.push(*diagnostic);
                self.synchronize(Some(Delimiter::RightBrace));
                self.skip_separators();
                continue;
            }
            self.skip_separators();
        }
        let close = self.expect_delimiter(Delimiter::RightBrace, "match block is not closed")?;
        let span = self.span(start.start(), close.span().end());
        Ok(Statement::new(
            StatementKind::Match(MatchStatement { value, arms }),
            span,
        ))
    }

    fn parse_match_arm(&mut self) -> ParseResult<MatchArm> {
        let start = self.current_span()?;
        let (pattern, guard, _) = self.parse_match_arm_header()?;
        let body = self.parse_block()?;
        Ok(MatchArm {
            pattern,
            guard,
            span: self.span(start.start(), body.span.end()),
            body,
        })
    }

    fn parse_match_arm_header(&mut self) -> ParseResult<(Pattern, Option<Expression>, Span)> {
        let pattern = self.parse_pattern()?;
        self.skip_inline();
        let guard = if self.take_keyword(Keyword::If).is_some() {
            self.skip_inline();
            Some(self.parse_expression()?)
        } else {
            None
        };
        self.skip_inline();
        let arrow = self.expect_operator(Operator::MatchArrow, "match arm requires `=>`")?;
        self.skip_layout();
        Ok((pattern, guard, arrow.span()))
    }

    fn parse_match_expression(&mut self) -> ParseResult<Expression> {
        let start = self.current_span()?;
        if !self.probing_projection {
            self.saw_match_expression = true;
        }
        let inherited = self
            .active_bounded_expression
            .replace(BoundedExpression::Match);
        let result = self.parse_match_expression_contents(start);
        self.active_bounded_expression = inherited;
        if result.is_ok() && !self.probing_projection {
            self.completed_bounded_expressions += 1;
            self.last_bounded_expression = Some(BoundedExpression::Match);
        }
        result
    }

    fn parse_match_expression_contents(&mut self, start: Span) -> ParseResult<Expression> {
        self.check_bounded_path(self.position, self.position)?;
        self.match_expression_spans.push(start);
        let result = self.parse_match_subject_and_arms(start);
        self.match_expression_spans.pop();
        result
    }

    fn parse_match_subject_and_arms(&mut self, start: Span) -> ParseResult<Expression> {
        self.take();
        self.skip_inline();
        let header_depth = self.continuation_depth;
        let previous_header = self.match_expression_header_depth.replace(header_depth);
        let subject = self.parse_block_header_expression();
        self.match_expression_header_depth = previous_header;
        self.continuation_depth = header_depth;
        if !self.probing_projection
            && let Some(completion) = &mut self.match_completion
        {
            let end = self
                .tokens
                .get(self.position)
                .map_or(self.source.len(), |token| token.span().start());
            completion.visit(start.end(), end, true);
        }
        let subject = subject?;
        self.skip_inline();
        if self.probing_projection && self.at_delimiter(Some(Delimiter::LeftBrace)) {
            let (_, close) = self.skip_probe_payload()?;
            return Ok(self.probe_placeholder(self.span(start.start(), close.end())));
        }
        let open_position = self.position;
        let open = self.expect_delimiter(
            Delimiter::LeftBrace,
            "match expression requires an arm list",
        )?;
        if let Some(completion) = &mut self.match_completion {
            let close = self.delimiter_ends[open_position];
            let end = if close > open_position {
                self.tokens[close].span().start()
            } else {
                self.source.len()
            };
            completion.visit(open.span().end(), end, true);
        }
        let preceding_depth = self.continuation_depth;
        self.continuation_depth += 1;
        let previous_arm_depth = self.match_arm_depth.replace(self.continuation_depth);
        let arms = self.parse_match_expression_arms(open.span());
        self.match_arm_depth = previous_arm_depth;
        self.continuation_depth = preceding_depth;
        let (arms, close) = arms?;
        if let Some(spans) = &mut self.format_spans {
            spans.match_lists.push((start, open.span(), close));
        }
        Ok(Expression::new(
            ExpressionKind::Match(Box::new(MatchExpression { subject, arms })),
            self.span(start.start(), close.end()),
        ))
    }

    fn parse_match_expression_arms(
        &mut self,
        list_open: Span,
    ) -> ParseResult<(Vec<MatchExpressionArm>, Span)> {
        self.skip_separators();
        if self.at_delimiter(Some(Delimiter::RightBrace)) {
            let error = self.invalid_here("match expression requires at least one arm");
            self.record_match_arm_error(error)?;
        }
        let mut arms = Vec::new();
        loop {
            self.check_cancelled()?;
            if let Some(close) = self.take_delimiter(Delimiter::RightBrace) {
                return Ok((arms, close.span()));
            }
            let arm_start = self.position;
            let arm_depth = self.continuation_depth;
            let arm = self.parse_match_expression_arm(list_open);
            self.continuation_depth = arm_depth;
            match arm {
                Ok(arm) => arms.push(arm),
                Err(error) => {
                    self.record_match_arm_error(error)?;
                    self.recover_match_expression_arm(arm_start)?;
                    self.skip_separators();
                    continue;
                }
            }
            self.skip_inline();
            if self.at_delimiter(Some(Delimiter::RightBrace)) {
                continue;
            }
            if !self.at_statement_separator() {
                let error =
                    self.expected("match arms require a separator", IncompleteReason::Brace);
                self.record_match_arm_error(error)?;
                self.recover_match_expression_arm(self.position)?;
            }
            self.skip_separators();
        }
    }

    fn parse_match_expression_arm(&mut self, list_open: Span) -> ParseResult<MatchExpressionArm> {
        let header = self.current_span()?;
        let (pattern, guard, arrow) = self.parse_match_arm_header()?;
        let (value, open, close) = self.parse_braced_value(
            "match expression arm requires `{`",
            "match expression arm requires exactly one expression",
        )?;
        if let Some(spans) = &mut self.format_spans {
            spans.match_arms.push(MatchArmSpans {
                list_open,
                header,
                arrow,
                open,
                close,
            });
        }
        Ok(MatchExpressionArm {
            pattern,
            guard,
            value,
            span: self.span(header.start(), close.end()),
        })
    }

    fn record_match_arm_error(&mut self, error: ParseError) -> ParseResult<()> {
        match error {
            ParseError::Invalid(diagnostic) => {
                self.invalid_match_arm = true;
                self.diagnostics.push(*diagnostic);
                Ok(())
            }
            error => Err(error),
        }
    }

    fn recover_match_expression_arm(&mut self, start: usize) -> ParseResult<()> {
        // Start at the arm's opener so an error inside a balanced operand
        // cannot turn the operand's newlines into arm separators.
        let failed = self.position;
        self.position = start;
        while let Some(kind) = self.current_kind() {
            self.check_cancelled()?;
            if self.position >= failed {
                if self.at_statement_separator() || self.at_delimiter(Some(Delimiter::RightBrace)) {
                    break;
                }
                if matches!(
                    kind,
                    TokenKind::Delimiter(Delimiter::RightBracket | Delimiter::RightParenthesis)
                ) {
                    return Err(ParseError::InvalidMany(std::mem::take(
                        &mut self.diagnostics,
                    )));
                }
            }
            let close = self.delimiter_ends[self.position];
            self.position = self.position.max(close) + 1;
        }
        Ok(())
    }

    fn parse_pattern(&mut self) -> ParseResult<Pattern> {
        match self.current_kind() {
            Some(TokenKind::Identifier) => {
                let name = self.parse_qualified_name()?;
                self.skip_inline();
                if name.segments.len() == 1
                    && self.source.slice(name.segments[0].span()).ok() == Some("_")
                {
                    return Ok(Pattern::Wildcard(name.span));
                }
                if self.at_delimiter(Some(Delimiter::LeftBrace)) {
                    self.enter_payload(Some(Delimiter::RightBrace))?;
                    let start = name.span.start();
                    self.take();
                    self.skip_layout();
                    let mut fields = Vec::new();
                    while !self.at_delimiter(Some(Delimiter::RightBrace)) {
                        self.check_cancelled()?;
                        let field = self.parse_identifier()?;
                        let field_start = field.span().start();
                        self.skip_inline();
                        let pattern = if self.at_shorthand_end() {
                            if self.source.slice(field.span()).ok() == Some("_") {
                                Pattern::Wildcard(field.span())
                            } else {
                                Pattern::Binding(field)
                            }
                        } else {
                            self.expect_operator(
                                Operator::Colon,
                                "record pattern field requires `:`",
                            )?;
                            self.skip_layout();
                            self.parse_pattern()?
                        };
                        let span = self.span(field_start, self.pattern_span(&pattern).end());
                        fields.push(PatternField {
                            name: field,
                            pattern,
                            span,
                        });
                        self.skip_layout();
                        if self.take_operator(Operator::Comma).is_none() {
                            break;
                        }
                        self.skip_layout();
                    }
                    let close = self
                        .expect_delimiter(Delimiter::RightBrace, "record pattern is not closed")?;
                    return Ok(Pattern::NominalRecord(NominalRecordPattern {
                        name,
                        fields,
                        span: self.span(start, close.span().end()),
                    }));
                }
                if self.at_delimiter(Some(Delimiter::LeftParenthesis)) {
                    self.enter_payload(Some(Delimiter::RightParenthesis))?;
                    let start = name.span.start();
                    self.take();
                    self.skip_layout();
                    let mut payload = Vec::new();
                    while !self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                        payload.push(self.parse_pattern()?);
                        self.skip_layout();
                        if self.take_operator(Operator::Comma).is_none() {
                            break;
                        }
                        self.skip_layout();
                    }
                    let close = self.expect_delimiter(
                        Delimiter::RightParenthesis,
                        "variant pattern is not closed",
                    )?;
                    return Ok(Pattern::Variant(VariantPattern {
                        constructor: name,
                        payload,
                        span: self.span(start, close.span().end()),
                    }));
                }
                if name.segments.len() > 1 {
                    return Ok(Pattern::Variant(VariantPattern {
                        span: name.span,
                        constructor: name,
                        payload: Vec::new(),
                    }));
                }
                Ok(Pattern::Binding(name.segments[0]))
            }
            Some(TokenKind::Delimiter(Delimiter::LeftBracket)) => self.parse_list_pattern(),
            Some(TokenKind::Delimiter(Delimiter::LeftParenthesis)) => {
                self.parse_tuple(Self::parse_pattern).map(Pattern::Tuple)
            }
            Some(TokenKind::Keyword(Keyword::Null | Keyword::True | Keyword::False))
            | Some(TokenKind::Number(_))
            | Some(TokenKind::SingleQuoted)
            | Some(TokenKind::DoubleQuoteStart) => Ok(Pattern::Literal(self.parse_literal(false)?)),
            Some(_) => Err(self.invalid_here("expected a match pattern")),
            None => Err(self.incomplete_here(IncompleteReason::Expression)),
        }
    }

    fn parse_list_pattern(&mut self) -> ParseResult<Pattern> {
        if self
            .next_non_layout_position(self.position + 1)
            .is_none_or(|position| {
                self.tokens[position].kind() != TokenKind::Operator(Operator::Spread)
            })
        {
            self.enter_payload(Some(Delimiter::RightBracket))?;
        }
        let open = self.take().expect("list-pattern opener is current");
        self.skip_layout();
        let mut elements = Vec::new();
        let mut rest = None;
        while !self.at_delimiter(Some(Delimiter::RightBracket)) {
            if self.take_operator(Operator::Spread).is_some() {
                if rest.is_some() {
                    return Err(self.invalid_here("list pattern has more than one rest binding"));
                }
                rest = Some(self.parse_identifier()?);
                self.skip_layout();
                if !self.at_delimiter(Some(Delimiter::RightBracket)) {
                    return Err(self.invalid_here("list rest binding must be last"));
                }
                break;
            }
            elements.push(self.parse_pattern()?);
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
        }
        let close = self.expect_delimiter(Delimiter::RightBracket, "list pattern is not closed")?;
        Ok(Pattern::List(ListPattern {
            elements,
            rest,
            span: self.span(open.span().start(), close.span().end()),
        }))
    }

    fn parse_control(&mut self, transfer: ControlTransfer) -> ParseResult<Statement> {
        let span = self.take().expect("control keyword is current").span();
        Ok(Statement::new(StatementKind::Control(transfer), span))
    }

    fn parse_return(&mut self) -> ParseResult<Statement> {
        let start = self.take().expect("return keyword is current").span();
        self.skip_inline();
        let value = if self.at_expression_end() {
            None
        } else {
            Some(self.parse_expression()?)
        };
        let end = value
            .as_ref()
            .map_or(start.end(), |expression| expression.span().end());
        Ok(Statement::new(
            StatementKind::Control(ControlTransfer::Return(value)),
            self.span(start.start(), end),
        ))
    }

    fn parse_job_statement(&mut self) -> ParseResult<Statement> {
        let chain = self.parse_conditional_chain()?;
        let start = chain.span();
        self.skip_inline();
        let background_span = self
            .take_operator(Operator::Background)
            .map(|token| token.span());
        let end = background_span.map_or(chain.span().end(), Span::end);
        Ok(Statement::new(
            StatementKind::Job(JobStatement {
                chain,
                background_span,
            }),
            self.span(start.start(), end),
        ))
    }

    fn parse_block(&mut self) -> ParseResult<Block> {
        if self.at_delimiter(Some(Delimiter::LeftBrace)) {
            self.enter_payload(None)?;
        }
        let open = self.expect_delimiter(Delimiter::LeftBrace, "expected a block")?;
        let statements = self.parse_statement_list(Some(Delimiter::RightBrace))?;
        let close = self.expect_delimiter(Delimiter::RightBrace, "block is not closed")?;
        Ok(Block {
            statements,
            span: self.span(open.span().start(), close.span().end()),
        })
    }

    fn parse_parameters(&mut self, closing: Delimiter) -> ParseResult<Vec<Parameter>> {
        self.skip_layout();
        let mut parameters = Vec::new();
        while !self.at_delimiter(Some(closing)) {
            let start = self.current_span()?;
            let pattern = self.parse_pattern()?;
            let name = self.pattern_primary_binding(&pattern).ok_or_else(|| {
                self.invalid_at(
                    self.pattern_span(&pattern),
                    "parameter pattern must bind a name",
                )
            })?;
            self.skip_inline();
            let type_annotation = if self.take_operator(Operator::Colon).is_some() {
                self.skip_layout();
                Some(self.parse_type_reference()?)
            } else {
                None
            };
            let end = type_annotation
                .as_ref()
                .map_or(name.span().end(), |reference| reference.span.end());
            parameters.push(Parameter {
                pattern,
                name,
                type_annotation,
                span: self.span(start.start(), end),
            });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
            if self.at_delimiter(Some(closing)) {
                break;
            }
        }
        Ok(parameters)
    }

    fn parse_type_parameters(&mut self) -> ParseResult<Vec<TypeParameter>> {
        self.skip_inline();
        if self.take_delimiter(Delimiter::LeftBracket).is_none() {
            return Ok(Vec::new());
        }
        self.skip_layout();
        if self.at_delimiter(Some(Delimiter::RightBracket)) {
            return Err(self.invalid_here("generic parameter list cannot be empty"));
        }
        let mut parameters = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBracket)) {
            let name = self.parse_identifier()?;
            let start = name.span().start();
            self.skip_inline();
            let mut constraints = Vec::new();
            let mut end = name.span().end();
            if self.take_operator(Operator::Colon).is_some() {
                loop {
                    self.skip_inline();
                    let constraint = self.parse_identifier()?;
                    end = constraint.span().end();
                    let value = match self.source.slice(constraint.span()).ok() {
                        Some("Equal") => TypeConstraint::Equal,
                        Some("Ordered") => TypeConstraint::Ordered,
                        _ => {
                            return Err(self.invalid_at(
                                constraint.span(),
                                "generic constraints are `Equal` or `Ordered`",
                            ));
                        }
                    };
                    if constraints.contains(&value) {
                        return Err(self.invalid_at(
                            constraint.span(),
                            "generic constraint cannot be repeated",
                        ));
                    }
                    constraints.push(value);
                    self.skip_inline();
                    if self.take_operator(Operator::Plus).is_none() {
                        break;
                    }
                }
            }
            parameters.push(TypeParameter {
                name,
                constraints,
                span: self.span(start, end),
            });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
        }
        self.expect_delimiter(
            Delimiter::RightBracket,
            "generic parameter list is not closed",
        )?;
        Ok(parameters)
    }

    fn parse_type_reference(&mut self) -> ParseResult<TypeReference> {
        if self.is_end() {
            return Err(self.incomplete_here(IncompleteReason::TypeReference));
        }
        if self.at_delimiter(Some(Delimiter::LeftParenthesis)) {
            let tuple = self.parse_tuple(Self::parse_type_reference)?;
            return Ok(TypeReference {
                span: tuple.span,
                kind: TypeReferenceKind::Tuple(Box::new(tuple)),
            });
        }
        let name = self.parse_qualified_name()?;
        let start = name.span;
        self.skip_inline();
        let mut arguments = Vec::new();
        let mut end = name.span.end();
        if self.at_delimiter(Some(Delimiter::LeftBracket)) {
            self.enter_payload(None)?;
            self.take();
            self.skip_layout();
            loop {
                arguments.push(self.parse_type_reference()?);
                self.skip_layout();
                if self.take_operator(Operator::Comma).is_none() {
                    break;
                }
                self.skip_layout();
                if self.at_delimiter(Some(Delimiter::RightBracket)) {
                    break;
                }
            }
            let close =
                self.expect_delimiter(Delimiter::RightBracket, "type arguments are not closed")?;
            end = close.span().end();
        }
        Ok(TypeReference {
            kind: TypeReferenceKind::Named { name, arguments },
            span: self.span(start.start(), end),
        })
    }

    fn parse_qualified_name(&mut self) -> ParseResult<QualifiedName> {
        let first = self.parse_identifier()?;
        let start = first.span().start();
        let mut end = first.span().end();
        let mut segments = vec![first];
        loop {
            let checkpoint = self.position;
            self.skip_inline();
            if self.take_operator(Operator::Colon).is_none()
                || self.take_operator(Operator::Colon).is_none()
            {
                self.position = checkpoint;
                break;
            }
            self.skip_inline();
            let segment = self.parse_identifier()?;
            end = segment.span().end();
            segments.push(segment);
        }
        Ok(QualifiedName {
            segments,
            span: self.span(start, end),
        })
    }

    fn pattern_span(&self, pattern: &Pattern) -> Span {
        match pattern {
            Pattern::Wildcard(span) => *span,
            Pattern::Literal(literal) => literal.span(),
            Pattern::Binding(identifier) => identifier.span(),
            Pattern::List(pattern) => pattern.span,
            Pattern::Tuple(pattern) => pattern.span,
            Pattern::NominalRecord(pattern) => pattern.span,
            Pattern::Variant(pattern) => pattern.span,
        }
    }

    fn pattern_primary_binding(&self, pattern: &Pattern) -> Option<Identifier> {
        match pattern {
            Pattern::Binding(identifier) => Some(*identifier),
            Pattern::Tuple(pattern) => pattern
                .elements
                .iter()
                .find_map(|pattern| self.pattern_primary_binding(pattern)),
            Pattern::List(pattern) => pattern
                .elements
                .iter()
                .find_map(|pattern| self.pattern_primary_binding(pattern))
                .or(pattern.rest),
            Pattern::NominalRecord(pattern) => pattern
                .fields
                .iter()
                .find_map(|field| self.pattern_primary_binding(&field.pattern)),
            Pattern::Variant(pattern) => pattern
                .payload
                .iter()
                .find_map(|pattern| self.pattern_primary_binding(pattern)),
            Pattern::Wildcard(_) | Pattern::Literal(_) => None,
        }
    }

    fn parse_conditional_chain(&mut self) -> ParseResult<ConditionalChain> {
        self.check_cancelled()?;
        let first = self.parse_and_chain()?;
        self.parse_conditional_suffix(first)
    }

    fn parse_conditional_suffix(&mut self, first: AndChain) -> ParseResult<ConditionalChain> {
        let start = first.span();
        let mut end = first.span().end();
        let mut terms = vec![first];
        let mut operators = Vec::new();
        loop {
            self.check_cancelled()?;
            self.skip_inline();
            let Some(operator) = self.take_operator(Operator::Or) else {
                break;
            };
            operators.push(AstNode::new(ConditionalOperator::Or, operator.span()));
            self.skip_layout();
            if self.is_end() {
                return Err(
                    self.incomplete_at(IncompleteReason::ConditionalOperand, operator.span())
                );
            }
            let term = self.parse_and_chain()?;
            end = term.span().end();
            terms.push(term);
        }
        Ok(ConditionalChain::new(
            terms,
            operators,
            self.span(start.start(), end),
        ))
    }

    fn parse_control_condition(&mut self) -> ParseResult<ConditionalChain> {
        self.control_condition_depth += 1;
        let previous = self.block_header_depth.replace(self.continuation_depth);
        let condition = self.parse_conditional_chain();
        self.block_header_depth = previous;
        self.control_condition_depth -= 1;
        condition
    }

    fn parse_block_header_expression(&mut self) -> ParseResult<Expression> {
        let previous = self.block_header_depth.replace(self.continuation_depth);
        let expression = self.parse_expression();
        self.block_header_depth = previous;
        expression
    }

    fn parse_value_chain(&mut self) -> ParseResult<ConditionalChain> {
        self.value_chain_depth += 1;
        let chain = self.parse_conditional_chain();
        self.value_chain_depth -= 1;
        chain
    }

    fn parse_and_chain(&mut self) -> ParseResult<AndChain> {
        self.check_cancelled()?;
        let first = self.parse_pipeline()?;
        self.parse_and_suffix(first)
    }

    fn parse_and_suffix(&mut self, first: Pipeline) -> ParseResult<AndChain> {
        let start = first.span();
        let mut end = first.span().end();
        let mut terms = vec![first];
        let mut operators = Vec::new();
        loop {
            self.check_cancelled()?;
            self.skip_inline();
            let Some(operator) = self.take_operator(Operator::And) else {
                break;
            };
            operators.push(AstNode::new(AndOperator::And, operator.span()));
            self.skip_layout();
            if self.is_end() {
                return Err(
                    self.incomplete_at(IncompleteReason::ConditionalOperand, operator.span())
                );
            }
            let term = self.parse_pipeline()?;
            end = term.span().end();
            terms.push(term);
        }
        Ok(AndChain::new(
            terms,
            operators,
            self.span(start.start(), end),
        ))
    }

    fn parse_pipeline(&mut self) -> ParseResult<Pipeline> {
        self.check_cancelled()?;
        let first = self.parse_stage()?;
        self.parse_pipeline_suffix(first)
    }

    fn parse_pipeline_suffix(&mut self, first: Stage) -> ParseResult<Pipeline> {
        let start = first.span();
        let mut end = first.span().end();
        let mut stages = vec![first];
        let mut operators = Vec::new();
        loop {
            self.check_cancelled()?;
            self.skip_inline();
            let operator = match self.current_kind() {
                Some(TokenKind::Operator(Operator::Pipe)) => PipeOperator::Stdout,
                Some(TokenKind::Operator(Operator::PipeBoth)) => PipeOperator::StdoutAndStderr,
                _ => break,
            };
            let token = self.take().expect("pipeline operator is current");
            operators.push(AstNode::new(operator, token.span()));
            self.skip_layout();
            if self.is_end() {
                return Err(self.incomplete_at(IncompleteReason::PipelineStage, token.span()));
            }
            let stage = self.parse_stage()?;
            end = stage.span().end();
            stages.push(stage);
        }
        Ok(Pipeline::new(
            stages,
            operators,
            self.span(start.start(), end),
        ))
    }

    fn parse_stage(&mut self) -> ParseResult<Stage> {
        self.skip_inline();
        if matches!(
            self.current_kind(),
            Some(TokenKind::Operator(Operator::Pipe | Operator::PipeBoth))
        ) {
            return Err(self.invalid_here("pipeline operator cannot begin a stage"));
        }
        if let Some(TokenKind::Keyword(keyword)) = self.current_kind()
            && !matches!(
                keyword,
                Keyword::Null | Keyword::True | Keyword::False | Keyword::If | Keyword::Match
            )
        {
            return Err(
                self.invalid_here("reserved words cannot start a command stage without `^`")
            );
        }
        if self.current_kind() == Some(TokenKind::Operator(Operator::Caret))
            && !self.starts_forced_command()
        {
            return if self.tokens.get(self.position + 1).is_none() {
                Err(self.incomplete_here(IncompleteReason::Expression))
            } else {
                Err(self.invalid_here("`^` must be adjacent to a command name"))
            };
        }
        if self.starts_forced_command() || !self.starts_expression_stage() {
            self.parse_command_stage()
        } else {
            let expression = self.parse_expression()?;
            let span = expression.span();
            Ok(Stage::new(StageKind::Expression(expression), span))
        }
    }

    fn parse_command_stage(&mut self) -> ParseResult<Stage> {
        let forced = self.starts_forced_command();
        let marker = if forced {
            Some(self.take().expect("forced command marker is current"))
        } else {
            None
        };
        let word = self.parse_word()?;
        if let Some(marker) = marker
            && marker.span().end() != word.span().start()
        {
            return Err(self.invalid_at(marker.span(), "`^` must be adjacent to a command name"));
        }
        let head_start = marker.map_or(word.span().start(), |token| token.span().start());
        let head = CommandHead::new(
            if forced {
                CommandHeadKind::ForcedExternal
            } else {
                CommandHeadKind::Bare
            },
            word,
            self.span(head_start, self.previous_end()),
        );
        let start = head.span();
        let mut end = head.span().end();
        let mut items = Vec::new();
        loop {
            self.skip_inline();
            if self.at_command_end() {
                break;
            }
            let item = self.parse_command_item()?;
            end = item.span().end();
            items.push(item);
        }
        let span = self.span(start.start(), end);
        if !self.probing_projection
            && let Some(completion) = &mut self.match_completion
            && completion.region.is_some_and(|(_, in_match)| in_match)
        {
            let end = self
                .tokens
                .get(self.position)
                .map_or(self.source.len(), |token| token.span().start());
            completion.visit(span.start(), end, false);
        }
        if self.probing_projection
            && let Some(commands) = &mut self.projection_commands
        {
            commands.push(span);
        }
        Ok(Stage::new(
            StageKind::Command(CommandStage { head, items }),
            span,
        ))
    }

    fn parse_command_item(&mut self) -> ParseResult<CommandItem> {
        if self.starts_redirection() {
            return self.parse_redirection_item();
        }
        if self.current_kind() == Some(TokenKind::Operator(Operator::Spread)) {
            return self.parse_spread_item();
        }
        if self.starts_closure() {
            if self.probing_projection {
                let (open, close) = self.skip_probe_payload()?;
                let span = self.span(open.start(), close.end());
                return Ok(CommandItem::new(
                    CommandItemKind::Spread(self.probe_placeholder(span)),
                    span,
                ));
            }
            let closure = self.parse_closure()?;
            let span = closure.span;
            return Ok(CommandItem::new(CommandItemKind::Closure(closure), span));
        }
        let word = self.parse_word()?;
        let span = word.span();
        Ok(CommandItem::new(CommandItemKind::Word(word), span))
    }

    fn parse_spread_item(&mut self) -> ParseResult<CommandItem> {
        let spread = self.take().expect("spread operator is current");
        let Some(open) = self.current().copied() else {
            return Err(self.incomplete_at(IncompleteReason::Expression, spread.span()));
        };
        if open.kind() != TokenKind::Delimiter(Delimiter::LeftBrace)
            || spread.span().end() != open.span().start()
        {
            return Err(
                self.invalid_at(spread.span(), "spread requires an adjacent `{expression}`")
            );
        }
        let interpolation = self.parse_interpolation()?;
        let span = self.span(spread.span().start(), interpolation.span().end());
        let WordPartKind::Interpolation(expression) = interpolation.into_kind() else {
            unreachable!("interpolation parser returns its matching part")
        };
        Ok(CommandItem::new(CommandItemKind::Spread(*expression), span))
    }

    fn parse_redirection_item(&mut self) -> ParseResult<CommandItem> {
        let start = self.current_span()?;
        let descriptor = if self.io_number_before_redirection() {
            Some(IoNumber::new(
                self.take().expect("descriptor is current").span(),
            ))
        } else {
            None
        };
        let operator = self
            .take()
            .ok_or_else(|| self.incomplete_here(IncompleteReason::RedirectionTarget))?;
        let operator_span = operator.span();
        let kind = match operator.kind() {
            TokenKind::Operator(Operator::Less) => {
                self.skip_inline();
                let target = self.parse_redirection_target(operator_span)?;
                RedirectionKind::Input {
                    descriptor,
                    operator_span,
                    target,
                }
            }
            TokenKind::Operator(Operator::Greater | Operator::Append) => {
                let mode = if operator.kind() == TokenKind::Operator(Operator::Append) {
                    OutputMode::Append
                } else {
                    OutputMode::Truncate
                };
                self.skip_inline();
                let target = self.parse_redirection_target(operator_span)?;
                RedirectionKind::File(FileRedirection {
                    descriptor,
                    mode,
                    operator_span,
                    target,
                })
            }
            TokenKind::Operator(Operator::Duplicate) => {
                let Some(descriptor) = descriptor else {
                    return Err(self.invalid_at(
                        operator_span,
                        "descriptor duplication requires a source descriptor",
                    ));
                };
                self.skip_inline();
                match self.current_kind() {
                    Some(TokenKind::Number(NumberKind::Integer)) => RedirectionKind::Duplicate {
                        descriptor,
                        operator_span,
                        target: IoNumber::new(
                            self.take().expect("target descriptor is current").span(),
                        ),
                    },
                    Some(TokenKind::Operator(Operator::Minus)) => RedirectionKind::Close {
                        descriptor,
                        operator_span,
                        target_span: self.take().expect("close marker is current").span(),
                    },
                    Some(_) => {
                        return Err(self.invalid_here(
                            "descriptor duplication requires a decimal descriptor or `-`",
                        ));
                    }
                    None => {
                        return Err(
                            self.incomplete_at(IncompleteReason::RedirectionTarget, operator_span)
                        );
                    }
                }
            }
            _ => return Err(self.invalid_at(operator_span, "expected a redirection operator")),
        };
        let end = match &kind {
            RedirectionKind::Input { target, .. } => target.span().end(),
            RedirectionKind::File(file) => file.target.span().end(),
            RedirectionKind::Duplicate { target, .. } => target.span().end(),
            RedirectionKind::Close { target_span, .. } => target_span.end(),
        };
        let span = self.span(start.start(), end);
        Ok(CommandItem::new(
            CommandItemKind::Redirection(Redirection::new(kind, span)),
            span,
        ))
    }

    fn parse_redirection_target(&mut self, operator: Span) -> ParseResult<Word> {
        if self.is_end() || self.at_command_end() {
            return Err(self.incomplete_at(IncompleteReason::RedirectionTarget, operator));
        }
        self.parse_word()
    }

    fn parse_word(&mut self) -> ParseResult<Word> {
        self.check_cancelled()?;
        let start = self.current_span()?;
        let mut parts = Vec::new();
        let mut end = start.start();
        loop {
            self.check_cancelled()?;
            if !parts.is_empty() && self.current_span().is_ok_and(|span| span.start() != end) {
                break;
            }
            let Some(part) = self.parse_word_part()? else {
                break;
            };
            end = part.span().end();
            parts.push(part);
        }
        if parts.is_empty() {
            return Err(self.invalid_here("expected a command word"));
        }
        Ok(Word::new(parts, self.span(start.start(), end)))
    }

    fn parse_word_part(&mut self) -> ParseResult<Option<WordPart>> {
        self.check_cancelled()?;
        let Some(token) = self.current().copied() else {
            return Ok(None);
        };
        if matches!(
            token.kind(),
            TokenKind::Delimiter(Delimiter::LeftBrace | Delimiter::RightBrace)
        ) && self
            .tokens
            .get(self.position + 1)
            .is_some_and(|next| next.kind() == token.kind() && token.is_adjacent_to(next))
        {
            let end = self.tokens[self.position + 1].span().end();
            self.position += 2;
            return Ok(Some(WordPart::new(
                WordPartKind::EscapedBrace,
                self.span(token.span().start(), end),
            )));
        }
        match token.kind() {
            TokenKind::BareEscape => {
                self.position += 1;
                Ok(Some(WordPart::new(WordPartKind::BareEscape, token.span())))
            }
            TokenKind::SingleQuoted => {
                self.position += 1;
                Ok(Some(WordPart::new(
                    WordPartKind::SingleQuoted,
                    token.span(),
                )))
            }
            TokenKind::DoubleQuoteStart => self.parse_double_quoted(false).map(Some),
            TokenKind::InterpolationStart | TokenKind::Delimiter(Delimiter::LeftBrace) => {
                self.parse_interpolation().map(Some)
            }
            TokenKind::EscapedBrace => {
                self.position += 1;
                Ok(Some(WordPart::new(
                    WordPartKind::EscapedBrace,
                    token.span(),
                )))
            }
            kind if is_bare_word_token(kind) => {
                let start = token.span();
                self.position += 1;
                let mut end = start.end();
                while let Some(next) = self.current().copied()
                    && next.span().start() == end
                    && is_bare_word_token(next.kind())
                {
                    self.check_cancelled()?;
                    end = next.span().end();
                    self.position += 1;
                }
                Ok(Some(WordPart::new(
                    WordPartKind::Bare,
                    self.span(start.start(), end),
                )))
            }
            _ => Ok(None),
        }
    }

    fn parse_double_quoted(&mut self, mut literal: bool) -> ParseResult<WordPart> {
        self.check_cancelled()?;
        if self.probing_projection {
            let (open, close) = self.skip_probe_payload()?;
            return Ok(WordPart::new(
                WordPartKind::DoubleQuoted(Vec::new()),
                self.span(open.start(), close.end()),
            ));
        }
        let open_position = self.position;
        let open = self.take().expect("double quote opener is current");
        let mut parts = Vec::new();
        while self.current_kind() != Some(TokenKind::DoubleQuoteEnd) {
            self.check_cancelled()?;
            let token = self.current().copied().ok_or_else(|| {
                self.incomplete_at(IncompleteReason::UnmatchedDoubleQuote, open.span())
            })?;
            let part = match token.kind() {
                TokenKind::DoubleText => {
                    self.position += 1;
                    WordPart::new(WordPartKind::DoubleText, token.span())
                }
                TokenKind::DoubleEscape | TokenKind::LineContinuation => {
                    self.position += 1;
                    WordPart::new(WordPartKind::DoubleEscape, token.span())
                }
                TokenKind::EscapedBrace => {
                    self.position += 1;
                    WordPart::new(WordPartKind::EscapedBrace, token.span())
                }
                TokenKind::InterpolationStart => {
                    if literal && (self.may_have_match || !self.bounded_opens.is_empty()) {
                        self.enter_payload_at(open_position)?;
                        literal = false;
                    }
                    self.parse_interpolation()?
                }
                _ => return Err(self.invalid_here("invalid double-quoted word part")),
            };
            parts.push(part);
        }
        let close = self.take().expect("double quote closer is current");
        Ok(WordPart::new(
            WordPartKind::DoubleQuoted(parts),
            self.span(open.span().start(), close.span().end()),
        ))
    }

    fn parse_interpolation(&mut self) -> ParseResult<WordPart> {
        if self.probing_projection {
            let (open, close) = self.skip_probe_payload()?;
            let span = self.span(open.start(), close.end());
            return Ok(WordPart::new(
                WordPartKind::Interpolation(Box::new(self.probe_placeholder(span))),
                span,
            ));
        }
        let open = self.take().expect("interpolation opener is current");
        self.continuation_depth += 1;
        self.skip_layout();
        let expression = self.parse_expression()?;
        self.skip_layout();
        let close = self.expect_delimiter(Delimiter::RightBrace, "interpolation is not closed")?;
        self.continuation_depth -= 1;
        let span = self.span(open.span().start(), close.span().end());
        if let Some(spans) = &mut self.format_spans {
            spans.interpolations.push(span);
        }
        Ok(WordPart::new(
            WordPartKind::Interpolation(Box::new(expression)),
            span,
        ))
    }

    fn parse_closure(&mut self) -> ParseResult<Closure> {
        self.enter_payload(None)?;
        let open = self.expect_delimiter(Delimiter::LeftBrace, "expected a closure")?;
        let marker = self.take().expect("closure marker follows opener");
        self.continuation_depth += 1;
        let parameters = if marker.kind() == TokenKind::Operator(Operator::Or) {
            Vec::new()
        } else {
            let parameters = self.parse_closure_parameters()?;
            self.expect_operator(Operator::Pipe, "closure parameters require a closing `|`")?;
            parameters
        };
        self.skip_layout();
        let result_type = if self.take_operator(Operator::Arrow).is_some() {
            self.skip_layout();
            Some(self.parse_type_reference()?)
        } else {
            None
        };
        self.skip_layout();
        let body = self.parse_value_chain()?;
        self.skip_layout();
        let close = self.expect_delimiter(Delimiter::RightBrace, "closure body is not closed")?;
        self.continuation_depth -= 1;
        Ok(Closure {
            parameters,
            result_type,
            body: Box::new(body),
            span: self.span(open.span().start(), close.span().end()),
        })
    }

    fn parse_closure_parameters(&mut self) -> ParseResult<Vec<Parameter>> {
        self.skip_layout();
        let mut parameters = Vec::new();
        while self.current_kind() != Some(TokenKind::Operator(Operator::Pipe)) {
            let start = self.current_span()?;
            let pattern = self.parse_pattern()?;
            let name = self.pattern_primary_binding(&pattern).ok_or_else(|| {
                self.invalid_at(
                    self.pattern_span(&pattern),
                    "parameter pattern must bind a name",
                )
            })?;
            self.skip_inline();
            let type_annotation = if self.take_operator(Operator::Colon).is_some() {
                self.skip_layout();
                Some(self.parse_type_reference()?)
            } else {
                None
            };
            let end = type_annotation
                .as_ref()
                .map_or(name.span().end(), |reference| reference.span.end());
            parameters.push(Parameter {
                pattern,
                name,
                type_annotation,
                span: self.span(start.start(), end),
            });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
        }
        Ok(parameters)
    }

    fn parse_expression(&mut self) -> ParseResult<Expression> {
        self.check_cancelled()?;
        let before = (self.completed_tuples, self.completed_bounded_expressions);
        let left = self.parse_unary()?;
        self.parse_binary_suffix(left, 1, before)
    }

    fn parse_binary_suffix(
        &mut self,
        mut left: Expression,
        minimum: u8,
        before: (usize, usize),
    ) -> ParseResult<Expression> {
        let mut wraps = (0, 0);
        loop {
            self.check_cancelled()?;
            self.skip_inline();
            let Some((operator, precedence)) = self.binary_operator() else {
                break;
            };
            if precedence < minimum {
                break;
            }
            let token = self.take().expect("binary operator is current");
            self.check_expression_chain(before, &mut wraps, token.span())?;
            self.skip_layout();
            let before_right = (self.completed_tuples, self.completed_bounded_expressions);
            let right = self.parse_unary()?;
            let right = self.parse_binary_suffix(right, precedence + 1, before_right)?;
            if self.completed_bounded_expressions > before_right.1 && wraps.1 == 0 {
                wraps.1 = 1;
            }
            left = if self.probing_projection {
                self.probe_placeholder(self.span(left.span().start(), right.span().end()))
            } else {
                self.binary(left, operator, token.span(), right)
            };
            if let Some((_, next_precedence)) = self.binary_operator()
                && precedence == next_precedence
            {
                let message = match precedence {
                    1 => "equality operators are non-associative",
                    2 => "comparison operators are non-associative",
                    3 => "range operators are non-associative",
                    _ => continue,
                };
                return Err(self.invalid_here(message));
            }
        }
        Ok(left)
    }

    fn binary_operator(&self) -> Option<(BinaryOperator, u8)> {
        Some(match self.current_kind()? {
            TokenKind::Operator(Operator::Equal) => (BinaryOperator::Equal, 1),
            TokenKind::Operator(Operator::NotEqual) => (BinaryOperator::NotEqual, 1),
            TokenKind::Operator(Operator::Less) => (BinaryOperator::Less, 2),
            TokenKind::Operator(Operator::LessEqual) => (BinaryOperator::LessEqual, 2),
            TokenKind::Operator(Operator::Greater) => (BinaryOperator::Greater, 2),
            TokenKind::Operator(Operator::GreaterEqual) => (BinaryOperator::GreaterEqual, 2),
            TokenKind::Keyword(Keyword::In) => (BinaryOperator::In, 2),
            TokenKind::Operator(Operator::Range) => (BinaryOperator::Range, 3),
            TokenKind::Operator(Operator::RangeInclusive) => (BinaryOperator::RangeInclusive, 3),
            TokenKind::Operator(Operator::Plus) => (BinaryOperator::Add, 4),
            TokenKind::Operator(Operator::Minus) => (BinaryOperator::Subtract, 4),
            TokenKind::Operator(Operator::Star) => (BinaryOperator::Multiply, 5),
            TokenKind::Operator(Operator::Slash) => (BinaryOperator::Divide, 5),
            TokenKind::Operator(Operator::Percent) => (BinaryOperator::Remainder, 5),
            _ => return None,
        })
    }

    fn parse_unary(&mut self) -> ParseResult<Expression> {
        self.check_cancelled()?;
        if self.unary_operator().is_none() {
            return self.parse_postfix();
        }
        self.parse_unary_prefix()
    }

    fn unary_operator(&self) -> Option<UnaryOperator> {
        match self.current_kind() {
            Some(TokenKind::Operator(Operator::Bang)) => Some(UnaryOperator::Not),
            Some(TokenKind::Operator(Operator::Plus)) => Some(UnaryOperator::Positive),
            Some(TokenKind::Operator(Operator::Minus)) => Some(UnaryOperator::Negative),
            _ => None,
        }
    }

    fn parse_unary_prefix(&mut self) -> ParseResult<Expression> {
        let mut operators = Vec::new();
        while let Some(operator) = self.unary_operator() {
            self.check_cancelled()?;
            let token = self.take().expect("unary operator is current");
            if self.tuple_groups != 0 && operators.len() == MAX_TUPLE_DEPTH {
                return Err(self.invalid_at(token.span(), TUPLE_DEPTH_ERROR));
            }
            operators.push(AstNode::new(operator, token.span()));
            self.skip_layout();
        }
        let before = (self.completed_tuples, self.completed_bounded_expressions);
        let mut operand = self.parse_postfix()?;
        if self.probing_projection {
            return Ok(self.probe_placeholder(operand.span()));
        }
        if self.completed_tuples > before.0
            && let Some(excess) = operators.get(MAX_TUPLE_DEPTH)
        {
            return Err(self.invalid_at(excess.span(), TUPLE_DEPTH_ERROR));
        }
        if self.active_bounded_expression.is_some() || self.completed_bounded_expressions > before.1
        {
            // Keep the first excessive node for the depth walk without building an unbounded unary tree.
            operators.truncate(MAX_COMPREHENSION_DEPTH + 1);
        }
        for operator in operators.into_iter().rev() {
            let span = self.span(operator.span().start(), operand.span().end());
            operand = Expression::new(
                ExpressionKind::Unary(UnaryExpression {
                    operator,
                    operand: Box::new(operand),
                }),
                span,
            );
        }
        Ok(operand)
    }

    fn parse_postfix(&mut self) -> ParseResult<Expression> {
        self.check_cancelled()?;
        let before = (self.completed_tuples, self.completed_bounded_expressions);
        let inherited = self.active_bounded_expression;
        self.skip_inline();
        if !self.probing_projection
            && !self.bounded_opens.is_empty()
            && inherited.is_none()
            && let Some(suffix) = self.after_primary()?
            && self.last_slice_suffix(suffix)?.is_some()
        {
            self.active_bounded_expression = Some(BoundedExpression::Slice);
        }
        let expression = self.parse_primary();
        self.active_bounded_expression = inherited;
        let result = self.parse_postfix_suffixes(expression?, before);
        self.active_bounded_expression = inherited;
        result
    }

    fn parse_postfix_suffixes(
        &mut self,
        mut expression: Expression,
        before: (usize, usize),
    ) -> ParseResult<Expression> {
        let mut wraps = (0, 0);
        let inherited = self.active_bounded_expression;
        let mut searched_tail = self.probing_projection || self.bounded_opens.is_empty();
        let mut last_slice = None;
        loop {
            self.check_cancelled()?;
            self.skip_inline();
            let suffix = matches!(
                self.current_kind(),
                Some(
                    TokenKind::Delimiter(Delimiter::LeftParenthesis | Delimiter::LeftBracket)
                        | TokenKind::Operator(Operator::Dot)
                )
            );
            if !searched_tail {
                let start = if suffix {
                    Some(self.position)
                } else if self.at_delimiter(Some(Delimiter::LeftBrace))
                    && matches!(
                        expression.kind(),
                        ExpressionKind::Name(_) | ExpressionKind::Qualified(_)
                    )
                    && self.starts_nominal_record()
                {
                    self.after_payload(self.position)
                } else {
                    None
                };
                if let Some(start) = start {
                    last_slice = self.last_slice_suffix(start)?;
                    searched_tail = true;
                }
            }
            self.active_bounded_expression = if last_slice.is_some_and(|last| self.position <= last)
            {
                Some(BoundedExpression::Slice)
            } else {
                inherited
            };
            if let Some(token) = self.current().copied()
                && suffix
            {
                self.check_expression_chain(before, &mut wraps, token.span())?;
            }
            match self.current_kind() {
                Some(TokenKind::Operator(Operator::Colon))
                    if matches!(
                        expression.kind(),
                        ExpressionKind::Name(_) | ExpressionKind::Qualified(_)
                    ) =>
                {
                    let checkpoint = self.position;
                    self.position += 1;
                    if self.take_operator(Operator::Colon).is_none() {
                        self.position = checkpoint;
                        break;
                    }
                    self.skip_inline();
                    let segment = self.parse_identifier()?;
                    let mut segments = match expression.into_kind() {
                        ExpressionKind::Name(reference) => vec![reference.name],
                        ExpressionKind::Qualified(name) => name.segments,
                        _ => unreachable!("qualified postfix starts from a name"),
                    };
                    let start = segments[0].span().start();
                    let end = segment.span().end();
                    segments.push(segment);
                    let name = QualifiedName {
                        segments,
                        span: self.span(start, end),
                    };
                    expression =
                        Expression::new(ExpressionKind::Qualified(name.clone()), name.span);
                }
                Some(TokenKind::Delimiter(Delimiter::LeftBrace))
                    if matches!(
                        expression.kind(),
                        ExpressionKind::Name(_) | ExpressionKind::Qualified(_)
                    ) && self.starts_nominal_record() =>
                {
                    if self.probing_projection {
                        let (_, close) = self.skip_probe_payload()?;
                        expression = self
                            .probe_placeholder(self.span(expression.span().start(), close.end()));
                        continue;
                    }
                    self.enter_payload(Some(Delimiter::RightBrace))?;
                    let name = match expression.into_kind() {
                        ExpressionKind::Name(reference) => QualifiedName {
                            segments: vec![reference.name],
                            span: reference.span,
                        },
                        ExpressionKind::Qualified(name) => name,
                        _ => unreachable!("record construction starts from a name"),
                    };
                    let start = name.span.start();
                    self.position += 1;
                    self.continuation_depth += 1;
                    self.skip_layout();
                    let mut fields = Vec::new();
                    while !self.at_delimiter(Some(Delimiter::RightBrace)) {
                        let field = self.parse_identifier()?;
                        let field_start = field.span().start();
                        self.skip_inline();
                        let value =
                            self.parse_record_field_value(field, "nominal field requires `:`")?;
                        fields.push(NominalRecordFieldExpression {
                            name: field,
                            span: self.span(field_start, value.span().end()),
                            value,
                        });
                        self.skip_layout();
                        if self.take_operator(Operator::Comma).is_none() {
                            break;
                        }
                        self.skip_layout();
                    }
                    let close = self.expect_delimiter(
                        Delimiter::RightBrace,
                        "nominal record construction is not closed",
                    )?;
                    self.continuation_depth -= 1;
                    let span = self.span(start, close.span().end());
                    expression = Expression::new(
                        ExpressionKind::NominalRecord(NominalRecordExpression { name, fields }),
                        span,
                    );
                }
                Some(TokenKind::Delimiter(Delimiter::LeftParenthesis)) => {
                    if self.probing_projection {
                        let (_, close) = self.skip_probe_payload()?;
                        expression = self
                            .probe_placeholder(self.span(expression.span().start(), close.end()));
                        continue;
                    }
                    self.enter_payload(None)?;
                    self.position += 1;
                    self.continuation_depth += 1;
                    self.skip_layout();
                    let mut arguments = Vec::new();
                    while !self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                        arguments.push(self.parse_expression()?);
                        self.skip_layout();
                        if self.take_operator(Operator::Comma).is_none() {
                            break;
                        }
                        self.skip_layout();
                        if self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                            break;
                        }
                    }
                    let close =
                        self.expect_delimiter(Delimiter::RightParenthesis, "call is not closed")?;
                    self.continuation_depth -= 1;
                    let span = self.span(expression.span().start(), close.span().end());
                    expression = Expression::new(
                        ExpressionKind::Call(CallExpression {
                            callee: Box::new(expression),
                            type_arguments: Vec::new(),
                            arguments,
                        }),
                        span,
                    );
                }
                Some(TokenKind::Delimiter(Delimiter::LeftBracket)) => {
                    let can_have_type_arguments = matches!(
                        expression.kind(),
                        ExpressionKind::Name(_) | ExpressionKind::Qualified(_)
                    ) && self.slice_separators[self.position] == 0
                        && self.bracket_is_followed_by_call();
                    if self.probing_projection {
                        let (_, close) = self.skip_probe_payload()?;
                        if !can_have_type_arguments {
                            expression = self.probe_placeholder(
                                self.span(expression.span().start(), close.end()),
                            );
                        }
                        continue;
                    }
                    self.enter_payload(None)?;
                    if can_have_type_arguments {
                        self.position += 1;
                        self.continuation_depth += 1;
                        self.skip_layout();
                        let mut type_arguments = Vec::new();
                        while !self.at_delimiter(Some(Delimiter::RightBracket)) {
                            type_arguments.push(self.parse_type_reference()?);
                            self.skip_layout();
                            if self.take_operator(Operator::Comma).is_none() {
                                break;
                            }
                            self.skip_layout();
                        }
                        self.expect_delimiter(
                            Delimiter::RightBracket,
                            "explicit type arguments are not closed",
                        )?;
                        self.continuation_depth -= 1;
                        self.skip_inline();
                        if self.at_delimiter(Some(Delimiter::LeftParenthesis)) {
                            self.enter_payload(None)?;
                            self.position += 1;
                            self.continuation_depth += 1;
                            self.skip_layout();
                            let mut arguments = Vec::new();
                            while !self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                                arguments.push(self.parse_expression()?);
                                self.skip_layout();
                                if self.take_operator(Operator::Comma).is_none() {
                                    break;
                                }
                                self.skip_layout();
                            }
                            let close = self.expect_delimiter(
                                Delimiter::RightParenthesis,
                                "call is not closed",
                            )?;
                            self.continuation_depth -= 1;
                            let span = self.span(expression.span().start(), close.span().end());
                            expression = Expression::new(
                                ExpressionKind::Call(CallExpression {
                                    callee: Box::new(expression),
                                    type_arguments,
                                    arguments,
                                }),
                                span,
                            );
                            continue;
                        }
                    }
                    expression = self.parse_read_subscript(expression)?;
                }
                Some(TokenKind::Operator(Operator::Dot)) => {
                    self.position += 1;
                    self.skip_inline();
                    let member = self.parse_identifier()?;
                    let span = self.span(expression.span().start(), member.span().end());
                    if self.probing_projection {
                        expression = self.probe_placeholder(span);
                        continue;
                    }
                    expression = Expression::new(
                        ExpressionKind::Member(MemberExpression {
                            target: Box::new(expression),
                            member,
                        }),
                        span,
                    );
                }
                _ => break,
            }
        }
        Ok(expression)
    }

    fn parse_read_subscript(&mut self, target: Expression) -> ParseResult<Expression> {
        let previous = self.active_bounded_expression;
        if self.slice_separators[self.position] != 0 {
            self.active_bounded_expression = Some(BoundedExpression::Slice);
        }
        let builtin_call = matches!(target.kind(), ExpressionKind::Builtin(_))
            && self.bracket_is_followed_by_call();
        let open = self.take().expect("subscript opener is current").span();
        self.continuation_depth += 1;
        let result = self.parse_read_subscript_contents(target, open, builtin_call);
        self.continuation_depth -= 1;
        self.active_bounded_expression = previous;
        result
    }

    fn parse_read_subscript_contents(
        &mut self,
        target: Expression,
        open: Span,
        builtin_call: bool,
    ) -> ParseResult<Expression> {
        self.skip_layout();
        let start = self.parse_expression()?;
        self.skip_layout();
        if builtin_call && self.current_kind() == Some(TokenKind::Operator(Operator::Comma)) {
            return Err(self.invalid_at(
                target.span(),
                "builtin calls do not accept explicit type arguments",
            ));
        }
        let bounds = if let Some(separator) = self.take_operator(Operator::Colon) {
            self.skip_layout();
            let end = self.parse_expression()?;
            self.skip_layout();
            Some((separator.span(), end))
        } else {
            None
        };
        let message = if bounds.is_some() {
            "expected `]` after slice endpoint"
        } else {
            "index is not closed"
        };
        let close = self
            .expect_delimiter(Delimiter::RightBracket, message)?
            .span();
        let span = self.span(target.span().start(), close.end());
        let kind = if let Some((separator, end)) = bounds {
            if let Some(spans) = &mut self.format_spans {
                spans.slice_brackets.push((open, separator, close));
            }
            self.completed_bounded_expressions += 1;
            self.last_bounded_expression = Some(BoundedExpression::Slice);
            ExpressionKind::Slice(Box::new(SliceExpression {
                target,
                open,
                start,
                separator,
                end,
                close,
            }))
        } else {
            ExpressionKind::Index(IndexExpression {
                target: Box::new(target),
                index: Box::new(start),
            })
        };
        Ok(Expression::new(kind, span))
    }

    fn last_slice_suffix(&self, mut position: usize) -> ParseResult<Option<usize>> {
        // Delimiter jumps bound each suffix census and skip recursive receivers.
        let mut last = None;
        while let Some(token) = self.tokens.get(position) {
            self.check_cancelled()?;
            match token.kind() {
                TokenKind::Delimiter(Delimiter::LeftBracket | Delimiter::LeftParenthesis) => {
                    if self.slice_separators[position] != 0 {
                        last = Some(position);
                    }
                    let close = self.delimiter_ends[position];
                    if close == 0 {
                        break;
                    }
                    position = close + 1;
                }
                TokenKind::Operator(Operator::Dot) => {
                    let Some(member) = self.postfix_layout_end(position + 1) else {
                        break;
                    };
                    if self.tokens[member].kind() != TokenKind::Identifier {
                        break;
                    }
                    position = member + 1;
                }
                _ => break,
            }
            let Some(next) = self.postfix_layout_end(position) else {
                break;
            };
            position = next;
        }
        Ok(last)
    }

    fn after_payload(&self, open: usize) -> Option<usize> {
        let close = *self.delimiter_ends.get(open)?;
        (close > open)
            .then(|| self.postfix_layout_end(close + 1))
            .flatten()
    }

    fn after_primary(&mut self) -> ParseResult<Option<usize>> {
        if self.current_kind() == Some(TokenKind::AtWord) {
            return Ok(self.postfix_layout_end(self.position + 1));
        }
        let parse = match self.current_kind() {
            Some(TokenKind::Keyword(Keyword::If)) => Self::parse_if_expression,
            Some(TokenKind::Keyword(Keyword::Match)) => Self::parse_match_expression,
            _ => return Ok(self.after_payload(self.position)),
        };
        // Find the end of a conditional receiver before descending into its arms.
        let position = self.position;
        let continuation = self.continuation_depth;
        let spans = self.format_spans.take();
        self.probing_projection = true;
        let primary = parse(self);
        let suffix = self.postfix_layout_end(self.position);
        self.position = position;
        self.continuation_depth = continuation;
        self.probing_projection = false;
        self.format_spans = spans;
        self.check_cancelled()?;
        Ok(primary.ok().and(suffix))
    }

    fn check_expression_chain(
        &self,
        before: (usize, usize),
        wraps: &mut (usize, usize),
        span: Span,
    ) -> ParseResult<()> {
        if let Some(kind) = self.active_bounded_expression.or_else(|| {
            (self.completed_bounded_expressions > before.1).then(|| {
                self.last_bounded_expression
                    .expect("a bounded expression completed")
            })
        }) {
            wraps.1 += 1;
            if wraps.1 > MAX_COMPREHENSION_DEPTH {
                return Err(self.invalid_at(span, kind.depth_error()));
            }
        }
        if self.tuple_groups != 0 || self.completed_tuples > before.0 {
            wraps.0 += 1;
            if wraps.0 > MAX_TUPLE_DEPTH {
                return Err(self.invalid_at(span, TUPLE_DEPTH_ERROR));
            }
        }
        Ok(())
    }

    fn parse_primary(&mut self) -> ParseResult<Expression> {
        self.check_cancelled()?;
        self.skip_inline();
        let Some(kind) = self.current_kind() else {
            return Err(self.incomplete_here(IncompleteReason::Expression));
        };
        if self.probing_projection
            && matches!(
                kind,
                TokenKind::Delimiter(
                    Delimiter::LeftBracket | Delimiter::LeftBrace | Delimiter::LeftParenthesis
                )
            )
        {
            let (open, close) = self.skip_probe_payload()?;
            return Ok(self.probe_placeholder(self.span(open.start(), close.end())));
        }
        match kind {
            TokenKind::Keyword(Keyword::If) => self.parse_if_expression(),
            TokenKind::Keyword(Keyword::Match) => self.parse_match_expression(),
            TokenKind::Delimiter(Delimiter::LeftBracket) => self.parse_list(),
            TokenKind::Delimiter(Delimiter::LeftBrace) if self.starts_closure() => {
                self.parse_closure_expression()
            }
            TokenKind::Delimiter(Delimiter::LeftBrace) => self.parse_record(),
            TokenKind::Delimiter(Delimiter::LeftParenthesis) => self.parse_grouped_job(),
            _ => self.parse_atom(kind),
        }
    }

    fn parse_closure_expression(&mut self) -> ParseResult<Expression> {
        let closure = self.parse_closure()?;
        let span = closure.span;
        Ok(Expression::new(ExpressionKind::Closure(closure), span))
    }

    fn parse_atom(&mut self, kind: TokenKind) -> ParseResult<Expression> {
        match kind {
            TokenKind::Keyword(Keyword::Null | Keyword::True | Keyword::False)
            | TokenKind::Number(_)
            | TokenKind::SingleQuoted
            | TokenKind::DoubleQuoteStart => {
                let literal = self.parse_literal(true)?;
                let span = literal.span();
                Ok(Expression::new(ExpressionKind::Literal(literal), span))
            }
            TokenKind::Identifier => {
                let name = self.parse_name_reference()?;
                Ok(Expression::new(ExpressionKind::Name(name), name.span))
            }
            TokenKind::AtWord => self.parse_builtin(),
            _ => Err(self.invalid_here("expected an expression")),
        }
    }

    fn parse_builtin(&mut self) -> ParseResult<Expression> {
        let token = self.take().expect("prefixed word is current");
        let span = token.span();
        if let Some(spans) = &mut self.format_spans {
            spans.builtin_atoms.push(span);
        }
        let prefix = self.span(span.start(), span.start() + 1);
        let name_span = self.span(prefix.end(), span.end());
        let name = self
            .source
            .slice(name_span)
            .expect("builtin name span comes from a lexer token");
        if name.is_empty() && self.next_non_layout_position(self.position).is_none() {
            self.check_cancelled()?;
            return Err(self.incomplete_at(IncompleteReason::Expression, prefix));
        }
        if !is_identifier(name) {
            return Err(self.invalid_at(prefix, "`@` must be followed by a builtin name"));
        }
        Ok(Expression::new(
            ExpressionKind::Builtin(Identifier::new(name_span)),
            span,
        ))
    }

    fn parse_literal(&mut self, expression: bool) -> ParseResult<Literal> {
        let token = self
            .current()
            .copied()
            .ok_or_else(|| self.incomplete_here(IncompleteReason::Expression))?;
        match token.kind() {
            TokenKind::Keyword(Keyword::Null) => {
                self.position += 1;
                Ok(Literal::new(LiteralKind::Null, token.span()))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.position += 1;
                Ok(Literal::new(LiteralKind::Boolean(true), token.span()))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.position += 1;
                Ok(Literal::new(LiteralKind::Boolean(false), token.span()))
            }
            TokenKind::Number(NumberKind::Integer) => {
                self.position += 1;
                Ok(Literal::new(LiteralKind::Integer, token.span()))
            }
            TokenKind::Number(NumberKind::Float) => {
                self.position += 1;
                Ok(Literal::new(LiteralKind::Float, token.span()))
            }
            TokenKind::SingleQuoted => {
                self.position += 1;
                Ok(Literal::new(LiteralKind::SingleQuoted, token.span()))
            }
            TokenKind::DoubleQuoteStart => {
                let part = self.parse_double_quoted(expression)?;
                let span = part.span();
                let WordPartKind::DoubleQuoted(parts) = part.into_kind() else {
                    unreachable!("double quote parser returns a double-quoted part")
                };
                Ok(Literal::new(LiteralKind::DoubleQuoted(parts), span))
            }
            _ => Err(self.invalid_here("expected a literal")),
        }
    }

    fn parse_list(&mut self) -> ParseResult<Expression> {
        self.enter_payload(Some(Delimiter::RightBracket))?;
        let candidate = self.comprehension_brackets[self.position].is_some();
        let open = self.take().expect("list opener is current");
        self.continuation_depth += 1;
        let previous = self.active_bounded_expression;
        if candidate {
            self.active_bounded_expression = Some(BoundedExpression::Comprehension);
        }
        let result = self.parse_list_contents(open.span());
        self.active_bounded_expression = previous;
        self.continuation_depth -= 1;
        result
    }

    fn parse_list_contents(&mut self, open: Span) -> ParseResult<Expression> {
        self.skip_layout();
        let mut values = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBracket)) {
            let marker = self.take_operator(Operator::Spread);
            let operand = self.parse_expression()?;
            self.skip_layout();
            if values.is_empty()
                && marker.is_none()
                && let Some(keyword) = self.take_keyword(Keyword::For)
            {
                return self.parse_comprehension(open, operand, keyword.span());
            }
            values.push(match marker {
                Some(marker) => ListItem::Spread {
                    marker: marker.span(),
                    operand,
                },
                None => ListItem::Element(operand),
            });
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
            if self.at_delimiter(Some(Delimiter::RightBracket)) {
                break;
            }
        }
        let close = self.expect_delimiter(Delimiter::RightBracket, "list is not closed")?;
        let span = self.span(open.start(), close.span().end());
        Ok(Expression::new(ExpressionKind::List(values), span))
    }

    fn parse_comprehension(
        &mut self,
        open: Span,
        projection: Expression,
        for_span: Span,
    ) -> ParseResult<Expression> {
        self.skip_layout();
        let (index, binding) = self.parse_for_binders()?;
        self.skip_layout();
        let in_span = self
            .expect_keyword(Keyword::In, "for binding requires `in`")?
            .span();
        self.skip_layout();
        let iterable = self.parse_expression()?;
        self.skip_layout();
        let filter = if let Some(keyword) = self.take_keyword(Keyword::If) {
            self.skip_layout();
            let guard = self.parse_expression()?;
            self.skip_layout();
            Some((keyword.span(), guard))
        } else {
            None
        };
        let close = self
            .expect_delimiter(
                Delimiter::RightBracket,
                "expected `]` after list comprehension",
            )?
            .span();
        if let Some(spans) = &mut self.format_spans {
            spans.comprehension_keywords.extend([for_span, in_span]);
            spans
                .comprehension_keywords
                .extend(filter.iter().map(|(span, _)| *span));
        }
        self.completed_bounded_expressions += 1;
        self.last_bounded_expression = Some(BoundedExpression::Comprehension);
        Ok(Expression::new(
            ExpressionKind::ListComprehension(Box::new(ListComprehension {
                open,
                projection,
                for_span,
                index,
                binding,
                in_span,
                iterable,
                filter,
                close,
            })),
            self.span(open.start(), close.end()),
        ))
    }

    fn parse_record(&mut self) -> ParseResult<Expression> {
        self.enter_payload(Some(Delimiter::RightBrace))?;
        let open = self.take().expect("record opener is current");
        self.continuation_depth += 1;
        self.skip_layout();
        let mut entries = Vec::new();
        while !self.at_delimiter(Some(Delimiter::RightBrace)) {
            let start = self.current_span()?;
            let key = match self.current_kind() {
                Some(TokenKind::Identifier) => RecordKey::Identifier(self.parse_identifier()?),
                Some(TokenKind::SingleQuoted) => {
                    RecordKey::SingleQuoted(self.take().expect("record key is current").span())
                }
                Some(TokenKind::DoubleQuoteStart) => {
                    RecordKey::DoubleQuoted(self.parse_double_quoted(false)?)
                }
                Some(_) => return Err(self.invalid_here("expected a record key")),
                None => return Err(self.incomplete_here(IncompleteReason::Expression)),
            };
            self.skip_inline();
            let value = if let RecordKey::Identifier(name) = &key {
                self.parse_record_field_value(*name, "record entry requires `:`")?
            } else {
                self.expect_operator(Operator::Colon, "record entry requires `:`")?;
                self.skip_layout();
                self.parse_expression()?
            };
            let span = self.span(start.start(), value.span().end());
            entries.push(RecordEntry { key, value, span });
            self.skip_layout();
            if self.take_operator(Operator::Comma).is_none() {
                break;
            }
            self.skip_layout();
            if self.at_delimiter(Some(Delimiter::RightBrace)) {
                break;
            }
        }
        let close = self.expect_delimiter(Delimiter::RightBrace, "record is not closed")?;
        self.continuation_depth -= 1;
        let span = self.span(open.span().start(), close.span().end());
        Ok(Expression::new(ExpressionKind::Record(entries), span))
    }

    fn at_shorthand_end(&self) -> bool {
        self.next_non_layout_position(self.position)
            .is_some_and(|position| {
                matches!(
                    self.tokens[position].kind(),
                    TokenKind::Operator(Operator::Comma)
                        | TokenKind::Delimiter(Delimiter::RightBrace)
                )
            })
    }

    fn parse_record_field_value(
        &mut self,
        name: Identifier,
        message: &str,
    ) -> ParseResult<Expression> {
        self.check_cancelled()?;
        if self.at_shorthand_end() {
            let span = name.span();
            return Ok(Expression::new(
                ExpressionKind::Name(NameReference { name, span }),
                span,
            ));
        }
        self.expect_operator(Operator::Colon, message)?;
        self.skip_layout();
        self.parse_expression()
    }

    fn parse_grouped_job(&mut self) -> ParseResult<Expression> {
        self.enter_payload(None)?;
        let comma = self.group_commas[self.position];
        let has_chain = self.group_has_chain[self.position];
        let open = self.take().expect("group opener is current");
        self.continuation_depth += 1;
        self.skip_layout();
        let in_tuple = !has_chain && comma.is_some_and(|comma| self.starts_tuple_head(comma));
        self.tuple_groups += usize::from(in_tuple);
        let result = self.parse_group_contents(open, comma);
        self.tuple_groups -= usize::from(in_tuple);
        self.continuation_depth -= 1;
        result
    }

    fn parse_group_contents(
        &mut self,
        open: Token,
        comma: Option<usize>,
    ) -> ParseResult<Expression> {
        self.skip_layout();
        if self.current_kind() == Some(TokenKind::Identifier)
            && self.name_is_assignment()
            && let Some(token) = self.next_non_inline(self.position + 1)
            && token.kind() != TokenKind::Operator(Operator::Assign)
        {
            return Err(self.invalid_at(token.span(), "compound assignment requires a statement"));
        }
        let chain = if let Some(comma) = comma
            && self.starts_tuple_head(comma)
        {
            let first = self.parse_expression()?;
            self.skip_layout();
            if self.position == comma {
                let tuple = self.parse_tuple_tail(open, first, Self::parse_expression)?;
                let span = tuple.span;
                return Ok(Expression::new(ExpressionKind::Tuple(tuple), span));
            }
            let span = first.span();
            let pipeline =
                self.parse_pipeline_suffix(Stage::new(StageKind::Expression(first), span))?;
            let and = self.parse_and_suffix(pipeline)?;
            self.parse_conditional_suffix(and)?
        } else {
            self.parse_conditional_chain()?
        };
        self.skip_layout();
        if self.current_kind() == Some(TokenKind::Operator(Operator::Background)) {
            return Err(self.invalid_here("backgrounding is forbidden inside a grouped job"));
        }
        let close =
            self.expect_delimiter(Delimiter::RightParenthesis, "grouped job is not closed")?;
        let span = self.span(open.span().start(), close.span().end());
        Ok(Expression::new(
            ExpressionKind::GroupedJob(Box::new(chain)),
            span,
        ))
    }

    fn starts_tuple_head(&self, comma: usize) -> bool {
        if self.starts_expression_stage() {
            return true;
        }
        let Some(head) = self.current().copied() else {
            return false;
        };
        if head.kind() != TokenKind::Identifier {
            return false;
        }
        let Some(next) = self.next_non_layout_position(self.position + 1) else {
            return false;
        };
        if next == comma {
            return head.is_adjacent_to(&self.tokens[comma])
                && self
                    .next_non_layout_position(comma + 1)
                    .is_none_or(|after| {
                        self.tokens[after].kind()
                            != TokenKind::Delimiter(Delimiter::RightParenthesis)
                    });
        }
        // A shorthand field is also an existing command interpolation.
        self.tokens[next].kind() == TokenKind::Delimiter(Delimiter::LeftBrace)
            && self
                .next_non_layout_position(next + 1)
                .is_some_and(|field| {
                    self.tokens[field].kind() == TokenKind::Identifier
                        && self
                            .next_non_layout_position(field + 1)
                            .is_some_and(|colon| {
                                let token = &self.tokens[colon];
                                token.kind() == TokenKind::Operator(Operator::Colon)
                                    && !self.tokens.get(colon + 1).is_some_and(|second| {
                                        second.kind() == TokenKind::Operator(Operator::Colon)
                                            && token.is_adjacent_to(second)
                                    })
                            })
                })
    }

    fn parse_tuple<T>(
        &mut self,
        parse_element: fn(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<TupleSyntax<T>> {
        self.enter_payload(None)?;
        let open = self.take().expect("tuple opener is current");
        self.skip_layout();
        let first = parse_element(self)?;
        self.skip_layout();
        self.parse_tuple_tail(open, first, parse_element)
    }

    fn parse_tuple_tail<T>(
        &mut self,
        open: Token,
        first: T,
        parse_element: fn(&mut Self) -> ParseResult<T>,
    ) -> ParseResult<TupleSyntax<T>> {
        let first_comma =
            self.expect_operator(Operator::Comma, "tuple requires at least two slots")?;
        let mut commas = vec![first_comma.span()];
        let mut elements = vec![first];
        let mut trailing_comma = None;
        loop {
            self.check_cancelled()?;
            self.skip_layout();
            elements.push(parse_element(self)?);
            self.skip_layout();
            let Some(comma) = self.take_operator(Operator::Comma) else {
                break;
            };
            commas.push(comma.span());
            self.skip_layout();
            if self.at_delimiter(Some(Delimiter::RightParenthesis)) {
                trailing_comma = Some(comma.span());
                break;
            }
        }
        let close = self.expect_delimiter(Delimiter::RightParenthesis, "tuple is not closed")?;
        self.completed_tuples += 1;
        if let Some(spans) = &mut self.format_spans {
            spans.spaced_commas.extend_from_slice(&commas);
            spans.tuple_trailing_commas.extend(trailing_comma);
        }
        Ok(TupleSyntax {
            elements,
            open: open.span(),
            commas,
            close: close.span(),
            span: self.span(open.span().start(), close.span().end()),
        })
    }

    fn binary(
        &self,
        left: Expression,
        operator: BinaryOperator,
        operator_span: Span,
        right: Expression,
    ) -> Expression {
        let span = self.span(left.span().start(), right.span().end());
        Expression::new(
            ExpressionKind::Binary(BinaryExpression {
                left: Box::new(left),
                operator: AstNode::new(operator, operator_span),
                right: Box::new(right),
            }),
            span,
        )
    }

    fn parse_identifier(&mut self) -> ParseResult<Identifier> {
        match self.take() {
            Some(token) if token.kind() == TokenKind::Identifier => {
                Ok(Identifier::new(token.span()))
            }
            Some(token) => Err(self.invalid_at(token.span(), "expected an identifier")),
            None => Err(self.incomplete_here(IncompleteReason::Expression)),
        }
    }

    fn parse_name_reference(&mut self) -> ParseResult<NameReference> {
        let name = self.parse_identifier()?;
        Ok(NameReference {
            name,
            span: name.span(),
        })
    }

    fn name_is_assignment(&self) -> bool {
        self.next_non_inline(self.position + 1)
            .is_some_and(|token| {
                matches!(
                    token.kind(),
                    TokenKind::Operator(
                        Operator::Assign
                            | Operator::AddAssign
                            | Operator::SubtractAssign
                            | Operator::MultiplyAssign
                            | Operator::DivideAssign
                            | Operator::RemainderAssign
                    )
                )
            })
    }

    fn name_is_indexed_assignment(&self) -> bool {
        let Some(open) = self.next_non_inline_position(self.position + 1) else {
            return false;
        };
        if self.tokens[open].kind() != TokenKind::Delimiter(Delimiter::LeftBracket) {
            return false;
        }
        let close = self.delimiter_ends[open];
        close > open
            && self
                .next_non_inline(close + 1)
                .is_some_and(|token| token.kind() == TokenKind::Operator(Operator::Assign))
    }

    fn starts_expression_stage(&self) -> bool {
        match self.current_kind() {
            Some(TokenKind::Identifier) => {
                let next_position = self.next_non_inline_position(self.position + 1);
                let next = next_position.and_then(|position| self.tokens.get(position));
                if self.value_chain_depth > 0
                    && next.is_none_or(|token| {
                        matches!(
                            token.kind(),
                            TokenKind::Newline
                                | TokenKind::Operator(
                                    Operator::Semicolon
                                        | Operator::Pipe
                                        | Operator::PipeBoth
                                        | Operator::And
                                        | Operator::Or
                                        | Operator::Background
                                )
                                | TokenKind::Delimiter(
                                    Delimiter::RightParenthesis
                                        | Delimiter::RightBracket
                                        | Delimiter::RightBrace
                                )
                        )
                    })
                {
                    return true;
                }
                if self.control_condition_depth > 0
                    && next.is_some_and(|token| {
                        token.kind() == TokenKind::Delimiter(Delimiter::LeftBrace)
                    })
                {
                    return true;
                }
                if self
                    .match_expression_header_depth
                    .is_some_and(|depth| depth + 1 == self.continuation_depth)
                    && next_position.is_some_and(|open| {
                        self.tokens[open].kind() == TokenKind::Delimiter(Delimiter::LeftBrace)
                            && self.after_payload(open).is_some_and(|after| {
                                self.tokens[after].kind()
                                    == TokenKind::Delimiter(Delimiter::RightParenthesis)
                            })
                    })
                {
                    return true;
                }
                if let (Some(position), Some(next)) = (next_position, next)
                    && next.kind() == TokenKind::Operator(Operator::Minus)
                    && !self
                        .current()
                        .is_some_and(|current| current.is_adjacent_to(next))
                    && self.tokens.get(position + 1).is_some_and(|second| {
                        second.kind() == TokenKind::Operator(Operator::Minus)
                            && next.is_adjacent_to(second)
                    })
                {
                    return false;
                }
                next.is_some_and(|token| {
                    matches!(
                        token.kind(),
                        TokenKind::Delimiter(Delimiter::LeftParenthesis | Delimiter::LeftBracket)
                            | TokenKind::Operator(
                                Operator::Colon
                                    | Operator::Dot
                                    | Operator::Equal
                                    | Operator::NotEqual
                                    | Operator::Less
                                    | Operator::LessEqual
                                    | Operator::Greater
                                    | Operator::GreaterEqual
                                    | Operator::Plus
                                    | Operator::Minus
                                    | Operator::Star
                                    | Operator::Slash
                                    | Operator::Percent
                                    | Operator::Range
                                    | Operator::RangeInclusive
                            )
                    )
                }) || (next
                    .is_some_and(|token| token.kind() == TokenKind::Operator(Operator::Colon))
                    && self
                        .next_non_inline(self.position + 2)
                        .is_some_and(|token| token.kind() == TokenKind::Operator(Operator::Colon)))
            }
            Some(
                TokenKind::AtWord
                | TokenKind::Number(_)
                | TokenKind::SingleQuoted
                | TokenKind::DoubleQuoteStart
                | TokenKind::Keyword(
                    Keyword::Null | Keyword::True | Keyword::False | Keyword::If | Keyword::Match,
                )
                | TokenKind::Delimiter(
                    Delimiter::LeftParenthesis | Delimiter::LeftBracket | Delimiter::LeftBrace,
                )
                | TokenKind::Operator(Operator::Bang | Operator::Plus | Operator::Minus),
            ) => true,
            _ => false,
        }
    }

    fn starts_forced_command(&self) -> bool {
        let Some(marker) = self.current() else {
            return false;
        };
        if marker.kind() != TokenKind::Operator(Operator::Caret) {
            return false;
        }
        self.tokens
            .get(self.position + 1)
            .is_some_and(|next| marker.is_adjacent_to(next) && can_start_word(next.kind()))
    }

    fn starts_closure(&self) -> bool {
        let Some(open) = self.current() else {
            return false;
        };
        open.kind() == TokenKind::Delimiter(Delimiter::LeftBrace)
            && self.tokens.get(self.position + 1).is_some_and(|marker| {
                open.is_adjacent_to(marker)
                    && matches!(
                        marker.kind(),
                        TokenKind::Operator(Operator::Pipe | Operator::Or)
                    )
            })
    }

    fn starts_nominal_record(&self) -> bool {
        if self.current_kind() != Some(TokenKind::Delimiter(Delimiter::LeftBrace)) {
            return false;
        }
        let Some(first) = self.next_non_layout_position(self.position + 1) else {
            return false;
        };
        match self.tokens[first].kind() {
            TokenKind::Delimiter(Delimiter::RightBrace) => {
                if self.match_expression_header_depth == Some(self.continuation_depth) {
                    return false;
                }
                // An empty brace at the end of a new loop header is its body.
                if self.loop_header_depth == Some(self.continuation_depth)
                    && self.next_non_inline(first + 1).is_none_or(|after| {
                        matches!(
                            after.kind(),
                            TokenKind::Newline
                                | TokenKind::Delimiter(Delimiter::RightBrace)
                                | TokenKind::Operator(Operator::Semicolon)
                        )
                    })
                {
                    return false;
                }
                self.if_expression_header_depth != Some(self.continuation_depth)
                    || self
                        .next_non_layout_position(first + 1)
                        .is_some_and(|after| {
                            self.tokens[after].kind() != TokenKind::Keyword(Keyword::Else)
                        })
            }
            TokenKind::Identifier => {
                self.next_non_layout_position(first + 1)
                    .is_some_and(|position| {
                        let colon = &self.tokens[position];
                        (colon.kind() == TokenKind::Operator(Operator::Colon)
                            && !self.tokens.get(position + 1).is_some_and(|second| {
                                second.kind() == TokenKind::Operator(Operator::Colon)
                                    && colon.is_adjacent_to(second)
                            }))
                            || (self.block_header_depth != Some(self.continuation_depth)
                                && matches!(
                                    colon.kind(),
                                    TokenKind::Operator(Operator::Comma)
                                        | TokenKind::Delimiter(Delimiter::RightBrace)
                                ))
                    })
            }
            _ => false,
        }
    }

    fn starts_redirection(&self) -> bool {
        matches!(
            self.current_kind(),
            Some(TokenKind::Operator(
                Operator::Less | Operator::Greater | Operator::Append | Operator::Duplicate
            ))
        ) || self.io_number_before_redirection()
    }

    fn io_number_before_redirection(&self) -> bool {
        let Some(number) = self.current() else {
            return false;
        };
        if number.kind() != TokenKind::Number(NumberKind::Integer) {
            return false;
        }
        self.tokens.get(self.position + 1).is_some_and(|operator| {
            number.is_adjacent_to(operator)
                && matches!(
                    operator.kind(),
                    TokenKind::Operator(
                        Operator::Less | Operator::Greater | Operator::Append | Operator::Duplicate
                    )
                )
        })
    }

    fn at_command_end(&self) -> bool {
        if self.starts_closure() {
            return false;
        }
        matches!(
            self.current_kind(),
            None | Some(TokenKind::Newline)
                | Some(TokenKind::Operator(
                    Operator::Semicolon
                        | Operator::Pipe
                        | Operator::PipeBoth
                        | Operator::And
                        | Operator::Or
                        | Operator::Background
                ))
                | Some(TokenKind::Delimiter(
                    Delimiter::RightParenthesis | Delimiter::RightBrace | Delimiter::RightBracket
                ))
        )
    }

    fn at_expression_end(&self) -> bool {
        matches!(
            self.current_kind(),
            None | Some(TokenKind::Newline)
                | Some(TokenKind::Operator(
                    Operator::Semicolon
                        | Operator::Pipe
                        | Operator::PipeBoth
                        | Operator::And
                        | Operator::Or
                        | Operator::Background
                        | Operator::Comma
                        | Operator::MatchArrow
                ))
                | Some(TokenKind::Delimiter(
                    Delimiter::RightParenthesis
                        | Delimiter::RightBrace
                        | Delimiter::RightBracket
                        | Delimiter::LeftBrace
                ))
        )
    }

    fn skip_inline(&mut self) {
        while matches!(
            self.current_kind(),
            Some(
                TokenKind::Whitespace
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
            )
        ) || (self.inline_newlines() && self.current_kind() == Some(TokenKind::Newline))
        {
            if (self.is_cancelled)() {
                break;
            }
            self.position += 1;
        }
    }

    fn inline_newlines(&self) -> bool {
        self.continuation_depth > 0 && self.match_arm_depth != Some(self.continuation_depth)
    }

    fn skip_layout(&mut self) {
        while matches!(
            self.current_kind(),
            Some(
                TokenKind::Whitespace
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
                    | TokenKind::Newline
            )
        ) {
            if (self.is_cancelled)() {
                break;
            }
            self.position += 1;
        }
    }

    fn skip_separators(&mut self) {
        while matches!(
            self.current_kind(),
            Some(
                TokenKind::Whitespace
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
                    | TokenKind::Newline
                    | TokenKind::Operator(Operator::Semicolon)
            )
        ) {
            if (self.is_cancelled)() {
                break;
            }
            self.position += 1;
        }
    }

    fn skip_separators_with_documentation(&mut self) -> Option<DocumentationBlock> {
        let mut lines = Vec::new();
        let mut newlines_after_documentation = 0usize;

        while let Some(token) = self.current().copied() {
            if (self.is_cancelled)() {
                break;
            }
            match token.kind() {
                TokenKind::DocumentationComment => {
                    if !lines.is_empty() && newlines_after_documentation != 1 {
                        lines.clear();
                    }
                    lines.push(token.span());
                    newlines_after_documentation = 0;
                    self.position += 1;
                }
                TokenKind::Newline => {
                    if !lines.is_empty() {
                        newlines_after_documentation += 1;
                        if newlines_after_documentation > 1 {
                            lines.clear();
                            newlines_after_documentation = 0;
                        }
                    }
                    self.position += 1;
                }
                TokenKind::Whitespace => self.position += 1,
                TokenKind::Comment
                | TokenKind::LineContinuation
                | TokenKind::Operator(Operator::Semicolon) => {
                    lines.clear();
                    newlines_after_documentation = 0;
                    self.position += 1;
                }
                _ => break,
            }
        }

        (!lines.is_empty() && newlines_after_documentation == 1)
            .then_some(DocumentationBlock { lines })
    }

    fn synchronize(&mut self, closing: Option<Delimiter>) {
        let mut delimiters = Vec::new();
        while let Some(token) = self.current().copied() {
            if (self.is_cancelled)() {
                break;
            }
            if delimiters.is_empty() {
                if closing.is_some_and(|delimiter| token.kind() == TokenKind::Delimiter(delimiter))
                {
                    break;
                }
                if matches!(
                    token.kind(),
                    TokenKind::Newline
                        | TokenKind::Operator(Operator::Semicolon | Operator::Background)
                ) {
                    self.position += 1;
                    break;
                }
            }

            match token.kind() {
                TokenKind::Delimiter(
                    delimiter @ (Delimiter::LeftParenthesis
                    | Delimiter::LeftBracket
                    | Delimiter::LeftBrace),
                ) => delimiters.push(delimiter),
                TokenKind::Delimiter(
                    Delimiter::RightParenthesis | Delimiter::RightBracket | Delimiter::RightBrace,
                ) if !delimiters.is_empty() => {
                    delimiters.pop();
                }
                _ => {}
            }
            self.position += 1;
        }
    }

    fn at_statement_separator(&self) -> bool {
        matches!(
            self.current_kind(),
            Some(TokenKind::Newline | TokenKind::Operator(Operator::Semicolon))
        )
    }

    fn at_delimiter(&self, delimiter: Option<Delimiter>) -> bool {
        delimiter
            .is_some_and(|delimiter| self.current_kind() == Some(TokenKind::Delimiter(delimiter)))
    }

    fn at_keyword(&self, keyword: Keyword) -> bool {
        self.current_kind() == Some(TokenKind::Keyword(keyword))
    }

    fn take_keyword(&mut self, keyword: Keyword) -> Option<Token> {
        if self.at_keyword(keyword) {
            self.take()
        } else {
            None
        }
    }

    fn expect_keyword(&mut self, keyword: Keyword, message: &str) -> ParseResult<Token> {
        self.take_keyword(keyword)
            .ok_or_else(|| self.expected(message, IncompleteReason::Expression))
    }

    fn expect_contextual_identifier(
        &mut self,
        spelling: &str,
        message: &str,
    ) -> ParseResult<Token> {
        let matches = self.current().is_some_and(|token| {
            token.kind() == TokenKind::Identifier
                && self.source.slice(token.span()).ok() == Some(spelling)
        });
        if matches {
            Ok(self
                .take()
                .expect("matching contextual identifier is current"))
        } else {
            Err(self.expected(message, IncompleteReason::Expression))
        }
    }

    fn take_operator(&mut self, operator: Operator) -> Option<Token> {
        if self.current_kind() == Some(TokenKind::Operator(operator)) {
            self.take()
        } else {
            None
        }
    }

    fn expect_operator(&mut self, operator: Operator, message: &str) -> ParseResult<Token> {
        self.take_operator(operator)
            .ok_or_else(|| self.expected(message, IncompleteReason::Expression))
    }

    fn take_delimiter(&mut self, delimiter: Delimiter) -> Option<Token> {
        if self.current_kind() == Some(TokenKind::Delimiter(delimiter)) {
            self.take()
        } else {
            None
        }
    }

    fn expect_delimiter(&mut self, delimiter: Delimiter, message: &str) -> ParseResult<Token> {
        self.take_delimiter(delimiter)
            .ok_or_else(|| self.expected(message, IncompleteReason::Expression))
    }

    fn expected(&self, message: &str, reason: IncompleteReason) -> ParseError {
        if self.is_end() {
            self.incomplete_here(reason)
        } else {
            self.invalid_here(message)
        }
    }

    fn next_non_inline(&self, position: usize) -> Option<&Token> {
        self.next_non_inline_position(position)
            .and_then(|position| self.tokens.get(position))
    }

    fn next_non_inline_position(&self, mut position: usize) -> Option<usize> {
        while let Some(token) = self.tokens.get(position) {
            if !matches!(
                token.kind(),
                TokenKind::Whitespace
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
            ) {
                return Some(position);
            }
            position += 1;
        }
        None
    }

    fn next_non_layout_position(&self, mut position: usize) -> Option<usize> {
        while let Some(token) = self.tokens.get(position) {
            if !matches!(
                token.kind(),
                TokenKind::Whitespace
                    | TokenKind::Newline
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
            ) {
                return Some(position);
            }
            position += 1;
        }
        None
    }

    fn bracket_is_followed_by_call(&self) -> bool {
        let close = self.delimiter_ends[self.position];
        if close <= self.position {
            return false;
        }
        self.postfix_layout_end(close + 1).is_some_and(|position| {
            self.tokens[position].kind() == TokenKind::Delimiter(Delimiter::LeftParenthesis)
        })
    }

    fn postfix_layout_end(&self, mut position: usize) -> Option<usize> {
        while let Some(token) = self.tokens.get(position) {
            if matches!(
                token.kind(),
                TokenKind::Whitespace
                    | TokenKind::Comment
                    | TokenKind::DocumentationComment
                    | TokenKind::LineContinuation
            ) || (self.inline_newlines() && token.kind() == TokenKind::Newline)
            {
                position += 1;
                continue;
            }
            return Some(position);
        }
        None
    }

    fn current(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn current_kind(&self) -> Option<TokenKind> {
        self.current().map(Token::kind)
    }

    fn current_span(&self) -> ParseResult<Span> {
        self.current()
            .map(Token::span)
            .ok_or_else(|| self.incomplete_here(IncompleteReason::Expression))
    }

    fn take(&mut self) -> Option<Token> {
        let token = self.current().copied()?;
        self.position += 1;
        Some(token)
    }

    fn previous_end(&self) -> usize {
        self.tokens
            .get(self.position.saturating_sub(1))
            .map_or(0, |token| token.span().end())
    }

    fn is_end(&self) -> bool {
        self.position >= self.tokens.len()
    }

    fn check_cancelled(&self) -> ParseResult<()> {
        if (self.is_cancelled)() {
            Err(ParseError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn span(&self, start: usize, end: usize) -> Span {
        self.source
            .span(start..end)
            .expect("parser combines source-local token boundaries")
    }

    fn incomplete_here(&self, reason: IncompleteReason) -> ParseError {
        let span = self.current().map_or_else(
            || self.span(self.source.len(), self.source.len()),
            Token::span,
        );
        self.incomplete_at(reason, span)
    }

    fn incomplete_at(&self, reason: IncompleteReason, span: Span) -> ParseError {
        ParseError::Incomplete(IncompleteInput::new(reason, span))
    }

    fn invalid_here(&self, message: &str) -> ParseError {
        let span = self.current().map_or_else(
            || self.span(self.source.len(), self.source.len()),
            Token::span,
        );
        self.invalid_at(span, message)
    }

    fn invalid_at(&self, span: Span, message: &str) -> ParseError {
        ParseError::Invalid(Box::new(
            Diagnostic::new(Severity::Error, "OP1000", message).with_primary(span, message),
        ))
    }
}

fn can_start_word(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Identifier
            | TokenKind::Keyword(_)
            | TokenKind::Number(_)
            | TokenKind::WordText
            | TokenKind::BareEscape
            | TokenKind::SingleQuoted
            | TokenKind::DoubleQuoteStart
            | TokenKind::InterpolationStart
    ) || is_bare_word_token(kind)
}

fn is_bare_word_token(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Identifier
            | TokenKind::Keyword(_)
            | TokenKind::Number(_)
            | TokenKind::WordText
            | TokenKind::AtWord
            | TokenKind::Operator(
                Operator::Assign
                    | Operator::AddAssign
                    | Operator::SubtractAssign
                    | Operator::MultiplyAssign
                    | Operator::DivideAssign
                    | Operator::RemainderAssign
                    | Operator::Equal
                    | Operator::NotEqual
                    | Operator::Plus
                    | Operator::Minus
                    | Operator::Star
                    | Operator::Slash
                    | Operator::Percent
                    | Operator::Bang
                    | Operator::Range
                    | Operator::RangeInclusive
                    | Operator::Arrow
                    | Operator::MatchArrow
                    | Operator::Dot
                    | Operator::Comma
                    | Operator::Colon
                    | Operator::Caret
            )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn cancellation_is_polled_during_shorthand_field_parsing_after_lexing() {
        for prefix in ["let fields = {", "let fields = Item {", "let Item {"] {
            let suffix = if prefix == "let Item {" {
                "} = item"
            } else {
                "}"
            };
            let file = SourceFile::new(
                crate::SourceId::new(81),
                "record.opaal",
                format!("{prefix}{}{suffix}", vec!["value"; 512].join(",")),
            );
            let lex_polls = AtomicUsize::new(0);
            lex_opaal_with_control(&file, &|| {
                lex_polls.fetch_add(1, Ordering::Relaxed);
                false
            })
            .unwrap();
            let polls = AtomicUsize::new(0);
            let outcome = parse_opaal_with_control(&file, &|| {
                polls.fetch_add(1, Ordering::Relaxed) >= lex_polls.load(Ordering::Relaxed) + 20
            });
            assert_eq!(outcome, ControlledParseOutcome::Cancelled);
            assert!(matches!(parse_opaal(&file), ParseOutcome::Complete(_)));
        }
    }
}
