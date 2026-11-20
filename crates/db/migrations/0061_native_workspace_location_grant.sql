-- A returning path/SSH alias is a new workspace authorization. Keep the
-- opaque grant across ordinary restarts and rotate it on location changes.
ALTER TABLE workspaces ADD COLUMN claude_location_grant TEXT;
ALTER TABLE sessions ADD COLUMN claude_location_grant TEXT;
ALTER TABLE queued_messages ADD COLUMN claude_location_grant TEXT;

UPDATE workspaces SET claude_location_grant = lower(hex(randomblob(16)));

CREATE TRIGGER init_workspace_location_grant AFTER INSERT ON workspaces BEGIN
    UPDATE workspaces SET claude_location_grant = lower(hex(randomblob(16))) WHERE id = NEW.id;
END;

CREATE TRIGGER rotate_workspace_location_grant AFTER UPDATE OF path, node_id, archived_at ON workspaces
WHEN OLD.path IS NOT NEW.path OR OLD.node_id IS NOT NEW.node_id OR OLD.archived_at IS NOT NEW.archived_at BEGIN
    UPDATE workspaces SET claude_location_grant = lower(hex(randomblob(16))) WHERE id = NEW.id;
END;

CREATE TRIGGER rotate_node_workspace_location_grants AFTER UPDATE OF name, transport, endpoint ON nodes
WHEN OLD.name IS NOT NEW.name OR OLD.transport IS NOT NEW.transport OR OLD.endpoint IS NOT NEW.endpoint BEGIN
    UPDATE workspaces SET claude_location_grant = lower(hex(randomblob(16))) WHERE node_id = NEW.id;
END;

-- Sessions created before workspace pinning cannot claim the current grant.
CREATE VIEW sessions_at_current_location AS
SELECT s.* FROM sessions s JOIN workspaces w ON s.workspace_id = w.id
WHERE s.claude_execution_node IS NULL
   OR (w.archived_at IS NULL AND s.claude_location_grant = w.claude_location_grant);
