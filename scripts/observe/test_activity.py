"""Synthetic database tests. No application credentials, real inputs or services."""

import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

if __package__:
    from . import activity
else:
    import activity


_SCHEMA = """
PRAGMA journal_mode=WAL;
CREATE TABLE events(
    session_id TEXT, seq INTEGER, ts TEXT, payload TEXT, parent_tool_id TEXT,
    type TEXT GENERATED ALWAYS AS (json_extract(payload,'$.type')) VIRTUAL,
    PRIMARY KEY(session_id,seq)
);
CREATE INDEX idx_events_session_type ON events(session_id,type,seq);
CREATE INDEX idx_events_type_ts ON events(type,ts);
CREATE TABLE sessions(id TEXT PRIMARY KEY,status TEXT,run_dir TEXT,request TEXT);
CREATE INDEX idx_sessions_detached ON sessions(status) WHERE run_dir IS NOT NULL;
CREATE TABLE approvals(id TEXT PRIMARY KEY,decision TEXT,created_at TEXT,decided_at TEXT,request TEXT);
CREATE INDEX idx_approvals_pending ON approvals(id) WHERE decision IS NULL;
CREATE TABLE queued_messages(held TEXT,created_at TEXT,request TEXT);
CREATE TABLE jobs(status TEXT);
CREATE TABLE tasks(status TEXT,title TEXT);
CREATE TABLE workspaces(activity TEXT);
CREATE TABLE hub_events(id INTEGER PRIMARY KEY AUTOINCREMENT,kind TEXT,payload TEXT);
"""
_T0 = "2026-12-13T00:00:00.000Z"
_T1 = "2026-12-13T08:00:01.234+08:00"


class ActivityTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "db ?# 中文.sqlite"
        self.db = sqlite3.connect(self.path)
        self.addCleanup(self.db.close)
        self.db.executescript(_SCHEMA)

    def event(self, seq, kind, ts=_T0, session="PRIVATE", parent=None):
        self.db.execute(
            "INSERT INTO events VALUES (?,?,?,?,?)",
            (session, seq, ts, json.dumps({"type": kind, "text": "PRIVATE"}), parent),
        )

    def sample(self, cursor=None):
        self.db.commit()
        before = json.dumps(cursor)
        new, counts = activity.poll(self.path, cursor)
        self.assertEqual(json.dumps(cursor), before)
        self.assertNotIn("PRIVATE", json.dumps([new, counts]))
        self.assertTrue(all(type(n) is int and n >= 0 for n in counts.values()))
        for value in new.values():
            values = value if isinstance(value, list) else [value]
            self.assertTrue(all(type(n) is int for n in values))
        return new, counts

    def test_baseline_and_deltas_do_not_expose_content(self):
        self.event(1, "user_message")
        self.db.executescript("""
            INSERT INTO tasks VALUES ('in_review','PRIVATE'), ('PRIVATE','PRIVATE');
            INSERT INTO jobs VALUES ('running'), ('done');
            INSERT INTO workspaces VALUES ('running'), ('starting');
            INSERT INTO hub_events(kind,payload) VALUES ('accounts_changed','PRIVATE');
        """)
        c, first = self.sample()
        self.assertEqual(first["user_messages"], 0)
        self.assertEqual(first["accounts_changed"], 0)
        self.assertEqual(first["jobs_running"], 1)
        self.assertEqual(first["tasks_in_review"], 1)
        self.assertEqual(first["workspaces_running"], 1)
        self.event(2, "user_message")
        self.event(3, "input_consumed")
        self.event(4, "tool_use")
        self.event(5, "api_retry")
        self.event(6, "error")
        self.event(7, "PRIVATE")
        self.db.executescript("""
            INSERT INTO hub_events(kind,payload)
                VALUES ('accounts_changed','PRIVATE'), ('PRIVATE','PRIVATE');
            UPDATE tasks SET status='done' WHERE status='in_review';
        """)
        c, delta = self.sample(c)
        self.assertEqual(first.keys(), delta.keys())
        for key in ("user_messages", "inputs_consumed", "tool_calls", "error_events",
                    "api_retries", "accounts_changed", "tasks_done"):
            self.assertEqual(delta[key], 1)
        _, idle = self.sample(c)
        self.assertEqual(idle["user_messages"], 0)
        self.assertEqual(idle["accounts_changed"], 0)
        self.assertEqual(idle["tasks_done"], 1)

    def test_reply_is_first_top_level_assistant_per_input_across_polls(self):
        c, _ = self.sample()
        self.event(1, "user_message")
        self.event(2, "assistant_message", parent="PRIVATE")
        self.event(3, "user_message", parent="PRIVATE")
        self.event(1, "assistant_message", session="PRIVATE-other")
        c, delta = self.sample(c)
        self.assertEqual(delta["first_reply_samples"], 0)
        self.assertEqual(delta["user_messages"], 1)
        self.event(4, "assistant_message", _T1)
        self.event(5, "assistant_message", _T1)
        self.event(6, "user_message")
        self.event(7, "finished")
        self.event(8, "assistant_message", _T1)
        self.event(9, "user_message", _T1)
        self.event(10, "assistant_message", _T0)
        self.event(11, "user_message", "bad timestamp")
        self.event(12, "assistant_message", _T1)
        _, delta = self.sample(c)
        self.assertEqual(delta["first_reply_samples"], 1)
        self.assertEqual(delta["first_reply_ms_sum"], 1234)
        self.assertEqual(delta["first_reply_ms_max"], 1234)
        self.assertEqual(delta["turns_finished"], 1)

    def test_open_items_close_between_polls_and_are_not_counted_twice(self):
        self.db.execute("INSERT INTO sessions VALUES ('PRIVATE','running','PRIVATE','PRIVATE')")
        self.db.execute("INSERT INTO approvals VALUES ('PRIVATE',NULL,?,NULL,'PRIVATE')", (_T0,))
        self.db.execute("INSERT INTO queued_messages VALUES ('PRIVATE',?,'PRIVATE')", (_T0,))
        c, first = self.sample()
        self.assertEqual(first["sessions_started"], 0)
        self.assertEqual(first["approvals_pending"], 1)
        self.assertEqual(first["queue_pending"], 1)
        self.assertEqual(first["queue_held"], 1)
        self.db.execute("UPDATE sessions SET status='interrupted'")
        self.db.execute("INSERT INTO sessions VALUES ('PRIVATE-new','failed',NULL,'PRIVATE')")
        self.db.execute("UPDATE approvals SET decision='allow',decided_at=?", (_T1,))
        self.db.execute("INSERT INTO approvals VALUES ('PRIVATE-new','deny',?,?,'PRIVATE')", (_T0,_T1))
        self.db.execute("DELETE FROM queued_messages")
        c, delta = self.sample(c)
        for key in ("approval_requests", "approval_allowed", "approval_denied",
                    "sessions_started", "sessions_interrupted", "sessions_failed"):
            self.assertEqual(delta[key], 1)
        self.assertEqual(delta["approval_resolved"], 2)
        self.assertEqual(delta["sessions_ended"], 2)
        self.assertEqual(delta["approval_wait_ms_sum"], 2468)
        self.assertEqual(delta["approval_wait_ms_max"], 1234)
        _, idle = self.sample(c)
        for key in ("sessions_ended", "approval_resolved", "approvals_pending",
                    "queue_pending", "queue_held", "queue_oldest_ms"):
            self.assertEqual(idle[key], 0)

    def test_gaps_are_flagged_and_do_not_replay_old_data(self):
        c, _ = self.sample()
        for i in range(5):
            self.event(i, "tool_use")
        with patch.object(activity, "_BATCH", 3):
            c, delta = self.sample(c)
        self.assertEqual(delta["capture_gap"], 1)
        self.assertEqual(delta["tool_calls"], 3)
        self.db.execute("DELETE FROM events WHERE seq > 1")
        c, delta = self.sample(c)
        self.assertEqual(delta["capture_gap"], 1)
        self.assertEqual(delta["tool_calls"], 0)
        self.event(2, "tool_use")
        _, delta = self.sample(c)
        self.assertEqual(delta["tool_calls"], 1)

    def test_read_only_wal_and_indexed_metadata(self):
        missing = self.path.with_name("missing.sqlite")
        with self.assertRaises(sqlite3.OperationalError):
            activity.poll(missing, None)
        self.assertFalse(missing.exists())
        c, _ = self.sample()
        self.event(1, "user_message")
        self.db.commit()
        self.db.execute("BEGIN IMMEDIATE")
        self.event(2, "user_message")
        _, delta = activity.poll(self.path, c)
        self.assertEqual(delta["user_messages"], 1)
        self.db.rollback()
        plan = self.db.execute("EXPLAIN " + activity._EVENT_SQL,
                               (*activity._EVENTS, 0, 10)).fetchall()
        self.assertFalse(any("json_extract" in str(row).lower() for row in plan))


if __name__ == "__main__":
    unittest.main()
