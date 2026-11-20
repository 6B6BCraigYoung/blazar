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
