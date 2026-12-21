#!/usr/bin/env python3
"""Validate the current OPAAL product shape and release candidate boundary."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path
from typing import Callable, Sequence


ROOT = Path(__file__).resolve().parents[1]
VERSION = "1.14.0"
RELEASED_VERSION = "1.13.0"
REPOSITORY = "https://github.com/ajhahnde/opaal"
WORKSPACE_PACKAGES = {
    "crates/opaal-syntax": "opaal-syntax",
    "crates/opaal-runtime": "opaal-runtime",
    "crates/opaal-lsp": "opaal-lsp",
    "crates/opaal-platform": "opaal-platform",
    "crates/opaal-platform-posix": "opaal-platform-posix",
    "crates/opaal-cli": "opaal-cli",
}
PRIMARY_BINARIES = {"opaal", "opaal-language-server"}
FUZZ_TARGETS = {
    "lexer", "parser", "expander", "resources", "data_operations_limits", "numeric_operations_limits", "random_limits", "stdio_limits", "docker_image_limits", "secret_sinks"
}
FUZZ_PATH_PACKAGES = {"opaal-platform", "opaal-runtime", "opaal-syntax"}
QUALIFICATION_FILES = {
    "ci/qualify_candidate_archives.sh",
    "ci/tests/test_candidate_archives.py",
    "ci/package_data_processing.py",
    "ci/qualify_data_processing.py",
    "ci/tests/test_data_processing_candidate.py",
    "ci/package_random_values.py",
    "ci/qualify_random_values.py",
    "ci/tests/test_random_values_candidate.py",
    "ci/qualify_operational_core.py",
    "ci/tests/test_qualify_operational_core.py",
    "RELEASING.md",
    "tests/golden/release-readiness/Cargo.lock",
    "tests/golden/release-readiness/Cargo.toml",
    "tests/golden/release-readiness/authority-ci.toml",
    "tests/golden/release-readiness/ca.pem",
    "tests/golden/release-readiness/opaal.toml",
    "tests/golden/release-readiness/readiness-probe/Cargo.toml",
    "tests/golden/release-readiness/readiness-probe/src/lib.rs",
    "tests/golden/release-readiness/release-readiness.opaal",
    "tests/golden/release-readiness/tasks.opaal",
}
SOURCE_DIRECTIVE = re.compile(
    r"^[ \t]*language[ \t]+[0-9]+(?=[ \t]*(?:[;#\r\n]|$))", re.MULTILINE
)
FORBIDDEN_PATHS = {
    "history",
    "transition-evidence",
    "crates/opaal-migrate",
    "tests/opaal-foundation/migration",
    "ci/check_transition.py",
    "fuzz/fuzz_targets/migration.rs",
}
REMOVED_IDENTIFIERS = {
    "ControlledVersionedParseOutcome",
    "ImportStatement",
    "LanguageDetection",
    "LanguageDirective",
    "LanguageIdentity",
    "ModuleNameImport",
    "OPAAL_V1",
    "OPAAL_LANGUAGE_NUMBER",
    "OpaalV1",
    "PureOpaalV1",
    "VersionedParseOutcome",
    "VersionedScript",
    "DEFAULT_OPAAL_V1_CALL_DEPTH",
    "DEFAULT_OPAAL_V1_COLLECTION_BYTES",
    "DEFAULT_OPAAL_V1_COLLECTION_ITEMS",
    "DEFAULT_OPAAL_V1_EVALUATION_STEPS",
    "language_major",
    "parse_opaal_submission",
}
REMOVED_LANGUAGE_IDENTIFIERS = {
    "BracedExpansion",
    "BracedExpansionStart",
    "CommandSubstitution",
    "CommandSubstitutionModifier",
    "CommandSubstitutionStart",
    "Expansion",
    "UnmatchedCommandSubstitution",
    "VariableReference",
}
CLASSIFIED_LEGACY_OPAAL = {
    "tests/opaal-foundation/language/lexical/invalid/removed-command-substitution.opaal",
}
OPAAL_FENCE = re.compile(r"```opaal[^\n]*\n(.*?)```", re.DOTALL)
TEXT_SUFFIXES = {
    "",
    ".json",
    ".md",
    ".opaal",
    ".py",
    ".rs",
    ".sh",
    ".toml",
    ".tsv",
    ".txt",
    ".yaml",
    ".yml",
}
Run = Callable[[Sequence[str], Path], subprocess.CompletedProcess[bytes]]


def run_command(command: Sequence[str], root: Path) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(command, cwd=root, capture_output=True, check=False)


def repository_files(root: Path) -> list[Path]:
    if (root / ".git").exists():
        completed = subprocess.run(
            ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"],
            cwd=root,
            capture_output=True,
            check=True,
        )
        paths = [Path(os.fsdecode(item)) for item in completed.stdout.split(b"\0") if item]
    else:
        paths = [path.relative_to(root) for path in root.rglob("*")]
    return sorted(
        (
            path
            for path in paths
            if not any(part in {".git", "__pycache__", "target"} for part in path.parts)
            and (root / path).is_file()
        ),
        key=Path.as_posix,
    )


def load_toml(path: Path, problems: list[str]) -> dict[str, object]:
    try:
        with path.open("rb") as handle:
            value = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError) as error:
        problems.append(f"{path}: cannot read TOML: {error}")
        return {}
    return value


def command_json(
    label: str,
    command: Sequence[str],
    root: Path,
    run: Run,
    problems: list[str],
) -> object | None:
    completed = run(command, root)
    if completed.returncode != 0:
        detail = completed.stderr.decode(errors="replace").strip()
        problems.append(f"{label}: command failed ({completed.returncode}): {detail}")
        return None
    try:
        return json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        problems.append(f"{label}: command returned invalid JSON: {error}")
        return None


def unquoted_dollar_lines(text: str) -> list[int]:
    lines: list[int] = []
    quote: str | None = None
    escaped = False
    for offset, character in enumerate(text):
        if quote == '"' and escaped:
            escaped = False
            continue
        if quote == '"' and character == "\\":
            escaped = True
            continue
        if quote is None and character in {"'", '"'}:
            quote = character
            continue
        if quote == character:
            quote = None
            continue
        if quote is None and character == "$":
            lines.append(text.count("\n", 0, offset) + 1)
    return lines


def removed_language_syntax_problems(path: Path, text: str) -> list[str]:
    relative = path.as_posix()
    if path.suffix == ".opaal" and relative not in CLASSIFIED_LEGACY_OPAAL:
        return [
            f"{relative}:{line}: unquoted dollar syntax remains"
            for line in unquoted_dollar_lines(text)
        ]
    if path.suffix == ".md":
        problems: list[str] = []
        for fence in OPAAL_FENCE.finditer(text):
            fence_line = text.count("\n", 0, fence.start(1)) + 1
            problems.extend(
                f"{relative}:{fence_line + line - 1}: dollar syntax remains in an OPAAL example"
                for line in unquoted_dollar_lines(fence.group(1))
            )
        return problems
    return []


def source_problems(root: Path, *, run: Run = run_command) -> list[str]:
    problems: list[str] = []
    files = repository_files(root)
    observed_paths = {path.as_posix() for path in files}

    for missing in sorted(QUALIFICATION_FILES - observed_paths):
        problems.append(f"operational-core qualification file is missing: {missing}")

    for forbidden in sorted(FORBIDDEN_PATHS):
        if forbidden in observed_paths or any(
            path.startswith(f"{forbidden}/") for path in observed_paths
        ):
            problems.append(f"forbidden current-tree path remains: {forbidden}")
    legacy_sources = sorted(path for path in observed_paths if path.endswith(".fsh"))
    if legacy_sources:
        problems.append(f"unsupported source files remain: {legacy_sources!r}")

    manifest = load_toml(root / "Cargo.toml", problems)
    workspace = manifest.get("workspace", {}) if isinstance(manifest, dict) else {}
    if not isinstance(workspace, dict):
        workspace = {}
    members = workspace.get("members")
    if members != list(WORKSPACE_PACKAGES):
        problems.append(f"workspace members differ: {members!r}")
    package_defaults = workspace.get("package", {})
    expected_defaults = {
        "version": VERSION,
        "license": "MPL-2.0",
        "repository": REPOSITORY,
        "publish": False,
    }
    observed_defaults = {
        key: package_defaults.get(key) if isinstance(package_defaults, dict) else None
        for key in expected_defaults
    }
    if observed_defaults != expected_defaults:
        problems.append(f"workspace package identity differs: {observed_defaults!r}")

    binary_names: set[str] = set()
    for crate_path, expected_name in WORKSPACE_PACKAGES.items():
        crate_manifest = load_toml(root / crate_path / "Cargo.toml", problems)
        package = crate_manifest.get("package", {}) if isinstance(crate_manifest, dict) else {}
        if not isinstance(package, dict) or package.get("name") != expected_name:
            problems.append(f"{crate_path}: package name must be {expected_name!r}")
        if not isinstance(package, dict) or package.get("publish") != {"workspace": True}:
            problems.append(f"{crate_path}: publish must inherit the workspace false value")
        bins = crate_manifest.get("bin", []) if isinstance(crate_manifest, dict) else []
        if isinstance(bins, list):
            binary_names.update(
                entry["name"]
                for entry in bins
                if isinstance(entry, dict) and isinstance(entry.get("name"), str)
            )
    if not PRIMARY_BINARIES <= binary_names:
        problems.append(
            f"primary binaries differ: missing={sorted(PRIMARY_BINARIES - binary_names)!r}"
        )

    fuzz_manifest = load_toml(root / "fuzz/Cargo.toml", problems)
    fuzz_package = fuzz_manifest.get("package", {}) if isinstance(fuzz_manifest, dict) else {}
    if not isinstance(fuzz_package, dict) or (
        fuzz_package.get("name"), fuzz_package.get("publish")
    ) != ("opaal-fuzz", False):
        problems.append("fuzz package must be named opaal-fuzz and remain unpublishable")
    fuzz_bins = fuzz_manifest.get("bin", []) if isinstance(fuzz_manifest, dict) else []
    observed_fuzz = {
        entry["name"]
        for entry in fuzz_bins
        if isinstance(entry, dict) and isinstance(entry.get("name"), str)
    } if isinstance(fuzz_bins, list) else set()
    if observed_fuzz != FUZZ_TARGETS:
        problems.append(f"fuzz targets differ: {sorted(observed_fuzz)!r}")

    fuzz_lock = load_toml(root / "fuzz/Cargo.lock", problems)
    fuzz_lock_packages = fuzz_lock.get("package", []) if isinstance(fuzz_lock, dict) else []
    observed_fuzz_versions = (
        {
            name: [
                package.get("version")
                for package in fuzz_lock_packages
                if isinstance(package, dict)
                and package.get("name") == name
                and package.get("source") is None
            ]
            for name in FUZZ_PATH_PACKAGES
        }
        if isinstance(fuzz_lock_packages, list)
        else {}
    )
    expected_fuzz_versions = {name: [VERSION] for name in FUZZ_PATH_PACKAGES}
    if observed_fuzz_versions != expected_fuzz_versions:
        problems.append(
            "fuzz lock OPAAL package versions differ: "
            f"{observed_fuzz_versions!r}"
        )

    metadata = command_json(
        "cargo metadata",
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        root,
        run,
        problems,
    )
    if isinstance(metadata, dict):
        observed_packages = {
            package.get("name"): (package.get("version"), package.get("publish"))
            for package in metadata.get("packages", [])
            if isinstance(package, dict)
        }
        expected_packages = {
            name: (VERSION, []) for name in WORKSPACE_PACKAGES.values()
        }
        if observed_packages != expected_packages:
            problems.append(f"cargo metadata package identity differs: {observed_packages!r}")

    exempt = {
        "ci/check_benchmarks.py",
        "ci/check_product.py",
        "ci/check_public_boundary.py",
        "ci/tests/test_check_product.py",
        "ci/tests/test_check_public_boundary.py",
    }
    predecessor = re.compile(r"\bFlash(?:OS|Shell|V1| 1)?\b|flash-v1|opaal-migrate", re.IGNORECASE)
    for path in files:
        if path.as_posix() in exempt or path.suffix.lower() not in TEXT_SUFFIXES:
            continue
        try:
            text = (root / path).read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if path.suffix == ".opaal" and SOURCE_DIRECTIVE.search(text):
            problems.append(f"{path.as_posix()}: source-generation directive remains")
        problems.extend(removed_language_syntax_problems(path, text))
        if predecessor.search(text):
            problems.append(f"{path.as_posix()}: predecessor product surface remains")
        if path.parts[:1] == ("crates",):
            for identifier in sorted(REMOVED_IDENTIFIERS):
                if re.search(rf"\b{re.escape(identifier)}\b", text):
                    problems.append(f"{path.as_posix()}: removed API remains: {identifier}")
        if len(path.parts) >= 3 and path.parts[0] == "crates" and path.parts[2] == "src":
            for identifier in sorted(REMOVED_LANGUAGE_IDENTIFIERS):
                if re.search(rf"\b{re.escape(identifier)}\b", text):
                    problems.append(
                        f"{path.as_posix()}: removed language handler remains: {identifier}"
                    )
        is_product_source = len(path.parts) >= 3 and path.parts[0] == "crates" and path.parts[2] == "src"
        if path.parts[:1] == ("docs",) or is_product_source or path.name in {
            "README.md",
            "SECURITY.md",
            "CHANGELOG.md",
        }:
            if re.search(r"\blanguage 1\b", text, re.IGNORECASE):
                problems.append(f"{path.as_posix()}: numeric source-language wording remains")
            if re.search(r"\b(?:language|source)[ -]generation\b", text, re.IGNORECASE):
                problems.append(f"{path.as_posix()}: source-generation wording remains")

    ci_path = root / ".github/workflows/ci.yml"
    release_path = root / ".github/workflows/release.yml"
    security_path = root / ".github/workflows/security.yml"
    try:
        ci = ci_path.read_text(encoding="utf-8")
        release = release_path.read_text(encoding="utf-8")
        security = security_path.read_text(encoding="utf-8")
    except OSError as error:
        problems.append(f"workflow inventory cannot be read: {error}")
    else:
        if "python3 ci/check_product.py source" not in ci:
            problems.append("CI does not run the product source validator")
        if "fuzz/run-smoke.sh" not in ci:
            problems.append("CI does not run the supported fuzz smoke")
        if "python3 ci/qualify_operational_core.py --profile qualification" not in ci:
            problems.append("CI does not run operational-core qualification")
        if not re.search(
            r"(?m)^  operational-core-linux:\n    name: [^\n]+\n    runs-on: ubuntu-24\.04$",
            ci,
        ):
            problems.append("CI does not pin the operational-core Linux host")
        if not re.search(
            r"(?m)^  operational-core-macos:\n    name: [^\n]+\n    runs-on: macos-26$",
            ci,
        ):
            problems.append("CI does not pin the operational-core Apple-silicon host")
        if not re.search(
            r"(?m)^  operational-core-linux-arm64:\n    name: [^\n]+\n    runs-on: ubuntu-24\.04-arm$",
            ci,
        ):
            problems.append("CI does not pin the operational-core Linux ARM64 host")
        for host in ("linux", "macos", "linux-arm64"):
            job = re.search(
                rf"(?ms)^  operational-core-{host}:\n(.*?)(?=^  [\w-]+:|\Z)",
                ci,
            )
            if job is None or not re.search(
                r"(?m)^\s+run: cargo test --workspace --locked --no-fail-fast$",
                job.group(1),
            ):
                problems.append(f"CI does not test the complete workspace on {host}")
        if not re.search(
            r"(?m)^\s*run: python3 benchmarks/run\.py --profile qualification\s*$",
            ci,
        ):
            problems.append("CI does not validate the full macOS performance profile")
        if "--budget-environment host-darwin-arm64" in ci:
            problems.append("CI applies a retained host budget to the shared macOS runner")
        required = re.search(r"(?ms)^  required:\n(.*?)(?=^  [\w-]+:|\Z)", ci)
        needs = re.search(r"(?m)^    needs: \[([^\n]+)\]$", required.group(1)) if required else None
        required_jobs = {
            "foundation", "policy", "fuzz", "operational-core-linux", "operational-core-macos",
            "operational-core-linux-arm64", "data-processing-linux", "data-processing-macos",
            "data-processing-linux-arm64", "installed-packages",
        }
        if needs is None or not required_jobs <= set(needs.group(1).split(", ")):
            problems.append(
                "CI required aggregate is missing source, archive or installed-package jobs"
            )
        installed = re.search(r"(?ms)^  installed-packages:\n(.*?)(?=^  [\w-]+:|\Z)", ci)
        if installed is None or not all(
            token in installed.group(1) for token in (
                "ref: ${{ github.event.pull_request.head.sha || github.sha }}",
                "actions/download-artifact@", "bash ci/stage_candidate_package.sh", "actions/upload-artifact@",
            )
        ):
            problems.append("CI does not stage and retain exact installed-package candidates")
        if installed is None or not re.search(r"(?m)^    timeout-minutes: 5$", installed.group(1)):
            problems.append("CI installed-package matrix cells do not have a five-minute timeout")
        for manager, target, runner, artifact in (
            ("apt", "linux-x86_64", "ubuntu-24.04", "data-processing-linux"),
            ("apt", "linux-arm64", "ubuntu-24.04-arm", "data-processing-linux-arm64"),
            ("dnf", "linux-x86_64", "ubuntu-24.04", "data-processing-linux"),
            ("dnf", "linux-arm64", "ubuntu-24.04-arm", "data-processing-linux-arm64"),
            ("brew", "macos-arm64", "macos-26", "data-processing-macos"),
        ):
            cell = (f"- manager: {manager}\n            platform: {target}\n"
                    f"            runner: {runner}\n            artifact: {artifact}\n")
            if installed is None or cell not in installed.group(1):
                problems.append(f"CI is missing the installed-package cell for {manager} on {target}")
        if installed is None or not all(token in installed.group(1) for token in (
            "fedora@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c",
            "--platform \"$container_platform\"", "createrepo_c git gnupg2",
            "test \"$(uname -m)\" = x86_64", "test \"$(uname -m)\" = aarch64",
            "linux/amd64", "linux/arm64", "stage_candidate_package.sh dnf",
            "matrix.manager == 'dnf'", "${{ runner.temp }}/dnf-package/installed-package/",
        )):
            problems.append("CI does not run native DNF qualification in its pinned Fedora environment")
        if installed is None or (
            "createrepo_c git gnupg2 python3 rpm-build rpm-sign" not in installed.group(1)
        ):
            problems.append("CI Fedora DNF staging container does not install Python 3")
        for candidate_host, runner, archive_arguments in (
            ("linux", "ubuntu-24.04", "linux-x86_64 dist"),
            ("macos", "macos-26", "macos-arm64 dist"),
            ("linux-arm64", "ubuntu-24.04-arm", 'linux-arm64 "$RUNNER_TEMP"'),
        ):
            job = re.search(rf"(?ms)^  data-processing-{candidate_host}:\n(.*?)(?=^  [\w-]+:|\Z)", ci)
            if job is None or f"runs-on: {runner}" not in job.group(1) or not all(
                owner in job.group(1) for owner in (
                    "ref: ${{ github.event.pull_request.head.sha || github.sha }}",
                    "cargo build --release --workspace --locked",
                    f"bash ci/qualify_candidate_archives.sh {archive_arguments}",
                    "actions/upload-artifact@",
                )
            ):
                problems.append(f"CI does not build/qualify/retain data-processing candidates on {candidate_host}")
            if (
                candidate_host == "linux-arm64"
                and job is not None
                and 'Path(event["manifest_path"]).parent.name' not in job.group(1)
            ):
                problems.append("CI ARM test-binary collection does not resolve Cargo artifacts by manifest path")
        if "python3 ci/check_product.py release-candidate" not in release:
            problems.append("release workflow does not run the release-candidate validator")
        if not all(token in release for token in (
            "runner: macos-26",
            f"tags: [v{VERSION}]",
            f"github.head_ref == 'release/opaal-{VERSION}'",
            "SOURCE_SHA: ${{ github.event.pull_request.head.sha || github.sha }}",
            "ref: ${{ env.SOURCE_SHA }}",
            "python3 ci/package_data_processing.py --platform",
            "python3 ci/package_source_formatting.py",
            "python3 ci/qualify_data_processing.py",
            "python3 ci/qualify_source_formatting.py",
            '--expected-source "$SOURCE_SHA"',
            "--report dist/release-qualification.json",
            "--report dist/release-source-formatting.json",
            "\n            dist/release-qualification.json\n",
            "\n            dist/release-source-formatting.json\n",
            f"\n            dist/opaal-v{VERSION}-source-formatting.tar.gz\n",
        )):
            problems.append("release workflow does not qualify and retain the exact release archive")
        if not re.search(
            r"needs:\s*\[dependency-review, cargo-policy, repository-policy\]",
            security,
        ):
            problems.append("security-required dependency inventory differs")
        if "name: security-required" not in security:
            problems.append("stable security-required aggregate is missing")
        if "check_transition" in ci + release + security:
            problems.append("a workflow still invokes the removed transition checker")

    benchmark = run(
        [sys.executable, "ci/check_benchmarks.py", "--contract-only"], root
    )
    if benchmark.returncode != 0:
        detail = benchmark.stderr.decode(errors="replace").strip()
        problems.append(f"benchmark contract validation failed: {detail}")

    changelog = (root / "CHANGELOG.md").read_text(encoding="utf-8", errors="replace")
    if "## [Unreleased]" not in changelog or f"## [{RELEASED_VERSION}]" not in changelog:
        problems.append("changelog must retain Unreleased and identify the current release line")
    return sorted(set(problems))


def release_candidate_problems(
    root: Path,
    *,
    run: Run = run_command,
) -> list[str]:
    problems = source_problems(root, run=run)
    changelog = (root / "CHANGELOG.md").read_text(encoding="utf-8", errors="replace")
    if f"## [{VERSION}]" not in changelog.splitlines():
        problems.append(f"changelog must identify the release-candidate version {VERSION}")

    version = run(
        [
            "cargo",
            "run",
            "--quiet",
            "--locked",
            "-p",
            "opaal-cli",
            "--bin",
            "opaal",
            "--",
            "--version",
        ],
        root,
    )
    if version.returncode != 0 or version.stdout.strip() != f"opaal {VERSION}".encode():
        problems.append("CLI version does not match the release-candidate workspace version")
    return sorted(set(problems))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=("source", "release-candidate"))
    arguments = parser.parse_args()
    problems = (
        source_problems(ROOT)
        if arguments.mode == "source"
        else release_candidate_problems(ROOT)
    )
    if problems:
        for problem in problems:
            print(problem, file=sys.stderr)
        print(f"product {arguments.mode}: failed ({len(problems)} findings)", file=sys.stderr)
        return 1
    print(f"product {arguments.mode}: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
