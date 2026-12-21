#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use opaal_platform::operational::FakeOperationalAdapter;
use opaal_runtime::module::{
    AnalysisControl, ModuleAnalysisOutcome, ModuleCanonicalizer, ModuleId, ModuleOrigin,
    ModulePathError, ModuleSourceError, ModuleSourceLoader, ValueType,
};
use opaal_runtime::project::{
    MAX_PROJECT_ENTRIES, MAX_PROJECT_INPUTS, ProjectProgramError,
    analyze_project_modules_controlled, check_project, load_project_program,
    parse_authority_document, parse_project_manifest, parse_tool_lock, read_tool_lock,
};

struct MemorySources(BTreeMap<PathBuf, Vec<u8>>);

impl ModuleCanonicalizer for MemorySources {
    fn canonicalize(&self, candidate: &Path) -> Result<PathBuf, ModulePathError> {
        Ok(candidate.to_path_buf())
    }
}

impl ModuleSourceLoader for MemorySources {
    fn load(&self, module: &ModuleId) -> Result<Vec<u8>, ModuleSourceError> {
        self.0
            .get(module.path())
            .cloned()
            .ok_or_else(|| ModuleSourceError::new("missing source"))
    }
}

const MANIFEST: &str = r#"
schema_version = 1

[project]
name = "demo"
root_module = "tasks.opaal"
required_opaal = ">=1.9.0,<2.0.0"

[paths]
root = "."
evidence = "target/evidence.json"

[tools.git]
adapter = "git"
version = ">=2.39.0,<3.0.0"

[endpoints.ready]
url = "http://127.0.0.1:43119/ready"
methods = ["GET"]
secret_headers = []
tls = false

[environments.ci]
authority = "authority.toml"
tool_lock = "tools.toml"
"#;

const AUTHORITY: &str = r#"
schema_version = 1
project = "demo"
environment = "ci"

[[rules]]
decision = "grant"
effect = "filesystem.read"
scope = "project.root"
required_enforcement = "enforced"

[[rules]]
decision = "grant"
effect = "process.run"
scope = "tool.git"
required_enforcement = "acknowledge-unenforced"
"#;

const LOCK: &str = r#"
schema_version = 1
project = "demo"
environment = "ci"
platform = "aarch64-apple-darwin"

[child_environment]
inherit = []

[[child_environment.variables]]
name = "PATH"
value = { encoding = "base64url-nopad", platform = "unix", value = "L2Jpbg" }

[[tools]]
id = "git"
adapter = "git"
path = { encoding = "base64url-nopad", platform = "unix", value = "L3Vzci9iaW4vZ2l0" }
version = "2.50.0"
digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
"#;

fn native_documents() -> (String, String) {
    (
        MANIFEST.replace(
            "adapter = \"git\"\nversion = \">=2.39.0,<3.0.0\"",
            "adapter = \"native\"",
        ),
        LOCK.replace("adapter = \"git\"", "adapter = \"native\"")
            .replace("version = \"2.50.0\"\n", ""),
    )
}

