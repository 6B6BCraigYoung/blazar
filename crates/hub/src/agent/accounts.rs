use std::path::{Path as FsPath, PathBuf};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::Row;

use crate::api::Shared;

mod cli_quota;
pub mod endpoint;
mod failover;
mod login;
mod manage;
mod mode;
mod probe;
mod quota;
pub mod selection;
mod verify;

pub use endpoint::{Endpoint, KEY_FILE};
pub use failover::{
    CONTINUE_TEXT, model_only_limit, note_failure, note_rate_limit, on_run_finished, retry_request,
};
pub use login::{LoginQuery, login_ws, node_login_ws};
pub use manage::{
    LocalSubscriptionImport, NewAccount, NewToken, PLANS, Patch, check_all, check_one,
    clear_model_block, create, import_subscription, list, recover_native, remove, set_token,
    update, valid_token,
};
pub use mode::{GlobalBody, Mode, global_get, global_put, set_mode};
pub use probe::{
    FRESH_HOURS, Probe, check_on_start, fresh, parse_claude_status, parse_codex_status, probe,
};
#[cfg(test)]
pub use quota::vouch_direct_egress_for_test;
pub use quota::{
    Quota, cli_models, note_cli_models, note_quota_headers, parse_codex_rate_limits,
    parse_oauth_usage, parse_quota_headers, quota, quota_all, verify_direct_egress,
};
pub use selection::{
    Candidate, Chosen, SeatInfo, Window, best, model_family, outlook, resolve, score, seats,
};
pub use verify::{Outcome as VerifyOutcome, Verdict, verify_one};

pub const PROVIDERS: &[&str] = &["claude", "codex"];

pub const QUOTA_ONLY: &[&str] = &["devin", "droid"];

pub const TOKEN_FILE: &str = ".blazar-oauth-token";
pub(crate) const NATIVE_ENROLLMENT_REQUIRED: &str =
    "请在笔记本账号页为已导入的 setup-token 登记原 AMA、已有 Claude 配置目录和登录邮箱";

#[must_use]
pub fn env_key(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "codex" => Some("CODEX_HOME"),
        _ => None,
    }
}

fn default_id(provider: &str) -> String {
    format!("{provider}-default")
}

fn mode_key(provider: &str) -> String {
    format!("accounts.mode.{provider}")
}

fn shared_items(provider: &str) -> &'static [(&'static str, bool)] {
    match provider {
        "claude" => &[
            ("settings.json", false),
            ("keybindings.json", false),
            ("CLAUDE.md", false),
            ("skills", false),
            ("commands", false),
            ("agents", false),
            ("projects", true),
            ("history.jsonl", false),
        ],
        "codex" => &[
            ("config.toml", false),
            ("AGENTS.md", false),
            ("prompts", false),
            ("skills", false),
            ("rules", false),
            ("sessions", true),
            ("history.jsonl", false),
        ],
        _ => &[],
    }
}

pub(crate) fn default_home(provider: &str) -> Option<PathBuf> {
    if let Some(dir) = env_key(provider)
        .and_then(std::env::var_os)
        .filter(|v| !v.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join(match provider {
        "claude" => ".claude",
        _ => ".codex",
    }))
}

