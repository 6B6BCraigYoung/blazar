use serde_json::Value;

pub(super) fn option<'a>(request: &'a Value, key: &str) -> Option<&'a str> {
    request[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Freeze an account chosen through a profile before this request can wait in a queue.
pub(super) async fn pin_profile_account(
    request: &mut Value,
    db: &mut sqlx::SqliteConnection,
) -> sqlx::Result<()> {
    if option(request, "account").is_none()
        && let Some(profile) = option(request, "profile")
    {
        let account: Option<Option<String>> =
            sqlx::query_scalar("SELECT account FROM agents WHERE id=?")
                .bind(profile)
                .fetch_optional(db)
                .await?;
        if let Some(id) = account
            .flatten()
            .filter(|a| !matches!(a.as_str(), "" | "auto"))
        {
            request["account"] = Value::String(id);
        }
    }
    Ok(())
}

pub(super) fn same_account(old: &Value, new: &Value) -> bool {
    let old = option(old, "account").filter(|a| *a != "auto");
    let new = option(new, "account").filter(|a| *a != "auto");
    old == new
}

pub fn editable_request(request: &Value) -> Option<Value> {
    let fields = [
        "text",
        "resume",
        "resume_session",
        "env",
        "disallowed_tools",
        "allowed_tools",
        "require_env",
        "permission_mode",
        "agent",
        "wait_secs",
        "brain",
        "profile",
        "model",
        "effort",
        "images",
        "output_style",
        "fast_mode",
        "thinking",
        "context_file",
        "resume_at_last",
        "retry_thread",
        "account",
        "exclude_accounts",
    ];
    let object = request.as_object()?;
    if object.keys().any(|key| !fields.contains(&key.as_str()))
        || object
            .get("env")
            .is_some_and(|env| !env.is_null() && env.as_object().is_none_or(|env| !env.is_empty()))
    {
        return None;
    }
    Some(request.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queued_edit_payload_retains_images_context_and_options() {
        let request = json!({"text":"hello", "images":[{"media_type":"image/png", "data":"YQ=="}], "context_file":"src/main.rs", "model":"demo-model", "resume_session":"thread-a"});
        assert_eq!(editable_request(&request), Some(request));
    }

    #[test]
    fn queued_edit_payload_never_exposes_environment_or_unknown_fields() {
        assert_eq!(
            editable_request(&json!({"text":"hello", "env":{"DEMO_TOKEN":"test-only"}})),
            None
        );
        assert_eq!(
            editable_request(&json!({"text":"hello", "future_secret":"test-only"})),
            None
        );
    }
}
