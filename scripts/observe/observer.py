"""Local aggregate observer for the installed macOS Blazar, never the dev app.

Only fixed non-negative integer fields leave this process. CPU percent uses
one core as 100. RSS is in KiB. Log metrics count new reports, not clicks.
The renderer may restart independently, so check web_alive and db_ok.
"""

from __future__ import annotations

import argparse
from datetime import date, timedelta
import json
import math
import os
from pathlib import Path
import re
import stat
import subprocess
import time

if __package__:
    from . import activity
else:
    import activity


_SUPPORT = Path.home() / "Library/Application Support"
PROFILE = _SUPPORT / "ai.blazar.Blazar/profiles/default"
DATA = _SUPPORT / "Blazar UI Observer/data"
INTERVAL = 15
_DESKTOP = "/Applications/Blazar.app/Contents/MacOS/blazar-desktop"
_WEB = "com.apple.WebKit.WebContent"
_LOG_LIMIT = 256 * 1024
_ACTIVITY = """
user_messages inputs_consumed assistant_messages turns_finished tool_calls
error_events api_retries accounts_changed inbox_changed nodes_changed
workspaces_changed jobs_changed tasks_changed tasks_backlog tasks_todo
tasks_in_progress tasks_in_review tasks_done tasks_cancelled
sessions_started sessions_ended sessions_interrupted sessions_failed
approval_requests approval_resolved approval_allowed approval_denied
first_reply_samples first_reply_ms_sum first_reply_ms_max
approval_wait_samples approval_wait_ms_sum approval_wait_ms_max capture_gap
approvals_pending approval_oldest_ms queue_pending queue_held queue_oldest_ms
jobs_running workspaces_running
""".split()
_FIELDS = _ACTIVITY + """
ts alive web_alive desktop_cpu_pct web_cpu_pct desktop_rss_kb web_rss_kb
web_stalls web_stall_max_ms desktop_stalls desktop_stall_max_ms
web_errors desktop_errors db_ok probe_errors log_gaps
""".split()


def _command(*args):
    result = subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, text=True, timeout=1.5, check=False)
    return result.stdout if result.returncode == 0 else ""


def _pid(web):
    name = "Blazar Web Content" if web else "ai.blazar.desktop"
    info = _command("/usr/bin/lsappinfo", "info", "-only", "pid", "-only",
                    "executablepath", "-only", "bundleID", name)
    bundle = re.search(r'(?m)^\s*bundleID="([^"]+)"', info)
    path = re.search(r'(?m)^\s*executable path="([^"]+)"', info)
    pid = re.search(r"(?m)^\s*pid\s*=\s*([1-9][0-9]*)\b", info)
    if not (bundle and path and pid):
        return None
    if web:
        if bundle[1] != _WEB or Path(path[1]).name != _WEB:
            return None
    elif bundle[1] != name or path[1] != _DESKTOP:
        return None
    return pid[1]


def _measure(row, web=False):
    pid = _pid(web)
    if not pid:
        return
    # Recheck the executable against the PID without requesting arguments.
    parts = _command("/bin/ps", "-p", pid, "-ww", "-o", "pid=,%cpu=,rss=,comm=").split(None, 3)
    if len(parts) != 4 or parts[0] != pid:
        row["probe_errors"] += 1
        return
    exe = parts[3].strip()
    if web:
        if not exe.startswith("/System/Library/") or Path(exe).name != _WEB:
            return
    elif exe != _DESKTOP:
        return
    prefix = "web" if web else "desktop"
    cpu = float(parts[1].replace(",", "."))
    rss = int(parts[2])
    if not math.isfinite(cpu) or cpu < 0 or rss < 0:
        raise ValueError
    row[prefix + "_cpu_pct"] = round(cpu)
    row[prefix + "_rss_kb"] = rss
    row["web_alive" if web else "alive"] = 1


_WEB_LINE = re.compile(r"^\d{4}-\d\d-\d\dT\S+\s+(\w+)\s+\S+\s+")
_WEB_DELAY = re.compile(r"(?:page blocked|long task) (\d{1,10}) ms\b")
_DESKTOP_LINE = re.compile(r"^\d{4}-\d\d-\d\dT\S+\s+(WARN|ERROR)\s+[\w:.-]+:\s+")
_START = re.compile(r"主线程\s*(\d{1,10})\s*秒(?:没|没有)响应")
_UPDATE = re.compile(r"主线程(?:仍然没响应，已经|恢复响应，卡了)\s*(\d{1,10})\s*秒")


def _count(line, web, row):
    match = (_WEB_LINE if web else _DESKTOP_LINE).match(line)
    if not match:
        return
    if web:
        if match[1] in ("error", "api", "panic", "console", "rejection"):
            row["web_errors"] += 1
        elif match[1] == "stall":
            duration = _WEB_DELAY.match(line, match.end())
            if duration:
                row["web_stalls"] += 1
                row["web_stall_max_ms"] = max(row["web_stall_max_ms"], int(duration[1]))
    elif match[1] == "ERROR":
        row["desktop_errors"] += 1
    else:
        # A watchdog emits start, still-stuck, and recovery lines for one hang.
        # The desktop also mirrors the web warning. Don't count that twice.
        duration = _START.match(line, match.end())
        if duration:
            row["desktop_stalls"] += 1
        else:
            duration = _UPDATE.match(line, match.end())
        if duration:
            row["desktop_stall_max_ms"] = max(row["desktop_stall_max_ms"], int(duration[1]) * 1000)