#[test]
fn native_tool_has_the_same_identity_without_a_version_claim() {
    use opaal_runtime::project::ToolContract;

    let (manifest_text, lock_text) = native_documents();
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), manifest_text.as_bytes()).unwrap();
    let lock = parse_tool_lock(&manifest, "ci", lock_text.as_bytes()).unwrap();
    let declaration = &manifest.tools()["git"];
    let locked = &lock.tools()["git"];
    assert_eq!(declaration.id().qualified_name(), "demo::tool::git");
    assert_eq!(declaration.contract(), &ToolContract::Native);
    assert_eq!(locked.contract(), &ToolContract::Native);
    assert_eq!(locked.contract().adapter_name(), "native");
    assert_eq!(locked.contract().version(), None);
    assert_eq!(locked.path().bytes(), b"/usr/bin/git");
    assert_eq!(locked.digest().len(), 71);

    for key in ["version = '1.0.0'", "probe = '--version'", "unknown = true"] {
        let invalid_manifest = manifest_text.replace(
            "adapter = \"native\"",
            &format!("adapter = 'native'\n{key}"),
        );
        assert!(
            parse_project_manifest(
                Path::new("/project/opaal.toml"),
                invalid_manifest.as_bytes()
            )
            .is_err()
        );
        let invalid_lock = lock_text.replace(
            "adapter = \"native\"",
            &format!("adapter = 'native'\n{key}"),
        );
        assert!(parse_tool_lock(&manifest, "ci", invalid_lock.as_bytes()).is_err());
    }
    let duplicate = lock_text.split("[[tools]]").nth(1).unwrap();
    assert_eq!(
        parse_tool_lock(
            &manifest,
            "ci",
            format!("{lock_text}\n[[tools]]{duplicate}").as_bytes()
        )
        .unwrap_err()
        .code(),
        "LOCK014"
    );
    assert_eq!(
        parse_tool_lock(&manifest, "ci", LOCK.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK010"
    );
}

#[test]
fn native_only_environment_can_be_empty_but_mixed_maintained_tools_keep_requirements() {
    use opaal_runtime::operational::process::child_environment;

    let (manifest_text, lock_text) = native_documents();
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), manifest_text.as_bytes()).unwrap();
    let empty_lock = lock_text.replace("[[child_environment.variables]]\nname = \"PATH\"\nvalue = { encoding = \"base64url-nopad\", platform = \"unix\", value = \"L2Jpbg\" }\n", "");
    let lock = parse_tool_lock(&manifest, "ci", empty_lock.as_bytes()).unwrap();
    assert!(child_environment(&lock).unwrap().is_empty());
    let mixed_manifest =
        format!("{manifest_text}\n[tools.cargo]\nadapter = 'cargo'\nversion = '>=1.0.0,<2.0.0'\n");
    let mixed_manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), mixed_manifest.as_bytes())
            .unwrap();
    let mixed_lock = format!(
        "{empty_lock}\n[[tools]]\nid = 'cargo'\nadapter = 'cargo'\nversion = '1.90.0'\npath = {{ encoding = 'base64url-nopad', platform = 'unix', value = 'L2Jpbi9jYXJnbw' }}\ndigest = 'sha256:{}'\n",
        "0".repeat(64)
    );
    let lock = parse_tool_lock(&mixed_manifest, "ci", mixed_lock.as_bytes()).unwrap();
    assert_eq!(child_environment(&lock).unwrap_err().code(), "PROCESS002");
}

#[test]
fn tool_lock_reader_uses_only_the_selected_environment_path() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let adapter = FakeOperationalAdapter::new();
    adapter.insert_file("/project/tools.toml", LOCK.as_bytes().to_vec());
    adapter.insert_file("/project/other.toml", LOCK.as_bytes().to_vec());
    assert!(read_tool_lock(&adapter, &manifest, "ci", Path::new("/project/tools.toml")).is_ok());
    assert_eq!(
        read_tool_lock(&adapter, &manifest, "ci", Path::new("/project/other.toml"))
            .unwrap_err()
            .code(),
        "LOCK021"
    );
}

