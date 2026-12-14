ALTER TABLE inbox ADD COLUMN approval_reminded_at TEXT;

CREATE TABLE acp_openings (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    lines TEXT NOT NULL
) STRICT;

CREATE TRIGGER clear_acp_opening_after_exit AFTER UPDATE OF status ON sessions
WHEN NEW.status != 'running'
BEGIN
    DELETE FROM acp_openings WHERE session_id=NEW.id;
END;
