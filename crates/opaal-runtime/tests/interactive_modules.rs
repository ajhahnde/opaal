#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use opaal_platform::FakePlatform;
use opaal_runtime::eval::FakeClock;
use opaal_runtime::module::{
    ModuleCanonicalizer, ModuleId, ModulePathError, ModuleSourceError, ModuleSourceLoader,
};
use opaal_runtime::plan::SessionOptions;
use opaal_runtime::resolve::ExecutableProbe;
use opaal_runtime::session::{Session, SubmitOutcome};
use opaal_runtime::{Environment, Value};

#[derive(Default)]
struct Sources {
    text: RefCell<BTreeMap<PathBuf, String>>,
    reads: RefCell<Vec<PathBuf>>,
}

impl Sources {
    fn put(&self, path: &str, text: &str) {
        self.text
            .borrow_mut()
            .insert(PathBuf::from(path), text.to_owned());
    }
}

impl ModuleCanonicalizer for Sources {
    fn canonicalize(&self, candidate: &Path) -> Result<PathBuf, ModulePathError> {
        let candidate = candidate.components().collect::<PathBuf>();
        if self.text.borrow().contains_key(&candidate) {
            Ok(candidate)
        } else {
            Err(ModulePathError::new("missing source"))
        }
    }
}

impl ModuleSourceLoader for Sources {
    fn load(&self, module: &ModuleId) -> Result<Vec<u8>, ModuleSourceError> {
        self.reads.borrow_mut().push(module.path().to_path_buf());
        self.text
            .borrow()
            .get(module.path())
            .map(|text| text.as_bytes().to_vec())
            .ok_or_else(|| ModuleSourceError::new("missing source"))
    }
}

struct NoExecutables;
impl ExecutableProbe for NoExecutables {
    fn is_executable(&self, _: &std::ffi::OsStr) -> bool {
        panic!("pure initialization must not probe executables")
    }
}

fn session() -> Session {
    Session::new("/work", Environment::new(), SessionOptions::default())
}

#[test]
fn interactive_if_expressions_validate_known_arms_before_publication() {
    let mut session = session();
    let sources = Sources::default();
    submit(&mut session, &sources, "let earlier: String = 'two'");
    submit(&mut session, &sources, "let inferred = 'two'");
    submit(&mut session, &sources, "let list = [1, 2]");
    submit(
        &mut session,
        &sources,
        "def earlier_result() -> String { return 'two' }",
    );
    submit(
        &mut session,
        &sources,
        "def consume(value: Int) -> Int { return value }",
    );
    submit(&mut session, &sources, "let dynamic = {|value| value}");
    submit(&mut session, &sources, "import std::math as math");
    sources.put(
        "/work/values.opaal",
        "def saved() -> Int { return 2 }\nexport {saved}\n",
    );
    submit(&mut session, &sources, "import './values.opaal' as values");
    for (source, code) in [
        ("let rejected = if true { 1 } else { 'two' }", "SIG025"),
        ("let rejected = if true { 1 } else { earlier }", "SIG025"),
        ("let rejected = if true { 1 } else { (inferred) }", "SIG025"),
        ("let rejected = if true { 1 } else { list }", "SIG025"),
        (
            "let rejected = if true { 1 } else { earlier_result() }",
            "SIG025",
        ),
        ("consume(if true { 1 } else { 'two' })", "SIG025"),
        ("dynamic(if true { 1 } else { 'two' })", "SIG025"),
        (
            "let rejected = if true { 1 } else { math::nonexistent() }",
            "OPR002",
        ),
        (
            "let rejected = if true { 1 } else { math::nonexistent }",
            "MOD009",
        ),
        (
            "let rejected = if true { 1 } else { math::abs('two') }",
            "SIG004",
        ),
        (
            "let rejected = if true { 1 } else { consume('two') }",
            "SIG004",
        ),
        ("let rejected = if true { 1 } else { consume() }", "SIG003"),
        (
            "let rejected = if true { 1 } else { missing::call() }",
            "MOD009",
        ),
        (
            "let rejected = if true { 1 } else { values::missing() }",
            "MOD009",
        ),
        (
            "let rejected = if true { 1 } else { values::missing }",
            "MOD009",
        ),
        ("let rejected = if true { 1 } else { missing() }", "MOD009"),
        (
            "let rejected = if true { 1 } else if missing { 2 } else { 3 }",
            "MOD009",
        ),
    ] {
        let error = session
            .submit_with_source_loader(
                "cell",
                source,
                &sources,
                &sources,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert!(error.render().contains(code), "{}", error.render());
    }
    submit(
        &mut session,
        &sources,
        "def accept_any(value: Any) -> Any { return value }",
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "accept_any(if false { 1 } else { 'two' })"
        ),
        Value::string("two")
    );
    assert_eq!(
        submit(&mut session, &sources, "(if true { 1 } else { 2 })"),
        Value::Int(1)
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "(if false { @int(1) } else { values::saved() })"
        ),
        Value::Int(2)
    );
}

