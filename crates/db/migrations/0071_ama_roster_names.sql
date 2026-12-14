-- Which AMA machines exist is configuration (the roster), not schema: the
-- fixed name lists from 0068 become a name-shape check, so adding a machine
-- needs no migration. Whether a name is an enabled AMA is checked at run time
-- against the roster and fails closed.
-- Same rebuild as 0068; identities and pinned sessions are preserved.
CREATE TEMP TABLE ama_account_bindings AS
SELECT id, egress_node, native_config_dir, native_login_email FROM accounts;
CREATE UNIQUE INDEX temp.ama_binding_id ON ama_account_bindings(id);
DROP TRIGGER accounts_keep_native_login_email;
DROP TRIGGER accounts_keep_native_cli_location;
DROP INDEX accounts_native_cli_location;
ALTER TABLE accounts DROP COLUMN native_login_email;
ALTER TABLE accounts DROP COLUMN native_config_dir;
ALTER TABLE accounts DROP COLUMN egress_node;
ALTER TABLE accounts ADD COLUMN egress_node TEXT CHECK (egress_node IS NULL OR (
        length(egress_node) BETWEEN 1 AND 63 AND egress_node != 'local'
        AND egress_node NOT GLOB '*[^a-z0-9-]*' AND substr(egress_node, 1, 1) != '-'));
ALTER TABLE accounts ADD COLUMN native_config_dir TEXT
    CHECK (native_config_dir IS NULL OR (
        provider = 'claude' AND auth_mode = 'token' AND egress_node IS NOT NULL
        AND substr(native_config_dir, 1, 1) = '/' AND length(native_config_dir) > 1
        AND substr(native_config_dir, -1) != '/' AND instr(native_config_dir, '//') = 0
        AND instr(native_config_dir || '/', '/./') = 0 AND instr(native_config_dir || '/', '/../') = 0
        AND instr(native_config_dir, char(0)) = 0
    ));

CREATE UNIQUE INDEX accounts_native_cli_location ON accounts(egress_node, native_config_dir)
    WHERE native_config_dir IS NOT NULL;

CREATE TRIGGER accounts_keep_native_cli_location
BEFORE UPDATE OF egress_node, native_config_dir ON accounts
WHEN OLD.native_config_dir IS NOT NULL
    AND (NEW.native_config_dir IS NOT OLD.native_config_dir OR NEW.egress_node IS NOT OLD.egress_node)
BEGIN
    SELECT RAISE(ABORT, 'native CLI location already bound');
END;
ALTER TABLE accounts ADD COLUMN native_login_email TEXT
    CHECK (native_login_email IS NULL OR (
        provider = 'claude' AND auth_mode = 'token' AND native_config_dir IS NOT NULL
        AND native_login_email = lower(trim(native_login_email))
        AND instr(native_login_email, '@') > 1
        AND instr(native_login_email, '@') < length(native_login_email)
        AND instr(substr(native_login_email, instr(native_login_email, '@') + 1), '@') = 0
        AND instr(native_login_email, char(0)) = 0
    ));

CREATE TRIGGER accounts_keep_native_login_email
BEFORE UPDATE OF native_login_email ON accounts
WHEN OLD.native_login_email IS NOT NULL AND NEW.native_login_email IS NOT OLD.native_login_email
BEGIN
    SELECT RAISE(ABORT, 'native CLI login email already bound');
END;

UPDATE accounts SET (egress_node, native_config_dir, native_login_email) =
    (SELECT egress_node, native_config_dir, native_login_email
     FROM ama_account_bindings b WHERE b.id = accounts.id);
DROP TABLE ama_account_bindings;

DROP VIEW workspace_test_sessions;
DROP VIEW sessions_at_current_location;
ALTER TABLE sessions ADD COLUMN new_execution_node TEXT
    CHECK (new_execution_node IS NULL OR (
        length(new_execution_node) BETWEEN 1 AND 63 AND new_execution_node != 'local'
        AND new_execution_node NOT GLOB '*[^a-z0-9-]*' AND substr(new_execution_node, 1, 1) != '-'));
UPDATE sessions SET new_execution_node = claude_execution_node WHERE claude_execution_node IS NOT NULL;
ALTER TABLE sessions DROP COLUMN claude_execution_node;
ALTER TABLE sessions RENAME COLUMN new_execution_node TO claude_execution_node;
CREATE VIEW sessions_at_current_location AS
SELECT s.* FROM sessions s JOIN workspaces w ON s.workspace_id = w.id
WHERE s.claude_execution_node IS NULL
   OR (w.archived_at IS NULL AND s.claude_location_grant = w.claude_location_grant);
CREATE VIEW workspace_test_sessions AS SELECT s.* FROM sessions_at_current_location s
WHERE s.workspace_test_allowed=1 AND s.status='running' AND s.node='local'
  AND s.claude_execution_node IS NOT NULL
  AND (SELECT json_extract(e.payload,'$.provider_session_id')=s.provider_session_id
              AND json_extract(e.payload,'$.permission_mode')='default'
       FROM events e WHERE e.session_id=s.id AND e.parent_tool_id IS NULL
         AND json_extract(e.payload,'$.type')='session_started'
       ORDER BY e.seq DESC LIMIT 1);