class _Tail:
    """Keep inode and byte offsets, never raw lines or unfinished fragments."""

    def __init__(self, path):
        self.path = path
        self.identity = None
        self.offset = 0
        try:
            info = path.lstat()
            if stat.S_ISREG(info.st_mode):
                self.identity = (info.st_dev, info.st_ino)
                self.offset = info.st_size
        except OSError:
            pass

    def _consume(self, path, identity, offset, row):
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or identity != (info.st_dev, info.st_ino):
                raise OSError
            if info.st_size < offset:
                row["log_gaps"] += 1
                offset = 0
            if info.st_size == offset:
                return offset
            clipped = info.st_size - offset > _LOG_LIMIT
            if clipped:
                row["log_gaps"] += 1
                offset = info.st_size - _LOG_LIMIT
            stream.seek(offset)
            data = stream.read(info.st_size - offset)
            end = data.rfind(b"\n") + 1
            start = data.find(b"\n") + 1 if clipped else 0
            for line in data[start:end].split(b"\n"):
                # No route, message, exception, last input or trail is retained.
                _count(line[:512].decode("utf-8", "replace"), self.path.name == "web.log", row)
            return offset + end

    def read(self, row):
        try:
            info = self.path.lstat()
        except FileNotFoundError:
            return
        if not stat.S_ISREG(info.st_mode):
            raise OSError
        identity = (info.st_dev, info.st_ino)
        if identity != self.identity:
            if self.identity is not None:
                try:
                    self._consume(self.path.with_suffix(".log.1"), self.identity, self.offset, row)
                except OSError:
                    row["log_gaps"] += 1
            self.identity = identity
            self.offset = 0
        if info.st_size != self.offset:
            self.offset = self._consume(self.path, identity, self.offset, row)


class Observer:
    def __init__(self, profile=PROFILE):
        self.db = profile / "blazar.sqlite"
        self.cursor = None
        self.logs = [_Tail(profile / "logs" / name) for name in ("web.log", "desktop.log")]

    def sample(self):
        row = dict.fromkeys(_FIELDS, 0)
        row["ts"] = int(time.time())
        try:
            _measure(row)
            if row["alive"]:
                _measure(row, web=True)
        except Exception:
            row["probe_errors"] += 1
        if row["alive"]:
            try:
                cursor, counts = activity.poll(self.db, self.cursor)
                values = {k: counts[k] for k in _ACTIVITY}
                if not all(type(n) is int and n >= 0 for n in values.values()):
                    raise ValueError
                row.update(values)
                self.cursor = cursor
                row["db_ok"] = 1
            except Exception:
                row["probe_errors"] += 1
        for log in self.logs:
            try:
                log.read(row)
            except Exception:
                row["probe_errors"] += 1
        return row


def _private_dir(path):
    path.mkdir(mode=0o700, exist_ok=True)
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
        raise OSError
    if stat.S_IMODE(info.st_mode) != 0o700:
        path.chmod(0o700)


def _append(row, directory=DATA, prune=True):
    # Enforce the allowlist again at the only persistent output boundary.
    clean = {k: row[k] for k in _FIELDS}
    if not all(type(v) is int and v >= 0 for v in clean.values()):
        raise ValueError
    day = date.fromtimestamp(clean["ts"])
    _private_dir(directory.parent)
    _private_dir(directory)
    if prune:
        cutoff = day - timedelta(days=6)
        for path in directory.glob("????-??-??.jsonl"):
            try:
                if date.fromisoformat(path.stem) < cutoff and stat.S_ISREG(path.lstat().st_mode):
                    path.unlink()
            except (OSError, ValueError):
                continue
    path = directory / (day.isoformat() + ".jsonl")
    flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK
    fd = os.open(path, flags, 0o600)
    with os.fdopen(fd, "ab") as stream:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
            raise OSError
        os.fchmod(fd, 0o600)
        stream.write(json.dumps(clean, separators=(",", ":")).encode("ascii") + b"\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--once", action="store_true")
    args = parser.parse_args()
    observer = Observer()
    last_day = None
    while True:
        start = time.monotonic()
        try:
            row = observer.sample()
            day = date.fromtimestamp(row["ts"])
            _append(row, prune=day != last_day)
            last_day = day
        except Exception:
            # Keep the observer alive without emitting local paths or error text.
            if args.once:
                return 1
        if args.once:
            return 0
        time.sleep(max(0.1, INTERVAL - (time.monotonic() - start)))


if __name__ == "__main__":
    raise SystemExit(main())