#[cfg(unix)]
pub fn prepare_dir(
    provider: &str,
    dir: &FsPath,
    shared_from: Option<&FsPath>,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let Some(src) = shared_from.filter(|s| s.is_dir()) else {
        return Ok(());
    };
    for (name, ensure) in shared_items(provider) {
        let from = src.join(name);
        let to = dir.join(name);
        if to.symlink_metadata().is_ok() {
            continue;
        }
        if !from.exists() {
            if !ensure {
                continue;
            }
            std::fs::create_dir_all(&from)?;
        }
        std::os::unix::fs::symlink(&from, &to)?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn prepare_dir(
    _provider: &str,
    dir: &FsPath,
    _shared_from: Option<&FsPath>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    blazar_core_types::private_storage::protect_directory(dir)
}

fn root(st: &Shared) -> PathBuf {
    st.mesh_ctx
        .staging_dir
        .parent()
        .map_or_else(std::env::temp_dir, FsPath::to_path_buf)
        .join("accounts")
}

#[derive(Debug, Clone, Serialize)]
pub struct Account {
    pub native_config_dir: Option<String>,
    pub native_login_email: Option<String>,
    pub workspace_grant_revision: i64,
    pub egress_node: Option<String>,
    pub id: String,
    pub provider: String,
    pub label: String,
    pub config_dir: Option<String>,
    pub email: Option<String>,
    pub plan: Option<String>,

    pub status: String,
    pub disabled: bool,
    pub checked_at: Option<String>,
    pub created_at: String,

    pub builtin: bool,

    pub kind: String,

    pub linked: Option<String>,

    pub endpoint: Option<Endpoint>,
}

/// Identifies the explicitly enrolled CLI location and its current workspace grant.
#[must_use]
pub fn native_binding_tag(
    account: &str,
    node: &str,
    dir: &str,
    email: &str,
    revision: i64,
) -> String {
    let mut hash = Sha256::new();
    hash.update(b"blazar/claude/native-cli-binding/v1\0");
    for field in [account, node, dir, email] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    hash.update(revision.to_be_bytes());
    format!("{:x}", hash.finalize())
}

pub(crate) fn valid_native_identity(dir: &str, email: &str) -> bool {
    manage::valid_native_dir(dir)
        && (email.is_empty() || manage::native_email(email).as_deref() == Some(email))
}

impl Account {
    pub fn native_binding_tag(&self) -> Option<String> {
        if self.provider != "claude" || self.kind != "token" || self.linked.is_some() {
            return None;
        }
        let dir = self.native_config_dir.as_deref()?;
        let email = self.native_login_email.as_deref().unwrap_or_default();
        if !valid_native_identity(dir, email) {
            return None;
        }
        Some(native_binding_tag(
            &self.id,
            self.egress_node
                .as_deref()
                .filter(|n| crate::link::is_ama(n))?,
            dir,
            email,
            self.workspace_grant_revision,
        ))
    }

    pub(crate) fn usable(&self) -> bool {
        !self.disabled
            && self.status != "logged_out"
            && (self.provider != "claude"
                || self.endpoint.is_some()
                || self.native_binding_tag().is_some())
    }

    fn env(&self) -> Option<(String, String)> {
        let key = env_key(&self.provider)?;
        self.config_dir.clone().map(|d| (key.to_owned(), d))
    }

    fn token_file(&self) -> Option<PathBuf> {
        (self.kind == "token" && self.native_login_email.is_none())
            .then(|| {
                self.config_dir
                    .as_ref()
                    .map(|d| PathBuf::from(d).join(TOKEN_FILE))
            })
            .flatten()
    }

    fn secret_file(&self) -> Option<(String, PathBuf)> {
        let dir = PathBuf::from(self.config_dir.as_ref()?);
        match self.kind.as_str() {
            "endpoint" => Some((endpoint::KEY_ENV.to_owned(), dir.join(KEY_FILE))),
            _ => None,
        }
    }
}

/// Inventory and general machine health never need an enrolled Claude identity.
pub(crate) async fn has_ama_accounts(st: &crate::state::AppState) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE provider='claude' AND auth_mode='token' AND egress_node IS NOT NULL)",
    ).fetch_one(st.db.pool()).await.unwrap_or(true)
}

fn linked_from(dir: &str) -> Option<String> {
    std::fs::read_link(PathBuf::from(dir).join(TOKEN_FILE))
        .ok()
        .map(|p| p.display().to_string())
}

