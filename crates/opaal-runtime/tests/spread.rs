#![forbid(unsafe_code)]

//! Explicit list spread (`...{expression}`) expands one `List` into zero or more
//! command arguments, and every ineligible spread value or element is a
//! source-spanned runtime error. Ordinary-word list rejection is covered by
//! `expansion.rs`; this file covers the spread item.

use std::ffi::OsStr;
use std::path::Path;

use opaal_runtime::builtin::standard_registry;
use opaal_runtime::eval::{ExpandedWord, RuntimeErrorKind, expand_spread};
use opaal_runtime::plan::plan_pipeline;
use opaal_runtime::resolve::ExecutableProbe;
use opaal_runtime::{
    BindingMutability, Environment, FiniteFloat, ScopeError, ScopeStack, Table, Value,
};
use opaal_syntax::{
    CommandItemKind, CommandStage, Expression, ParseOutcome, SourceFile, SourceId, Span, StageKind,
    StatementKind, parse_opaal,
};

#[path = "support/numeric.rs"]
mod numeric;

fn source(text: &str) -> SourceFile {
    SourceFile::new(SourceId::new(1), "test.opaal", text)
}

fn command(file: &SourceFile) -> CommandStage {
    let script = match parse_opaal(file) {
        ParseOutcome::Complete(script) => script,
        other => panic!("source did not parse: {other:?}"),
    };
    let statement = &script.statements()[0];
    let StatementKind::Job(job) = statement.kind() else {
        panic!("expected a bare command statement");
    };
    let pipeline = &job.chain.or_terms()[0].and_terms()[0];
    let StageKind::Command(stage) = pipeline.stages()[0].kind() else {
        panic!("expected a command stage");
    };
    stage.clone()
}

/// The first spread item of a bare command: its expression and whole item span.
fn spread_item(stage: &CommandStage) -> (Expression, Span) {
    for item in &stage.items {
        if let CommandItemKind::Spread(expression) = item.kind() {
            return (expression.clone(), item.span());
        }
    }
    panic!("command has no spread item");
}

/// Expands the first spread item of a single-command source in the given scope.
fn expand_in(text: &str, scope: &mut ScopeStack) -> Result<Vec<ExpandedWord>, RuntimeErrorKind> {
    let file = source(text);
    let stage = command(&file);
    let (expression, item_span) = spread_item(&stage);
    expand_spread(&expression, item_span, &file, scope).map_err(|error| error.kind().clone())
}

fn bind(scope: &mut ScopeStack, name: &str, value: Value) {
    scope
        .declare(name, BindingMutability::Immutable, &value)
        .unwrap();
}

fn values(words: &[ExpandedWord]) -> Vec<&OsStr> {
    words.iter().map(ExpandedWord::value).collect()
}

#[test]
fn spread_expands_a_list_into_multiple_arguments() {
    let mut scope = ScopeStack::new();
    bind(
        &mut scope,
        "args",
        Value::list(vec![Value::string("status"), Value::string("--short")]),
    );
    let words = expand_in("git ...{args}", &mut scope).unwrap();
    assert_eq!(
        values(&words),
        [OsStr::new("status"), OsStr::new("--short")]
    );
}

#[test]
fn an_empty_list_spread_contributes_no_arguments() {
    let mut scope = ScopeStack::new();
    bind(&mut scope, "none", Value::list(vec![]));
    let words = expand_in("git ...{none}", &mut scope).unwrap();
    assert!(words.is_empty());
}

#[test]
fn each_element_uses_its_canonical_word_encoding() {
    let mut scope = ScopeStack::new();
    bind(
        &mut scope,
        "mix",
        Value::list(vec![
            Value::Int(-7),
            Value::Bool(true),
            Value::Path(opaal_runtime::NativePath::new("/etc/hosts")),
        ]),
    );
    let words = expand_in("show ...{mix}", &mut scope).unwrap();
    assert_eq!(
        values(&words),
        [
            OsStr::new("-7"),
            OsStr::new("true"),
            OsStr::new("/etc/hosts"),
        ]
    );
}

