#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use opaal_lsp::protocol::request_failure_response;
use opaal_lsp::query::{RequestControl, RequestError, prepare_request};
use opaal_lsp::uri::DocumentUri;
use opaal_lsp::workspace::Workspace;
use opaal_syntax::{PositionEncoding, SourceFile, SourceId};
use serde_json::{Value, json};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let serial = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("opaal-lsp-queries-{}-{serial}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn uri(&self, name: &str) -> DocumentUri {
        DocumentUri::from_absolute_path(&self.0.join(name)).unwrap()
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn position(text: &str, offset: usize, encoding: PositionEncoding) -> Value {
    let source = SourceFile::new(SourceId::new(0), "<request>", text);
    let position = source.text_position(offset, encoding).unwrap();
    json!({"line": position.line(), "character": position.character()})
}

fn positional(uri: &DocumentUri, text: &str, offset: usize, encoding: PositionEncoding) -> Value {
    json!({
        "textDocument": {"uri": uri.as_str()},
        "position": position(text, offset, encoding)
    })
}

fn request(
    workspace: &Workspace,
    encoding: PositionEncoding,
    control: &RequestControl,
    method: &str,
    params: Value,
) -> Result<Value, RequestError> {
    prepare_request(
        &workspace.diagnostic_snapshot(),
        encoding,
        control.clone(),
        method,
        &params,
    )
    .finish(workspace)
}

#[test]
fn if_expression_conditions_and_arms_have_original_definition_ranges() {
    let directory = TestDirectory::new();
    let uri = directory.uri("conditional.opaal");
    let text = "let decision = true\nlet left = 'pass'\nlet right = 'fail'\nlet label = \"界🙂{if decision { left } else { right }}\"\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        for name in ["decision", "left", "right"] {
            let declaration = text.find(name).unwrap();
            let reference = text.rfind(name).unwrap();
            let result = request(
                &workspace,
                encoding,
                &RequestControl::new(),
                "textDocument/definition",
                positional(&uri, text, reference + 1, encoding),
            )
            .unwrap();
            assert_eq!(
                result,
                json!({"uri": uri.as_str(), "range": {
                    "start": position(text, declaration, encoding),
                    "end": position(text, declaration + name.len(), encoding),
                }}),
                "{name} in {encoding:?}"
            );
        }
    }
}

#[test]
fn if_expression_depth_limit_is_reported_through_document_analysis() {
    let directory = TestDirectory::new();
    let mut workspace = Workspace::new();
    for depth in [32, 33] {
        let text = format!(
            "let selected = {}true{}\n",
            "if (".repeat(depth),
            ") { true } else { false }".repeat(depth)
        );
        let uri = directory.uri(&format!("conditional-{depth}.opaal"));
        workspace.open(uri, 1, text).unwrap();
    }
    let diagnostics = workspace
        .diagnostic_snapshot()
        .analyze_diagnostics(PositionEncoding::Utf16)
        .unwrap();
    let documents = diagnostics.documents();
    assert_eq!(documents.len(), 1, "{documents:?}");
    assert_eq!(documents[0].uri(), &directory.uri("conditional-33.opaal"));
    let diagnostic = &documents[0].diagnostics()[0];
    assert_eq!(diagnostic.code(), Some("OP1000"));
    assert_eq!(
        diagnostic.range().start().character(),
        "let selected = ".len() + 32 * "if (".len()
    );
}

#[test]
fn pure_policy_cases_use_ordinary_diagnostics_hover_definitions_and_signatures() {
    let directory = TestDirectory::new();
    let uri = directory.uri("policy-tests.opaal");
    let policy_uri = directory.uri("policy.opaal");
    let policy = "export { assess }\ndef assess() -> Bool\n{\n    return true\n}\n";
    let text = "import './policy.opaal' as policy\nexport { test_policy }\ndef test_policy() -> Bool\n{\n    return policy::assess()\n}\n";
    let mut workspace = Workspace::new();
    workspace
        .open(policy_uri.clone(), 1, policy.into())
        .unwrap();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let diagnostics = workspace
        .diagnostic_snapshot()
        .analyze_diagnostics(PositionEncoding::Utf16)
        .unwrap();
    assert!(
        diagnostics
            .documents()
            .iter()
            .all(|doc| doc.diagnostics().is_empty()),
        "{diagnostics:?}"
    );
    let offset = text.find("policy::assess").unwrap() + "policy::".len();
    let query = |method, cursor| {
        request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            method,
            positional(&uri, text, cursor, PositionEncoding::Utf16),
        )
        .unwrap()
    };
    let definition = query("textDocument/definition", offset);
    assert!(
        definition.to_string().contains(policy_uri.as_str()),
        "{definition}"
    );
    let hover = query(
        "textDocument/hover",
        text.find("def test_policy").unwrap() + 5,
    );
    assert!(hover.to_string().contains("test_policy"), "{hover}");
    assert!(hover.to_string().contains("Bool"), "{hover}");
    let signature = query("textDocument/signatureHelp", offset + "assess(".len());
    assert!(
        signature.to_string().contains("assess() -> Bool"),
        "{signature}"
    );
}

#[test]
fn math_aliases_signatures_completion_and_diagnostics_use_the_shared_catalog() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let api_uri = directory.uri("api.opaal");
    let text = "import './api.opaal' as api\napi::math::clamp(1.0, 0.0, 2.0)\n";
    let mut workspace = Workspace::new();
    workspace
        .open(
            api_uri,
            1,
            "import std::math as math\nexport { math }\n".into(),
        )
        .unwrap();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let result = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/signatureHelp",
        positional(
            &uri,
            text,
            text.rfind("2.0").unwrap() + 1,
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert_eq!(result["activeParameter"], 2);
    assert_eq!(result["signatures"].as_array().unwrap().len(), 3);
    assert_eq!(
        result["signatures"][0]["label"],
        "std::math::clamp(value: Int, min: Int, max: Int) -> Int"
    );
    assert_eq!(
        result["signatures"][1]["label"],
        "std::math::clamp(value: Float, min: Float, max: Float) -> Float"
    );
    assert_eq!(
        result["signatures"][2]["label"],
        "std::math::clamp(value: Number, min: Number, max: Number) -> Number"
    );
    let completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/completion",
        positional(
            &uri,
            text,
            text.find("api::math::clamp").unwrap() + "api::math::".len(),
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    let mut names = completion
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "api::math::abs",
            "api::math::ceil",
            "api::math::clamp",
            "api::math::floor",
            "api::math::max",
            "api::math::min",
            "api::math::round",
            "api::math::sqrt"
        ]
    );
    let hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/hover",
        positional(
            &uri,
            text,
            text.find("clamp").unwrap() + 2,
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("no implicit conversion")
    );
    for invalid in [
        "api::math::min(@int(1), @float(2.0))",
        "api::math::abs()",
        "api::math::unknown(1)",
    ] {
        let mut workspace = Workspace::new();
        workspace
            .open(
                directory.uri("api.opaal"),
                1,
                "import std::math as math\nexport { math }\n".into(),
            )
            .unwrap();
        workspace
            .open(
                uri.clone(),
                1,
                format!("import './api.opaal' as api\n{invalid}\n"),
            )
            .unwrap();
        let analysis = workspace
            .diagnostic_snapshot()
            .analyze_diagnostics(PositionEncoding::Utf16)
            .unwrap();
        assert!(
            analysis
                .documents()
                .iter()
                .any(|document| !document.diagnostics().is_empty()),
            "{invalid}"
        );
    }
}

