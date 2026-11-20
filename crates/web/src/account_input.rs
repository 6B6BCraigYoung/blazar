use serde_json::Value;

pub(crate) const IMPORT_HELP: &str =
    "请在笔记本打开 Blazar.app，选择「账号 → 在本机导入 setup-token…」。";

pub(crate) fn subscription_input(input: &str) -> bool {
    input.contains("sk-ant-oat")
}

fn contains_subscription(value: &Value) -> bool {
    match value {
        Value::String(text) => subscription_input(text),
        Value::Array(items) => items.iter().any(contains_subscription),
        Value::Object(fields) => fields
            .iter()
            .any(|(k, v)| subscription_input(k) || contains_subscription(v)),
        _ => false,
    }
}

/// Only the bundled desktop import window receives personal subscription tokens.
pub(crate) fn blocked_account_request(path: &str, body: &Value) -> bool {
    (path == "/api/accounts" || path.starts_with("/api/accounts/"))
        && (subscription_input(path) || contains_subscription(body))
}

#[cfg(test)]
mod tests {
    use super::blocked_account_request;
    use serde_json::json;

    #[test]
    fn account_writes_reject_misplaced_personal_tokens_before_http() {
        for path in [
            "/api/accounts",
            "/api/accounts/endpoint-test",
            "/api/accounts/fixture/token",
            "/api/accounts/fixture",
        ] {
            for body in [
                json!({"key": "Bearer sk-ant-oat01-fixture"}),
                json!({"token": "sk-ant-oat01-fixture"}),
                json!({"endpoint": {"models": ["sk-ant-oat01-fixture"]}}),
                json!({"native_config_dir": "/fixture/sk-ant-oat01-only"}),
            ] {
                assert!(blocked_account_request(path, &body));
            }
            assert!(!blocked_account_request(
                path,
                &json!({"key":"sk-ant-api03-fixture"})
            ));
            assert!(!blocked_account_request(
                path,
                &json!({"native_login_email":"fixture@example.test"})
            ));
        }
    }
}