#[test]
fn entropy_effect_and_selected_environment_grant_use_only_evaluation_scope() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let source = br#"import std::random as random
action sample() -> Int { effects { entropy.system(), }  return random::int(0, 4) }
action ready() -> Int { effects { entropy.system(), }  return if false { sample() } else { 1 } }
task release = ready
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        source.to_vec(),
    )]));
    let project = load_project_program(manifest.clone(), &sources, &sources).unwrap();
    let authority_text = format!(
        "{AUTHORITY}\n[[rules]]\ndecision = 'grant'\neffect = 'entropy.system'\nscope = 'evaluation'\nrequired_enforcement = 'enforced'\n"
    );
    let authority = parse_authority_document(&manifest, "ci", authority_text.as_bytes()).unwrap();
    let tools = parse_tool_lock(&manifest, "ci", LOCK.as_bytes()).unwrap();
    let checked = check_project(&project, "release", "ci", &authority, &tools, []).unwrap();
    assert_eq!(checked.task().effects().len(), 1);
    assert_eq!(checked.task().effects()[0].capability(), "entropy.system");
    assert_eq!(checked.task().effects()[0].scope(), "evaluation");
    for scope in ["project.root", "tool.git", "entropy", ""] {
        let invalid = authority_text.replace("scope = 'evaluation'", &format!("scope = '{scope}'"));
        assert!(parse_authority_document(&manifest, "ci", invalid.as_bytes()).is_err());
    }
    let duplicate = format!(
        "{authority_text}\n[[rules]]\ndecision = 'deny'\neffect = 'entropy.system'\nscope = 'evaluation'\n"
    );
    assert!(parse_authority_document(&manifest, "ci", duplicate.as_bytes()).is_err());
    let undeclared = String::from_utf8(source.to_vec()).unwrap().replace(
        "action ready() -> Int { effects { entropy.system(), }",
        "action ready() -> Int { effects {}",
    );
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        undeclared.into_bytes(),
    )]));
    assert!(load_project_program(manifest, &sources, &sources).is_err());
}

#[test]
fn explicit_project_task_and_documents_bind_without_execution() {
    for grouped in [false, true] {
        let manifest_path = Path::new("/project/opaal.toml");
        let manifest = parse_project_manifest(manifest_path, MANIFEST.as_bytes()).unwrap();
        let source = br#"import project::context as project
import project::tools as tools

action ready(candidate: String) -> String
{
effects {
    filesystem.read(project::root),
    process.run(tools::git),
}


    return candidate
}

task release = ready
"#;
        let source = if grouped {
            String::from_utf8(source.to_vec())
                .unwrap()
                .replace(
                    "import project::context as project\nimport project::tools as tools",
                    "import {project::context as project, project::tools}",
                )
                .into_bytes()
        } else {
            source.to_vec()
        };
        let sources = MemorySources(BTreeMap::from([(
            PathBuf::from("/project/tasks.opaal"),
            source.to_vec(),
        )]));
        let project = load_project_program(manifest.clone(), &sources, &sources).unwrap();
        let authority = parse_authority_document(&manifest, "ci", AUTHORITY.as_bytes()).unwrap();
        let tools = parse_tool_lock(&manifest, "ci", LOCK.as_bytes()).unwrap();
        let checked = check_project(
            &project,
            "release",
            "ci",
            &authority,
            &tools,
            [("candidate".to_owned(), "artifact.tar".to_owned())],
        )
        .unwrap();

        assert_eq!(checked.task().id().qualified_name(), "demo::release");
        assert_eq!(checked.task().action().id().name(), "ready");
        assert_eq!(checked.task().effects().len(), 2);
        assert_eq!(manifest.id().name(), "demo");
        assert_eq!(
            manifest.tools()["git"].id().qualified_name(),
            "demo::tool::git"
        );
        assert_eq!(
            manifest.environments()["ci"].id().qualified_name(),
            "demo::environment::ci"
        );
        assert_eq!(checked.downstream().project(), Some(manifest.id()));
        assert_eq!(checked.downstream().task(), Some(checked.task().id()));
        assert_eq!(
            checked.downstream().environment(),
            Some(manifest.environments()["ci"].id())
        );
        assert_eq!(
            checked.downstream().action(),
            Some(checked.task().action().id())
        );
        assert_eq!(manifest.id().manifest_path(), manifest_path);
        assert_eq!(manifest.id().root(), Path::new("/project"));
        assert!(manifest.id().manifest_digest().starts_with("sha256:"));
        assert_eq!(manifest.id().manifest_digest().len(), 71);
    }
}