#[test]
fn random_reexports_signatures_effect_hover_and_completion_use_the_shared_catalog() {
    let directory = TestDirectory::new();
    let uri = directory.uri("random.opaal");
    for (call, signature) in [
        ("int(0, 4)", "std::random::int(min: Int, max: Int) -> Int"),
        ("float()", "std::random::float() -> Float"),
        ("bytes(16)", "std::random::bytes(count: Int) -> Bytes"),
    ] {
        let text = format!("import './api.opaal' as api\napi::random::{call}\n");
        let mut workspace = Workspace::new();
        workspace
            .open(
                directory.uri("api.opaal"),
                1,
                "import std::random as random\nexport { random }\n".into(),
            )
            .unwrap();
        workspace.open(uri.clone(), 1, text.clone()).unwrap();
        let signatures = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/signatureHelp",
            positional(
                &uri,
                &text,
                text.find('(').unwrap() + 1,
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        assert_eq!(signatures["signatures"].as_array().unwrap().len(), 1);
        assert_eq!(signatures["signatures"][0]["label"], signature);
        let hover = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/hover",
            positional(
                &uri,
                &text,
                text.find(call).unwrap() + 1,
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("entropy.system")
        );
        let completion = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/completion",
            positional(
                &uri,
                &text,
                text.find("api::random::").unwrap() + "api::random::".len(),
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        let mut names = completion
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "api::random::bytes",
                "api::random::float",
                "api::random::int"
            ]
        );
        let analysis = workspace
            .diagnostic_snapshot()
            .analyze_diagnostics(PositionEncoding::Utf16)
            .unwrap();
        assert!(
            analysis
                .documents()
                .iter()
                .all(|document| document.diagnostics().is_empty())
        );
    }
}

#[test]
fn stdio_signatures_and_effect_hover_use_the_shared_catalog_without_transfer() {
    let directory = TestDirectory::new();
    let uri = directory.uri("stdio.opaal");
    for (call, signature, effect) in [
        (
            "read_stdin(0)",
            "std::io::read_stdin(max_bytes: Int) -> Bytes",
            "stdin.read",
        ),
        (
            "print(42)",
            "std::io::print(text: Any) -> Null",
            "stdout.write",
        ),
        (
            "println([42])",
            "std::io::println(text: Any) -> Null",
            "stdout.write",
        ),
        (
            "eprint(true)",
            "std::io::eprint(text: Any) -> Null",
            "stderr.write",
        ),
        (
            "eprintln({jobs: 42})",
            "std::io::eprintln(text: Any) -> Null",
            "stderr.write",
        ),
        (
            "write_stdout(input)",
            "std::io::write_stdout(bytes: Bytes) -> Null",
            "stdout.write",
        ),
        (
            "write_stderr(input)",
            "std::io::write_stderr(bytes: Bytes) -> Null",
            "stderr.write",
        ),
    ] {
        let text =
            format!("import std::io as io\nlet input: Bytes = io::read_stdin(0)\nio::{call}\n");
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.clone()).unwrap();
        let offset = text.rfind(call).unwrap();
        let signatures = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/signatureHelp",
            positional(
                &uri,
                &text,
                offset + call.find('(').unwrap() + 1,
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        assert_eq!(signatures["signatures"].as_array().unwrap().len(), 1);
        assert_eq!(signatures["signatures"][0]["label"], signature);
        let hover = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/hover",
            positional(&uri, &text, offset + 1, PositionEncoding::Utf16),
        )
        .unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains(effect)
        );
        let analysis = workspace
            .diagnostic_snapshot()
            .analyze_diagnostics(PositionEncoding::Utf16)
            .unwrap();
        assert!(
            analysis
                .documents()
                .iter()
                .all(|document| document.diagnostics().is_empty())
        );
    }
}

#[test]
fn string_operation_signatures_expose_every_argument_and_active_parameter() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = "import std::string as text\ntext::replace(\"old\", \"old\", \"new\")\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let result = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/signatureHelp",
        positional(
            &uri,
            text,
            text.rfind("\"new\"").unwrap() + 1,
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert_eq!(result["activeParameter"], 2);
    assert_eq!(
        result["signatures"][0]["label"],
        "std::string::replace(input: String, pattern: String, replacement: String) -> String"
    );
    assert_eq!(
        result["signatures"][0]["parameters"],
        json!([{"label":"input"}, {"label":"pattern"}, {"label":"replacement"}])
    );
}

#[test]
fn string_signature_keeps_the_last_parameter_active_before_the_closing_parenthesis() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = "import std::string as text\ntext::replace(\"old\", \"old\", \"new\"   )\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let result = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/signatureHelp",
        positional(
            &uri,
            text,
            text.rfind(')').unwrap(),
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert_eq!(result["activeParameter"], 2);
}

