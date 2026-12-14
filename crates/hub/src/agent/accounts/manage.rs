use std::collections::HashMap;
#[cfg(test)]
use std::path::Path as FsPath;
use std::path::PathBuf;

use axum::extract::ConnectInfo;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use blazar_transport::{ExecSpec, LocalTransport, NodeTransport};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;

use crate::api::Shared;
use crate::state::ServerEvent;

#[cfg(test)]
use super::TOKEN_FILE;
use super::endpoint::{EndpointInput, PRESETS};
use super::probe::{check, shell};
use super::quota::{can_query_quota, refresh_quota};
use super::selection::{model_blocks, running_of, score, windows_of};
use super::{
    Account, PROVIDERS, QUOTA_ONLY, all, default_home, fail, get, mode_key, mode_of, prepare_dir,
    root,
};

const QUOTA_FRESH_MINUTES: i64 = 5;
const LAST_OK_LOOKBACK_HOURS: i64 = 2;

// SQLite keeps CROSS JOIN in this order. Filter the few recent sessions first,
// then seek their events by session_id. A type-first plan visits the entire
// event history on every account refresh, even when all sessions are old.
const LAST_OK_SQL: &str = "SELECT s.account_id, MAX(e.ts)
    FROM sessions s CROSS JOIN events e ON e.session_id = s.id
    WHERE s.created_at > ?1 AND s.account_id IS NOT NULL
      AND e.type IN ('progress', 'assistant_message', 'tool_use', 'thinking')
    GROUP BY s.account_id";

