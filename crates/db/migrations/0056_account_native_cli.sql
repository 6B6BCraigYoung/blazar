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