#[test]
fn completion_is_deterministic_and_retains_registry_results_without_a_program() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = "pw\nif true {";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();

    let result = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/completion",
        positional(
            &uri,
            text,
            text.find("pw").unwrap() + 2,
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();

    assert_eq!(result.as_array().unwrap().len(), 1);
    assert_eq!(result[0]["label"], "pwd");
    assert_eq!(result[0]["sortText"], "0:pwd");
    assert_eq!(result[0]["textEdit"]["newText"], "pwd");
    assert_eq!(
        result[0]["textEdit"]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    assert_eq!(
        result[0]["textEdit"]["range"]["end"],
        json!({"line": 0, "character": 2})
    );
}

#[test]
fn semantic_completion_hover_and_signature_help_use_shared_program_data() {
    let directory = TestDirectory::new();
    let root_uri = directory.uri("main.opaal");
    let library_uri = directory.uri("library.opaal");
    let root = concat!(
        "",
        "import './library.opaal' as library\n",
        "let message = library::greet('world')\n",
        "let copied = library::greet\n",
        "let whole = @int(3.9)\n",
        "let decimal = @number(whole)\n",
        "let home = @env('HOME')\n",
        "let files = @glob('*.opaal')\n",
        "let latest = @status\n",
        "let argv = @args\n",
        "copied\n",
        "pwd\n",
        "^tool\n",
        "kill --kill %1\n",
    );
    let library = concat!(
        "",
        "## Imported greeting\n",
        "def greet(name: String) -> String { name }\n",
        "export { greet }\n",
        "cd '/tmp'\n",
    );
    let mut workspace = Workspace::new();
    workspace.open(root_uri.clone(), 4, root.into()).unwrap();
    workspace.open(library_uri, 7, library.into()).unwrap();
    let analysis = workspace
        .diagnostic_snapshot()
        .analyze_diagnostics(PositionEncoding::Utf16)
        .unwrap();
    assert!(
        analysis
            .documents()
            .iter()
            .all(|document| document.diagnostics().is_empty()),
        "{analysis:#?}"
    );
    let control = RequestControl::new();

    let bare_value_cursor = root.find("copied\npwd").unwrap() + "cop".len();
    let bare_value_completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(&root_uri, root, bare_value_cursor, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        bare_value_completion
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| { candidate["label"] == "copied" && candidate["kind"] == 6 })
    );

    let variable_cursor = root.find("library::greet").unwrap() + "library::gr".len();
    let completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(&root_uri, root, variable_cursor, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(completion[0]["label"], "library::greet");

    let call = root.find("library::greet('world')").unwrap() + "library::gr".len();
    let hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, call, PositionEncoding::Utf16),
    )
    .unwrap();
    let hover_text = hover["contents"]["value"].as_str().unwrap();
    assert!(hover_text.contains("def greet(name: String) -> String"));
    assert!(hover_text.contains("Imported greeting"));

    let argument = root.find("'world'").unwrap() + 2;
    let signature = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/signatureHelp",
        positional(&root_uri, root, argument, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(
        signature["signatures"][0]["label"],
        "greet(name: String) -> String"
    );
    assert_eq!(signature["activeParameter"], 0);

    let intrinsic_call = root.find("@int(3.9)").unwrap() + 1;
    let intrinsic_completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(&root_uri, root, intrinsic_call + 1, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        intrinsic_completion
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| candidate["label"] == "@int")
    );
    let intrinsic_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, intrinsic_call, PositionEncoding::Utf16),
    )
    .unwrap();
    let intrinsic_hover = intrinsic_hover["contents"]["value"].as_str().unwrap();
    assert!(
        intrinsic_hover.contains("@int(value: Number | Int | Float) -> Int"),
        "{intrinsic_hover}"
    );

    let intrinsic_argument = root.find("3.9").unwrap() + 1;
    let intrinsic_signature = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/signatureHelp",
        positional(&root_uri, root, intrinsic_argument, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(
        intrinsic_signature["signatures"][0]["label"],
        "@int(value: Number | Int | Float) -> Int"
    );
    assert_eq!(intrinsic_signature["activeParameter"], 0);

    let number_call = root.find("@number(whole)").unwrap();
    let number_completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(&root_uri, root, number_call + 3, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        number_completion
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| candidate["label"] == "@number")
    );
    let number_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, number_call + 1, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        number_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("@number(value: Number | Int | Float) -> Number")
    );

    let env_call = root.find("@env('HOME')").unwrap() + 1;
    let env_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, env_call, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        env_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("@env(name: String) -> Any")
    );

    let glob_call = root.find("@glob('*.opaal')").unwrap() + 1;
    let glob_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, glob_call, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        glob_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("@glob(pattern: String | Path) -> List[Path]")
    );
    let glob_argument = root.find("'*.opaal'").unwrap() + 2;
    let glob_signature = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/signatureHelp",
        positional(&root_uri, root, glob_argument, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(
        glob_signature["signatures"][0]["label"],
        "@glob(pattern: String | Path) -> List[Path]"
    );

    let status_read = root.find("status").unwrap() + 2;
    let status_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, status_read, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        status_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("@status: Any")
    );
    let argv = root.find("@args").unwrap();
    let argv_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, argv, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        argv_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("@args: List[String]")
    );
    let definition = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/definition",
        positional(&root_uri, root, argv, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(definition, Value::Null);

    let command = root.find("pwd\n").unwrap() + 1;
    let command_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, command, PositionEncoding::Utf16),
    )
    .unwrap();
    let command_hover = command_hover["contents"]["value"].as_str().unwrap();
    assert!(command_hover.contains("pwd"));
    assert!(command_hover.contains("Positionals: 0..=0"));

    let explicit_external = root.find("^tool").unwrap() + 2;
    let explicit_external_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, explicit_external, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(explicit_external_hover, Value::Null);

    let kill_argument = root.find("--kill %1").unwrap() + "--kill ".len();
    let command_signature = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/signatureHelp",
        positional(&root_uri, root, kill_argument, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(
        command_signature["signatures"][0]["label"],
        "kill [SIGNAL] %JOB..."
    );
    assert_eq!(
        command_signature["signatures"][0]["parameters"][0]["label"],
        "argument 1...: word"
    );
    let signature_documentation = command_signature["signatures"][0]["documentation"]["value"]
        .as_str()
        .unwrap();
    assert!(signature_documentation.contains("Options: `--continue`"));
    assert!(signature_documentation.contains("conflicts with"));
    assert_eq!(command_signature["activeParameter"], 0);

    let flag_cursor = root.find("--kill").unwrap() + 4;
    let flags = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(&root_uri, root, flag_cursor, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(flags[0]["label"], "--kill");
    assert_eq!(flags[0]["sortText"], "2:--kill");

    let import_name = root.find("as library").unwrap() + "as ".len() + 2;
    let effects = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&root_uri, root, import_name, PositionEncoding::Utf16),
    )
    .unwrap();
    let effects = effects["contents"]["value"].as_str().unwrap();
    assert!(effects.contains("Module initializer effects"));
    assert!(effects.contains("working directory"));
}

#[test]
fn interpolation_is_shared_by_completion_hover_and_signature_help() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = concat!(
        "",
        "def accept(value: String) -> String { value }\n",
        "let text: String = 'value'\n",
        "let label: String = \"prefix-{text}\"\n",
        "accept(\"{text}\")\n",
        "which ...{[accept(text)]}\n",
        "let copy = label\n",
    );
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let control = RequestControl::new();

    let interpolation_reference = text.find("{text}").unwrap() + 2;
    let interpolation_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&uri, text, interpolation_reference, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        interpolation_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("let text: String"),
        "{interpolation_hover:#}"
    );

    let label_reference = text.rfind("label").unwrap() + 2;
    let label_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&uri, text, label_reference, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        label_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("let label: String")
    );

    let argument = text.find("accept(\"{text}\")").unwrap() + "accept(\"{te".len();
    let signature = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/signatureHelp",
        positional(&uri, text, argument, PositionEncoding::Utf16),
    )
    .unwrap();
    assert_eq!(
        signature["signatures"][0]["label"],
        "accept(value: String) -> String"
    );

    let spread_reference = text.find("accept(text)").unwrap() + "accept(te".len();
    let spread_hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&uri, text, spread_reference, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        spread_hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("let text: String"),
        "{spread_hover:#}"
    );

    let completion_text = concat!(
        "def accept(value: String) -> String { value }\n",
        "let text: String = 'value'\n",
        "let label: String = \"{text}\"\n",
    );
    workspace
        .change(&uri, Some(2), completion_text.into())
        .unwrap();
    let completion_cursor = completion_text.find("{text}").unwrap() + "{te".len();
    let completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(
            &uri,
            completion_text,
            completion_cursor,
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert!(
        completion
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["label"] == "text" && item["textEdit"]["newText"] == "text" }),
        "{completion:#}"
    );
}

