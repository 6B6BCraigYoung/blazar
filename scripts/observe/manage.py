"""Manage the per-user macOS observer. All printed results are numeric JSON.

report --minutes 5 --at 2026-12-13T12:17 ends at 12:17 local time.
stop unloads until the next login or start. uninstall leaves local samples.
"""

from __future__ import annotations

import argparse
from datetime import date, datetime, timedelta
import json
import os
from pathlib import Path
import plistlib
import re
import stat
import subprocess
import sys
import tempfile
import time

if __package__:
    from . import observer
else:
    import observer


LABEL = "ai.blazar.ui-observer"
SOURCE = Path(__file__).resolve().parent
SCRIPTS = ("activity.py", "observer.py")
_GAUGES = ("queue_pending", "queue_held", "queue_oldest_ms", "approvals_pending",
           "approval_oldest_ms", "jobs_running", "workspaces_running",
           *("tasks_" + s for s in observer.activity._TASKS))
_PEAKS = ("web_stall_max_ms", "desktop_stall_max_ms", "first_reply_ms_max", "approval_wait_ms_max")
_PROCESSES = {"desktop": "alive", "web": "web_alive"}
_COUNTERS = [k for k in observer._FIELDS if k not in (*_GAUGES, *_PEAKS, "ts", "db_ok",
             "alive", "web_alive") and not k.endswith(("_cpu_pct", "_rss_kb"))]


def _owned(path, is_dir=False):
    """Check existing objects without following redirects, including broken symlinks."""
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    expected = stat.S_ISDIR(info.st_mode) if is_dir else (
        stat.S_ISREG(info.st_mode) and info.st_nlink == 1)
    if not expected or info.st_uid != os.getuid():
        raise OSError
    return True


