-- session_id is the thread. Keep the actual originating turn so completion
-- notices can check account and workspace ownership across Hub restarts.
ALTER TABLE jobs ADD COLUMN source_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL;
