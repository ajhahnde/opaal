import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ci.qualify_data_processing import QualificationError
from ci.qualify_installed_package import check_installed_program, check_source, manager_inventory, project_hashes, qualify
from ci.package_release import ROOT


class InstalledPackageTests(unittest.TestCase):
    def test_root_can_admit_archives_but_cannot_replay_package(self):
        source = "candidate-source"
        with patch("ci.qualify_installed_package.os.geteuid", return_value=0), \
                patch("ci.qualify_installed_package.platform.system", return_value="Linux"), \
                patch("ci.qualify_installed_package.platform.machine", return_value="x86_64"), \
                patch("ci.qualify_installed_package.command", side_effect=[
                    subprocess.CompletedProcess([], 0, stdout=source.encode(), stderr=b""),
                    subprocess.CompletedProcess([], 0, stdout=b"", stderr=b""),
                ]), patch("ci.qualify_installed_package.check_copies") as check_copies:
            check_source(source, "linux-x86_64", Path("/tmp/evidence"))
            check_copies.assert_called_once_with(ROOT)
            with self.assertRaisesRegex(QualificationError, "requires an unprivileged user"):
                qualify(None)

    def test_dnf_receipt_uses_rpm_version_and_path_ownership(self):
        version = b"opaal\t1.14.0-1.x86_64"
        outputs = iter([version, version, version])

        def query(args, cwd, env):
            del cwd, env
            return subprocess.CompletedProcess(args, 0, stdout=next(outputs), stderr=b"")

        paths = ["/usr/bin/opaal", "/usr/bin/opaal-language-server"]
        with patch("ci.qualify_installed_package.command", side_effect=query):
            result = manager_inventory("dnf", "opaal", paths, Path("/tmp/evidence"))

        self.assertEqual(result["manager"], "dnf")
        self.assertEqual(result["query"], version.decode())
        self.assertEqual(result["ownership"], [version.decode(), version.decode()])

    def test_native_manager_requires_regular_file_at_owned_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            installed, packaged = root / "opaal", root / "packaged"
            packaged.write_bytes(b"candidate")
            packaged.chmod(0o755)
            installed.symlink_to(packaged)

            with patch.dict(os.environ, {"PATH": str(root)}):
                for manager in ("apt", "dnf", "rpm"):
                    with self.subTest(manager=manager), self.assertRaisesRegex(
                            QualificationError, "manager-owned regular file"):
                        check_installed_program(installed, packaged, manager)

                packaged.chmod(0o555)
                result = check_installed_program(installed, packaged, "brew")
                self.assertEqual(result["real_path"], str(packaged.resolve()))

    def test_project_preservation_refuses_a_byte_identical_link(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            project = root / "project"
            project.mkdir()
            source = root / "outside"
            source.write_bytes(b"fixture")
            (project / "source.opaal").symlink_to(source)

            with self.assertRaisesRegex(QualificationError, "not a regular project entry"):
                project_hashes(project)