#[test]
fn structured_error_catch_binding_is_shared_by_completion_and_hover() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = concat!(
        "",
        "try {\n",
        "    throw \"boom\"\n",
        "} catch error {\n",
        "    let copy: Error = error\n",
        "}\n",
    );
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let control = RequestControl::new();

    let reference = text.rfind("error").unwrap();
    let completion = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/completion",
        positional(&uri, text, reference + 3, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        completion
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["label"] == "error" && item["textEdit"]["newText"] == "error" }),
        "{completion:#}"
    );

    let hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &control,
        "textDocument/hover",
        positional(&uri, text, reference + 2, PositionEncoding::Utf16),
    )
    .unwrap();
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("let error: Error")
    );
}

#[test]
fn definition_and_references_project_canonical_cross_file_locations() {
    let directory = TestDirectory::new();
    let root_uri = directory.uri("main.opaal");
    let library_uri = directory.uri("library.opaal");
    let root = concat!(
        "",
        "import './library.opaal' as library\n",
        "let message = library::greet('world')\n",
    );
    let library = concat!(
        "",
        "def greet(name: String) -> String { name }\n",
        "export { greet }\n",
    );
    let mut workspace = Workspace::new();
    workspace.open(root_uri.clone(), 1, root.into()).unwrap();
    workspace
        .open(library_uri.clone(), 2, library.into())
        .unwrap();
    let analysis = workspace
        .diagnostic_snapshot()
        .analyze_diagnostics(PositionEncoding::Utf16)
        .unwrap();
    assert!(
        analysis
            .documents()
            .iter()
            .all(|document| document.diagnostics().is_empty()),
        "{analysis:#?}"
    );
    let call = root.rfind("library::greet").unwrap() + "library::gr".len();
    let control = RequestControl::new();

    let definition = request(
        &workspace,
        PositionEncoding::Utf8,
        &control,
        "textDocument/definition",
        positional(&root_uri, root, call, PositionEncoding::Utf8),
    )
    .unwrap();
    assert_eq!(definition["uri"], library_uri.as_str());
    assert_eq!(
        definition["range"]["start"],
        json!({"line": 0, "character": 4})
    );
    assert_eq!(
        definition["range"]["end"],
        json!({"line": 0, "character": 9})
    );

    let mut params = positional(&root_uri, root, call, PositionEncoding::Utf8);
    params["context"] = json!({"includeDeclaration": true});
    let references = request(
        &workspace,
        PositionEncoding::Utf8,
        &control,
        "textDocument/references",
        params,
    )
    .unwrap();
    let references = references.as_array().unwrap();
    assert_eq!(references.len(), 3);
    assert_eq!(references[0]["uri"], root_uri.as_str());
    assert_eq!(references[2]["uri"], library_uri.as_str());

    let declaration = library.find("greet").unwrap() + 2;
    let mut params = positional(&library_uri, library, declaration, PositionEncoding::Utf8);
    params["context"] = json!({"includeDeclaration": true});
    let from_dependency_root = request(
        &workspace,
        PositionEncoding::Utf8,
        &control,
        "textDocument/references",
        params,
    )
    .unwrap();
    assert_eq!(
        from_dependency_root.as_array().unwrap().len(),
        3,
        "all open-root programs contribute current cross-file references"
    );
}

#[test]
fn formatting_returns_zero_or_one_full_document_edit() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = "if true {\nlet value=1\n}\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let params = json!({
        "textDocument": {"uri": uri.as_str()},
        "options": {"tabSize": 8, "insertSpaces": false}
    });

    let edits = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/formatting",
        params,
    )
    .unwrap();
    assert_eq!(edits.as_array().unwrap().len(), 1);
    assert_eq!(edits[0]["newText"], "if true {\n    let value=1\n}\n");
    assert_eq!(
        edits[0]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    assert_eq!(edits[0]["range"]["end"], json!({"line": 3, "character": 0}));

    workspace
        .change(&uri, Some(2), "if true {\n    let value=1\n}\n".into())
        .unwrap();
    let unchanged = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri.as_str()}, "options": {}}),
    )
    .unwrap();
    assert_eq!(unchanged, json!([]));

    workspace.change(&uri, Some(3), "if true {".into()).unwrap();
    let incomplete = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri.as_str()}, "options": {}}),
    )
    .unwrap();
    assert_eq!(incomplete, json!([]));
}

#[test]
fn declaration_formatting_uses_shared_bytes_encoding_and_snapshot_controls() {
    use opaal_syntax::{FormatOutcome, format_source_opaal};

    let directory = TestDirectory::new();
    let uri = directory.uri("declarations.opaal");
    let text = "def identity(value:String)->String { return value }\n# 界🙂";
    let source = SourceFile::new(SourceId::new(0), "declarations.opaal", text);
    let FormatOutcome::Complete(expected) = format_source_opaal(&source) else {
        panic!("complete fixture");
    };
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.into()).unwrap();
        let params = json!({"textDocument": {"uri": uri.as_str()}, "options": {"tabSize": 8, "insertSpaces": false}});
        let edits = request(
            &workspace,
            encoding,
            &RequestControl::new(),
            "textDocument/formatting",
            params.clone(),
        )
        .unwrap();
        assert_eq!(edits.as_array().unwrap().len(), 1);
        assert_eq!(edits[0]["newText"], expected);
        assert_eq!(
            edits[0]["range"]["end"],
            position(text, text.len(), encoding)
        );

        let pending = prepare_request(
            &workspace.diagnostic_snapshot(),
            encoding,
            RequestControl::new(),
            "textDocument/formatting",
            &params,
        );
        workspace.change(&uri, Some(2), expected.clone()).unwrap();
        assert!(
            pending.finish(&workspace).is_err(),
            "stale formatting must not edit the new version"
        );
        assert_eq!(
            request(
                &workspace,
                encoding,
                &RequestControl::new(),
                "textDocument/formatting",
                params.clone()
            )
            .unwrap(),
            json!([])
        );
        for (version, invalid) in [(3, "def waiting()\n"), (4, "| broken\n")] {
            workspace
                .change(&uri, Some(version), invalid.into())
                .unwrap();
            assert_eq!(
                request(
                    &workspace,
                    encoding,
                    &RequestControl::new(),
                    "textDocument/formatting",
                    params.clone()
                )
                .unwrap(),
                json!([])
            );
        }
        let cancelled = RequestControl::new();
        cancelled.cancel();
        assert!(
            request(
                &workspace,
                encoding,
                &cancelled,
                "textDocument/formatting",
                params.clone()
            )
            .is_err()
        );
        workspace.close(&uri).unwrap();
        assert_eq!(
            request(
                &workspace,
                encoding,
                &RequestControl::new(),
                "textDocument/formatting",
                params
            )
            .unwrap(),
            json!([])
        );
    }
}