#[test]
fn controlled_project_analysis_shares_cli_modules_and_honors_cancellation() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        br#"import project::context as project
let root = project::root
"#
        .to_vec(),
    )]));
    let cli = load_project_program(manifest.clone(), &sources, &sources).unwrap();
    let outcome = analyze_project_modules_controlled(
        &manifest,
        &sources,
        &sources,
        &AnalysisControl::never(),
    );
    let ModuleAnalysisOutcome::Complete(report) = outcome else {
        panic!("shared project analysis should complete")
    };
    assert_eq!(report.program(), Some(cli.modules()));

    let invalid_sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        b"let root = missing\n".to_vec(),
    )]));
    let ProjectProgramError::Module(cli_error) =
        load_project_program(manifest.clone(), &invalid_sources, &invalid_sources).unwrap_err()
    else {
        panic!("invalid source should produce a module diagnostic")
    };
    let ModuleAnalysisOutcome::Complete(editor_report) = analyze_project_modules_controlled(
        &manifest,
        &invalid_sources,
        &invalid_sources,
        &AnalysisControl::never(),
    ) else {
        panic!("invalid source analysis should complete with diagnostics")
    };
    assert_eq!(
        editor_report.issues()[0].error(),
        cli_error.error(),
        "saved CLI and editor analysis must retain the same semantic diagnostic"
    );

    let cancelled = AnalysisControl::cooperative(|| true);
    assert!(matches!(
        analyze_project_modules_controlled(&manifest, &sources, &sources, &cancelled),
        ModuleAnalysisOutcome::Cancelled
    ));
}

#[test]
fn operational_standard_signatures_expose_nominal_values_and_project_identities() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let source = br#"import std::http as http
import std::process as process
import std::time as time
import std::url as url
import std::version as version

action nominal_surface(input: String) -> String
{
effects {}

    let parsed_version = version::parse(input)
    let parsed_url = url::parse("https://example.com/")
    return version::render(parsed_version)
}

task release = nominal_surface
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        source.to_vec(),
    )]));
    let project = load_project_program(manifest, &sources, &sources).unwrap();

    let standard_module = |namespace: &str, module: &str| {
        project
            .modules()
            .graph()
            .modules()
            .find(|candidate| {
                matches!(
                    candidate.origin(),
                    ModuleOrigin::Standard {
                        namespace: candidate_namespace,
                        module: candidate_module,
                    } if candidate_namespace == namespace && candidate_module == module
                )
            })
            .unwrap()
    };
    let signature = |module: &str, name: &str| {
        project
            .modules()
            .types()
            .functions(standard_module("std", module))
            .iter()
            .find(|signature| signature.name() == name)
            .unwrap()
    };
    assert_eq!(
        signature("time", "wall_now").result().to_string(),
        "Timestamp"
    );
    assert_eq!(
        signature("version", "parse").result().to_string(),
        "Version"
    );
    assert_eq!(
        signature("version", "render").parameters()[0]
            .value_type()
            .to_string(),
        "Version"
    );
    assert_eq!(signature("url", "parse").result().to_string(), "Url");
    assert_eq!(
        signature("http", "request").result().to_string(),
        "HttpResponse"
    );

    let assert_project_identity = |value_type: &ValueType, module: &str, name: &str| {
        let ValueType::Nominal { id, arguments } = value_type else {
            panic!("expected nominal project identity, found {value_type}");
        };
        assert!(arguments.is_empty());
        assert_eq!(id.module(), standard_module("project", module));
        assert_eq!(id.name(), name);
    };
    assert_project_identity(
        signature("http", "request").parameters()[0].value_type(),
        "endpoints",
        "EndpointIdentity",
    );
    assert_project_identity(
        signature("http", "secret_header").parameters()[1].value_type(),
        "secrets",
        "SecretIdentity",
    );
    assert_project_identity(
        signature("process", "run").parameters()[0].value_type(),
        "tools",
        "ToolIdentity",
    );
    assert_eq!(
        signature("http", "request").parameters()[3]
            .value_type()
            .to_string(),
        "SecretHeader"
    );
    assert_eq!(
        signature("http", "request").parameters()[4].value_type(),
        &ValueType::Bytes
    );
}

