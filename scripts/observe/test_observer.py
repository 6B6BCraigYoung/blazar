"""Run with python3 -E -s -B scripts/observe/test_observer.py. No live probes."""

import json
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest
from datetime import date, timedelta
from unittest.mock import patch

if __package__:
    from . import observer as obs
else:
    import observer as obs


_TIME = "2026-12-13T01:02:03.456+00:00 "
_WEB = _TIME + "stall /w/PRIVATE page blocked 3100 ms; last input PRIVATE\n"
_WARN = _TIME + " WARN blazar_desktop::watchdog: "


def _mock_command(*args):
    web = args[-1] == "Blazar Web Content"
    if args[0] == "/usr/bin/lsappinfo":
        bundle = obs._WEB if web else "ai.blazar.desktop"
        exe = obs._WEB if web else obs._DESKTOP
        return (f'    bundleID="{bundle}"\n    executable path="{exe}"\n'
                f'    pid = {42 if web else 31} !cgsConnection\n')
    if args[2] == "42":
        return "42 115.7 807333 /System/Library/Frameworks/WebKit/" + obs._WEB
    return f"31 20.1 59188 {obs._DESKTOP}"


class ObserverTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.logs = self.root / "logs"
        self.logs.mkdir()
        self.web = self.logs / "web.log"
        self.desktop = self.logs / "desktop.log"
        self.data = self.root / "observer" / "data"
        cmd = patch.object(obs, "_command", return_value="")
        self.command = cmd.start()
        self.addCleanup(cmd.stop)
        poll = patch.object(obs.activity, "poll")
        self.poll = poll.start()
        self.addCleanup(poll.stop)

    def test_production_only_and_no_parameters_in_ps(self):
        demo = _mock_command("/usr/bin/lsappinfo", "ai.blazar.desktop")
        self.command.return_value = demo.replace("ai.blazar.desktop", "ai.blazar.desktop.dev")
        watcher = obs.Observer(self.root)
        self.assertFalse(watcher.sample()["alive"])
        self.command.return_value = demo.replace("Blazar.app", "Blazar Dev.app")
        self.assertFalse(watcher.sample()["alive"])
        self.command.side_effect = [demo, "31 99.9 1 /PRIVATE/blazar-desktop"]
        self.assertFalse(watcher.sample()["alive"])
        self.poll.assert_not_called()
        self.command.side_effect = _mock_command
        counts = dict.fromkeys(obs._ACTIVITY, 0)
        counts["user_messages"] = 3
        counts["PRIVATE"] = "untrusted"
        self.poll.return_value = ({"events": 123}, counts)
        row = watcher.sample()
        self.assertEqual(row["alive"], 1)
        self.assertEqual(row["web_alive"], 1)
        self.assertEqual(row["desktop_cpu_pct"], 20)
        self.assertEqual(row["web_cpu_pct"], 116)
        self.assertEqual(row["desktop_rss_kb"], 59188)
        self.assertEqual(row["web_rss_kb"], 807333)
        self.assertEqual(row["user_messages"], 3)
        self.assertEqual(row["db_ok"], 1)
        self.assertNotIn("PRIVATE", json.dumps(row))
        self.assertTrue(all(type(n) is int and n >= 0 for n in row.values()))
        self.poll.assert_called_once_with(self.root / "blazar.sqlite", None)
        self.assertEqual(watcher.cursor, {"events": 123})
        for call in self.command.call_args_list:
            if call.args[0] == "/bin/ps":
                self.assertIn("-p", call.args)
                self.assertEqual(call.args[-1], "pid=,%cpu=,rss=,comm=")

    def test_timeouts_and_db_errors_do_not_leak(self):
        watcher = obs.Observer(self.root)
        self.command.side_effect = subprocess.TimeoutExpired("PRIVATE", 1.5)
        row = watcher.sample()
        self.assertFalse(row["alive"])
        self.assertEqual(row["probe_errors"], 1)
        self.poll.assert_not_called()
        watcher.cursor = {"events": 1}
        self.command.side_effect = _mock_command
        self.poll.side_effect = RuntimeError("PRIVATE")
        row = watcher.sample()
        self.assertEqual(watcher.cursor, {"events": 1})
        self.assertEqual(row["probe_errors"], 1)
        self.assertEqual(row["db_ok"], 0)
        self.assertNotIn("PRIVATE", json.dumps(row))

    def test_tail_from_eof_partial_lines_and_rotation(self):
        self.web.write_text(_WEB)
        self.desktop.write_text(_WARN + "主线程 11 秒没响应，卡在：PRIVATE\n")
        watcher = obs.Observer(self.root)
        row = watcher.sample()
        self.assertEqual(row["desktop_stalls"] + row["web_stalls"], 0)
        with self.web.open("a") as stream:
            stream.write(_WEB + _TIME + "api /PRIVATE GET /PRIVATE -> 500\n" + _WEB[:32])
        with self.desktop.open("a") as stream:
            stream.write(_WARN + "主线程 3 秒没响应，卡在：PRIVATE\n"
                         + _WARN + "主线程仍然没响应，已经 7 秒，卡在：PRIVATE\n"
                         + _WARN + "主线程恢复响应，卡了 10 秒，卡在：PRIVATE\n"
                         + _TIME + " WARN blazar::web: 网页卡住：PRIVATE\n"
                         + _TIME + " ERROR blazar::web: PRIVATE\n")
        row = watcher.sample()
        self.assertEqual(row["web_errors"], 1)
        self.assertEqual(row["desktop_errors"], 1)
        self.assertEqual(row["desktop_stalls"], 1)
        self.assertEqual(row["desktop_stall_max_ms"], 10000)
        self.assertEqual(row["web_stalls"], 1)
        self.assertEqual(row["web_stall_max_ms"], 3100)
        with self.web.open("a") as stream:
            stream.write(_WEB[32:])
        self.web.rename(self.web.with_suffix(".log.1"))
        self.web.write_text(_TIME + "stall / long task 5802 ms; PRIVATE\n")
        row = watcher.sample()
        self.assertEqual(row["web_stalls"], 2)
        self.assertEqual(row["web_stall_max_ms"], 5802)
        self.assertEqual(row["log_gaps"], 0)
        self.assertEqual(watcher.sample()["web_stalls"], 0)
        self.web.write_text(_TIME + "error / PRIVATE\n")
        row = watcher.sample()
        self.assertEqual(row["log_gaps"], 1)
        self.assertEqual(row["web_errors"], 1)
        self.assertNotIn("PRIVATE", json.dumps(row))

    def test_absent_logs_and_bounded_tail(self):
        watcher = obs.Observer(self.root)
        self.web.write_text("PRIVATE" * 100 + "\n" + _WEB)
        with patch.object(obs, "_LOG_LIMIT", 150):
            row = watcher.sample()
        self.assertEqual(row["log_gaps"], 1)
        self.assertEqual(row["web_stalls"], 1)
        self.assertNotIn("PRIVATE", json.dumps(row))
        self.assertEqual(watcher.sample()["web_stalls"], 0)

    def test_permissions_retention_and_allowlist(self):
        row = obs.Observer(self.root).sample()
        row["PRIVATE"] = "PRIVATE"
        day = date.fromtimestamp(row["ts"])
        file = self.data / f"{day}.jsonl"
        self.data.mkdir(parents=True)
        for age in (6, 7, 15):
            (self.data / f"{day - timedelta(days=age)}.jsonl").touch()
        (self.data / "notes.jsonl").touch()
        file.touch()
        file.chmod(0o644)
        obs._append(row, self.data)
        obs._append(row, self.data)
        for d in (self.data, self.data.parent):
            self.assertEqual(stat.S_IMODE(d.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(file.stat().st_mode), 0o600)
        self.assertEqual(len(file.read_text().splitlines()), 2)
        self.assertNotIn("PRIVATE", file.read_text())
        self.assertTrue((self.data / "notes.jsonl").exists())
        self.assertTrue((self.data / f"{day - timedelta(days=6)}.jsonl").exists())
        self.assertFalse((self.data / f"{day - timedelta(days=7)}.jsonl").exists())
        self.assertFalse((self.data / f"{day - timedelta(days=15)}.jsonl").exists())
        row["ts"] = "PRIVATE"
        with self.assertRaises(ValueError):
            obs._append(row, self.data)

    def test_reject_symlink_and_run_once_in_temporary_directory(self):
        watcher = obs.Observer(self.root)
        row = watcher.sample()
        self.data.mkdir(parents=True)
        victim = self.root / "private"
        victim.write_text("PRIVATE")
        file = self.data / f"{date.fromtimestamp(row['ts'])}.jsonl"
        file.symlink_to(victim)
        with self.assertRaises(OSError):
            obs._append(row, self.data)
        self.assertEqual(victim.read_text(), "PRIVATE")
        file.unlink()
        write = obs._append
        with patch.object(obs, "Observer", return_value=watcher), \
             patch("sys.argv", ["observer.py", "--once"]), \
             patch.object(obs, "_append", side_effect=lambda r, **kw: write(r, self.data, **kw)):
            self.assertEqual(obs.main(), 0)
        self.assertEqual(len(file.read_text().splitlines()), 1)
        self.poll.assert_not_called()


if __name__ == "__main__":
    unittest.main()
