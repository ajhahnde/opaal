#![forbid(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "opaal-checker-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn source(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn opaal(arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_opaal"))
        .args(arguments)
        .output()
        .unwrap()
}

#[test]
fn checker_help_and_usage_are_opaal_only() {
    let help = opaal(["check", "--help"]);
    assert!(help.status.success(), "{help:?}");
    assert!(help.stderr.is_empty());
    let stdout = String::from_utf8(help.stdout).unwrap();
    assert!(stdout.starts_with("Analyze OPAAL source without executing it\n"));
    assert!(stdout.contains("opaal check [--] SOURCE"));
    assert!(stdout.contains("regular .opaal files"));

    let misuse = opaal(["check"]);
    assert_eq!(misuse.status.code(), Some(2), "{misuse:?}");
    assert!(misuse.stdout.is_empty());
    assert_eq!(
        String::from_utf8(misuse.stderr).unwrap(),
        "opaal: check requires exactly one source path\n"
    );
}

#[test]
fn directive_free_module_closure_checks_silently() {
    let temp = TempDir::new("closure");
    temp.source("dependency.opaal", "let answer = 42\n");
    let root = temp.source(
        "main.opaal",
        "import './dependency.opaal' as dependency\nlet ready = true\nready\n",
    );

    let output = opaal([OsString::from("check"), root.into_os_string()]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn a_former_header_in_an_import_is_only_an_unknown_bare_name() {
    let temp = TempDir::new("ordinary-former-header");
    temp.source("dependency.opaal", "language 1\nlet answer = 42\n");
    let root = temp.source("main.opaal", "import './dependency.opaal' as dependency\n");

    let output = opaal([OsString::from("check"), root.into_os_string()]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("error[CMD007]: unknown bare command or callable `language`"));
    assert!(!stderr.contains("source generation"));
}

#[test]
fn checker_analyzes_effects_without_executing_them() {
    let temp = TempDir::new("non-execution");
    let marker = temp.0.join("marker.txt");
    let root = temp.source(
        "main.opaal",
        &format!(
            "^echo changed > '{}'\n^touch '{}'\n",
            marker.display(),
            marker.display()
        ),
    );

    let output = opaal([OsString::from("check"), root.into_os_string()]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    assert!(!marker.exists(), "checking must not execute source effects");
}

#[test]
fn builtin_input_context_and_legacy_diagnostics_follow_resolution() {
    let temp = TempDir::new("builtin-input-context");
    let library = temp.source(
        "library.opaal",
        "export def capture() -> List[String] { return @args }\n",
    );
    let root = temp.source(
        "root.opaal",
        "import './library.opaal' as library\nlet argv = library::capture()\n",
    );
    assert!(
        opaal([OsStr::new("check"), library.as_os_str()])
            .status
            .success()
    );
    let output = opaal([OsStr::new("check"), root.as_os_str()]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("library.opaal:1:"), "{error}");
    assert!(
        error.contains("`@args` is available only in the invoked script root"),
        "{error}"
    );

    for (source, expected) in [
        ("let value = @unknown", "unknown builtin `@unknown`"),
        ("@unknown", "Use `^@unknown`"),
        ("let value = @", "prefix requires a builtin name"),
        (
            "let value = @status()",
            "builtin value `@status` cannot be called",
        ),
        ("let value = @int", "requires a direct call"),
        (
            "let value = @int[Float](3.9)",
            "do not accept explicit type arguments",
        ),
        (
            "let value = @int[Float, Bool](3.9)",
            "do not accept explicit type arguments",
        ),
        ("let value = @env(42)", "SIG004"),
        ("let value = @int(1, 2)", "SIG003"),
        (
            "let value = int[Float, Bool](3.9)",
            "remove these type arguments",
        ),
        ("let value = {status}", "status: @status"),
        (
            "type Snapshot = { status: Any }\nlet value = Snapshot {status}",
            "status: @status",
        ),
    ] {
        let root = temp.source("negative.opaal", source);
        let output = opaal([OsStr::new("check"), root.as_os_str()]);
        assert_eq!(output.status.code(), Some(1), "{source}: {output:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{source}: {error}");
        if source == "let value = @unknown" {
            assert!(!error.contains("`^@unknown`"), "{error}");
        }
    }

    let lexical = temp.source(
        "lexical.opaal",
        "def int[T](value: T) -> T { return value }\nlet local = int[String]('local')\n",
    );
    assert!(
        opaal([OsStr::new("check"), lexical.as_os_str()])
            .status
            .success()
    );
}

#[test]
fn explicit_builtins_preserve_argument_bytes_and_live_status() {
    let temp = TempDir::new("builtin-script");
    let path = temp.source(
        "explicit.opaal",
        include_str!("../../../tests/golden/source-formatting/explicit-builtins/standalone.opaal"),
    );
    let checked = opaal([OsStr::new("check"), path.as_os_str()]);
    assert!(checked.status.success(), "{checked:?}");
    let output = opaal([
        path.as_os_str(),
        OsStr::new("two words"),
        OsStr::new("--beta"),
        OsStr::new(""),
        OsStr::new("ü"),
    ]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        output.stdout,
        "3\n@release\nuser@example.com\ntwo words\n--beta\n\nü\n7\n".as_bytes()
    );
}