#[test]
fn conditional_arms_see_previously_selected_imports() {
    let mut session = session();
    let sources = Sources::default();
    sources.put(
        "/work/values.opaal",
        "def consume(value: Any) -> Any { return value }\nexport {consume}\n",
    );
    submit(
        &mut session,
        &sources,
        "import std::math::{abs as magnitude_of}",
    );
    submit(
        &mut session,
        &sources,
        "import './values.opaal'::{consume as prior_consume}",
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "(if false { 1 } else { magnitude_of(-2) })"
        ),
        Value::Int(2)
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "prior_consume(if false { 1 } else { 'two' })"
        ),
        Value::string("two")
    );
}

#[test]
fn interactive_empty_conditional_results_keep_type_evidence_across_cells() {
    let mut session = session();
    let sources = Sources::default();
    submit(
        &mut session,
        &sources,
        "def identity[T](value: T) -> T { return value }",
    );
    submit(
        &mut session,
        &sources,
        "mut selected = if true { [] } else { [1] }",
    );
    submit(&mut session, &sources, "let saved = (selected)");
    for text in [
        "identity(selected)",
        "identity((selected))",
        "identity(saved)",
        "identity((saved))",
    ] {
        assert_eq!(
            submit(&mut session, &sources, text),
            Value::list(Vec::new()),
            "{text}"
        );
    }
    submit(&mut session, &sources, "selected = 'mutable'");
    assert_eq!(
        submit(&mut session, &sources, "identity(selected)"),
        Value::string("mutable")
    );
    submit(
        &mut session,
        &sources,
        "let nested = [if true { [] } else { [1] }]",
    );
    assert_eq!(
        submit(&mut session, &sources, "identity(nested)"),
        Value::list(vec![Value::list(Vec::new())])
    );
}

fn submit(session: &mut Session, sources: &Sources, text: &str) -> Value {
    let (outcome, value) = session
        .submit_with_source_loader(
            "cell",
            text,
            sources,
            sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_or_else(|error| panic!("{}\n{text}", error.render()));
    assert_eq!(outcome, SubmitOutcome::Continued);
    value
}

#[test]
fn record_shorthand_survives_later_cells_and_restored_pattern_callbacks() {
    let sources = Sources::default();
    let mut session = session();
    submit(
        &mut session,
        &sources,
        "import std::list\ntype Item = {value: Int}",
    );
    submit(
        &mut session,
        &sources,
        "def make(value: Int) -> Item { let item = Item {value}; return item }",
    );
    submit(
        &mut session,
        &sources,
        "let pick = {|Item {value}: Item| -> Int value}",
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "list::map([make(3), make(7)], pick)"
        ),
        Value::list(vec![Value::Int(3), Value::Int(7)])
    );
    assert!(
        session
            .submit_with_source_loader(
                "failed",
                "let unpublished = {missing}",
                &sources,
                &sources,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new()
            )
            .is_err()
    );
    assert!(session.scope().get("unpublished").is_none());
    assert_eq!(
        submit(&mut session, &sources, "pick(make(9))"),
        Value::Int(9)
    );
}

#[test]
fn compound_assignments_survive_later_cells_restored_callbacks_and_failed_publication() {
    let sources = Sources::default();
    let mut session = session();
    submit(&mut session, &sources, "import std::math\nimport std::list");
    submit(
        &mut session,
        &sources,
        "def step(seed: Int) -> Int { mut total = seed; total += math::abs(@int(-2)); return total }",
    );
    assert_eq!(
        submit(&mut session, &sources, "list::map([1, 2], step)"),
        Value::list(vec![Value::Int(3), Value::Int(4)])
    );
    submit(&mut session, &sources, "mut total: Int = 7");
    submit(&mut session, &sources, "total +=\n2");
    assert_eq!(submit(&mut session, &sources, "total"), Value::Int(9));
    let failed = session.submit_with_source_loader(
        "failed",
        "let before = 3\ntotal /= 0\nlet unpublished = 4",
        &sources,
        &sources,
        &NoExecutables,
        &FakePlatform::full(),
        &FakeClock::new(),
        &mut Vec::new(),
    );
    assert!(failed.is_err());
    assert_eq!(
        submit(&mut session, &sources, "total + before"),
        Value::Int(12)
    );
    assert!(session.scope().get("unpublished").is_none());
    assert_eq!(
        submit(&mut session, &sources, "list::map([3], step)"),
        Value::list(vec![Value::Int(5)])
    );
}

#[test]
fn same_report_module_builds_and_formats_values_across_cells() {
    let sources = Sources::default();
    sources.put(
        "/work/report.opaal",
        include_str!("../../../tests/golden/data-processing/report.opaal"),
    );
    let mut session = session();
    submit(&mut session, &sources, "import './report.opaal' as report");
    submit(&mut session, &sources, "import std::data as data");
    submit(
        &mut session,
        &sources,
        "let report_value = report::build({jobs: []})",
    );
    let encoded = submit(&mut session, &sources, "data::json_encode(report_value)");
    assert_eq!(
        encoded,
        Value::bytes(
            include_str!("../../../tests/golden/data-processing/valid/empty.expected.json")
                .trim_end()
                .as_bytes()
                .to_vec()
        )
    );
    assert_eq!(
        *sources.reads.borrow(),
        [PathBuf::from("/work/report.opaal")]
    );
}

