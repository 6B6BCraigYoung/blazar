"""Isolated lifecycle and reporting tests. launchctl is always mocked."""

from contextlib import redirect_stdout
from datetime import datetime
from io import StringIO
import json
from pathlib import Path
import plistlib
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import manage
else:
    import manage


class ManageTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name) / "PRIVATE user"
        (self.home / "Library/Application Support").mkdir(parents=True)
        self.manager = manage.Manager(self.home)
        proc = patch.object(manage.subprocess, "run", side_effect=self.launchctl)
        self.launch = proc.start()
        self.addCleanup(proc.stop)
        self.loaded = False
        self.running = False
        self.fail_op = None
        self.calls = []
        self.now = int(datetime.fromisoformat("2026-12-13T00:02:00").timestamp())
        clock = patch.object(manage.time, "time", return_value=self.now)
        clock.start()
        self.addCleanup(clock.stop)

    def launchctl(self, args, **options):
        self.assertEqual(args[0], "/bin/launchctl")
        self.assertEqual(options["stderr"], subprocess.DEVNULL)
        self.assertIn("timeout", options)
        op = args[1]
        self.calls.append(op)
        code = 0
        if self.fail_op == op:
            code, self.fail_op = 5, None
        elif op == "print":
            code = 0 if self.loaded else 113
        elif op == "bootstrap":
            self.assertEqual(args[2:], (self.manager.domain, str(self.manager.plist)))
            self.assertTrue(self.manager.plist.is_file())
            self.running = self.loaded = True
        elif op == "bootout":
            self.assertEqual(args[2:], (self.manager.target,))
            self.running = self.loaded = False
        elif op == "kickstart":
            self.assertEqual(args[2:], (self.manager.target,))
            self.running = True
        else:
            self.fail("unexpected operation")
        state = "running" if self.running else "waiting"
        return subprocess.CompletedProcess(args, code, f"PRIVATE\n\tstate = {state}\n")

    def cli(self, *args, expected=0):
        out = StringIO()
        with redirect_stdout(out):
            code = manage.main(list(args), self.home)
        self.assertEqual(code, expected)
        self.assertNotIn("PRIVATE", out.getvalue())
        data = json.loads(out.getvalue())
        self.assertTrue(all(type(n) is int and n >= 0 for n in data.values()))
        return data

    def sample(self, offset, **overrides):
        row = dict.fromkeys(manage.observer._FIELDS, 0)
        row.update(ts=self.now + offset, PRIVATE="PRIVATE")
        row.update(overrides)
        self.manager.data.mkdir(mode=0o700, parents=True, exist_ok=True)
        day = datetime.fromtimestamp(row["ts"]).date()
        path = self.manager.data / f"{day}.jsonl"
        with path.open("a") as f:
            f.write(json.dumps(row) + "\n")
        return path

    def test_install_paths_permissions_and_lifecycle(self):
        m = self.manager
        self.assertFalse(self.cli("status")["installed"])
        self.assertEqual(self.cli("install"), {"ok": 1})
        self.assertEqual(self.calls[-1], "bootstrap")
        config = plistlib.loads(m.plist.read_bytes())
        self.assertEqual(config["Label"], "ai.blazar.ui-observer")
        self.assertEqual(config["ProgramArguments"], [
            sys.executable, "-E", "-s", "-B", str(m.bin / "observer.py")])
        self.assertTrue(config["RunAtLoad"])
        self.assertEqual(config["KeepAlive"], {"SuccessfulExit": False})
        self.assertEqual(config["ThrottleInterval"], 30)
        self.assertEqual(config["ProcessType"], "Background")
        for key in ("StandardOutPath", "StandardErrorPath"):
            self.assertEqual(config[key], "/dev/null")
        self.assertEqual(stat.S_IMODE(m.plist.stat().st_mode), 0o600)
        for folder in (m.bin, m.root):
            self.assertEqual(stat.S_IMODE(folder.stat().st_mode), 0o700)
        for name in manage.SCRIPTS:
            self.assertEqual((m.bin / name).read_bytes(), (manage.SOURCE / name).read_bytes())
            self.assertEqual(stat.S_IMODE((m.bin / name).stat().st_mode), 0o700)
        self.assertEqual(self.cli("status")["running"], 1)
        self.cli("start")
        self.assertEqual(self.calls.count("bootstrap"), 1)
        self.running = False
        self.cli("start")
        self.assertEqual(self.calls[-1], "kickstart")
        self.cli("stop")
        self.cli("stop")
        self.assertEqual(self.calls.count("bootout"), 1)
        self.assertFalse(self.cli("status")["loaded"])
        self.cli("start")
        self.assertEqual(self.calls.count("bootstrap"), 2)
        keep = self.sample(-5)
        self.cli("uninstall")
        self.assertFalse(self.loaded)
        self.assertFalse(m.plist.exists())
        self.assertFalse(m.bin.exists())
        self.assertTrue(keep.is_file())
        self.cli("uninstall")
        self.cli("start", expected=1)

    def test_rollback_failed_install_and_update(self):
        m = self.manager
        self.fail_op = "bootstrap"
        self.cli("install", expected=1)
        self.assertFalse(m.plist.exists())
        self.assertEqual(list(m.bin.iterdir()), [])
        self.cli("install")
        old = m.bin / "activity.py"
        old.write_bytes(b"# previous install\n")
        self.fail_op = "bootstrap"
        self.cli("install", expected=1)
        self.assertTrue(self.loaded)
        self.assertEqual(old.read_bytes(), b"# previous install\n")
        self.assertTrue(m.installed())
        self.assertEqual({p.name for p in m.bin.iterdir()}, set(manage.SCRIPTS))
        self.fail_op = "bootout"
        self.cli("uninstall", expected=1)
        self.assertTrue(m.plist.is_file())
        self.assertTrue(old.is_file())

    def test_does_not_replace_unrelated_service_or_symlink(self):
        m = self.manager
        m.plist.parent.mkdir()
        m.plist.write_bytes(plistlib.dumps({"Label": "PRIVATE"}))
        self.cli("install", expected=1)
        self.cli("uninstall", expected=1)
        self.assertEqual(plistlib.loads(m.plist.read_bytes())["Label"], "PRIVATE")
        m.plist.unlink()
        m.root.symlink_to(self.home, target_is_directory=True)
        self.cli("install", expected=1)
        self.assertFalse((self.home / "bin").exists())
        self.launch.assert_not_called()

    def test_report_marks_missing_samples_including_window_edges(self):
        self.assertEqual(self.cli("report", "--minutes", "2")["max_sample_gap_s"], 120)
        self.sample(-105)
        self.sample(-45)
        data = self.cli("report", "--minutes", "2")
        self.assertEqual(data["sample_gaps"], 2)
        self.assertEqual(data["max_sample_gap_s"], 60)
        self.assertEqual(data["web_stalls"], 0)

    def test_report_across_midnight_sums_deltas_and_excludes_missing_probes(self):
        self.sample(-300, user_messages=100)
        self.sample(-180, alive=1, db_ok=1, web_alive=1, user_messages=3, queue_pending=4,
                    desktop_cpu_pct=6, web_cpu_pct=190, first_reply_samples=2,
                    first_reply_ms_sum=4200, first_reply_ms_max=2800)
        self.sample(-60, alive=1, db_ok=1, desktop_cpu_pct=10, queue_pending=1,
                    first_reply_samples=1, first_reply_ms_sum=300, web_stalls=2,
                    web_stall_max_ms=4567)
        self.sample(0, probe_errors=1)
        self.sample(1, user_messages=100)
        data = self.cli("report", "--minutes", "5", "--at", "2026-12-13T00:02")
        self.launch.assert_not_called()
        self.assertEqual(data["samples"], 3)
        self.assertEqual(data["db_samples"], 2)
        self.assertEqual(data["user_messages"], 3)
        self.assertEqual(data["web_stalls"], 2)
        self.assertEqual(data["web_stall_max_ms"], 4567)
        self.assertEqual(data["desktop_cpu_pct_avg"], 8)
        self.assertEqual(data["web_cpu_pct_avg"], 190)
        self.assertEqual(data["queue_pending_max"], 4)
        self.assertEqual(data["queue_pending_last"], 1)
        self.assertEqual(data["first_reply_ms_avg"], 1500)
        self.assertEqual(data["first_reply_ms_max"], 2800)
        self.assertEqual(data["end_ts"], self.now)

    def test_status_uses_latest_valid_row_and_never_displays_raw_lines(self):
        self.assertEqual(self.cli("report")["samples"], 0)
        self.sample(-5, alive=1, web_stalls=2)
        path = self.sample(-3, web_errors="PRIVATE")
        with path.open("a") as f:
            f.write("PRIVATE\n" + json.dumps({"ts": self.now})[:-1])
        result = self.cli("status")
        self.assertEqual(result["has_sample"], 1)
        self.assertEqual(result["sample_age_s"], 5)
        self.assertEqual(result["web_stalls"], 2)
        self.assertEqual(self.cli("report")["samples"], 1)
        self.cli("report", "--minutes", "0", expected=1)
        self.cli("report", "--at", "PRIVATE", expected=1)


if __name__ == "__main__":
    unittest.main()