def _atomic(path, data, mode):
    fd, name = tempfile.mkstemp(prefix=".observer-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as f:
            os.fchmod(f.fileno(), mode)
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(name, path)
    finally:
        Path(name).unlink(missing_ok=True)


def _ctl(*args):
    return subprocess.run(("/bin/launchctl", *args), stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          timeout=10, text=True, errors="replace", check=False)


def _require(*args):
    if _ctl(*args).returncode:
        raise OSError


class Manager:
    def __init__(self, home):
        library = home / "Library"
        self.root = library / "Application Support" / "Blazar UI Observer"
        self.bin = self.root / "bin"
        self.data = self.root / "data"
        self.plist = library / "LaunchAgents" / (LABEL + ".plist")
        self.domain = f"gui/{os.getuid()}"
        self.target = f"{self.domain}/{LABEL}"

    def config(self, python):
        return {
            "Label": LABEL,
            "ProgramArguments": [python, "-E", "-s", "-B", str(self.bin / "observer.py")],
            "RunAtLoad": True,
            "KeepAlive": {"SuccessfulExit": False},
            "ThrottleInterval": 30,
            "ProcessType": "Background",
            "StandardOutPath": "/dev/null",
            "StandardErrorPath": "/dev/null",
        }

    def installed(self):
        for path in (self.plist.parent, self.root, self.bin):
            _owned(path, is_dir=True)
        if not _owned(self.plist):
            return False
        config = plistlib.loads(self.plist.read_bytes())
        python = config["ProgramArguments"][0]
        if not Path(python).is_absolute() or config != self.config(python):
            raise OSError
        return True

    def state(self):
        info = _ctl("print", self.target)
        loaded = info.returncode == 0
        running = loaded and bool(re.search(r"(?m)^\s*state = running\s*$", info.stdout))
        return loaded, running

    def install(self):
        python = sys.executable
        if not os.path.isabs(python) or not os.access(python, os.X_OK):
            raise OSError
        existing = self.installed()
        loaded, _ = self.state()
        if loaded and not existing:
            raise OSError
        self.plist.parent.mkdir(mode=0o700, exist_ok=True)
        observer._private_dir(self.root)
        observer._private_dir(self.bin)
        files = {self.bin / name: ((SOURCE / name).read_bytes(), 0o700) for name in SCRIPTS}
        files[self.plist] = (plistlib.dumps(self.config(python)), 0o600)
        saved = {p: p.read_bytes() if _owned(p) else None for p in files}
        if not existing and any(value is not None for value in saved.values()):
            raise OSError
        if loaded:
            _require("bootout", self.target)
        replaced = []
        try:
            for path, (data, mode) in files.items():
                _atomic(path, data, mode)
                replaced.append(path)
            _require("bootstrap", self.domain, str(self.plist))
        except Exception:
            for path in reversed(replaced):
                if saved[path] is None:
                    path.unlink(missing_ok=True)
                else:
                    _atomic(path, saved[path], files[path][1])
            if loaded:
                _require("bootstrap", self.domain, str(self.plist))
            raise

    def start(self):
        if not self.installed() or not all(_owned(self.bin / name) for name in SCRIPTS):
            raise OSError
        loaded, running = self.state()
        if not loaded:
            _require("bootstrap", self.domain, str(self.plist))
        elif not running:
            _require("kickstart", self.target)

    def stop(self):
        if self.installed() and self.state()[0]:
            _require("bootout", self.target)

    def uninstall(self):
        if not self.installed():
            return
        paths = [self.bin / name for name in SCRIPTS if _owned(self.bin / name)]
        self.stop()
        for path in paths:
            path.unlink()
        self.plist.unlink()
        if self.bin.exists() and not any(self.bin.iterdir()):
            self.bin.rmdir()

    def rows(self, start, end, tail=False):
        if not _owned(self.root, True) or not _owned(self.data, True):
            return
        first, last = date.fromtimestamp(start), date.fromtimestamp(end)
        for i in range((last - first).days + 1):
            day = (last - timedelta(days=i)) if tail else (first + timedelta(days=i))
            path = self.data / (day.isoformat() + ".jsonl")
            if not _owned(path):
                continue
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                if tail:
                    stream.seek(max(0, os.fstat(fd).st_size - 65536))
                for line in stream:
                    if not line.endswith(b"\n") or len(line) > 16384:
                        continue
                    try:
                        raw = json.loads(line)
                    except (ValueError, RecursionError):
                        continue
                    if not isinstance(raw, dict):
                        continue
                    row = {key: raw.get(key, 0) for key in observer._FIELDS}
                    if (all(type(v) is int and v >= 0 for v in row.values())
                            and start < row["ts"] <= end):
                        yield row

    def status(self, now):
        loaded, running = self.state()
        latest = max(self.rows(now - 7 * 86400, now, tail=True),
                     key=lambda row: row["ts"], default={})
        return {"installed": int(self.installed()), "loaded": int(loaded),
                "running": int(running), "has_sample": int(bool(latest)),
                "sample_age_s": now - latest["ts"] if latest else 0, **latest}


def aggregate(rows, start, end):
    """Sum deltas, use latest/peak snapshots, and exclude missing process samples."""
    result = dict.fromkeys((*_COUNTERS, *_PEAKS, "samples", "db_samples",
                            "desktop_samples", "web_samples", "latest_ts"), 0)
    for k in _GAUGES:
        result[k + "_last"] = result[k + "_max"] = 0
    for prefix in _PROCESSES:
        for suffix in ("_cpu_pct", "_rss_kb"):
            result[prefix + suffix + "_avg"] = result[prefix + suffix + "_max"] = 0
    # Include the edges of the requested window. A long unsampled span can mean
    # sleep or a stopped collector. Never report it as a network or app failure.
    last_db = 0
    previous = start
    gaps = longest = 0
    for row in rows:
        interval = row["ts"] - previous
        previous = max(previous, row["ts"])
        longest = max(longest, interval)
        gaps += int(interval > 2 * observer.INTERVAL)
        result["samples"] += 1
        result["latest_ts"] = max(result["latest_ts"], row["ts"])
        for k in _COUNTERS:
            result[k] += row[k]
        for k in _PEAKS:
            result[k] = max(result[k], row[k])
        for prefix, alive in _PROCESSES.items():
            if row[alive]:
                result[prefix + "_samples"] += 1
                for suffix in ("_cpu_pct", "_rss_kb"):
                    k = prefix + suffix
                    result[k + "_avg"] += row[k]
                    result[k + "_max"] = max(result[k + "_max"], row[k])
        if row["db_ok"]:
            result["db_samples"] += 1
            for k in _GAUGES:
                result[k + "_max"] = max(result[k + "_max"], row[k])
                if row["ts"] >= last_db:
                    result[k + "_last"] = row[k]
            last_db = max(last_db, row["ts"])
    for prefix in _PROCESSES:
        for suffix in ("_cpu_pct", "_rss_kb"):
            result[prefix + suffix + "_avg"] //= max(1, result[prefix + "_samples"])
    for prefix in ("first_reply", "approval_wait"):
        result[prefix + "_ms_avg"] = result[prefix + "_ms_sum"] // max(1, result[prefix + "_samples"])
    result.update(start_ts=start, end_ts=end,
                  max_sample_gap_s=max(longest, end - previous),
                  sample_gaps=gaps + int(end - previous > 2 * observer.INTERVAL))
    return result


def main(argv=None, home=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for op in ("install", "start", "stop", "status", "uninstall"):
        commands.add_parser(op)
    report = commands.add_parser("report")
    report.add_argument("--minutes", type=int, default=5)
    report.add_argument("--at", help="ISO 8601 window end, defaults to now")
    args = parser.parse_args(argv)
    manager = Manager(home or Path.home())
    try:
        now = int(time.time())
        if args.command == "status":
            result = manager.status(now)
        elif args.command == "report":
            if not 1 <= args.minutes <= 7 * 1440:
                raise ValueError
            end = int(datetime.fromisoformat(args.at.replace("Z", "+00:00")).timestamp()) if args.at else now
            start = end - args.minutes * 60
            if start < 0:
                raise ValueError
            result = aggregate(manager.rows(start, end), start, end)
        else:
            getattr(manager, args.command)()
            result = {"ok": 1}
    except Exception:
        # Never include launchctl output, filesystem paths or the failing input.
        print('{"ok":0}')
        return 1
    print(json.dumps(result, separators=(",", ":"), sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