pub async fn list(State(st): State<Shared>) -> Response {
    let now = Utc::now();
    let windows = windows_of(&st).await;
    let running = running_of(&st).await;
    let blocks = model_blocks(&st).await;
    let last: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT account_id, MAX(created_at) FROM sessions WHERE account_id IS NOT NULL GROUP BY account_id",
    )
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    // Model output (text, thinking, tool calls) in a session is proof that a
    // request on that account went through. Only recent sessions matter here.
    let last_ok: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(LAST_OK_SQL)
        .bind((now - Duration::hours(LAST_OK_LOOKBACK_HOURS)).to_rfc3339())
        .fetch_all(st.db.pool())
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let last_run: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT runtime_kind, MAX(created_at) FROM sessions GROUP BY runtime_kind",
    )
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let mut accounts = Vec::new();
    let mut cli = Vec::new();
    for a in all(&st, None).await {
        let w = windows.get(&a.id).cloned().unwrap_or_default();
        let mut v = serde_json::to_value(&a).unwrap_or_default();
        v["stale"] = json!(!super::probe::fresh(a.checked_at.as_deref(), now));
        v["egress_ama"] = json!(a.egress_node.as_deref().is_some_and(crate::link::is_ama));
        v["score"] = json!(score(&w, now));
        v["windows"] = json!(w.iter().filter(|x| x.live(now)).collect::<Vec<_>>());
        v["running"] = json!(running.get(&a.id).copied().unwrap_or(0));
        v["last_used_at"] = json!(last.get(&a.id));
        v["last_ok_at"] = json!(last_ok.get(&a.id));
        if a.provider == "claude"
            && let Some(models) = super::quota::cli_models(&st, &a.id).await
        {
            v["cli_models"] = models;
        }
        if a.kind == "endpoint" {
            v["balance"] = json!(super::endpoint::balance_of(&st, &a.id).await);
            v["route"] = json!(super::quota::route_of(&st, &a).await);
            v["quota_synced_at"] = json!(super::quota::synced_at(&st, &a.id).await);
        }
        v["can_verify"] = json!(super::verify::can_verify(&a));
        v["verify"] = json!(super::verify::last_verdict(&st, &a.id).await);
        v["model_blocks"] = json!(
            blocks
                .get(&a.id)
                .map(|ms| ms
                    .iter()
                    .map(|(m, at)| json!({ "model": m, "observed_at": at }))
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        if QUOTA_ONLY.contains(&a.provider.as_str()) {
            v["last_used_at"] = json!(last_run.get(&a.provider));
            cli.push(v);
        } else {
            accounts.push(v);
        }
    }
    let mut modes = serde_json::Map::new();
    for p in PROVIDERS {
        modes.insert((*p).to_owned(), json!(mode_of(&st, p).await));
    }
    Json(json!({
        "accounts": accounts,
        "cli": cli,
        "modes": modes,
        "root": root(&st).display().to_string(),
        "endpoint_presets": PRESETS,
        "ama_nodes": blazar_transport::ama_nodes(),
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct NewAccount {
    pub native_config_dir: Option<String>,
    pub native_login_email: Option<String>,
    pub egress_node: Option<String>,
    pub provider: String,
    pub label: String,
    #[serde(default)]
    pub token: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub token_file: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub endpoint: Option<EndpointInput>,
    #[serde(default)]
    pub key: Option<String>,
}

pub fn valid_token(s: &str) -> Result<String, String> {
    let t = s.trim();
    if !t.starts_with("sk-ant-oat") {
        return Err("不像是 claude setup-token 生成的 token（应以 sk-ant-oat 开头）".into());
    }
    if t.len() > 512
        || !t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return Err("token 里有多余的字符，确认只复制了 token 本身".into());
    }
    Ok(t.to_owned())
}

#[cfg(test)]
fn write_token(path: &FsPath, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(std::io::Error::other(
            "这个账号引用的是别处的 token，要换就去源头那个 hub 改",
        ));
    }
    #[cfg(unix)]
    {
        let mut pending = tempfile::Builder::new()
            .prefix(".blazar-secret-")
            .tempfile_in(
                path.parent()
                    .ok_or_else(|| std::io::Error::other("账号目录不存在"))?,
            )?;
        pending.write_all(token.as_bytes())?;
        pending.as_file().sync_all()?;
        pending.persist(path)?;
        Ok(())
    }
    #[cfg(not(unix))]
    blazar_core_types::private_storage::write(path, token.as_bytes())
}

fn valid_label(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > 40 || s.chars().any(char::is_control) {
        return Err("名字 1–40 个字".into());
    }
    Ok(s.to_owned())
}

type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

fn local_peer(peer: Peer) -> bool {
    peer.is_some_and(|Extension(ConnectInfo(addr))| addr.ip().is_loopback())
}

const LOCAL_IMPORT_ONLY: &str = "Claude 凭据仅在绑定的 AMA 上使用";

pub async fn create(State(st): State<Shared>, peer: Peer, Json(req): Json<NewAccount>) -> Response {
    if req.token.is_some() || req.token_file.is_some() {
        return fail(StatusCode::FORBIDDEN, LOCAL_IMPORT_ONLY);
    }
    if !PROVIDERS.contains(&req.provider.as_str()) {
        return fail(StatusCode::BAD_REQUEST, "不支持该运行时");
    }
    let label = match valid_label(&req.label) {
        Ok(label) => label,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    if req.endpoint.is_some() {
        return fail(StatusCode::FORBIDDEN, LOCAL_IMPORT_ONLY);
    }
    if req.provider == "claude" {
        if !local_peer(peer) || req.key.is_some() {
            return fail(StatusCode::FORBIDDEN, LOCAL_IMPORT_ONLY);
        }
        let Some(node) = req
            .egress_node
            .as_deref()
            .filter(|n| crate::link::is_ama(n))
        else {
            return fail(StatusCode::BAD_REQUEST, "请选择账号所在的 AMA");
        };
        let Some(dir) = req
            .native_config_dir
            .as_deref()
            .filter(|v| valid_native_dir(v))
        else {
            return fail(StatusCode::BAD_REQUEST, "请输入远端配置目录");
        };
        let email = req.native_login_email.as_deref().and_then(native_email);
        let id = uuid::Uuid::now_v7().to_string();
        let result = sqlx::query("INSERT INTO accounts (id,provider,display_name,auth_mode,status,created_at,egress_node,native_config_dir,native_login_email,workspace_grant_revision) VALUES (?,'claude',?,'token','unknown',?,?,?,?,1)")
            .bind(&id).bind(label).bind(Utc::now().to_rfc3339()).bind(node).bind(dir).bind(email).execute(st.db.pool()).await;
        if let Err(e) = result {
            return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        st.emit(ServerEvent::AccountsChanged);
        return Json(get(&st, &id).await).into_response();
    }
    if req.egress_node.is_some() {
        return fail(StatusCode::BAD_REQUEST, "账号出口无效");
    }
    match create_managed_account(&st, &req.provider, &label).await {
        Ok(account) => Json(account).into_response(),
        Err(error) => fail(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// Only the local credential window receives this input. No Hub route dispatches it.
pub enum LocalSubscriptionImport {
    Create { label: String, egress_node: String },
    Replace { account_id: String },
}

pub async fn import_subscription(
    st: &Shared,
    request: LocalSubscriptionImport,
    token: String,
) -> Result<Account, String> {
    let token = valid_token(&token)?;
    let (id, node) = match &request {
        LocalSubscriptionImport::Create { label, egress_node } => {
            let label = valid_label(label)?;
            if !crate::link::is_ama(egress_node) {
                return Err("请选择账号所在的 AMA".into());
            }
            let id = uuid::Uuid::now_v7().to_string();
            sqlx::query("INSERT INTO accounts (id,provider,display_name,auth_mode,status,created_at,egress_node,workspace_grant_revision) VALUES (?,'claude',?,'token','unknown',?,?,1)")
                .bind(&id).bind(label).bind(Utc::now().to_rfc3339()).bind(egress_node)
                .execute(st.db.pool()).await.map_err(|e| e.to_string())?;
            (id, egress_node.clone())
        }
        LocalSubscriptionImport::Replace { account_id } => {
            let node: Option<Option<String>> = sqlx::query_scalar(
                "SELECT egress_node FROM accounts WHERE id = ?1 AND provider = 'claude' AND auth_mode = 'token'",
            )
            .bind(account_id)
            .fetch_optional(st.db.pool())
            .await
            .map_err(|e| e.to_string())?;
            match node.flatten().as_deref() {
                Some(node) if crate::link::is_ama(node) => (account_id.clone(), node.to_owned()),
                Some(_) => return Err("该账号没有绑定的 AMA".into()),
                None => return Err("没有这个账号".into()),
            }
        }
    };
    #[cfg(unix)]
    let stored = crate::agent::ama_egress::store(st, &id, "token", token.as_bytes()).await;
    #[cfg(not(unix))]
    let stored: Result<(), String> = Err("Claude 凭据仅在支持 Unix socket 的机器上使用".into());
    if let Err(e) = stored {
        if matches!(request, LocalSubscriptionImport::Create { .. }) {
            let _ = sqlx::query("DELETE FROM accounts WHERE id = ?1")
                .bind(&id)
                .execute(st.db.pool())
                .await;
        }
        return Err(format!("无法把凭据写入 {node}：{e}"));
    }
    if matches!(request, LocalSubscriptionImport::Replace { .. }) {
        // Replacing the credential revokes every authorization the old one issued.
        sqlx::query(
            "UPDATE accounts SET status = 'unknown', checked_at = NULL,
                    workspace_grant_revision = workspace_grant_revision + 1
             WHERE id = ?1",
        )
        .bind(&id)
        .execute(st.db.pool())
        .await
        .map_err(|e| e.to_string())?;
    }
    st.emit(ServerEvent::AccountsChanged);
    get(st, &id)
        .await
        .ok_or_else(|| "账号写入后读不回来".into())
}

/// Never resolve a subscription file via an arbitrary path stored in an old account.
async fn create_managed_account(
    st: &Shared,
    provider: &str,
    label: &str,
) -> anyhow::Result<Account> {
    let id = uuid::Uuid::now_v7().to_string();
    let dir = root(st).join(provider).join(&id);
    let shared = st.services.local(|| default_home(provider)).flatten();
    let (provider_owned, d) = (provider.to_owned(), dir.clone());
    let write =
        tokio::task::spawn_blocking(move || prepare_dir(&provider_owned, &d, shared.as_deref()))
            .await?;
    if let Err(error) = write {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(error.into());
    }
    let res = sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, egress_node)
         VALUES (?1, ?2, ?3, 'cli', 'logged_out', ?4, ?5, NULL)",
    )
    .bind(&id).bind(provider).bind(label)
    .bind(dir.display().to_string()).bind(Utc::now().to_rfc3339())
    .execute(st.db.pool()).await;
    if let Err(error) = res {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(error.into());
    }
    st.emit(ServerEvent::AccountsChanged);
    get(st, &id)
        .await
        .ok_or_else(|| anyhow::anyhow!("账号写入后读不回来"))
}

#[derive(Deserialize)]
pub struct NewToken {
    pub token: String,
}

#[derive(Deserialize)]
pub struct NativeRecovery {
    pub workspace_grant_revision: i64,
    pub checked_at: Option<String>,
}

pub async fn recover_native(
    State(st): State<Shared>,
    Path(id): Path<String>,
    peer: Peer,
    Json(seen): Json<NativeRecovery>,
) -> Response {
    if !local_peer(peer) {
        return fail(StatusCode::FORBIDDEN, "请在笔记本确认恢复使用此账号");
    }
    let Some(account) = get(&st, &id).await else {
        return fail(StatusCode::NOT_FOUND, "没有这个账号");
    };
    if account.native_binding_tag().is_none() || account.linked.is_some() {
        return fail(
            StatusCode::CONFLICT,
            "此操作仅适用于已登记的原生 Claude 账号",
        );
    }
    // Local acknowledgement only. Old runs and queued messages retain the previous grant.
    let result = sqlx::query(
        "UPDATE accounts SET status = 'unknown', checked_at = NULL,
                workspace_grant_revision = workspace_grant_revision + 1
         WHERE id = ?1 AND workspace_grant_revision = ?2 AND checked_at IS ?3
           AND disabled = 0 AND status = 'logged_out' AND provider = 'claude'
           AND auth_mode = 'token' AND egress_node IN (SELECT value FROM json_each(?4))
           AND native_config_dir IS NOT NULL",
    )
    .bind(&id)
    .bind(seen.workspace_grant_revision)
    .bind(seen.checked_at)
    .bind(crate::link::ama_roster_json())
    .execute(st.db.pool())
    .await;
    match result {
        Ok(r) if r.rows_affected() == 1 => {
            st.emit(ServerEvent::AccountsChanged);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(_) => fail(StatusCode::CONFLICT, "账号状态已变化，请刷新后查看"),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn set_token(
    State(st): State<Shared>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let _ = (st, id, request);
    fail(StatusCode::FORBIDDEN, LOCAL_IMPORT_ONLY)
}

#[derive(Deserialize)]
pub struct Patch {
    pub native_config_dir: Option<String>,
    pub native_login_email: Option<String>,
    pub egress_node: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub disabled: Option<bool>,

    #[serde(default)]
    pub plan: Option<String>,
}

pub const PLANS: &[&str] = &["pro", "max5x", "max20x", "team", "enterprise"];

pub(super) fn valid_native_dir(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|relative| {
        relative
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
            && !path.chars().any(char::is_control)
    })
}

pub(super) fn native_email(value: &str) -> Option<String> {
    let email = value.trim();
    let (name, domain) = email.split_once('@')?;
    if email.len() > 254
        || name.is_empty()
        || name.len() > 64
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains("..")
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || ".!#$%&'*+-/=?^_`{|}~".contains(c))
        || domain.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
    {
        return None;
    }
    Some(email.to_ascii_lowercase())
}

pub async fn update(
    State(st): State<Shared>,
    Path(id): Path<String>,
    peer: Peer,
    Json(p): Json<Patch>,
) -> Response {
    if (p.egress_node.is_some() || p.native_config_dir.is_some() || p.native_login_email.is_some())
        && !local_peer(peer)
    {
        return fail(StatusCode::FORBIDDEN, "请在笔记本设置账号的执行环境");
    }
    let Some(account) = get(&st, &id).await else {
        return fail(StatusCode::NOT_FOUND, "没有这个账号");
    };
    if p.native_config_dir.is_some() || p.native_login_email.is_some() {
        if p.native_config_dir
            .as_deref()
            .is_some_and(|dir| !valid_native_dir(dir))
        {
            return fail(
                StatusCode::BAD_REQUEST,
                "请输入 AMA 上原生 CLI 配置目录的规范绝对路径",
            );
        }
        if account.provider != "claude" || account.kind != "token" || account.linked.is_some() {
            return fail(
                StatusCode::CONFLICT,
                "只能为本机导入的 Claude 账号登记原生 CLI",
            );
        }
    }
    let native_login_email = match p.native_login_email.as_deref().map(native_email) {
        Some(None) => {
            return fail(
                StatusCode::BAD_REQUEST,
                "请输入原 AMA 上此 Claude 账号的登录邮箱",
            );
        }
        value => value.flatten(),
    };
    let label = match p.label.as_deref().map(valid_label).transpose() {
        Ok(l) => l,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    if let Some(plan) = p.plan.as_deref().filter(|x| !x.is_empty())
        && !PLANS.contains(&plan)
    {
        return fail(StatusCode::BAD_REQUEST, format!("未知订阅 {plan}"));
    }
    if p.egress_node
        .as_deref()
        .is_some_and(|n| !crate::link::is_ama(n))
    {
        return fail(StatusCode::BAD_REQUEST, "账号出口无效");
    }
    let result = sqlx::query(
        "UPDATE accounts SET egress_node = COALESCE(egress_node, ?5),
                native_config_dir = COALESCE(native_config_dir, ?6),
                native_login_email = COALESCE(native_login_email, ?7),
                workspace_grant_revision = workspace_grant_revision + CASE
                    WHEN native_login_email IS NULL AND ?7 IS NOT NULL THEN 1
                    WHEN provider = 'claude' AND auth_mode = 'token' AND ?3 IS NOT NULL AND disabled != ?3 THEN 1
                    ELSE 0 END,
                display_name = COALESCE(?2, display_name),
                disabled = COALESCE(?3, disabled),
                plan = CASE WHEN ?4 IS NULL THEN plan WHEN ?4 = '' THEN NULL ELSE ?4 END
         WHERE id = ?1 AND (?5 IS NULL OR (auth_mode = 'token' AND (egress_node IS NULL OR egress_node = ?5)))
           AND (?6 IS NULL OR (provider = 'claude' AND auth_mode = 'token'
                AND COALESCE(egress_node, ?5) IS NOT NULL
                AND (native_config_dir IS NULL OR native_config_dir = ?6)))
           AND (?7 IS NULL OR (provider = 'claude' AND auth_mode = 'token' AND COALESCE(native_config_dir, ?6) IS NOT NULL
                AND (native_login_email IS NULL OR native_login_email = ?7)))",
    )
    .bind(&id)
    .bind(label)
    .bind(p.disabled.map(i64::from))
    .bind(p.plan.as_deref())
    .bind(&p.egress_node)
    .bind(&p.native_config_dir)
    .bind(native_login_email)
    .execute(st.db.pool())
    .await;
    match result {
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return fail(
                StatusCode::CONFLICT,
                "这台 AMA 上的 CLI 配置目录已绑定其他账号",
            );
        }
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Ok(r) if r.rows_affected() == 0 => {
            return fail(
                StatusCode::CONFLICT,
                "账号须先登记原 AMA 和 CLI 配置目录，已绑定的目录和登录邮箱均固定",
            );
        }
        Ok(_) => {}
    }
    st.emit(ServerEvent::AccountsChanged);
    get(&st, &id).await.map_or_else(
        || fail(StatusCode::NOT_FOUND, "没有这个账号"),
        |a| Json(a).into_response(),
    )
}

pub async fn remove(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let Some(a) = get(&st, &id).await else {
        return fail(StatusCode::NOT_FOUND, "没有这个账号");
    };
    let Some(dir) = a.config_dir.clone() else {
        return fail(StatusCode::CONFLICT, "默认账号不能删除，可以停用");
    };
    if running_of(&st).await.get(&id).copied().unwrap_or(0) > 0 {
        return fail(
            StatusCode::CONFLICT,
            "还有会话在用这个账号，等它结束或先中断",
        );
    }

    let logout = match a.provider.as_str() {
        "claude" => "auth logout",
        _ => "logout",
    };
    if let Some((k, v)) = a
        .env()
        .filter(|_| a.kind == "login" && a.provider != "claude")
    {
        let spec = ExecSpec::new("bash")
            .arg("-lc")
            .arg(shell(&a.provider, &format!("{logout} >/dev/null 2>&1")))
            .env(k, v);
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            LocalTransport.exec(spec),
        )
        .await;
    }
    let dir = PathBuf::from(dir);
    if dir.starts_with(root(&st)) && dir.is_dir() {
        let d = dir.clone();
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(d)).await {
            tracing::warn!(target: "blazar::accounts", "删除账号目录 {} 失败: {e}", dir.display());
        }
    }
    let pool = st.db.pool();
    let _ = sqlx::query("DELETE FROM rate_limit_snapshots WHERE account_id = ?1")
        .bind(&id)
        .execute(pool)
        .await;
    super::endpoint::forget_balance(&st, &id).await;
    let _ = sqlx::query("DELETE FROM accounts WHERE id = ?1")
        .bind(&id)
        .execute(pool)
        .await;
    let _ = sqlx::query("UPDATE agents SET account = NULL WHERE account = ?1")
        .bind(&id)
        .execute(pool)
        .await;
    if mode_of(&st, &a.provider).await == id {
        let _ = crate::office::kv_put(&st, &mode_key(&a.provider), &json!("")).await;
    }
    st.emit(ServerEvent::AccountsChanged);
    StatusCode::NO_CONTENT.into_response()
}

pub async fn check_one(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let Some(a) = get(&st, &id).await else {
        return fail(StatusCode::NOT_FOUND, "没有这个账号");
    };
    match check(&st, &a).await {
        Some(a) => Json(a).into_response(),
        None => fail(StatusCode::NOT_FOUND, "没有这个账号"),
    }
}

pub async fn check_all(State(st): State<Shared>) -> Response {
    let list = all(&st, None).await;
    let checks = list.iter().map(|a| check(&st, a));
    let n = futures::future::join_all(checks).await.len();

    let now = Utc::now();
    let windows = windows_of(&st).await;
    let stale = |a: &Account| {
        windows.get(&a.id).is_none_or(|ws| {
            ws.iter().all(|w| {
                DateTime::parse_from_rfc3339(&w.observed_at).is_ok_and(|t| {
                    t.with_timezone(&Utc) + Duration::minutes(QUOTA_FRESH_MINUTES) < now
                })
            })
        })
    };
    let due: Vec<Account> = all(&st, None)
        .await
        .into_iter()
        .filter(|a| {
            a.kind != "token"
                && can_query_quota(a)
                && !a.disabled
                && a.status != "logged_out"
                && stale(a)
        })
        .collect();
    let refreshed = futures::future::join_all(due.iter().map(|a| refresh_quota(&st, a))).await;
    Json(json!({ "checked": n, "quota": refreshed.iter().filter(|r| r.is_ok()).count() }))
        .into_response()
}

pub async fn clear_model_block(
    State(st): State<Shared>,
    Path((id, model)): Path<(String, String)>,
) -> Response {
    let _ = sqlx::query("DELETE FROM account_model_blocks WHERE account_id = ?1 AND model = ?2")
        .bind(&id)
        .bind(&model)
        .execute(st.db.pool())
        .await;
    st.emit(ServerEvent::AccountsChanged);
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn last_ok_seeks_events_for_recent_sessions_only() -> sqlx::Result<()> {
        use sqlx::Connection;

        let mut db = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
        sqlx::raw_sql(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, account_id TEXT, created_at TEXT);
             CREATE TABLE events (session_id TEXT, type TEXT, ts TEXT, seq INTEGER);
             CREATE INDEX idx_events_type_ts ON events(type, ts);
             CREATE INDEX idx_events_session_type ON events(session_id, type, seq);
             INSERT INTO sessions VALUES
               ('a', 'one', '11'), ('b', 'one', '12'), ('c', 'two', '10'), ('d', NULL, '12');
             INSERT INTO events VALUES
               ('a','thinking','12',1), ('b','tool_use','13',1), ('b','user_message','14',2),
               ('c','assistant_message','15',1), ('d','progress','16',1);",
        )
        .execute(&mut db)
        .await?;
        let result: Vec<(String, String)> = sqlx::query_as(LAST_OK_SQL)
            .bind("10")
            .fetch_all(&mut db)
            .await?;
        assert_eq!(result, vec![("one".to_owned(), "13".to_owned())]);

        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(&format!("EXPLAIN QUERY PLAN {LAST_OK_SQL}"))
                .bind("10")
                .fetch_all(&mut db)
                .await?;
        assert!(
            plan.iter().any(|(_, _, _, detail)| {
                detail.contains("SEARCH e ") && detail.contains("session_id=?")
            }),
            "expected an event lookup per session, got {plan:?}"
        );
        Ok(())
    }

    #[test]
    fn only_setup_tokens_are_accepted() {
        assert_eq!(
            valid_token("  sk-ant-oat01-AbC_d-9\n").unwrap(),
            "sk-ant-oat01-AbC_d-9"
        );
        assert!(
            valid_token("sk-ant-api03-xyz").is_err(),
            "API key 不是订阅 token"
        );
        assert!(valid_token("sk-ant-oat01-abc def").is_err());
        assert!(valid_token("export CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_token_is_read_through_but_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("host-account");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join(TOKEN_FILE), "sk-ant-oat01-host\n").unwrap();
        let mine = tmp.path().join("mine");
        std::fs::create_dir_all(&mine).unwrap();
        let target = source.join(TOKEN_FILE);
        std::os::unix::fs::symlink(&target, mine.join(TOKEN_FILE)).unwrap();
        assert_eq!(
            std::fs::read_to_string(mine.join(TOKEN_FILE))
                .unwrap()
                .trim(),
            "sk-ant-oat01-host"
        );
        assert_eq!(
            super::super::linked_from(&mine.display().to_string()).as_deref(),
            Some(target.display().to_string().as_str())
        );
        assert!(write_token(&mine.join(TOKEN_FILE), "sk-ant-oat01-new").is_err());
        assert_eq!(
            std::fs::read_to_string(source.join(TOKEN_FILE)).unwrap(),
            "sk-ant-oat01-host\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ama_2_imports_into_the_isolated_egress_store() {
        let staging = tempfile::tempdir().unwrap();
        let st = crate::state::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, staging.path().to_path_buf()),
            crate::services::Services::Isolated,
        );
        let created = import_subscription(
            &st,
            LocalSubscriptionImport::Create {
                label: "claude-C".into(),
                egress_node: "ama-2".into(),
            },
            "sk-ant-oat01-fixture".into(),
        )
        .await
        .unwrap();
        assert_eq!(created.egress_node.as_deref(), Some("ama-2"));
        let stored = staging
            .path()
            .join("egress")
            .join(&created.id)
            .join("token.json");
        assert_eq!(std::fs::read(&stored).unwrap(), b"sk-ant-oat01-fixture");
        let replaced = import_subscription(
            &st,
            LocalSubscriptionImport::Replace {
                account_id: created.id.clone(),
            },
            "sk-ant-oat01-rotated".into(),
        )
        .await
        .unwrap();
        assert_eq!(replaced.id, created.id);
        assert_eq!(std::fs::read(&stored).unwrap(), b"sk-ant-oat01-rotated");
        for other in ["ama-3", "AMA-2", "ama-2 ", "local"] {
            let refused = import_subscription(
                &st,
                LocalSubscriptionImport::Create {
                    label: "x".into(),
                    egress_node: other.into(),
                },
                "sk-ant-oat01-fixture".into(),
            )
            .await;
            assert!(refused.is_err(), "{other:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(TOKEN_FILE);
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_token(&path, "sk-ant-oat01-new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sk-ant-oat01-new");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
