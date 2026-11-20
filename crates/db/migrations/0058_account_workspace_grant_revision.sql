ALTER TABLE accounts ADD COLUMN workspace_grant_revision INTEGER NOT NULL DEFAULT 0
    CHECK (workspace_grant_revision >= 0);
