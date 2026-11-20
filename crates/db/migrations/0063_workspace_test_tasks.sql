-- This grant belongs only to the registered test. Editing it must not interrupt chat.
CREATE TABLE workspace_test_tasks (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    profile TEXT NOT NULL CHECK (json_valid(profile)),
    task_grant TEXT NOT NULL CHECK (length(task_grant) = 32 AND task_grant NOT GLOB '*[^0-9a-f]*')
) STRICT;

CREATE TRIGGER protect_workspace_test_grant BEFORE UPDATE ON workspace_test_tasks
WHEN NEW.workspace_id != OLD.workspace_id
  OR (NEW.profile != OLD.profile AND NEW.task_grant = OLD.task_grant) BEGIN
    SELECT RAISE(ABORT, 'changed workspace test requires a new grant');
END;

ALTER TABLE sessions ADD COLUMN workspace_test_allowed INTEGER NOT NULL DEFAULT 0
    CHECK (workspace_test_allowed IN (0,1));

-- Use the actual mode and provider UUID reported by the verified CLI, not only
-- the requested mode. A subagent's session event cannot authorize the parent.
CREATE VIEW workspace_test_sessions AS SELECT s.* FROM sessions_at_current_location s
WHERE s.workspace_test_allowed=1 AND s.status='running' AND s.node='local'
  AND s.claude_execution_node IN ('ama-0','ama-1')
  AND (SELECT json_extract(e.payload,'$.provider_session_id')=s.provider_session_id
              AND json_extract(e.payload,'$.permission_mode')='default'
       FROM events e WHERE e.session_id=s.id AND e.parent_tool_id IS NULL
         AND json_extract(e.payload,'$.type')='session_started'
       ORDER BY e.seq DESC LIMIT 1);

CREATE TRIGGER revoke_relocated_workspace_test AFTER UPDATE OF claude_location_grant ON workspaces
WHEN OLD.claude_location_grant IS NOT NEW.claude_location_grant BEGIN
    DELETE FROM workspace_test_tasks WHERE workspace_id = NEW.id;
END;