#[test]
fn invalid_positions_fail_while_unopened_or_dynamic_targets_use_standard_empty_shapes() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let unopened = directory.uri("closed.opaal");
    let text = "let value = 1\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let control = RequestControl::new();

    assert_eq!(
        request(
            &workspace,
            PositionEncoding::Utf16,
            &control,
            "textDocument/hover",
            json!({
                "textDocument": {"uri": uri.as_str()},
                "position": {"line": 0, "character": 999}
            }),
        ),
        Err(RequestError::InvalidParams)
    );
    assert_eq!(
        request(
            &workspace,
            PositionEncoding::Utf16,
            &control,
            "textDocument/hover",
            json!({
                "textDocument": {"uri": unopened.as_str()},
                "position": {"line": 0, "character": 0}
            }),
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        request(
            &workspace,
            PositionEncoding::Utf16,
            &control,
            "textDocument/hover",
            json!({
                "textDocument": {"uri": "untitled:buffer"},
                "position": {"line": 0, "character": 0}
            }),
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        request(
            &workspace,
            PositionEncoding::Utf16,
            &control,
            "textDocument/references",
            json!({
                "textDocument": {"uri": uri.as_str()},
                "position": {"line": 0, "character": 0},
                "context": {"includeDeclaration": false}
            }),
        )
        .unwrap(),
        json!([])
    );
}

#[test]
fn explicit_cancellation_wins_and_generation_changes_return_content_modified() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = "let value = 1\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();

    let cancelled = RequestControl::new();
    cancelled.cancel();
    assert_eq!(
        request(
            &workspace,
            PositionEncoding::Utf16,
            &cancelled,
            "textDocument/hover",
            positional(&uri, text, 4, PositionEncoding::Utf16),
        ),
        Err(RequestError::RequestCancelled)
    );

    let control = RequestControl::new();
    let prepared = prepare_request(
        &workspace.diagnostic_snapshot(),
        PositionEncoding::Utf16,
        control.clone(),
        "textDocument/hover",
        &positional(&uri, text, 4, PositionEncoding::Utf16),
    );
    workspace
        .change(&uri, Some(2), "let value = 2\n".into())
        .unwrap();
    assert_eq!(
        prepared.finish(&workspace),
        Err(RequestError::ContentModified)
    );

    control.cancel();
    assert_eq!(
        prepared.finish(&workspace),
        Err(RequestError::RequestCancelled)
    );

    assert_eq!(
        request_failure_response(json!("stale"), RequestError::ContentModified),
        json!({
            "jsonrpc": "2.0",
            "id": "stale",
            "error": {"code": -32801, "message": "Content modified"}
        })
    );
    assert_eq!(
        request_failure_response(json!(9), RequestError::InvalidParams),
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "error": {"code": -32602, "message": "Invalid params"}
        })
    );
    assert_eq!(
        request_failure_response(json!(10), RequestError::AnalysisLimitExceeded),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "error": {"code": -32803, "message": "Analysis limit exceeded"}
        })
    );
}

#[test]
fn callback_operation_signatures_show_relations_and_argument_positions() {
    let directory = TestDirectory::new();
    let uri = directory.uri("main.opaal");
    let text = "import std::list as list\nlist::fold[Int, Int]([1], 0, {|a, x| a + x}   )\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let result = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/signatureHelp",
        positional(
            &uri,
            text,
            text.rfind(')').unwrap(),
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert_eq!(result["activeParameter"], 2);
    assert_eq!(
        result["signatures"][0]["label"],
        "std::list::fold[T, A](input: List[T], initial: A, combine: Callable(A, T) -> A) -> A"
    );
    assert_eq!(
        result["signatures"][0]["parameters"],
        json!([{"label":"input"}, {"label":"initial"}, {"label":"combine"}])
    );
    let hover = request(
        &workspace,
        PositionEncoding::Utf16,
        &RequestControl::new(),
        "textDocument/hover",
        positional(
            &uri,
            text,
            text.find("fold").unwrap(),
            PositionEncoding::Utf16,
        ),
    )
    .unwrap();
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Callable(A, T) -> A")
    );
}

#[test]
fn inline_map_keeps_binder_and_conflict_ranges_in_both_encodings() {
    let directory = TestDirectory::new();
    let uri = directory.uri("map.opaal");
    let text = "import std::list as list\nlist::map(['界🙂'], {|item| item})\n";
    let conflict = text.replace("|item|", "|item: Int|");
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.into()).unwrap();
        let diagnostics = workspace
            .diagnostic_snapshot()
            .analyze_diagnostics(encoding)
            .unwrap();
        assert!(
            diagnostics
                .documents()
                .iter()
                .all(|doc| doc.diagnostics().is_empty())
        );
        let binder = text.find("item").unwrap();
        let query = |method, offset| {
            request(
                &workspace,
                encoding,
                &RequestControl::new(),
                method,
                positional(&uri, text, offset, encoding),
            )
            .unwrap()
        };
        assert_eq!(
            query("textDocument/definition", text.rfind("item").unwrap()),
            json!({
                "uri": uri.as_str(),
                "range": {"start": position(text, binder, encoding), "end": position(text, binder + 4, encoding)}
            })
        );
        assert_eq!(
            query("textDocument/signatureHelp", text.rfind(')').unwrap())["signatures"][0]["label"],
            "std::list::map[T, U](input: List[T], transform: Callable(T) -> U) -> List[U]"
        );
        assert!(
            query("textDocument/completion", text.rfind("item").unwrap() + 2)
                .as_array()
                .unwrap()
                .iter()
                .any(|candidate| candidate["label"] == "item")
        );
        workspace.change(&uri, Some(2), conflict.clone()).unwrap();
        let diagnostics = workspace
            .diagnostic_snapshot()
            .analyze_diagnostics(encoding)
            .unwrap();
        let [diagnostic] = diagnostics.documents()[0].diagnostics() else {
            panic!("{diagnostics:?}")
        };
        assert_eq!(diagnostic.code(), Some("OPR003"));
        let source = SourceFile::new(SourceId::new(0), "conflict", conflict.as_str());
        let span = source
            .span(conflict.find('{').unwrap()..conflict.find('}').unwrap() + 1)
            .unwrap();
        assert_eq!(
            diagnostic.range().start(),
            source.text_position(span.start(), encoding).unwrap()
        );
        assert_eq!(
            diagnostic.range().end(),
            source.text_position(span.end(), encoding).unwrap()
        );
        workspace.change(&uri, Some(3), text.into()).unwrap();
        let diagnostics = workspace
            .diagnostic_snapshot()
            .analyze_diagnostics(encoding)
            .unwrap();
        assert!(
            diagnostics
                .documents()
                .iter()
                .all(|doc| doc.diagnostics().is_empty())
        );
    }
}

