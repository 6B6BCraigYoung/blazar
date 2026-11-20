-- The run directory and relay belong to the notebook. Claude itself runs on
-- the account's original host. Existing sessions keep their recorded topology.
ALTER TABLE sessions ADD COLUMN claude_execution_node TEXT
    CHECK (claude_execution_node IN ('ama-0', 'ama-1'));