#[test]
fn project_identity_includes_the_exact_manifest_context() {
    let first =
        parse_project_manifest(Path::new("/first/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let second =
        parse_project_manifest(Path::new("/second/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let changed_manifest = MANIFEST.replace("name = \"demo\"", "name = \"other\"");
    let changed =
        parse_project_manifest(Path::new("/first/opaal.toml"), changed_manifest.as_bytes())
            .unwrap();

    assert_ne!(first.id(), second.id());
    assert_ne!(first.id(), changed.id());
    assert_eq!(first.id().name(), second.id().name());
}

#[test]
fn corrupt_future_and_ambient_documents_refuse() {
    let manifest_path = Path::new("/project/opaal.toml");
    let future = MANIFEST.replacen("schema_version = 1", "schema_version = 2", 1);
    assert_eq!(
        parse_project_manifest(manifest_path, future.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT001"
    );

    let manifest = parse_project_manifest(manifest_path, MANIFEST.as_bytes()).unwrap();
    let ambient = LOCK.replace("inherit = []", "inherit = [\"PATH\"]");
    assert_eq!(
        parse_tool_lock(&manifest, "ci", ambient.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK003"
    );

    let duplicate = format!(
        "{AUTHORITY}\n[[rules]]\ndecision = \"deny\"\neffect = \"filesystem.read\"\nscope = \"project.root\"\n"
    );
    assert_eq!(
        parse_authority_document(&manifest, "ci", duplicate.as_bytes())
            .unwrap_err()
            .code(),
        "AUTH005"
    );
}

#[test]
fn hostile_schema_boundaries_and_native_encodings_refuse() {
    let manifest_path = Path::new("/project/opaal.toml");

    let false_loopback = MANIFEST.replace("http://127.0.0.1:43119", "http://127.example:43119");
    assert_eq!(
        parse_project_manifest(manifest_path, false_loopback.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT017"
    );

    let invalid_percent = MANIFEST.replace("/ready", "/%ZZ");
    assert_eq!(
        parse_project_manifest(manifest_path, invalid_percent.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT017"
    );

    let encoded_control = MANIFEST.replace("/ready", "/%0A");
    assert_eq!(
        parse_project_manifest(manifest_path, encoded_control.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT017"
    );

    let invalid_method = MANIFEST.replace("methods = [\"GET\"]", "methods = [\"-\"]");
    assert_eq!(
        parse_project_manifest(manifest_path, invalid_method.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT014"
    );

    let invalid_tls = MANIFEST
        .replace("http://127.0.0.1:43119/ready", "https://EXAMPLE.com/ready")
        .replace(
            "tls = false",
            "tls = true\ntls_server_name = \"EXAMPLE.com\"\nca = \"ca.pem\"",
        );
    assert_eq!(
        parse_project_manifest(manifest_path, invalid_tls.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT016"
    );

    let mut too_deep = String::from("schema_version = 1\n[");
    too_deep.push_str(&vec!["nested"; 16].join("."));
    too_deep.push_str("]\nvalue = 1\n");
    assert_eq!(
        parse_project_manifest(manifest_path, too_deep.as_bytes())
            .unwrap_err()
            .code(),
        "PROJECT026"
    );

    let manifest = parse_project_manifest(manifest_path, MANIFEST.as_bytes()).unwrap();
    let noncanonical_native_bytes = LOCK.replacen("L2Jpbg", "L2Jpbh", 1);
    assert_eq!(
        parse_tool_lock(&manifest, "ci", noncanonical_native_bytes.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK018"
    );

    let nul_environment = LOCK.replacen("L2Jpbg", "AA", 1);
    assert_eq!(
        parse_tool_lock(&manifest, "ci", nul_environment.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK019"
    );

    let relative_tool = LOCK.replace(
        "platform = \"unix\", value = \"L3Vzci9iaW4vZ2l0\"",
        "platform = \"unix\", value = \"Z2l0\"",
    );
    assert_eq!(
        parse_tool_lock(&manifest, "ci", relative_tool.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK020"
    );

    let nonnormalized_tool = LOCK.replace(
        "platform = \"unix\", value = \"L3Vzci9iaW4vZ2l0\"",
        "platform = \"unix\", value = \"L3Vzci9iaW4vLi4vZXZpbA\"",
    );
    assert_eq!(
        parse_tool_lock(&manifest, "ci", nonnormalized_tool.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK020"
    );

    let exact_environment_value = "QUFB".repeat(16_383);
    let exact_environment = LOCK.replacen("L2Jpbg", &exact_environment_value, 1);
    assert!(parse_tool_lock(&manifest, "ci", exact_environment.as_bytes()).is_ok());
    let first_excess_environment =
        exact_environment.replacen("name = \"PATH\"", "name = \"PATHX\"", 1);
    assert_eq!(
        parse_tool_lock(&manifest, "ci", first_excess_environment.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK007"
    );

    let mut oversized_lock = LOCK.to_owned();
    for index in 0..MAX_PROJECT_ENTRIES {
        oversized_lock.push_str(&format!(
            "\n[[tools]]\nid = \"extra{index}\"\nadapter = \"git\"\npath = {{ encoding = \"base64url-nopad\", platform = \"unix\", value = \"L2Jpbg\" }}\nversion = \"2.50.0\"\ndigest = \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n"
        ));
    }
    assert_eq!(
        parse_tool_lock(&manifest, "ci", oversized_lock.as_bytes())
            .unwrap_err()
            .code(),
        "LOCK005"
    );
}

#[test]
fn task_inputs_are_bounded_and_checked_against_the_declared_type() {
    let manifest_path = Path::new("/project/opaal.toml");
    let manifest = parse_project_manifest(manifest_path, MANIFEST.as_bytes()).unwrap();
    let source = br#"action ready(candidate: Int) -> Int { effects {}  return candidate }
task release = ready
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        source.to_vec(),
    )]));
    let project = load_project_program(manifest.clone(), &sources, &sources).unwrap();
    let authority = parse_authority_document(&manifest, "ci", AUTHORITY.as_bytes()).unwrap();
    let tools = parse_tool_lock(&manifest, "ci", LOCK.as_bytes()).unwrap();

    assert_eq!(
        check_project(
            &project,
            "release",
            "ci",
            &authority,
            &tools,
            [("candidate".to_owned(), "not-an-int".to_owned())],
        )
        .unwrap_err()
        .code(),
        "CHECK008"
    );
    check_project(
        &project,
        "release",
        "ci",
        &authority,
        &tools,
        [("candidate".to_owned(), "42".to_owned())],
    )
    .unwrap();

    let too_many = (0..=MAX_PROJECT_INPUTS).map(|index| (format!("input{index}"), String::new()));
    assert_eq!(
        check_project(&project, "release", "ci", &authority, &tools, too_many,)
            .unwrap_err()
            .code(),
        "CHECK007"
    );
}

#[test]
fn number_task_inputs_keep_the_exact_supplied_text_and_decimal_family() {
    let manifest = parse_project_manifest(
        Path::new("/project/opaal.toml"),
        MANIFEST.replace(">=1.9.0", ">=1.14.0").as_bytes(),
    )
    .unwrap();
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        b"action ready(candidate: Number) -> Number { effects {}  return candidate }\ntask release = ready\n".to_vec(),
    )]));
    let project = load_project_program(manifest, &sources, &sources).unwrap();
    let parameter = &project
        .task("release")
        .unwrap()
        .action()
        .callable()
        .parameters()[0];
    assert_eq!(parameter.value_type(), &ValueType::Number);
    assert_eq!(
        opaal_runtime::project::task_input_binding_forms(parameter.value_type()),
        &["value"]
    );
    let authority =
        parse_authority_document(project.manifest(), "ci", AUTHORITY.as_bytes()).unwrap();
    let tools = parse_tool_lock(project.manifest(), "ci", LOCK.as_bytes()).unwrap();
    let check = |text: &str| {
        check_project(
            &project,
            "release",
            "ci",
            &authority,
            &tools,
            [("candidate".to_owned(), text.to_owned())],
        )
    };
    for (text, expected) in [
        ("+000.10e+0", "0.1"),
        ("9007199254740993", "9007199254740993"),
        ("1e6144", "1e6144"),
        ("-0e99999", "0"),
    ] {
        let checked = check(text).unwrap();
        assert_eq!(checked.inputs()["candidate"], text);
        assert!(
            matches!(checked.argument_values().unwrap().as_slice(), [opaal_runtime::Value::Number(number)] if number.to_string() == expected)
        );
    }
    for invalid in [
        "1e6145",
        "1e-6144",
        "12345678901234567890123456789012345",
        " 1",
        "1_0",
        "0x10",
        "NaN",
    ] {
        assert_eq!(check(invalid).unwrap_err().code(), "CHECK008");
    }
}

#[test]
fn tasks_inspect_but_cannot_bind_parameter_types_without_an_exact_input_spelling() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let source = br#"action ready(candidate: List[String]) -> String { effects {}  return "ready" }
task release = ready
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        source.to_vec(),
    )]));

    let project = load_project_program(manifest, &sources, &sources).unwrap();
    let parameter = &project
        .task("release")
        .unwrap()
        .action()
        .callable()
        .parameters()[0];
    assert_eq!(
        parameter.value_type(),
        &ValueType::List(Box::new(ValueType::String))
    );
    assert!(opaal_runtime::project::task_input_binding_forms(parameter.value_type()).is_empty());
    let authority =
        parse_authority_document(project.manifest(), "ci", AUTHORITY.as_bytes()).unwrap();
    let tools = parse_tool_lock(project.manifest(), "ci", LOCK.as_bytes()).unwrap();
    let error = check_project(
        &project,
        "release",
        "ci",
        &authority,
        &tools,
        [("candidate".to_owned(), "[]".to_owned())],
    )
    .unwrap_err();
    assert_eq!(error.code(), "TASK005");
}

#[test]
fn project_loading_rejects_unknown_bare_command_heads() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let source = br#"action ready() -> Status { effects {}
    misspelled
}
task release = ready
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        source.to_vec(),
    )]));

    let error = load_project_program(manifest, &sources, &sources).unwrap_err();
    let opaal_runtime::project::ProjectProgramError::Module(error) = error else {
        panic!("expected a command-aware module error");
    };
    assert!(error.render().contains("CMD007"), "{}", error.render());
}