#[test]
fn list_query_and_order_signatures_expose_option_and_ordered_constraints() {
    for (text, expected, parameter) in [
        (
            "import std::list as list\nlist::find[Int]([1], {|x| true}   )\n",
            "std::list::find[T](input: List[T], predicate: Callable(T) -> Bool) -> Option[T]",
            1,
        ),
        (
            "import std::list as list\nlist::sort_by[Int, String]([1], {|x| 'key'}   )\n",
            "std::list::sort_by[T, K: Ordered](input: List[T], key: Callable(T) -> K) -> List[T]",
            1,
        ),
        (
            "import std::list as list\nlist::sort[Int]([1]   )\n",
            "std::list::sort[T: Ordered](input: List[T]) -> List[T]",
            0,
        ),
        (
            "import std::list as list\nlist::take[Int]([1], 2   )\n",
            "std::list::take[T](input: List[T], count: Int) -> List[T]",
            1,
        ),
    ] {
        let directory = TestDirectory::new();
        let uri = directory.uri("main.opaal");
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.into()).unwrap();
        let result = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/signatureHelp",
            positional(
                &uri,
                text,
                text.rfind(')').unwrap(),
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        assert_eq!(result["activeParameter"], parameter);
        assert_eq!(result["signatures"][0]["label"], expected);
    }
}

#[test]
fn record_signatures_hover_and_completion_share_the_structural_contract() {
    for (call, expected, parameter) in [
        (
            "keys({ a: 1 })",
            "std::record::keys(input: Record) -> List[String]",
            0,
        ),
        (
            "has({}, 'a')",
            "std::record::has(input: Record, key: String) -> Bool",
            1,
        ),
        (
            "get_or({}, 'a', null)",
            "std::record::get_or(input: Record, key: String, default: Any) -> Any",
            2,
        ),
        (
            "select({}, [])",
            "std::record::select(input: Record, keys: List[String]) -> Record",
            1,
        ),
        (
            "set({}, 'a', null)",
            "std::record::set(input: Record, key: String, value: Any) -> Record",
            2,
        ),
        (
            "merge({}, {})",
            "std::record::merge(left: Record, right: Record) -> Record",
            1,
        ),
    ] {
        let text = format!("import std::record as fields\nfields::{call}\n");
        let directory = TestDirectory::new();
        let uri = directory.uri("main.opaal");
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.clone()).unwrap();
        let signature = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/signatureHelp",
            positional(
                &uri,
                &text,
                text.rfind(')').unwrap(),
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        assert_eq!(signature["activeParameter"], parameter);
        assert_eq!(signature["signatures"][0]["label"], expected);
        let hover = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/hover",
            positional(
                &uri,
                &text,
                text.find("fields::").unwrap() + "fields::".len(),
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        let contents = hover["contents"]["value"].as_str().unwrap();
        assert!(contents.contains(expected), "{contents}");
        assert!(contents.contains("nominal records"));
        let completion = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/completion",
            positional(
                &uri,
                &text,
                text.find("fields::").unwrap() + "fields::".len(),
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        let labels = completion
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap())
            .collect::<Vec<_>>();
        for name in ["keys", "has", "get_or", "select", "set", "merge"] {
            assert!(
                labels.contains(&format!("fields::{name}").as_str()),
                "{labels:?}"
            );
        }
    }
}

#[test]
fn data_signatures_hover_and_completion_share_pure_codec_contracts() {
    for (call, expected, parameter) in [
        (
            "toml_decode(input)",
            "std::data::toml_decode(input: Bytes) -> Any",
            0,
        ),
        (
            "get({}, ['x'])",
            "std::data::get(input: Any, keys: List[String]) -> Any",
            1,
        ),
        (
            "json_encode({})",
            "std::data::json_encode(input: Any) -> Bytes",
            0,
        ),
        (
            "json_decode(input)",
            "std::data::json_decode(input: Bytes) -> Any",
            0,
        ),
    ] {
        let text = format!(
            "import std::data as codecs\ndef run(input: Bytes) -> Any {{ codecs::{call} }}\n"
        );
        let directory = TestDirectory::new();
        let uri = directory.uri("main.opaal");
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.clone()).unwrap();
        let signature = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/signatureHelp",
            positional(
                &uri,
                &text,
                text.rfind(')').unwrap(),
                PositionEncoding::Utf16,
            ),
        )
        .unwrap();
        assert_eq!(signature["activeParameter"], parameter);
        assert_eq!(signature["signatures"][0]["label"], expected);
        let offset = text.find("codecs::").unwrap() + "codecs::".len();
        let hover = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/hover",
            positional(&uri, &text, offset, PositionEncoding::Utf16),
        )
        .unwrap();
        let contents = hover["contents"]["value"].as_str().unwrap();
        assert!(contents.contains(expected), "{contents}");
        assert!(!contents.contains("controlled operation unavailable"));
        if call.starts_with("json_decode") {
            assert!(contents.contains("8 MiB/depth64"));
        }
        let completion = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/completion",
            positional(&uri, &text, offset, PositionEncoding::Utf16),
        )
        .unwrap();
        let labels = completion
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap())
            .collect::<Vec<_>>();
        for name in ["toml_decode", "get", "json_encode", "json_decode"] {
            assert!(
                labels.contains(&format!("codecs::{name}").as_str()),
                "{labels:?}"
            );
        }
    }
}

