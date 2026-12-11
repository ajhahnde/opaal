import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ci.qualify_data_processing import QualificationError
from ci.qualify_installed_package import check_installed_program, project_hashes


class InstalledPackageTests(unittest.TestCase):
    def test_native_manager_requires_regular_file_at_owned_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            installed, packaged = root / "opaal", root / "packaged"
            packaged.write_bytes(b"candidate")
            packaged.chmod(0o755)
            installed.symlink_to(packaged)

            with patch.dict(os.environ, {"PATH": str(root)}):
                for manager in ("apt", "rpm", "pacman"):
                    with self.subTest(manager=manager), self.assertRaisesRegex(
                            QualificationError, "manager-owned regular file"):
                        check_installed_program(installed, packaged, manager)

                packaged.chmod(0o555)
                for manager in ("brew", "nix"):
                    with self.subTest(manager=manager):
                        result = check_installed_program(installed, packaged, manager)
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
