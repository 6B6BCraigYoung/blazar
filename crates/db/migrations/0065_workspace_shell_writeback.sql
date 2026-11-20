-- Only a freshly started, eligible native session can publish a reviewed edit.
ALTER TABLE sessions ADD COLUMN workspace_shell_writeback_allowed INTEGER NOT NULL DEFAULT 0
    CHECK (workspace_shell_writeback_allowed IN (0,1));
