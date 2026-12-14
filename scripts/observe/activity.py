"""Bounded, read-only activity samples for the local Blazar database.

A user_message is a top-level input event, not evidence of a human click.
Inputs can be relayed. input_consumed is separate, not an additional send.
A first reply is the first top-level assistant_message after the latest
user_message in that session and turn, not time to first token. Finished
turns and closed sessions are distinct. Approvals include automatic actions.

Keep the cursor in memory. It contains integer watermarks and bounded pending
row numbers, never service IDs. Queue, pending, running and task fields are
snapshots. Other counts and latency samples are deltas since the last poll.
A transient queued item may disappear between samples. A capture_gap marks
a capped batch or a receding high-water mark. Reset after database replacement.
"""

from __future__ import annotations

from contextlib import closing
from datetime import datetime
from pathlib import Path
import sqlite3
import time


_BATCH = 512
_PENDING = 192
_TASKS = ("backlog", "todo", "in_progress", "in_review", "done", "cancelled")
_CHANGES = ("accounts_changed", "inbox_changed", "nodes_changed", "workspaces_changed",
            "jobs_changed", "tasks_changed")
_EVENTS = {
    "user_message": "user_messages",
    "input_consumed": "inputs_consumed",
    "assistant_message": "assistant_messages",
    "finished": "turns_finished",
    "tool_use": "tool_calls",
    "error": "error_events",
    "api_retry": "api_retries",
}

# events.type is a virtual column (migration 0072). Read the stored index
# keys, not the JSON. Bound the outer loop by rowid even for late timestamps.
# Look up the nearest earlier input and reject intervening replies/turn ends.
_EVENT_SQL = """
SELECT k.type, e.ts, CASE WHEN k.type='assistant_message' THEN (
    SELECT u.ts FROM events u INDEXED BY idx_events_session_type
    WHERE u.session_id=e.session_id AND u.type='user_message'
      AND u.parent_tool_id IS NULL AND u.seq < e.seq
      AND u.seq > COALESCE((
          SELECT max(p.seq) FROM events p INDEXED BY idx_events_session_type
          WHERE p.session_id=e.session_id AND p.type='assistant_message'
            AND p.parent_tool_id IS NULL AND p.seq < e.seq
      ), -1)
      AND u.seq > COALESCE((
          SELECT max(f.seq) FROM events f INDEXED BY idx_events_session_type
          WHERE f.session_id=e.session_id AND f.type='finished'
            AND f.parent_tool_id IS NULL AND f.seq < e.seq
      ), -1)
    ORDER BY u.seq DESC LIMIT 1
) END
FROM events e CROSS JOIN events k INDEXED BY idx_events_session_type
  ON k.session_id=e.session_id AND k.type IN ({}) AND k.seq=e.seq
WHERE e.rowid > ? AND e.rowid <= ? AND e.parent_tool_id IS NULL
""".format(",".join("?" for _ in _EVENTS))


def _timestamp(value):
    if not isinstance(value, str):
        return None
    try:
        dt = datetime.fromisoformat(value.replace("Z", "+00:00"))
        return round(dt.timestamp() * 1000) if dt.tzinfo else None
    except (ValueError, OverflowError, OSError):
        return None


def _duration(out, name, start, end):
    a, b = _timestamp(start), _timestamp(end)
    if a is None or b is None or b < a:
        return
    out[name + "_samples"] += 1
    out[name + "_ms_sum"] += b - a
    key = name + "_ms_max"
    out[key] = max(out[key], b - a)


def _window(db, table, cursor, new, out):
    # Table names are fixed by the caller. Seek to the end, not through history.
    head = db.execute(f"SELECT coalesce(max(rowid),0) FROM {table}").fetchone()[0]
    new[table] = head
    last = cursor.get(table, head)
    if head < last:
        out["capture_gap"] = 1
        return head
    if head - last > _BATCH:
        out["capture_gap"] = 1
        return head - _BATCH
    return last