#[test]
fn canonical_snapshots_survive_source_changes_and_transitive_nominals() {
    let sources = Sources::default();
    sources.put("/work/model.opaal", "type Item = { value: Int }\ndef get(item: Item) -> Int { item.value }\nexport { Item, get }\n");
    sources.put(
        "/work/facade.opaal",
        "import './model.opaal' as model\nexport { model }\n",
    );
    let mut session = session();
    submit(&mut session, &sources, "import './facade.opaal' as api");
    submit(
        &mut session,
        &sources,
        "let item: api::model::Item = api::model::Item {value: 7}",
    );
    sources.put("/work/model.opaal", "invalid source after import");
    submit(&mut session, &sources, "import './model.opaal' as same");
    assert_eq!(
        submit(&mut session, &sources, "same::get(item)"),
        Value::Int(7)
    );
    assert_eq!(sources.reads.borrow().len(), 2);
}

#[test]
fn failed_initialization_does_not_publish_and_prior_statements_survive() {
    let sources = Sources::default();
    sources.put("/work/good.opaal", "let answer = 42\nexport { answer }\n");
    sources.put("/work/bad.opaal", "let broken = 1 / 0\nexport { broken }\n");
    let mut session = session();
    let error = session
        .submit_with_source_loader(
            "cell",
            "let before = 9\nimport './good.opaal' as good\nimport './bad.opaal' as bad",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(error.render().contains("bad.opaal"), "{}", error.render());
    assert_eq!(
        submit(&mut session, &sources, "before + good::answer"),
        Value::Int(51)
    );
    assert!(session.scope().get("bad::broken").is_none());
    sources.put("/work/bad.opaal", "let broken = 3\nexport { broken }\n");
    submit(&mut session, &sources, "import './bad.opaal' as bad");
    assert_eq!(submit(&mut session, &sources, "bad::broken"), Value::Int(3));
}

#[test]
fn local_source_capability_is_explicit_and_initializers_have_no_host() {
    let sources = Sources::default();
    sources.put(
        "/work/hostile.opaal",
        "^danger\nlet answer = 1\nexport { answer }\n",
    );
    let snapshot = opaal_runtime::NativeSessionSnapshot::from_snapshot(
        "/work",
        Vec::<(String, String)>::new(),
        opaal_runtime::HostEnvironmentLimits::OPAAL,
    )
    .unwrap();
    let mut session = Session::from_ambient_snapshot(snapshot, SessionOptions::default());
    let denied = session
        .submit_with_value(
            "cell",
            "import './hostile.opaal' as hostile",
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(denied.render().contains("MOD013"));
    assert!(sources.reads.borrow().is_empty());
    let denied = session
        .submit_with_source_loader(
            "cell",
            "import './hostile.opaal' as hostile",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(denied.render().contains("hostile.opaal"));
    assert!(session.scope().get("hostile::answer").is_none());
}

#[test]
fn dependency_and_cell_share_the_step_budget_and_failed_cells_can_retry() {
    use opaal_runtime::eval::{CancellationToken, EvalLimits, ResourceBudget};
    let sources = Sources::default();
    sources.put("/work/a.opaal", "let answer = 42\nexport { answer }\n");
    let run = |steps, text: &str| {
        let mut session = session();
        let limits =
            EvalLimits::pure_opaal(CancellationToken::never(), ResourceBudget::steps(steps));
        let outcome = session.submit_with_source_loader_and_limits(
            "cell",
            text,
            &sources,
            &sources,
            &limits,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        );
        (session, outcome)
    };
    let import = "import './a.opaal' as a";
    let whole = "import './a.opaal' as a\nlet answer = a::answer";
    let import_steps = (0..32).find(|steps| run(*steps, import).1.is_ok()).unwrap();
    let whole_steps = (0..32).find(|steps| run(*steps, whole).1.is_ok()).unwrap();
    assert!(whole_steps > import_steps);
    let (mut limited, failure) = run(whole_steps - 1, whole);
    assert!(failure.is_err());
    assert_eq!(limited.scope().get("a::answer"), Some(&Value::Int(42)));
    assert!(limited.scope().get("answer").is_none());
    assert_eq!(submit(&mut limited, &sources, "a::answer"), Value::Int(42));
    let (mut limited, failure) = run(import_steps - 1, import);
    assert!(failure.is_err());
    assert!(limited.scope().get("a::answer").is_none());
    submit(&mut limited, &sources, import);
    assert_eq!(submit(&mut limited, &sources, "a::answer"), Value::Int(42));
}

#[test]
fn cancellation_at_every_observed_import_poll_leaves_no_alias_or_snapshot() {
    use opaal_runtime::eval::{CancellationToken, EvalLimits, ResourceBudget};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let sources = Sources::default();
    sources.put("/work/a.opaal", "let answer = 42\nexport { answer }\n");
    let run = |cancel_at| {
        let mut session = session();
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&polls);
        let token = CancellationToken::from_fn(move || {
            observed.fetch_add(1, Ordering::Relaxed) >= cancel_at
        });
        let limits = EvalLimits::pure_opaal(token, ResourceBudget::opaal());
        let outcome = session
            .submit_with_source_loader_and_limits(
                "cell",
                "import './a.opaal' as a",
                &sources,
                &sources,
                &limits,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap();
        (session, outcome.0, polls.load(Ordering::Relaxed))
    };
    let count = run(usize::MAX).2;
    for cancel_at in 0..count {
        let (mut cancelled, outcome, _) = run(cancel_at);
        assert!(
            matches!(outcome, SubmitOutcome::Cancelled(_)),
            "poll {cancel_at}: {outcome:?}"
        );
        assert!(cancelled.scope().get("a::answer").is_none());
        submit(&mut cancelled, &sources, "import './a.opaal' as a");
        assert_eq!(
            submit(&mut cancelled, &sources, "a::answer"),
            Value::Int(42)
        );
    }
}

#[test]
fn aliases_keep_distinct_nominals_and_standard_generic_outcomes_across_cells() {
    let sources = Sources::default();
    for path in ["/work/one.opaal", "/work/two.opaal"] {
        sources.put(path, "type Item = { value: Int }\ndef get(item: Item) -> Int { item.value }\nexport { Item, get }\n");
    }
    let mut session = session();
    submit(
        &mut session,
        &sources,
        "import './one.opaal' as one\nimport './one.opaal' as same\nimport './two.opaal' as two\nimport std::outcome as outcome\nimport std::list as list",
    );
    submit(
        &mut session,
        &sources,
        "let item: same::Item = one::Item {value: 3}",
    );
    assert_eq!(
        submit(&mut session, &sources, "same::get(item)"),
        Value::Int(3)
    );
    let failed = session.submit_with_source_loader(
        "cell",
        "two::get(item)",
        &sources,
        &sources,
        &NoExecutables,
        &FakePlatform::full(),
        &FakeClock::new(),
        &mut Vec::new(),
    );
    assert!(
        failed.is_err(),
        "different defining modules cannot share a nominal identity"
    );
    submit(
        &mut session,
        &sources,
        "let found: outcome::Option[Int] = list::find[Int]([1, 2], {|x| x == 2})",
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "match found { outcome::Option::Some(x) => { x }; outcome::Option::None => { 0 } }"
        ),
        Value::Int(2)
    );
    assert_eq!(sources.reads.borrow().len(), 2);
}

#[test]
fn alias_collisions_and_imported_syntax_errors_preserve_the_session() {
    let sources = Sources::default();
    sources.put("/work/bad.opaal", "def broken(\n");
    let mut session = session();
    submit(&mut session, &sources, "let existing = 4");
    let error = session
        .submit_with_source_loader(
            "cell",
            "import './bad.opaal' as broken",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(error.render().contains("bad.opaal"), "{}", error.render());
    assert_eq!(submit(&mut session, &sources, "existing"), Value::Int(4));
    sources.put("/work/bad.opaal", "let value = 1\nexport { value }\n");
    let error = session
        .submit_with_source_loader(
            "cell",
            "import './bad.opaal' as existing",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(error.render().contains("MOD011"));
    assert_eq!(submit(&mut session, &sources, "existing"), Value::Int(4));
    submit(&mut session, &sources, "import './bad.opaal' as good");
    assert_eq!(submit(&mut session, &sources, "good::value"), Value::Int(1));
}

#[test]
fn retained_source_count_accepts_the_boundary_and_refuses_first_excess() {
    let sources = Sources::default();
    let mut session = session();
    for _ in 0..256 {
        assert_eq!(submit(&mut session, &sources, "1"), Value::Int(1));
    }
    let failed = session
        .submit_with_source_loader(
            "cell",
            "1",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(failed.render().contains("retained source limit"));
    assert!(sources.reads.borrow().is_empty());
}

#[test]
fn a_declaration_cannot_publish_types_from_a_later_local_import() {
    let sources = Sources::default();
    sources.put(
        "/work/bad.opaal",
        "type Item = { value: Int }\nlet broken = 1 / 0\nexport { Item }\n",
    );
    let mut session = session();
    let error = session
        .submit_with_source_loader(
            "cell",
            "let before = 9\ntype Wrapper = { item: bad::Item }\nimport './bad.opaal' as bad",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(error.render().contains("initialize"), "{}", error.render());
    assert_eq!(submit(&mut session, &sources, "before"), Value::Int(9));
    sources.put(
        "/work/bad.opaal",
        "type Item = { value: Int }\nexport { Item }\n",
    );
    submit(
        &mut session,
        &sources,
        "import './bad.opaal' as bad\ntype Wrapper = { item: bad::Item }",
    );
    submit(
        &mut session,
        &sources,
        "let wrapped = Wrapper {item: bad::Item {value: 7}}",
    );
    assert_eq!(
        submit(&mut session, &sources, "wrapped.item.value"),
        Value::Int(7)
    );
}

#[test]
fn partial_import_groups_retain_first_entry_nominals_callables_and_retry_without_reload() {
    for prefix in ["", "let before = 9\n"] {
        for middle in ["", "std::math,"] {
            let sources = Sources::default();
            sources.put("/work/good.opaal", "type Item = { value: Int }\ndef make(value: Int) -> Item { return Item {value: value} }\nexport {Item, make}\n");
            sources.put("/work/bad.opaal", "let broken = 1 / 0\nexport {broken}\n");
            let mut session = session();
            let error = session
                .submit_with_source_loader(
                    "cell",
                    format!("{prefix}import {{'./good.opaal', {middle} './bad.opaal'}}"),
                    &sources,
                    &sources,
                    &NoExecutables,
                    &FakePlatform::full(),
                    &FakeClock::new(),
                    &mut Vec::new(),
                )
                .unwrap_err();
            assert!(error.render().contains("bad.opaal"), "{}", error.render());
            assert!(session.scope().get("bad::broken").is_none());
            assert_eq!(
                session.scope().get("before"),
                (!prefix.is_empty()).then_some(&Value::Int(9))
            );
            submit(
                &mut session,
                &sources,
                "let item: good::Item = good::make(42)\ndef read() -> Int { item.value }",
            );
            sources.put(
                "/work/good.opaal",
                "invalid after successful initialization",
            );
            assert_eq!(submit(&mut session, &sources, "read()"), Value::Int(42));
            sources.put("/work/bad.opaal", "let broken = 3\nexport {broken}\n");
            submit(&mut session, &sources, "import './bad.opaal'");
            assert_eq!(submit(&mut session, &sources, "bad::broken"), Value::Int(3));
            assert_eq!(
                sources
                    .reads
                    .borrow()
                    .iter()
                    .filter(|path| path.ends_with("good.opaal"))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn cancellation_schedules_preserve_the_same_import_publication_prefixes() {
    use opaal_runtime::eval::{CancellationToken, EvalLimits, ResourceBudget};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let states = |text: &str| {
        let run = |cancel_at| {
            let sources = Sources::default();
            for name in ["a", "b"] {
                sources.put(
                    &format!("/work/{name}.opaal"),
                    "let answer = 42\nexport {answer}\n",
                );
            }
            let mut session = session();
            let polls = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&polls);
            let token = CancellationToken::from_fn(move || {
                observed.fetch_add(1, Ordering::Relaxed) >= cancel_at
            });
            let limits = EvalLimits::pure_opaal(token, ResourceBudget::opaal());
            let outcome = session
                .submit_with_source_loader_and_limits(
                    "cell",
                    text,
                    &sources,
                    &sources,
                    &limits,
                    &NoExecutables,
                    &FakePlatform::full(),
                    &FakeClock::new(),
                    &mut Vec::new(),
                )
                .unwrap();
            let state = (
                session.scope().get("a::answer").is_some(),
                session.scope().get("b::answer").is_some(),
            );
            assert!(!state.1 || state.0);
            if state.0 {
                sources.put("/work/a.opaal", "invalid snapshot replacement");
                assert_eq!(submit(&mut session, &sources, "a::answer"), Value::Int(42));
            }
            (state, outcome, polls.load(Ordering::Relaxed))
        };
        let (_, outcome, count) = run(usize::MAX);
        assert_eq!(outcome.0, SubmitOutcome::Continued);
        let mut states = std::collections::BTreeSet::from([(true, true)]);
        for cancel_at in 0..count {
            states.insert(run(cancel_at).0);
        }
        states
    };
    let singles = states("import './a.opaal' as a\nimport './b.opaal' as b");
    assert_eq!(
        singles,
        std::collections::BTreeSet::from([(false, false), (true, false), (true, true)])
    );
    assert_eq!(states("import {'./a.opaal', './b.opaal'}"), singles);
}

#[test]
fn a_partial_first_group_charges_its_retained_cell_once_like_expanded_singles() {
    for source in [
        "import './good.opaal' as good\nimport './bad.opaal' as bad",
        "import {'./good.opaal', './bad.opaal'}",
    ] {
        let sources = Sources::default();
        sources.put("/work/good.opaal", "let answer = 42\nexport {answer}\n");
        sources.put("/work/bad.opaal", "let broken = 1 / 0\nexport {broken}\n");
        let mut session = session();
        assert!(
            session
                .submit_with_source_loader(
                    "cell",
                    source,
                    &sources,
                    &sources,
                    &NoExecutables,
                    &FakePlatform::full(),
                    &FakeClock::new(),
                    &mut Vec::new()
                )
                .is_err()
        );
        for _ in 0..253 {
            assert_eq!(
                submit(&mut session, &sources, "good::answer"),
                Value::Int(42)
            );
        }
        let failure = session
            .submit_with_source_loader(
                "cell",
                "1",
                &sources,
                &sources,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert!(failure.render().contains("retained source limit"));
    }
}

#[test]
fn groups_keep_expanded_single_step_charging_and_partial_publication_at_every_budget() {
    let sources = Sources::default();
    for name in ["a", "b"] {
        sources.put(
            &format!("/work/{name}.opaal"),
            "let answer = 42\nexport {answer}\n",
        );
    }
    let states = |source: &str| {
        (0..32)
            .map(|steps| {
                let mut session = session();
                let limits = opaal_runtime::eval::EvalLimits::pure_opaal(
                    opaal_runtime::eval::CancellationToken::never(),
                    opaal_runtime::eval::ResourceBudget::steps(steps),
                );
                let outcome = session.submit_with_source_loader_and_limits(
                    "cell",
                    source,
                    &sources,
                    &sources,
                    &limits,
                    &NoExecutables,
                    &FakePlatform::full(),
                    &FakeClock::new(),
                    &mut Vec::new(),
                );
                let a = session.scope().get("a::answer").is_some();
                let b = session.scope().get("b::answer").is_some();
                if let Err(error) = &outcome {
                    assert!(error.render().contains("budget"), "{}", error.render());
                }
                (outcome.is_ok(), a, b)
            })
            .collect::<Vec<_>>()
    };
    let singles = states("import './a.opaal' as a\nimport './b.opaal' as b");
    assert!(singles.contains(&(false, true, false)));
    assert!(singles.contains(&(true, true, true)));
    assert_eq!(states("import {'./a.opaal', './b.opaal'}"), singles);
}

#[test]
fn selected_values_functions_and_operations_survive_later_cells() {
    let sources = Sources::default();
    sources.put(
        "/work/model.opaal",
        "let code: Int = 7\ndef make(value: Int) -> Int { return value + 1 }\nexport {code, make}\n",
    );
    let mut session = session();
    submit(
        &mut session,
        &sources,
        "import './model.opaal'::{code, make as create}",
    );
    assert_eq!(
        submit(&mut session, &sources, "create(code)"),
        Value::Int(8)
    );
    submit(
        &mut session,
        &sources,
        "import std::math::{abs as magnitude_of}",
    );
    assert_eq!(
        submit(&mut session, &sources, "magnitude_of(-7)"),
        Value::Int(7)
    );
    assert_eq!(sources.reads.borrow().len(), 1);
}

#[test]
fn cancellation_during_selector_admission_publishes_no_names() {
    use opaal_runtime::eval::{CancellationToken, EvalLimits, ResourceBudget};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let sources = Sources::default();
    let run = |cancel_at| {
        let mut session = session();
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&polls);
        let token = CancellationToken::from_fn(move || {
            observed.fetch_add(1, Ordering::Relaxed) >= cancel_at
        });
        let result = session
            .submit_with_source_loader_and_limits(
                "cell",
                "import std::math::{abs as first, abs as second}",
                &sources,
                &sources,
                &EvalLimits::pure_opaal(token, ResourceBudget::opaal()),
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap();
        (session, result.0, polls.load(Ordering::Relaxed))
    };
    let count = run(usize::MAX).2;
    assert!(count > 2);
    for schedule in 0..count {
        let (session, outcome, _) = run(schedule);
        assert!(
            matches!(outcome, SubmitOutcome::Cancelled(_)),
            "{schedule}: {outcome:?}"
        );
        assert!(
            !session
                .visible_operation_names()
                .iter()
                .any(|name| name == "first" || name == "second")
        );
    }
}

#[test]
fn selected_operational_source_functions_keep_pure_refusal() {
    let sources = Sources::default();
    let mut session = session();
    submit(&mut session, &sources, "import std::filesystem::{read}");
    let mut output = Vec::new();
    let (outcome, _) = session
        .submit_with_source_loader(
            "cell",
            "read('must-not-read', 1)",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut output,
        )
        .unwrap();
    assert!(matches!(outcome, SubmitOutcome::Refused(_)));
    assert!(output.is_empty());
}

#[test]
fn failed_member_initializer_retains_only_prior_declarations_and_can_retry() {
    let sources = Sources::default();
    sources.put("/work/good.opaal", "let answer = 42\nexport {answer}\n");
    sources.put("/work/bad.opaal", "let broken = 1 / 0\nexport {broken}\n");
    let mut session = session();
    let result = session.submit_with_source_loader(
        "cell",
        "let before = 9\nimport {'./good.opaal'::{answer}, './bad.opaal'::{broken}}",
        &sources,
        &sources,
        &NoExecutables,
        &FakePlatform::full(),
        &FakeClock::new(),
        &mut Vec::new(),
    );
    assert!(result.is_err());
    assert_eq!(session.scope().get("before"), Some(&Value::Int(9)));
    assert_eq!(session.scope().get("answer"), Some(&Value::Int(42)));
    assert!(session.scope().get("broken").is_none());
    assert_eq!(
        submit(&mut session, &sources, "answer + before"),
        Value::Int(51)
    );
    sources.put("/work/bad.opaal", "let broken = 3\nexport {broken}\n");
    submit(&mut session, &sources, "import './bad.opaal'::{broken}");
    assert_eq!(submit(&mut session, &sources, "broken"), Value::Int(3));
}

#[test]
fn selected_operations_follow_lexical_publication_and_nested_shadowing() {
    let sources = Sources::default();
    let mut session = session();
    let error = session
        .submit_with_source_loader(
            "cell",
            "magnitude_of(-7)\nimport std::math::{abs as magnitude_of}",
            &sources,
            &sources,
            &NoExecutables,
            &FakePlatform::full(),
            &FakeClock::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(error.render().contains("magnitude_of"));
    assert!(
        !session
            .visible_operation_names()
            .iter()
            .any(|name| name == "magnitude_of")
    );
    submit(
        &mut session,
        &sources,
        "import std::math::{abs as magnitude_of}",
    );
    for text in ["let magnitude_of = 1", "import std::math as magnitude_of"] {
        assert!(
            session
                .submit_with_source_loader(
                    "cell",
                    text,
                    &sources,
                    &sources,
                    &NoExecutables,
                    &FakePlatform::full(),
                    &FakeClock::new(),
                    &mut Vec::new()
                )
                .is_err()
        );
    }
    submit(
        &mut session,
        &sources,
        "def shadow() -> Int {let magnitude_of = {|value: Int| value + 1}; return magnitude_of(-7)}",
    );
    assert_eq!(submit(&mut session, &sources, "shadow()"), Value::Int(-6));
    submit(
        &mut session,
        &sources,
        "import std::value::{length as count_items}",
    );
    submit(
        &mut session,
        &sources,
        "def count() -> Int {[1, 2, 3] | count_items}",
    );
    assert_eq!(submit(&mut session, &sources, "count()"), Value::Int(3));
}

#[test]
fn selected_name_collisions_report_both_original_locations() {
    let sources = Sources::default();
    for text in [
        "let taken = 1\nimport std::math::{abs as taken}",
        "import std::math::{abs as taken, abs as taken}",
    ] {
        let error = session()
            .submit_with_source_loader(
                "cell",
                text,
                &sources,
                &sources,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap_err();
        let rendered = error.render();
        assert!(rendered.contains("MOD011"), "{rendered}");
        assert!(
            rendered.contains("the first binding was declared here"),
            "{rendered}"
        );
    }
}

#[test]
fn list_spreads_retain_values_and_callbacks_inside_spread_operands_across_cells() {
    let sources = Sources::default();
    let mut session = session();
    submit(&mut session, &sources, "import std::list");
    submit(
        &mut session,
        &sources,
        "let items = [1, 2]\nlet combined = [...items, 3]",
    );
    assert_eq!(
        submit(&mut session, &sources, "combined"),
        Value::list(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
    );
    submit(
        &mut session,
        &sources,
        "let callbacks = [...[{|x: Int| -> Int x + 1}]]",
    );
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "list::map[Int, Int]([3], callbacks[0])"
        ),
        Value::list(vec![Value::Int(4)])
    );
    submit(
        &mut session,
        &sources,
        "def spread[T](items: List[T]) -> List[T] { return [...items] }",
    );
    assert_eq!(
        submit(&mut session, &sources, "spread[Int]([4, 5])"),
        Value::list(vec![Value::Int(4), Value::Int(5)])
    );
}

#[test]
fn prefix_file_exports_and_inert_direct_exports_survive_retained_cells() {
    let sources = Sources::default();
    sources.put("/work/model.opaal", "export {check_*}\nlet [check_left, check_right]: List[Int] = [2, 3]\ndef check_sum() -> Int { return check_left + check_right }\n");
    let mut session = session();
    submit(&mut session, &sources, "import './model.opaal' as model");
    assert_eq!(
        submit(&mut session, &sources, "model::check_sum()"),
        Value::Int(5)
    );
    submit(&mut session, &sources, "let retained = model::check_sum()");
    submit(&mut session, &sources, "export {\n missing_*,\n}");
    assert_eq!(submit(&mut session, &sources, "retained"), Value::Int(5));
    submit(&mut session, &sources, "let missing_later = 1");
    assert_eq!(
        submit(&mut session, &sources, "retained + missing_later"),
        Value::Int(6)
    );
}

#[test]
fn inline_patterns_export_nested_binders_and_keep_mutation_in_the_owner() {
    let policy = concat!(
        "type Pair = { value: Int }\n",
        "export let (Pair {value: field}, [head, _, ...tail]) = (Pair {value: 7}, [1, 2, 3])\n",
        "export mut (left, right) = (2, 3)\n",
        "right = 4\n",
    );
    let grouped = format!(
        "{}export {{ field, head, tail, left, right }}\n",
        policy.replace("export ", "")
    );
    for source in [policy, &grouped] {
        let sources = Sources::default();
        sources.put("/work/policy.opaal", source);
        let mut session = session();
        submit(
            &mut session,
            &sources,
            "import {'./policy.opaal' as api, './policy.opaal'::{field, head, tail, left, right}}",
        );
        assert_eq!(
            submit(&mut session, &sources, "field + head + left + right"),
            Value::Int(14)
        );
        assert_eq!(
            submit(&mut session, &sources, "tail"),
            Value::list(vec![Value::Int(3)])
        );
        assert_eq!(
            *sources.reads.borrow(),
            [PathBuf::from("/work/policy.opaal")]
        );
        for text in ["right = 8", "api::right = 8"] {
            assert!(
                session
                    .submit_with_source_loader(
                        "cell",
                        text,
                        &sources,
                        &sources,
                        &NoExecutables,
                        &FakePlatform::full(),
                        &FakeClock::new(),
                        &mut Vec::new()
                    )
                    .is_err()
            );
        }
        assert_eq!(submit(&mut session, &sources, "api::right"), Value::Int(4));
    }
}

#[test]
fn comprehensions_keep_types_and_bindings_across_prompt_cells() {
    let sources = Sources::default();
    let mut session = session();
    submit(
        &mut session,
        &sources,
        "def keep[T](rows: List[T]) -> List[T] { return rows }",
    );
    submit(&mut session, &sources, "let item: List[Int] = [1, 2, 3]");
    submit(
        &mut session,
        &sources,
        "let rows = [item * 2 for item in item if false]",
    );
    assert_eq!(
        submit(&mut session, &sources, "keep((rows))"),
        Value::list(vec![])
    );
    for (text, expected) in [
        ("let invalid = [item for item in [] if 1]", "SIG029"),
        ("let invalid = keep([[] for n in []])", "SIG010"),
        ("let invalid = [missing for n in [] if false]", "MOD009"),
    ] {
        let error = session
            .submit_with_source_loader(
                "comprehension-cell",
                text,
                &sources,
                &sources,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert!(format!("{error:?}").contains(expected), "{text}: {error:?}");
    }
    assert_eq!(
        submit(&mut session, &sources, "item"),
        Value::list(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
    );
}

#[test]
fn indexed_replacement_retains_cell_types_aliases_and_index_only_callables() {
    let sources = Sources::default();
    let mut session = session();
    submit(&mut session, &sources, "mut items: List[Int] = [1, 2]");
    submit(&mut session, &sources, "let saved = items");
    submit(&mut session, &sources, "items[1] = 8");
    assert_eq!(
        submit(&mut session, &sources, "[items, saved]"),
        Value::list(vec![
            Value::list(vec![Value::Int(1), Value::Int(8)]),
            Value::list(vec![Value::Int(1), Value::Int(2)])
        ])
    );
    submit(&mut session, &sources, "def position() -> Int { return 1 }");
    submit(
        &mut session,
        &sources,
        "def replace(input: List[Int]) -> List[Int] { mut result: List[Int] = input\nresult[position()] = 9\nreturn result }",
    );
    assert_eq!(
        submit(&mut session, &sources, "replace(items)"),
        Value::list(vec![Value::Int(1), Value::Int(9)])
    );
    submit(
        &mut session,
        &sources,
        "def wrong() -> Any { return 'private-sentinel' }",
    );
    submit(
        &mut session,
        &sources,
        "try { items[0] = wrong() } catch failure { null }",
    );
    assert_eq!(
        submit(&mut session, &sources, "items"),
        Value::list(vec![Value::Int(1), Value::Int(8)])
    );
    submit(&mut session, &sources, "import std::list");
    assert_eq!(
        submit(
            &mut session,
            &sources,
            "list::map([[1,2]], {|input: List[Int]| -> List[Int] replace(input)})"
        ),
        Value::list(vec![Value::list(vec![Value::Int(1), Value::Int(9)])])
    );
}

#[test]
fn slices_keep_types_in_later_cells_and_captured_callables() {
    let sources = Sources::default();
    let mut session = session();
    for text in [
        "import std::list as list",
        "let counts: List[Int] = [10, 20, 30]",
        "let empty = counts[\n3:3\n]",
        "let capture = {|| -> List[Int] list::map(empty[0:0], {|n| n + 1}) }",
    ] {
        submit(&mut session, &sources, text);
    }
    assert_eq!(
        submit(&mut session, &sources, "list::map(empty, {|n| n + 1})"),
        Value::list(vec![])
    );
    assert_eq!(
        submit(&mut session, &sources, "capture()"),
        Value::list(vec![])
    );
    for (text, code) in [
        ("let failed = counts[0:4]", "RUN001"),
        ("let failed = counts[0:'last']", "SIG032"),
    ] {
        let error = session
            .submit_with_source_loader(
                "slice-cell",
                text,
                &sources,
                &sources,
                &NoExecutables,
                &FakePlatform::full(),
                &FakeClock::new(),
                &mut Vec::new(),
            )
            .unwrap_err();
        assert!(format!("{error:?}").contains(code), "{text}: {error:?}");
    }
    assert_eq!(
        submit(&mut session, &sources, "let failed = counts[1:3]\nfailed"),
        Value::list(vec![Value::Int(20), Value::Int(30)])
    );
}
