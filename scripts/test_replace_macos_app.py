import importlib.util
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "installer", Path(__file__).with_name("replace-macos-app.py")
)
installer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer)


@unittest.skipUnless(sys.platform == "darwin", "requires macOS bundle and signature tools")
class BundleInstallTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.app = root / "Blazar.app"
        self.backup = root / "previous.app"
        self.source = root / "build" / "Blazar.app"
        bundle = self.source / "Contents"
        (bundle / "MacOS").mkdir(parents=True)
        shutil.copy("/usr/bin/true", bundle / "MacOS" / "blazar-desktop")
        with (bundle / "Info.plist").open("wb") as f:
            plistlib.dump({
                "CFBundleIdentifier": "ai.blazar.desktop",
                "CFBundlePackageType": "APPL",
                "CFBundleExecutable": "blazar-desktop",
            }, f)
        self.resource = bundle / "Resources" / "version"
        self.resource.parent.mkdir()
        self.sign("old")
        installer.publish(self.source, self.app, self.backup)
        self.sign("new")

    def sign(self, version):
        self.resource.write_text(version)
        subprocess.run(["codesign", "--force", "--sign", "-", str(self.source)], check=True)

    def version(self, app):
        return (app / "Contents/Resources/version").read_text()

    def test_upgrade_preserves_signed_previous_version(self):
        installer.publish(self.source, self.app, self.backup)
        self.assertEqual(self.version(self.app), "new")
        self.assertEqual(self.version(self.backup), "old")
        for app in (self.app, self.backup):
            subprocess.run(["codesign", "--verify", "--deep", "--strict", str(app)], check=True)

    def test_bad_signature_keeps_old_version(self):
        self.resource.write_text("modified after signing")
        with self.assertRaises(subprocess.CalledProcessError):
            installer.publish(self.source, self.app, self.backup)
        self.assertEqual(self.version(self.app), "old")
        self.assertFalse(self.backup.exists())
        self.assertFalse(list(self.app.parent.glob(".blazar-install-*")))

    def test_failed_swap_keeps_old_version(self):
        with patch.object(installer, "swap", side_effect=OSError("swap failed")):
            with self.assertRaises(OSError):
                installer.publish(self.source, self.app, self.backup)
        self.assertEqual(self.version(self.app), "old")

    def test_failed_backup_restores_installed_version(self):
        with self.assertRaises(FileNotFoundError):
            installer.publish(self.source, self.app, self.app.parent / "missing" / "old.app")
        self.assertEqual(self.version(self.app), "old")
        self.assertEqual(self.version(self.source), "new")
        self.assertFalse(list(self.app.parent.glob(".blazar-install-*")))


if __name__ == "__main__":
    unittest.main()