pub(crate) fn from_row(r: &sqlx::sqlite::SqliteRow) -> Account {
    let config_dir: Option<String> = r.try_get("config_dir").ok().flatten();
    let kind = match r.try_get::<String, _>("auth_mode").as_deref() {
        Ok("token") => "token",
        Ok("endpoint") => "endpoint",
        _ => "login",
    };
    let endpoint = r
        .try_get::<Option<String>, _>("endpoint")
        .ok()
        .flatten()
        .filter(|_| kind == "endpoint")
        .and_then(|raw| serde_json::from_str::<Endpoint>(&raw).ok())
        .map(endpoint::settled);
    Account {
        native_config_dir: r.get("native_config_dir"),
        native_login_email: r.get("native_login_email"),
        workspace_grant_revision: r.get("workspace_grant_revision"),
        egress_node: r.get("egress_node"),
        endpoint,
        linked: config_dir
            .as_deref()
            .filter(|_| kind == "token")
            .and_then(linked_from),
        id: r.try_get("id").unwrap_or_default(),
        provider: r.try_get("provider").unwrap_or_default(),
        label: r.try_get("display_name").unwrap_or_default(),
        builtin: config_dir.is_none(),
        config_dir,
        email: r.try_get("email").ok().flatten(),
        plan: r.try_get("plan").ok().flatten(),
        status: r.try_get("status").unwrap_or_default(),
        disabled: r.try_get::<i64, _>("disabled").unwrap_or(0) != 0,
        checked_at: r.try_get("checked_at").ok().flatten(),
        created_at: r.try_get("created_at").unwrap_or_default(),
        kind: kind.to_owned(),
    }
}

pub async fn get(st: &Shared, id: &str) -> Option<Account> {
    sqlx::query("SELECT * FROM accounts WHERE id = ?1")
        .bind(id)
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten()
        .map(|r| from_row(&r))
}

pub(crate) async fn endpoints(st: &Shared) -> Vec<Account> {
    all(st, Some("claude"))
        .await
        .into_iter()
        .filter(|a| a.kind == "endpoint")
        .collect()
}

async fn all(st: &Shared, provider: Option<&str>) -> Vec<Account> {
    sqlx::query(
        "SELECT * FROM accounts WHERE (?1 IS NULL OR provider = ?1)
         ORDER BY provider, config_dir IS NOT NULL, created_at",
    )
    .bind(provider)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
    .iter()
    .map(from_row)
    .collect()
}

async fn mode_of(st: &Shared, provider: &str) -> String {
    crate::office::kv_get(st, &mode_key(provider))
        .await
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn fail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_tag_format_survives_restarts_and_distinguishes_field_boundaries() {
        assert_eq!(
            native_binding_tag(
                "acct",
                "ama-0",
                "/fixture/.claude",
                "fixture@example.test",
                3
            ),
            "6c0aad8db35ea0383df6c4eac92921afe40016cfc902440bfbedd5f6390c94a3"
        );
        assert_ne!(
            native_binding_tag("ab", "c", "d", "e", 3),
            native_binding_tag("a", "bc", "d", "e", 3)
        );
    }

    #[cfg(unix)]
    #[test]
    fn account_dir_links_shared_config_but_not_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".claude");
        std::fs::create_dir_all(home.join("skills")).unwrap();
        std::fs::write(home.join("settings.json"), "{}").unwrap();
        std::fs::write(home.join(".credentials.json"), "secret").unwrap();
        let dir = tmp.path().join("accounts/claude/x");

        prepare_dir("claude", &dir, Some(&home)).unwrap();
        prepare_dir("claude", &dir, Some(&home)).unwrap();

        for name in ["settings.json", "skills", "projects"] {
            assert!(
                dir.join(name).symlink_metadata().unwrap().is_symlink(),
                "{name}"
            );
        }
        assert!(
            home.join("projects").is_dir(),
            "会话历史目录要先建出来，账号之间才能续接"
        );
        assert!(!dir.join(".credentials.json").exists());
        assert!(!dir.join("CLAUDE.md").exists());

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            home.join("settings.json").exists(),
            "删账号不能删到共享的原文件"
        );
    }
}