#[test]
fn effect_closure_uses_project_identity_instead_of_local_alias_spelling() {
    let manifest_path = Path::new("/project/opaal.toml");
    let manifest = parse_project_manifest(manifest_path, MANIFEST.as_bytes()).unwrap();
    let root = br#"import './child.opaal' as child
import project::context as project
action ready(candidate: String) -> String
{
effects {
    filesystem.read(project::root),
}

    return child::read(candidate)
}
task release = ready
"#;
    let child = br#"import project::context as context
export { read }
action read(candidate: String) -> String
{
effects {
    filesystem.read(context::root),
}

    return candidate
}
"#;
    let sources = MemorySources(BTreeMap::from([
        (PathBuf::from("/project/tasks.opaal"), root.to_vec()),
        (PathBuf::from("/project/child.opaal"), child.to_vec()),
    ]));
    let project = load_project_program(manifest, &sources, &sources).unwrap();
    assert_eq!(project.task("release").unwrap().effects().len(), 1);
}

#[test]
fn project_identities_require_explicit_imports_and_context_paths_remain_project_bound() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();

    let raw = br#"action ready() -> String
{
effects { filesystem.read(project::context::root), }
 return "ready" }
task release = ready
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        raw.to_vec(),
    )]));
    let error = load_project_program(manifest.clone(), &sources, &sources).unwrap_err();
    let opaal_runtime::project::ProjectProgramError::Contract(error) = error else {
        panic!("expected an explicit-import contract error");
    };
    assert_eq!(error.code(), "ACT012");

    let value = br#"import project::context as project