#[test]
fn number_annotations_admit_concrete_words_and_preserve_argv_order() {
    struct ForwardProbe;
    impl ExecutableProbe for ForwardProbe {
        fn is_executable(&self, path: &OsStr) -> bool {
            path == OsStr::new("/tools/forward")
        }
    }

    let program = numeric::load(
        "let whole: Number = 2\nlet fraction: Number = 2.5\n\
         let args: List[Number] = [whole, fraction]\nlet empty: List[Number] = []\n\
         ^/tools/forward '{literal}' {whole} {fraction} ...{args} ...{empty}",
    );
    let root = program.graph().root();
    let file = program.sources().source(root).unwrap();
    let script = program.sources().script(root).unwrap();
    let StatementKind::Job(job) = script.statements().last().unwrap().kind() else {
        panic!("source must end in a command job");
    };
    let fraction = Value::Float(FiniteFloat::new(2.5).unwrap());
    let mut scope = ScopeStack::new();
    bind(&mut scope, "whole", Value::Int(2));
    bind(&mut scope, "fraction", fraction.clone());
    bind(
        &mut scope,
        "args",
        Value::list(vec![Value::Int(2), fraction]),
    );
    bind(&mut scope, "empty", Value::list(vec![]));
    let plan = plan_pipeline(
        &job.chain.or_terms()[0].and_terms()[0],
        Path::new("/project"),
        file,
        &mut scope,
        &Environment::new(),
        &standard_registry(),
        &ForwardProbe,
    )
    .unwrap();
    assert_eq!(
        values(plan.stages()[0].argv()),
        ["/tools/forward", "{literal}", "2", "2.5", "2", "2.5"].map(OsStr::new),
    );
}

#[test]
fn an_empty_element_is_one_argument_without_provenance() {
    let mut scope = ScopeStack::new();
    bind(&mut scope, "args", Value::list(vec![Value::string("")]));
    let words = expand_in("show ...{args}", &mut scope).unwrap();
    assert_eq!(words.len(), 1);
    assert_eq!(words[0].value(), OsStr::new(""));
    assert!(words[0].parts().is_empty());
}

#[test]
fn a_non_list_spread_value_is_an_error_at_the_item() {
    let mut scope = ScopeStack::new();
    bind(&mut scope, "one", Value::string("solo"));
    let file = source("git ...{one}");
    let stage = command(&file);
    let (expression, item_span) = spread_item(&stage);
    let error = expand_spread(&expression, item_span, &file, &mut scope).unwrap_err();
    assert_eq!(
        error.kind(),
        &RuntimeErrorKind::SpreadValueNotList { actual: "string" }
    );
    assert_eq!(error.span(), item_span);
}

#[test]
fn an_ineligible_element_reports_its_zero_based_index() {
    let mut scope = ScopeStack::new();
    bind(
        &mut scope,
        "args",
        Value::list(vec![Value::Int(1), Value::Null]),
    );
    assert_eq!(
        expand_in("show ...{args}", &mut scope).unwrap_err(),
        RuntimeErrorKind::SpreadElementNotWordEligible {
            index: 1,
            actual: "null",
        }
    );
}

#[test]
fn spread_never_recursively_flattens_a_nested_list() {
    let mut scope = ScopeStack::new();
    bind(
        &mut scope,
        "args",
        Value::list(vec![Value::list(vec![Value::Int(1)])]),
    );
    assert_eq!(
        expand_in("show ...{args}", &mut scope).unwrap_err(),
        RuntimeErrorKind::SpreadElementNotWordEligible {
            index: 0,
            actual: "list",
        }
    );
}

#[test]
fn a_table_is_never_word_eligible_so_rendering_cannot_become_serialization() {
    // A table reaching argv would make human presentation an implicit external
    // serialization step, which the value model forbids. It must be refused by
    // family, exactly as a record or a list is.
    let table = Table::new(
        vec!["name".to_owned(), "size".to_owned()],
        vec![vec![Value::string("a"), Value::Int(1)]],
    )
    .unwrap();

    let mut scope = ScopeStack::new();
    bind(&mut scope, "args", Value::list(vec![Value::from(table)]));
    assert_eq!(
        expand_in("show ...{args}", &mut scope).unwrap_err(),
        RuntimeErrorKind::SpreadElementNotWordEligible {
            index: 0,
            actual: "table",
        }
    );
}

#[test]
fn an_unknown_spread_binding_is_a_scope_error() {
    let mut scope = ScopeStack::new();
    assert_eq!(
        expand_in("git ...{missing}", &mut scope).unwrap_err(),
        RuntimeErrorKind::Scope(ScopeError::UnknownBinding("missing".to_owned()))
    );
}

#[test]
fn each_spread_word_carries_the_whole_item_span() {
    let mut scope = ScopeStack::new();
    bind(&mut scope, "args", Value::list(vec![Value::string("x")]));
    let file = source("git ...{args}");
    let stage = command(&file);
    let (expression, item_span) = spread_item(&stage);
    let words = expand_spread(&expression, item_span, &file, &mut scope).unwrap();
    assert_eq!(words[0].span(), item_span);
    assert_eq!(words[0].parts(), [item_span]);
}