#[test]
fn complete_report_and_policy_observers_resolve_the_same_source_operations() {
    let directory = TestDirectory::new();
    let fixtures =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden/data-processing");
    let mut workspace = Workspace::new();
    for name in [
        "report.opaal",
        "json-report.opaal",
        "text-report.opaal",
        "policy-operations.opaal",
    ] {
        let source = fs::read_to_string(fixtures.join(name)).unwrap();
        workspace.open(directory.uri(name), 1, source).unwrap();
    }
    let diagnostics = workspace
        .diagnostic_snapshot()
        .analyze_diagnostics(PositionEncoding::Utf16)
        .unwrap();
    assert!(
        diagnostics
            .documents()
            .iter()
            .all(|document| document.diagnostics().is_empty()),
        "{diagnostics:?}"
    );
    for (name, token, expected) in [
        (
            "report.opaal",
            "string::trim",
            "std::string::trim(input: String) -> String",
        ),
        (
            "report.opaal",
            "list::map",
            "std::list::map[T, U](input: List[T], transform: Callable(T) -> U) -> List[U]",
        ),
        (
            "policy-operations.opaal",
            "list::find",
            "std::list::find[T](input: List[T], predicate: Callable(T) -> Bool) -> Option[T]",
        ),
        (
            "policy-operations.opaal",
            "record::merge",
            "std::record::merge(left: Record, right: Record) -> Record",
        ),
    ] {
        let text = fs::read_to_string(fixtures.join(name)).unwrap();
        let uri = directory.uri(name);
        let offset = text.find(token).unwrap() + token.find("::").unwrap() + 2;
        let hover = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/hover",
            positional(&uri, &text, offset, PositionEncoding::Utf16),
        )
        .unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{hover:#}"
        );
        let argument = offset + text[offset..].find('(').unwrap() + 1;
        let signature = request(
            &workspace,
            PositionEncoding::Utf16,
            &RequestControl::new(),
            "textDocument/signatureHelp",
            positional(&uri, &text, argument, PositionEncoding::Utf16),
        )
        .unwrap();
        assert_eq!(signature["signatures"][0]["label"], expected);
    }
}

#[test]
fn inferred_group_alias_locations_remain_original_utf8_and_utf16_subspans() {
    let directory = TestDirectory::new();
    fs::create_dir(directory.0.join("界🙂")).unwrap();
    let uri = directory.uri("imports.opaal");
    let library_uri = directory.uri("界🙂/library.opaal");
    let text = "import { './界🙂/library.opaal', std::math as numbers }\nlet result = library::greet('hello')\nnumbers::abs(-7)\n";
    let library = "def greet(name: String) -> String { return name }\nexport {greet}\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    workspace
        .open(library_uri.clone(), 1, library.into())
        .unwrap();
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let start = text.find("library.opaal").unwrap();
        let control = RequestControl::new();
        let definition = request(
            &workspace,
            encoding,
            &control,
            "textDocument/definition",
            positional(&uri, text, start + 2, encoding),
        )
        .unwrap();
        assert_eq!(definition["uri"], uri.as_str());
        assert_eq!(
            definition["range"]["start"],
            position(text, start, encoding)
        );
        assert_eq!(
            definition["range"]["end"],
            position(text, start + "library".len(), encoding)
        );
        let hover = request(
            &workspace,
            encoding,
            &control,
            "textDocument/hover",
            positional(&uri, text, start + 2, encoding),
        )
        .unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("module `library`")
        );
        let call = text.rfind("greet").unwrap();
        let definition = request(
            &workspace,
            encoding,
            &control,
            "textDocument/definition",
            positional(&uri, text, call + 2, encoding),
        )
        .unwrap();
        assert_eq!(definition["uri"], library_uri.as_str());
        let mut params = positional(&uri, text, call + 2, encoding);
        params["context"] = json!({"includeDeclaration":true});
        let references = request(
            &workspace,
            encoding,
            &control,
            "textDocument/references",
            params,
        )
        .unwrap();
        assert_eq!(references.as_array().unwrap().len(), 3);
        let edits = request(
            &workspace,
            encoding,
            &control,
            "textDocument/formatting",
            json!({"textDocument":{"uri":uri.as_str()},"options":{}}),
        )
        .unwrap();
        let source = SourceFile::new(SourceId::new(0), "expected", text);
        let opaal_syntax::FormatOutcome::Complete(expected) =
            opaal_syntax::format_source_opaal(&source)
        else {
            panic!("format")
        };
        assert_eq!(edits[0]["newText"], expected);
    }
}

#[test]
fn member_imports_share_original_navigation_and_operation_metadata_in_both_encodings() {
    let directory = TestDirectory::new();
    let uri = directory.uri("members.opaal");
    let model_uri = directory.uri("mødel.opaal");
    let model = "def greet(name: String) -> String {return name}\nexport {greet}\n";
    let text = "import './mødel.opaal'::{greet as welcome}\nlet marker = '界🙂'; let output = welcome('λ')\nimport std::math::{abs as magnitude_of}\nlet count = magnitude_of(-7)\n";
    let mut workspace = Workspace::new();
    workspace.open(model_uri.clone(), 1, model.into()).unwrap();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let query = |method, cursor| {
            request(
                &workspace,
                encoding,
                &RequestControl::new(),
                method,
                positional(&uri, text, cursor, encoding),
            )
            .unwrap()
        };
        for cursor in [
            text.find("greet").unwrap(),
            text.find("welcome").unwrap(),
            text.rfind("welcome").unwrap(),
        ] {
            let definition = query("textDocument/definition", cursor);
            assert_eq!(definition["uri"], model_uri.as_str());
            assert_eq!(definition["range"]["start"], position(model, 4, encoding));
            assert_eq!(definition["range"]["end"], position(model, 9, encoding));
            assert!(
                query("textDocument/hover", cursor)["contents"]["value"]
                    .as_str()
                    .unwrap()
                    .contains("greet")
            );
        }
        let call = text.rfind("magnitude_of").unwrap();
        assert!(
            query("textDocument/hover", call)["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("std::math::abs")
        );
        let signature = query("textDocument/signatureHelp", call + "magnitude_of(".len());
        assert_eq!(signature["activeParameter"], 0);
        assert!(
            signature["signatures"][0]["label"]
                .as_str()
                .unwrap()
                .contains("abs")
        );
        let completion = query("textDocument/completion", call + 5);
        assert!(
            completion
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == "magnitude_of" && item["kind"] == 3)
        );
        let mut params = positional(&uri, text, text.rfind("welcome").unwrap(), encoding);
        params["context"] = json!({"includeDeclaration":true});
        let references = request(
            &workspace,
            encoding,
            &RequestControl::new(),
            "textDocument/references",
            params,
        )
        .unwrap();
        assert_eq!(references.as_array().unwrap().len(), 5, "{references}");
    }
}

