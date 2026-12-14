-- A verification scope: the exact commands one task will run, reviewed by the user
-- once. While approved and unexpired, only that thread's identical commands skip
-- the approval card; anything else still asks.
CREATE TABLE approval_scopes (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    thread_id    TEXT NOT NULL,
    session_id   TEXT NOT NULL,
    card_id      TEXT,
    title        TEXT NOT NULL,
    steps        TEXT NOT NULL,  -- JSON [{command, why}]
    minutes      INTEGER NOT NULL,
    status       TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approved', 'declined', 'revoked')),
    hits         INTEGER NOT NULL DEFAULT 0,
    created_at   TEXT NOT NULL,
    approved_at  TEXT,
    expires_at   TEXT
) STRICT;
CREATE INDEX idx_approval_scopes_thread ON approval_scopes(thread_id) WHERE status = 'approved';
CREATE INDEX idx_approval_scopes_card ON approval_scopes(card_id);
