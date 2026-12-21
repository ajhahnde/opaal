from __future__ import annotations

import json
import re
import subprocess
import tempfile
import unittest
from pathlib import Path
from typing import Sequence

from ci import check_product as checker


class ProductCheckerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix="opaal-product-check-")
        self.root = Path(self.temporary.name)
        members = "\n".join(f'    "{path}",' for path in checker.WORKSPACE_PACKAGES)
        self.write(
            "Cargo.toml",
            f"""[workspace]
resolver = "3"
members = [
{members}
]

[workspace.package]
version = "{checker.VERSION}"
license = "MPL-2.0"
repository = "{checker.REPOSITORY}"
publish = false
""",
        )
        for path, name in checker.WORKSPACE_PACKAGES.items():
            binary = ""
            if name == "opaal-cli":
                binary = '\n[[bin]]\nname = "opaal"\npath = "src/main.rs"\n'
            elif name == "opaal-lsp":
                binary = (
                    '\n[[bin]]\nname = "opaal-language-server"\npath = "src/main.rs"\n'
                )
            self.write(
                f"{path}/Cargo.toml",
                f"""[package]
name = "{name}"
version.workspace = true
license.workspace = true
repository.workspace = true
publish.workspace = true
{binary}""",
            )
        fuzz_bins = "\n".join(
            f'[[bin]]\nname = "{name}"\npath = "fuzz_targets/{name}.rs"'
            for name in sorted(checker.FUZZ_TARGETS)
        )
        self.write(
            "fuzz/Cargo.toml",
            f"""[package]
name = "opaal-fuzz"
version = "0.0.0"
publish = false
{fuzz_bins}
""",
        )
        fuzz_lock_packages = "\n\n".join(
            f'[[package]]\nname = "{name}"\nversion = "{checker.VERSION}"'
            for name in sorted(checker.FUZZ_PATH_PACKAGES)
        )
        self.write("fuzz/Cargo.lock", f"version = 4\n\n{fuzz_lock_packages}\n")
        self.write(
            ".github/workflows/ci.yml",
            "python3 ci/check_product.py source\n"
            "fuzz/run-smoke.sh\n"
            "python3 ci/qualify_operational_core.py --profile qualification\n"
            "  operational-core-linux:\n"
            "    name: Operational core (Linux x86_64)\n"
            "    runs-on: ubuntu-24.04\n"
            "        run: cargo test --workspace --locked --no-fail-fast\n"
            "  operational-core-macos:\n"
            "    name: Operational core (macOS ARM64)\n"
            "    runs-on: macos-26\n"
            "        run: cargo test --workspace --locked --no-fail-fast\n"
            "  operational-core-linux-arm64:\n"
            "    name: Operational core (Linux ARM64)\n"
            "    runs-on: ubuntu-24.04-arm\n"
            "        run: cargo test --workspace --locked --no-fail-fast\n"
            "run: python3 benchmarks/run.py --profile qualification\n"
            "  required:\n"
            "    name: required\n"
            "    needs: [foundation, policy, fuzz, operational-core-linux, operational-core-macos, operational-core-linux-arm64, data-processing-linux, data-processing-macos, data-processing-linux-arm64, installed-packages]\n"
            "  installed-packages:\n"
            "    timeout-minutes: 5\n"
            "          - manager: apt\n"
            "            platform: linux-x86_64\n"
            "            runner: ubuntu-24.04\n"
            "            artifact: data-processing-linux\n"
            "          - manager: apt\n"
            "            platform: linux-arm64\n"
            "            runner: ubuntu-24.04-arm\n"
            "            artifact: data-processing-linux-arm64\n"
            "          - manager: dnf\n"
            "            platform: linux-x86_64\n"
            "            runner: ubuntu-24.04\n"
            "            artifact: data-processing-linux\n"
            "          - manager: dnf\n"
            "            platform: linux-arm64\n"
            "            runner: ubuntu-24.04-arm\n"
            "            artifact: data-processing-linux-arm64\n"
            "          - manager: brew\n"
            "            platform: macos-arm64\n"
            "            runner: macos-26\n"
            "            artifact: data-processing-macos\n"
            "    ref: ${{ github.event.pull_request.head.sha || github.sha }}\n"
            "    run: bash ci/stage_candidate_package.sh\n"
            "fedora@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c\n"
            "--platform \"$container_platform\"\n"
            "createrepo_c git gnupg2 python3 rpm-build rpm-sign\n"
            "test \"$(uname -m)\" = x86_64\n"
            "test \"$(uname -m)\" = aarch64\n"
            "linux/amd64\nlinux/arm64\n"
            "bash ci/stage_candidate_package.sh dnf\n"
            "matrix.manager == 'dnf'\n"
            "${{ runner.temp }}/dnf-package/installed-package/\n"
            "    uses: actions/download-artifact@\n"
            "    uses: actions/upload-artifact@\n"
            "  data-processing-linux:\n"
            "    runs-on: ubuntu-24.04\n"
            "    ref: ${{ github.event.pull_request.head.sha || github.sha }}\n"
            "    run: cargo build --release --workspace --locked\n"
            "    run: bash ci/qualify_candidate_archives.sh linux-x86_64 dist\n"
            "    uses: actions/upload-artifact@\n"
            "  data-processing-macos:\n"
            "    runs-on: macos-26\n"
            "    ref: ${{ github.event.pull_request.head.sha || github.sha }}\n"
            "    run: cargo build --release --workspace --locked\n"
            "    run: bash ci/qualify_candidate_archives.sh macos-arm64 dist\n"
            "    uses: actions/upload-artifact@\n"
            "  data-processing-linux-arm64:\n"
            "    runs-on: ubuntu-24.04-arm\n"
            "    ref: ${{ github.event.pull_request.head.sha || github.sha }}\n"
            "    run: cargo build --release --workspace --locked\n"
            '    run: bash ci/qualify_candidate_archives.sh linux-arm64 "$RUNNER_TEMP"\n'
            "    uses: actions/upload-artifact@\n"
            "    Path(event[\"manifest_path\"]).parent.name\n",
        )
        self.write(
            ".github/workflows/release.yml",
            "runner: macos-26\n"
            f"tags: [v{checker.VERSION}]\n"
            f"github.head_ref == 'release/opaal-{checker.VERSION}'\n"
            "SOURCE_SHA: ${{ github.event.pull_request.head.sha || github.sha }}\n"
            "ref: ${{ env.SOURCE_SHA }}\n"
            "python3 ci/check_product.py release-candidate\n"
            "python3 ci/package_data_processing.py --platform\n"
            "python3 ci/package_source_formatting.py\n"
            "python3 ci/qualify_data_processing.py\n"
            "python3 ci/qualify_source_formatting.py\n"
            '--expected-source "$SOURCE_SHA"\n'
            "--report dist/release-qualification.json\n"
            "--report dist/release-source-formatting.json\n"
            "path: |\n"
            "            dist/release-qualification.json\n"
            "            dist/release-source-formatting.json\n"
            f"            dist/opaal-v{checker.VERSION}-source-formatting.tar.gz\n",
        )
        self.write(
            ".github/workflows/security.yml",
            "name: security-required\n"
            "needs: [dependency-review, cargo-policy, repository-policy]\n",
        )
        self.write("ci/check_benchmarks.py", "# fixture\n")
        for path in checker.QUALIFICATION_FILES:
            self.write(path, "fixture\n")
        self.write("README.md", "# OPAAL\n\nA language for automation.\n")
        self.write(
            "CHANGELOG.md",
            f"# Changelog\n\n## [Unreleased]\n\n## [{checker.VERSION}]\n\n## [{checker.RELEASED_VERSION}]\n",
        )
        self.write("SECURITY.md", "# Security\n")

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def write(self, relative: str, text: str) -> None:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def runner(
        self, command: Sequence[str], root: Path
    ) -> subprocess.CompletedProcess[bytes]:
        del root
        if list(command[:2]) == ["cargo", "metadata"]:
            payload = {
                "packages": [
                    {"name": name, "version": checker.VERSION, "publish": []}
                    for name in checker.WORKSPACE_PACKAGES.values()
                ]
            }
            return subprocess.CompletedProcess(command, 0, json.dumps(payload).encode(), b"")
        if list(command[:2]) == ["cargo", "run"]:
            return subprocess.CompletedProcess(
                command, 0, f"opaal {checker.VERSION}\n".encode(), b""
            )
        if command[-2:] == ["ci/check_benchmarks.py", "--contract-only"]:
            return subprocess.CompletedProcess(command, 0, b"benchmark: ok\n", b"")
        return subprocess.CompletedProcess(command, 1, b"", b"unexpected command")

    def test_accepts_exact_current_product_and_release_candidate(self) -> None:
        self.assertEqual(checker.source_problems(self.root, run=self.runner), [])
        self.assertEqual(
            checker.release_candidate_problems(self.root, run=self.runner),
            [],
        )

    def test_rejects_workspace_fuzz_and_removed_api_drift(self) -> None:
        self.write("history/predecessor.txt", "retained\n")
        self.write("fuzz/fuzz_targets/migration.rs", "fn main() {}\n")
        self.write(
            "crates/opaal-runtime/src/lib.rs",
            "/// One language generation.\n"
            "pub struct LanguageIdentity;\n"
            "pub const OPAAL_V1: u16 = 1;\n",
        )
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn("forbidden current-tree path remains: history", findings)
        self.assertIn("fuzz/fuzz_targets/migration.rs", findings)
        self.assertIn("removed API remains: LanguageIdentity", findings)
        self.assertIn("removed API remains: OPAAL_V1", findings)
        self.assertIn("source-generation wording remains", findings)

    def test_changelog_requires_unreleased_and_current_release_sections(self) -> None:
        for content in (f"## [{checker.RELEASED_VERSION}]\n", "## [Unreleased]\n\n## [0.0.0]\n"):
            with self.subTest(content=content):
                self.write("CHANGELOG.md", content)
                self.assertIn(
                    "changelog must retain Unreleased and identify the current release line",
                    checker.source_problems(self.root, run=self.runner),
                )

    def test_requires_candidate_build_identity_qualification_and_retention(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text()
        for required in (
            "ref: ${{ github.event.pull_request.head.sha || github.sha }}",
            "cargo build --release --workspace --locked",
            "bash ci/qualify_candidate_archives.sh", "actions/upload-artifact@",
        ):
            with self.subTest(required=required):
                path.write_text(original.replace(required, "removed"))
                findings = "\n".join(checker.source_problems(self.root, run=self.runner))
                for candidate_host in ("linux", "macos", "linux-arm64"):
                    self.assertIn(f"CI does not build/qualify/retain data-processing candidates on {candidate_host}", findings)
        path.write_text(original.replace(
            "operational-core-macos, operational-core-linux-arm64",
            "operational-core-macos"))
        self.assertIn("CI required aggregate is missing source, archive or installed-package jobs",
                      checker.source_problems(self.root, run=self.runner))

    def test_requires_installed_package_cells_and_gate(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text()
        path.write_text(original.replace(", installed-packages]", "]")
                        .replace("            artifact: data-processing-macos\n", "")
                        .replace("bash ci/stage_candidate_package.sh", "removed"))
        findings = checker.source_problems(self.root, run=self.runner)
        self.assertIn("CI required aggregate is missing source, archive or installed-package jobs", findings)
        self.assertIn("CI does not stage and retain exact installed-package candidates", findings)
        self.assertIn("CI is missing the installed-package cell for brew on macos-arm64", findings)

    def test_requires_native_dnf_cells_and_five_minute_timeout(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text()
        path.write_text(original.replace(
            "          - manager: dnf\n            platform: linux-arm64\n"
            "            runner: ubuntu-24.04-arm\n            artifact: data-processing-linux-arm64\n",
            "",
        ).replace("    timeout-minutes: 5\n", "    timeout-minutes: 20\n"))
        findings = checker.source_problems(self.root, run=self.runner)
        self.assertIn("CI is missing the installed-package cell for dnf on linux-arm64", findings)
        self.assertIn("CI installed-package matrix cells do not have a five-minute timeout", findings)

    def test_requires_pinned_native_fedora_qualification(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text()
        path.write_text(original.replace(
            "fedora@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c",
            "fedora:latest",
        ))
        self.assertIn(
            "CI does not run native DNF qualification in its pinned Fedora environment",
            checker.source_problems(self.root, run=self.runner),
        )

    def test_requires_python_in_fedora_dnf_staging_environment(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text()
        path.write_text(original.replace(
            "createrepo_c git gnupg2 python3 rpm-build rpm-sign",
            "createrepo_c git gnupg2 rpm-build rpm-sign",
        ))
        self.assertIn(
            "CI Fedora DNF staging container does not install Python 3",
            checker.source_problems(self.root, run=self.runner),
        )

    def test_requires_release_archive_qualification_and_retention(self) -> None:
        path = self.root / ".github/workflows/release.yml"
        original = path.read_text()
        for required in (
            "runner: macos-26", "ref: ${{ env.SOURCE_SHA }}",
            f"tags: [v{checker.VERSION}]", f"github.head_ref == 'release/opaal-{checker.VERSION}'",
            "python3 ci/qualify_data_processing.py", "python3 ci/qualify_source_formatting.py",
            '--expected-source "$SOURCE_SHA"',
            "\n            dist/release-qualification.json\n",
            "\n            dist/release-source-formatting.json\n",
        ):
            with self.subTest(required=required):
                path.write_text(original.replace(required, "removed"))
                self.assertIn("release workflow does not qualify and retain the exact release archive",
                              checker.source_problems(self.root, run=self.runner))

    def test_arm_test_binary_collection_uses_the_manifest_path(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text()
        required = 'Path(event["manifest_path"]).parent.name'
        path.write_text(original.replace(required, "removed"))
        self.assertIn(
            "CI ARM test-binary collection does not resolve Cargo artifacts by manifest path",
            checker.source_problems(self.root, run=self.runner),
        )

    def test_rejects_source_directives(self) -> None:
        self.write("examples/stale.opaal", "## note\r\nlanguage 1; let answer = 42\r\n")
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn("source-generation directive remains", findings)

    def test_rejects_removed_language_syntax_and_handlers(self) -> None:
        self.write("examples/stale.opaal", "echo $name\n")
        self.write("docs/stale.md", "```opaal\necho ${name}\n```\n")
        self.write(
            "crates/opaal-cli/src/highlight.rs",
            "enum TokenHandler { CommandSubstitutionStart }\n",
        )
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn("examples/stale.opaal:1: unquoted dollar syntax remains", findings)
        self.assertIn("docs/stale.md:2: dollar syntax remains in an OPAAL example", findings)
        self.assertIn(
            "removed language handler remains: CommandSubstitutionStart", findings
        )

    def test_allows_literal_dollars_and_the_classified_negative_fixture(self) -> None:
        self.write("examples/literal.opaal", "echo \"$name\" '$(literal)'\n")
        self.write(
            "tests/opaal-foundation/language/lexical/invalid/removed-command-substitution.opaal",
            "echo $(removed)\n",
        )
        self.assertEqual(checker.source_problems(self.root, run=self.runner), [])

    def test_rejects_workflow_dependency_and_invocation_drift(self) -> None:
        self.write(
            ".github/workflows/ci.yml",
            "python3 ci/check_transition.py verify\nneeds: [foundation, policy]\n",
        )
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn("does not run the product source validator", findings)
        self.assertIn("does not run the supported fuzz smoke", findings)
        self.assertIn("does not run operational-core qualification", findings)
        self.assertIn("does not pin the operational-core Linux host", findings)
        self.assertIn("does not pin the operational-core Apple-silicon host", findings)
        self.assertIn("does not test the complete workspace on linux", findings)
        self.assertIn("does not test the complete workspace on macos", findings)
        self.assertIn("does not validate the full macOS performance profile", findings)
        self.assertIn("required aggregate", findings)
        self.assertIn("removed transition checker", findings)

    def test_requires_workspace_tests_in_each_host_job(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        original = path.read_text(encoding="utf-8")
        command = "        run: cargo test --workspace --locked --no-fail-fast\n"
        for host in ("linux", "macos", "linux-arm64"):
            with self.subTest(host=host):
                index = ("linux", "macos", "linux-arm64").index(host)
                start = [match.start() for match in re.finditer(re.escape(command), original)][index]
                changed = original[:start] + original[start:].replace(command, "", 1)
                self.write(
                    ".github/workflows/ci.yml",
                    changed,
                )
                findings = set(checker.source_problems(self.root, run=self.runner))
                self.assertIn(f"CI does not test the complete workspace on {host}", findings)
                for other in {"linux", "macos", "linux-arm64"} - {host}:
                    self.assertNotIn(f"CI does not test the complete workspace on {other}", findings)

    def test_requires_every_operational_core_qualification_file(self) -> None:
        missing = "tests/golden/release-readiness/tasks.opaal"
        (self.root / missing).unlink()
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn(f"operational-core qualification file is missing: {missing}", findings)

    def test_rejects_stale_opaal_versions_in_the_fuzz_lock(self) -> None:
        path = self.root / "fuzz/Cargo.lock"
        self.write(
            "fuzz/Cargo.lock",
            path.read_text(encoding="utf-8").replace(
                f'version = "{checker.VERSION}"',
                'version = "1.0.0-alpha.1"',
                1,
            ),
        )
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn("fuzz lock OPAAL package versions differ", findings)

    def test_rejects_applying_retained_host_budget_to_shared_macos_ci(self) -> None:
        path = self.root / ".github/workflows/ci.yml"
        self.write(
            ".github/workflows/ci.yml",
            path.read_text(encoding="utf-8").replace(
                "run: python3 benchmarks/run.py --profile qualification",
                "run: python3 benchmarks/run.py --profile qualification "
                "--budget-environment host-darwin-arm64",
            ),
        )
        findings = "\n".join(checker.source_problems(self.root, run=self.runner))
        self.assertIn("retained host budget", findings)

    def test_release_candidate_requires_its_own_changelog_section(self) -> None:
        self.write("CHANGELOG.md", f"## [Unreleased]\n\n## [{checker.RELEASED_VERSION}]\n")
        problem = f"changelog must identify the release-candidate version {checker.VERSION}"
        self.assertIn(problem, checker.release_candidate_problems(self.root, run=self.runner))

    def test_release_candidate_rejects_wrong_cli_version(self) -> None:
        def wrong_version(
            command: Sequence[str], root: Path
        ) -> subprocess.CompletedProcess[bytes]:
            if list(command[:2]) == ["cargo", "run"]:
                return subprocess.CompletedProcess(command, 0, b"opaal 1.0.0-alpha.1\n", b"")
            return self.runner(command, root)

        findings = "\n".join(
            checker.release_candidate_problems(self.root, run=wrong_version)
        )
        self.assertIn("CLI version does not match", findings)


if __name__ == "__main__":
    unittest.main()