#[test]
fn list_spread_operands_keep_original_symbols_and_utf16_locations() {
    let directory = TestDirectory::new();
    let uri = directory.uri("spread.opaal");
    let text =
        "import std::list\nlet items = [1, 2]\nlet result = ['界🙂', ...list::reverse(items)]\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let query = |method, cursor| {
            request(
                &workspace,
                encoding,
                &RequestControl::new(),
                method,
                positional(&uri, text, cursor, encoding),
            )
            .unwrap()
        };
        let offset = text.rfind("items").unwrap();
        assert_eq!(
            query("textDocument/definition", offset),
            json!({
                "uri": uri.as_str(), "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 9}}
            })
        );
        assert!(
            query("textDocument/hover", offset)["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("items")
        );
        assert!(
            !query("textDocument/signatureHelp", offset)["signatures"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let references = request(&workspace, encoding, &RequestControl::new(), "textDocument/references",
            json!({"textDocument": {"uri": uri.as_str()}, "position": position(text, offset, encoding),
                   "context": {"includeDeclaration": true}})).unwrap();
        assert_eq!(references.as_array().unwrap().len(), 2);
        assert!(
            references
                .as_array()
                .unwrap()
                .iter()
                .any(|reference| reference["range"]["start"] == position(text, offset, encoding))
        );
    }
}

#[test]
fn tuple_pattern_bindings_have_independent_hover_types_and_utf16_locations() {
    let directory = TestDirectory::new();
    let uri = directory.uri("tuples.opaal");
    let text = "let (count, label) = (3, '界🙂')\nlet report = ('界🙂', count, label)\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        for (binding, ty, character) in [("count", "Number", 5), ("label", "String", 12)] {
            let offset = text.rfind(binding).unwrap();
            let query = |method| {
                request(
                    &workspace,
                    encoding,
                    &RequestControl::new(),
                    method,
                    positional(&uri, text, offset, encoding),
                )
                .unwrap()
            };
            let hover = query("textDocument/hover");
            assert!(
                hover["contents"]["value"].as_str().unwrap().contains(ty),
                "{hover}"
            );
            assert_eq!(
                query("textDocument/definition"),
                json!({
                    "uri": uri.as_str(),
                    "range": {"start": {"line": 0, "character": character},
                              "end": {"line": 0, "character": character + binding.len()}}
                }),
            );
            let references = request(
                &workspace, encoding, &RequestControl::new(), "textDocument/references",
                json!({"textDocument": {"uri": uri.as_str()}, "position": position(text, offset, encoding),
                       "context": {"includeDeclaration": false}}),
            ).unwrap();
            assert_eq!(
                references[0]["range"]["start"],
                position(text, offset, encoding)
            );
        }
    }
}

#[test]
fn loop_hover_and_definition_follow_each_binding_in_both_encodings() {
    let directory = TestDirectory::new();
    let uri = directory.uri("indexed-loop.opaal");
    let text = "let rows = [(7, 'ready')]\nfor index, (item, label) in rows {\n    let pair = ('界🙂', index, item, label)\n}\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        for (name, ty) in [("index", "Int"), ("item", "Number"), ("label", "String")] {
            let declaration = text.find(name).unwrap();
            let reference = text.rfind(name).unwrap();
            let query = |method| {
                request(
                    &workspace,
                    encoding,
                    &RequestControl::new(),
                    method,
                    positional(&uri, text, reference, encoding),
                )
                .unwrap()
            };
            let hover = query("textDocument/hover");
            assert_eq!(
                hover["contents"]["value"],
                format!("```opaal\nlet {name}: {ty}\n```")
            );
            let usages = request(
                &workspace, encoding, &RequestControl::new(), "textDocument/references",
                json!({"textDocument": {"uri": uri.as_str()}, "position": position(text, reference, encoding),
                       "context": {"includeDeclaration": false}}),
            ).unwrap();
            assert_eq!(
                usages,
                json!([{
                    "uri": uri.as_str(),
                    "range": {
                        "start": position(text, reference, encoding),
                        "end": position(text, reference + name.len(), encoding)
                    }
                }])
            );
            assert_eq!(
                query("textDocument/definition"),
                json!({
                    "uri": uri.as_str(),
                    "range": {
                        "start": position(text, declaration, encoding),
                        "end": position(text, declaration + name.len(), encoding)
                    }
                })
            );
        }
    }
}

#[test]
fn tuple_hover_preserves_unknown_any_and_empty_slot_evidence() {
    let directory = TestDirectory::new();
    let uri = directory.uri("tuple-evidence.opaal");
    let text = "let dynamic: Any = 7\nlet (unproven, declared, empty, typed) = ([1, 'mixed'], dynamic, [], [1])\nlet observed = (unproven, declared, empty, typed)\n";
    let mut workspace = Workspace::new();
    workspace.open(uri.clone(), 1, text.into()).unwrap();
    let encoding = PositionEncoding::Utf16;
    for (name, expected) in [
        ("unproven", "unknown"),
        ("declared", "Any"),
        ("empty", "empty list"),
        ("typed", "List[Number]"),
    ] {
        let hover = request(
            &workspace,
            encoding,
            &RequestControl::new(),
            "textDocument/hover",
            positional(&uri, text, text.rfind(name).unwrap(), encoding),
        )
        .unwrap();
        assert!(
            hover["contents"]["value"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{name}: {hover}"
        );
    }
}

#[test]
fn prefix_selectors_have_no_singular_target_and_concrete_uses_keep_identity() {
    for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16] {
        let directory = TestDirectory::new();
        let uri = directory.uri("prefix.opaal");
        let text =
            "export { check_* }\nlet check_value: Int = 5\nlet result = ['界🙂', check_value]\n";
        let mut workspace = Workspace::new();
        workspace.open(uri.clone(), 1, text.into()).unwrap();
        let control = RequestControl::new();
        for offset in text.find("check_*").unwrap()..text.find("check_*").unwrap() + 7 {
            let params = positional(&uri, text, offset, encoding);
            for method in ["textDocument/hover", "textDocument/definition"] {
                assert!(
                    request(&workspace, encoding, &control, method, params.clone())
                        .unwrap()
                        .is_null()
                );
            }
            let mut refs = params;
            refs["context"] = json!({"includeDeclaration": true});
            assert_eq!(
                request(
                    &workspace,
                    encoding,
                    &control,
                    "textDocument/references",
                    refs
                )
                .unwrap(),
                json!([])
            );
        }
        let params = positional(&uri, text, text.rfind("check_value").unwrap(), encoding);
        let definition = request(
            &workspace,
            encoding,
            &control,
            "textDocument/definition",
            params.clone(),
        )
        .unwrap();
        assert_eq!(definition["uri"], uri.as_str());
        assert_eq!(
            definition["range"]["start"],
            json!({"line": 1, "character": 4})
        );
        assert!(
            !request(
                &workspace,
                encoding,
                &control,
                "textDocument/hover",
                params.clone()
            )
            .unwrap()
            .is_null()
        );
        let mut refs = params;
        refs["context"] = json!({"includeDeclaration": true});
        let references = request(
            &workspace,
            encoding,
            &control,
            "textDocument/references",
            refs,
        )
        .unwrap();
        assert_eq!(references.as_array().unwrap().len(), 2);
        assert_eq!(references[0], definition);
    }
}