let saved = project::root
action ready() -> String { effects {}  return "ready" }
task release = ready
"#;
    let sources = MemorySources(BTreeMap::from([(
        PathBuf::from("/project/tasks.opaal"),
        value.to_vec(),
    )]));
    let project = load_project_program(manifest, &sources, &sources).unwrap();
    assert_eq!(
        project.task("release").unwrap().action().id().name(),
        "ready"
    );
}

#[test]
fn all_project_origins_are_shared_by_singles_groups_and_missing_project_refusals() {
    let manifest = MANIFEST.replace(
        "[tools.git]\nadapter = \"git\"\nversion = \">=2.39.0,<3.0.0\"\n",
        "",
    );
    let manifest_text = format!(
        "{manifest}\n[tools.docker]\nadapter = 'docker'\nversion = '=29.9.0'\n[targets.ci]\nadapter = 'docker'\ntool = 'docker'\nsocket = {{encoding = 'base64url-nopad', platform = 'unix', value = 'L3RtcC9kb2NrZXIuc29jaw'}}\nconfig_directory = 'docker-empty'\napi_version = '1.48'\n"
    );
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), manifest_text.as_bytes()).unwrap();
    let entries = [
        "project::context",
        "project::tools",
        "project::endpoints",
        "project::secrets",
        "project::targets",
    ];
    for source in [
        entries
            .iter()
            .map(|entry| format!("import {entry}\n"))
            .collect::<String>(),
        format!("import {{ {} }}\n", entries.join(",")),
    ] {
        let sources = MemorySources(BTreeMap::from([(
            PathBuf::from("/project/tasks.opaal"),
            source.into_bytes(),
        )]));
        let project = load_project_program(manifest.clone(), &sources, &sources).unwrap();
        let modules = project.modules();
        for name in ["context", "tools", "endpoints", "secrets", "targets"] {
            assert!(
                modules
                    .aliases()
                    .alias(modules.graph().root(), name)
                    .is_some()
            );
        }
        let error = opaal_runtime::module::ModuleProgramLoader::new(&sources, &sources)
            .load(Path::new("/project/tasks.opaal"))
            .unwrap_err();
        assert!(error.to_string().contains("project"));
    }
}

#[test]
fn selected_actions_and_project_values_keep_their_original_project_identity() {
    let manifest =
        parse_project_manifest(Path::new("/project/opaal.toml"), MANIFEST.as_bytes()).unwrap();
    let sources = MemorySources(BTreeMap::from([
        (PathBuf::from("/project/tasks.opaal"), b"import './actions.opaal'::{ready as selected}\nimport project::context::{root as project_root}\nlet saved = project_root\ntask release = selected\n".to_vec()),
        (PathBuf::from("/project/actions.opaal"), b"action ready() -> Int { effects {} return 5}\nexport {ready}\n".to_vec()),
    ]));
    let project = load_project_program(manifest, &sources, &sources).unwrap();
    let action = project.task("release").unwrap().action();
    assert_eq!(action.id().name(), "ready");
    assert_eq!(
        action.id().module().path(),
        Path::new("/project/actions.opaal")
    );
}