def _activity(db, cursor):
    now = time.time_ns() // 1_000_000
    out = dict.fromkeys((
        *_EVENTS.values(), *_CHANGES, *("tasks_" + status for status in _TASKS),
        "sessions_started", "sessions_ended", "sessions_interrupted", "sessions_failed",
        "approval_requests", "approval_resolved", "approval_allowed", "approval_denied",
        "first_reply_samples", "first_reply_ms_sum", "first_reply_ms_max",
        "approval_wait_samples", "approval_wait_ms_sum", "approval_wait_ms_max",
        "capture_gap",
    ), 0)
    new = {}
    lo = _window(db, "events", cursor, new, out)
    if lo < new["events"]:
        for kind, ts, start in db.execute(_EVENT_SQL, (*_EVENTS, lo, new["events"])):
            out[_EVENTS[kind]] += 1
            if start is not None:
                _duration(out, "first_reply", start, ts)

    lo = _window(db, "hub_events", cursor, new, out)
    for (kind,) in db.execute("SELECT kind FROM hub_events WHERE id > ?", (lo,)):
        if kind in _CHANGES:
            out[kind] += 1

    # Only revisit rows that were open. On startup use the two partial
    # indexes instead of scanning all historical sessions and approvals.
    for table, pending, where, cols in (
        ("sessions", "running", "status='running' AND run_dir IS NOT NULL", "status"),
        ("approvals", "waiting", "decision IS NULL", "decision,created_at,decided_at"),
    ):
        lo = _window(db, table, cursor, new, out)
        active = []
        if table not in cursor or new[table] < cursor[table]:
            active = [r[0] for r in db.execute(
                f"SELECT rowid FROM {table} WHERE {where} LIMIT ?", (_PENDING + 1,)
            )]
        else:
            old = cursor.get(pending, [])[:_PENDING]
            sql = f"SELECT rowid,{cols} FROM {table} WHERE rowid > ?"
            if old:
                sql += " OR rowid IN (" + ",".join("?" for _ in old) + ")"
            for rowid, status, *times in db.execute(sql, (lo, *old)):
                if table == "sessions":
                    out["sessions_started"] += int(rowid > lo)
                    if status == "running":
                        active.append(rowid)
                    elif status in ("done", "failed", "interrupted"):
                        out["sessions_ended"] += 1
                        out["sessions_interrupted"] += int(status == "interrupted")
                        out["sessions_failed"] += int(status == "failed")
                else:
                    out["approval_requests"] += int(rowid > lo)
                    if status is None:
                        active.append(rowid)
                    else:
                        out["approval_resolved"] += 1
                        out["approval_allowed"] += int(status == "allow")
                        out["approval_denied"] += int(status == "deny")
                        if status in ("allow", "deny"):
                            _duration(out, "approval_wait", *times)
        if len(active) > _PENDING:
            out["capture_gap"] = 1
        new[pending] = active[:_PENDING]

    waiting, oldest = db.execute(
        "SELECT count(*),min(created_at) FROM approvals WHERE decision IS NULL"
    ).fetchone()
    out["approvals_pending"] = waiting
    out["approval_oldest_ms"] = max(0, now - (_timestamp(oldest) or now))
    queued, held, oldest = db.execute(
        "SELECT count(*),count(held),min(created_at) FROM queued_messages"
    ).fetchone()
    out["queue_pending"] = queued  # Includes held rows.
    out["queue_held"] = held
    out["queue_oldest_ms"] = max(0, now - (_timestamp(oldest) or now))
    out["jobs_running"] = db.execute(
        "SELECT count(*) FROM jobs WHERE status='running'"
    ).fetchone()[0]
    out["workspaces_running"] = db.execute(
        "SELECT count(*) FROM workspaces WHERE activity='running'"
    ).fetchone()[0]
    for status, n in db.execute("SELECT status,count(*) FROM tasks GROUP BY status"):
        if status in _TASKS:
            out["tasks_" + status] = n
    return new, out


def poll(db_path: Path, cursor: dict | None) -> tuple[dict, dict]:
    """Return a new cursor and integer metrics. On sqlite3.Error retain the old cursor."""
    uri = db_path.absolute().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True, timeout=0.05)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA temp_store=MEMORY")
        db.execute("BEGIN")  # One consistent WAL snapshot, released on return or error.
        return _activity(db, cursor or {})
