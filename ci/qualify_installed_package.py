#!/usr/bin/env python3
"""Replay the saved repository checks through a manager-owned candidate pair."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import stat
import subprocess
import tempfile
from pathlib import Path

if __package__:
    from .check_source_formatting import public_paths
    from .package_controlled_native_tools import check_copies
    from .package_release import PLATFORMS, ROOT, VERSION
    from .qualify_controlled_native_tools import FIXTURES, corpus, payload, policy_tests, prepare, saved_cases, sha
    from .qualify_data_processing import command, language_server, require, success, unpack
else:
    from check_source_formatting import public_paths
    from package_controlled_native_tools import check_copies
    from package_release import PLATFORMS, ROOT, VERSION
    from qualify_controlled_native_tools import FIXTURES, corpus, payload, policy_tests, prepare, saved_cases, sha
    from qualify_data_processing import command, language_server, require, success, unpack

PROGRAMS = ("opaal", "opaal-language-server")
HOSTS = dict(zip(PLATFORMS, (("Linux", "x86_64"), ("Linux", "aarch64"), ("Darwin", "arm64"))))
MAX_INVENTORY_BYTES = 1024 * 1024


def manager_inventory(manager, package, paths, cwd):
    def query(*args):
        env = {**os.environ, "LC_ALL": "C"}
        result = command(list(args), cwd, env)
        require(result.returncode == 0, f"{args[0]} inventory failed: {result.stderr[:4096]!r}")
        require(len(result.stdout) <= MAX_INVENTORY_BYTES, "manager inventory exceeds receipt limit")
        return result.stdout.decode().strip()

    if manager == "apt":
        inventory = query("dpkg-query", "-W", "-f=${Package}\t${Version}\t${Status}", package)
        require(inventory.endswith("\tinstall ok installed"), "package is not installed")
        owners = query("dpkg-query", "-S", *paths).splitlines()
        require(set(owners) == {f"{package}: {path}" for path in paths}, "dpkg ownership differs")
    elif manager == "rpm":
        identity = "%{NAME}\t%{VERSION}-%{RELEASE}.%{ARCH}"
        inventory = query("rpm", "-q", "--queryformat", identity, package)
        owners = [query("rpm", "-qf", "--queryformat", identity, path) for path in paths]
        require(all(owner == inventory for owner in owners), "RPM ownership differs")
    elif manager == "pacman":
        inventory = query("pacman", "-Q", package)
        owners = [query("pacman", "-Qqo", path) for path in paths]
        require(owners == [package] * len(paths), "pacman ownership differs")
    elif manager == "brew":
        inventory = query("brew", "list", "--versions", package)
        require(bool(inventory), "Homebrew found no installed formula version")
        owned = {Path(path) for path in query("brew", "list", "--formula", package).splitlines()}
        owners = [str(path.resolve(strict=True)) for path in paths]
        require(all(Path(owner) in owned for owner in owners), "Homebrew Cellar ownership differs")
    else:
        profile = paths[0].parent.parent
        inventory = json.loads(query("nix", "profile", "list", "--json", "--profile", profile))
        element = inventory["elements"][package]
        require(element["active"], "Nix profile entry is inactive")
        owners = [str(path.resolve(strict=True)) for path in paths]
        require(any(all(Path(owner) == Path(store) / "bin" / path.name
                        for path, owner in zip(paths, owners))
                    for store in element["storePaths"]), "Nix profile ownership differs")
    return {"manager": manager, "package": package, "query": inventory, "ownership": owners}


def project_hashes(project):
    require(project.is_dir() and not project.is_symlink(), "project directory is not a real directory")
    hashes = {}
    for path in sorted(project.rglob("*")):
        require(not path.is_symlink() and (path.is_dir() or path.is_file()),
                f"not a regular project entry: {path}")
        if path.is_file():
            hashes[path.relative_to(project).as_posix()] = sha(path)
    return hashes


def check_generated_project(project, reference, target):
    expected = {name: digest for name, digest in project_hashes(reference).items()
                if name.endswith(".opaal") or name.startswith("fixtures/") or name in {
                    "README.md", "comparison.py", "offline-authority.toml",
                }}
    lock = {
        "linux-x86_64": "offline-tools-linux.toml",
        "linux-arm64": "offline-tools-linux-arm64.toml",
        "macos-arm64": "offline-tools-macos.toml",
    }[target]
    expected["offline-tools.toml"] = sha(reference / lock)
    expected["opaal.toml"] = sha(reference / "offline.toml")
    generated = project_hashes(project)
    require(generated == expected, "generated project inventory or bytes differ from the saved reference")
    return generated


def check_source(source, target, output):
    require((platform.system(), platform.machine()) == HOSTS[target], "candidate target differs from native host")
    require(os.geteuid() != 0, "package replay requires an unprivileged user")
    require(not output.resolve().is_relative_to(ROOT), "package replay must run outside the checkout")
    require(success(command(["git", "rev-parse", "HEAD"], ROOT, os.environ), "checkout identity")
            .decode().strip() == source, "expected source differs from checkout head")
    success(command(["git", "diff", "--quiet", "HEAD", "--", "crates", "Cargo.toml", "Cargo.lock",
                     "rust-toolchain.toml", "LICENSE", "README.md", "examples/repository-check", FIXTURES],
                    ROOT, os.environ), "candidate source inputs")
    check_copies(ROOT)


def unpack_fixtures(archive, temporary, source):
    inputs, manifest = unpack(archive, temporary, kind="native-fixtures", version=VERSION,
                              source=source, platform="portable")
    expected = {name.removeprefix(FIXTURES + "/"): sha(ROOT / name) for name in public_paths(ROOT)
                if name.startswith(FIXTURES + "/")}
    require(project_hashes(inputs) == expected, "fixture inventory or bytes differ from checkout")
    return inputs, manifest


def check_installed_program(path, packaged, manager):
    selected = shutil.which(path.name)
    require(selected is not None and Path(selected).parent.resolve() == path.parent.resolve(),
            f"PATH selects {selected!r} instead of the manager's {path}")
    real = path.resolve(strict=True)
    require(real.is_file() and not real.is_relative_to(ROOT), f"not an installed executable: {real}")
    linked_manager = manager in {"brew", "nix"}
    require(linked_manager or not path.is_symlink(), f"expected a manager-owned regular file at {path}")
    mode = stat.S_IMODE(real.stat().st_mode)
    expected_mode = 0o555 if linked_manager else 0o755
    require(mode == expected_mode and os.access(path, os.X_OK),
            f"installed mode differs: {real} is {oct(mode)}, expected {oct(expected_mode)}")
    digest = sha(real)
    require(digest == sha(packaged), f"installed bytes differ: {real}")
    return {"path": str(path), "real_path": str(real), "mode": mode, "sha256": digest}


def qualify(args):
    source, target = args.expected_source, args.platform
    require(args.bin_directory.is_absolute(), "use an absolute manager bin directory")
    paths = [args.bin_directory / name for name in PROGRAMS]
    output = args.output.resolve()
    check_source(source, target, output)
    output.mkdir()
    with tempfile.TemporaryDirectory(prefix="opaal-package-archives-") as directory:
        temporary = Path(directory).resolve()
        require(not temporary.is_relative_to(ROOT), "archive extraction must be outside the checkout")
        programs, archive = unpack(args.archive, temporary, kind="binaries", version=VERSION,
                                   source=source, platform=target)
        inputs, fixtures = unpack_fixtures(args.fixtures, temporary, source)
        inventory = manager_inventory(args.manager, args.package, paths, output)
        installed = {path.name: check_installed_program(path, programs / path.name, args.manager)
                     for path in paths}

        results = output / "commands"
        results.mkdir()
        commands = {}

        def record(name, result):
            stdout, stderr = results / f"{name}.stdout", results / f"{name}.stderr"
            stdout.write_bytes(result.stdout)
            stderr.write_bytes(result.stderr)
            observation = {"exit": result.returncode, "stdout_sha256": sha(stdout), "stderr_sha256": sha(stderr)}
            commands[name] = observation
            (results / f"{name}.json").write_text(json.dumps(observation) + "\n")

        binary, server = paths
        result = command([binary, "--version"], output, {})
        record("version", result)
        require(success(result, "installed version") == f"opaal {VERSION}\n".encode(), "CLI version differs")
        server_info = language_server(server, output, {}, version=VERSION, record=record)
        reference = inputs / "reference"
        work = prepare(binary, reference, output, "repo check ü")
        generated = check_generated_project(work, reference, target)
        result = command([binary, "check", "--project", "opaal.toml", "--task", "saved",
                          "--environment", "offline", "--format", "json"], work, {})
        record("project-check", result)
        check = json.loads(success(result, "saved project check"))
        require(check["schema"] == "opaal.check.v4"
                and check["outcome"]["code"] == "CHECK000" and check["outcome"]["class"] == "success"
                and check["project"]["name"] == "repository_check" and check["project"]["environment"] == "offline"
                and check["toolchain"]["version"] == VERSION and check["findings"] == [],
                "saved project check contract differs")
        result = command([binary, "format", "--check", *sorted(work.glob("*.opaal"))], work, {})
        record("format-check", result)
        success(result, "canonical source format")
        policy_tests(binary, work, record=record)
        rows, case_inventory = corpus(inputs)
        cases = saved_cases(binary, work, rows, case_inventory, record=record)
        case_inputs = {row["name"]: hashlib.sha256(payload(row, "saved")).hexdigest()
                       for row in rows if row["name"] in cases}
        require(all(sha(work / name) == digest for name, digest in generated.items()), "project bytes changed")

    receipt = {"schema": "opaal.package-qualification.v1", "source": source, "version": VERSION,
               "platform": target, "host": {"kernel": platform.release(), "system": platform.system(),
                                           "machine": platform.machine(), "libc": platform.libc_ver()},
               "archive_sha256": archive["sha256"], "fixture_archive_sha256": fixtures["sha256"],
               "inventory": inventory, "installed": installed, "server_info": server_info,
               "project_directory": work.name, "generated_sha256": generated, "cases": cases,
               "case_inputs_sha256": case_inputs, "commands": commands}
    (output / "qualification.json").write_text(json.dumps(receipt, sort_keys=True, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--fixtures", required=True, type=Path)
    parser.add_argument("--expected-source", required=True)
    parser.add_argument("--platform", required=True, choices=PLATFORMS)
    parser.add_argument("--manager", required=True, choices=("apt", "brew", "rpm", "pacman", "nix"))
    parser.add_argument("--package", required=True, help="installed package, formula or profile entry name")
    parser.add_argument("--bin-directory", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path, help="absent directory outside the checkout")
    qualify(parser.parse_args())
    print("Installed OPAAL pair passed the saved repository checks.")


if __name__ == "__main__":
    main()
