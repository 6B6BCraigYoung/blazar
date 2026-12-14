use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::api::Shared;
use crate::state::ServerEvent;

use super::cli_quota::{refresh_devin, refresh_droid};
use super::failover::upsert_window;
use super::probe::shell;
use super::selection::windows_of;
use super::{Account, QUOTA_ONLY, all, fail, get};

pub async fn quota_all(State(st): State<Shared>) -> Response {
    let due: Vec<Account> = all(&st, None)
        .await
        .into_iter()
        .filter(|a| can_query_quota(a) && !a.disabled && a.status != "logged_out")
        .collect();
    let results = futures::future::join_all(due.iter().map(|a| refresh_quota(&st, a))).await;
    let failed: Vec<Value> = due
        .iter()
        .zip(&results)
        .filter_map(|(a, r)| {
            r.as_ref()
                .err()
                .map(|e| json!({ "id": a.id, "label": a.label, "error": e }))
        })
        .collect();
    Json(json!({
        "refreshed": results.iter().filter(|r| r.is_ok()).count(),
        "total": due.len(),
        "failed": failed,
    }))
    .into_response()
}

pub async fn quota(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let Some(a) = get(&st, &id).await else {
        return fail(StatusCode::NOT_FOUND, "没有这个账号");
    };
    if a.disabled {
        return fail(StatusCode::CONFLICT, "账号已停用");
    }
    if a.provider == "claude" && a.kind == "token" {
        let now = Utc::now();
        let mut windows = windows_of(&st).await.remove(&a.id).unwrap_or_default();
        windows.retain(|w| w.live(now));
        if windows.is_empty() {
            return fail(
                StatusCode::CONFLICT,
                "setup-token 仅用于模型请求。当前没有有效的额度记录，Claude 会话上报额度后会显示。",
            );
        }
        return Json(json!({
            "ok": true, "refreshed": false, "source": "cache", "windows": windows,
            "message": "已读取保存的额度记录。新数据会在 Claude 会话上报额度时更新。",
        }))
        .into_response();
    }
    if !can_query_quota(&a) {
        return fail(
            StatusCode::CONFLICT,
            "浏览器登录的 Claude 账号查不了额度，跑一次会话就会更新",
        );
    }
    match refresh_quota(&st, &a).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Quota {
    pub windows: Vec<(String, f64, Option<String>)>,
    pub rejected: bool,
    pub reset: Option<String>,
}

fn window_name(key: &str) -> Option<String> {
    let (n, rest) = key.split_at(key.find(|c: char| !c.is_ascii_digit())?);
    if n.is_empty() {
        return None;
    }
    let (unit, scope) = rest.split_at(1);
    if !scope.is_empty() && !scope.starts_with('_') {
        return None;
    }
    let base = match (n, unit) {
        ("5", "h") => "five_hour".to_owned(),
        ("7", "d") => "seven_day".to_owned(),
        (n, "h") => format!("{n}_hour"),
        (n, "d") => format!("{n}_day"),
        _ => return None,
    };
    Some(format!("{base}{scope}"))
}

#[must_use]
pub fn parse_quota_headers(raw: &str) -> Quota {
    const P: &str = "anthropic-ratelimit-unified-";
    let mut h: HashMap<String, String> = HashMap::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            if let Some(rest) = k.strip_prefix(P) {
                h.insert(rest.to_owned(), v.trim().to_owned());
            }
        }
    }
    let at = |k: &str| {
        h.get(k)
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|t| DateTime::from_timestamp(t, 0))
            .map(|t| t.to_rfc3339())
    };
    let mut windows: Vec<(String, f64, Option<String>)> = h
        .iter()
        .filter_map(|(k, v)| {
            let key = k.strip_suffix("-utilization")?;
            let name = window_name(key)?;
            Some((name, v.parse().ok()?, at(&format!("{key}-reset"))))
        })
        .collect();
    windows.sort_by(|a, b| a.0.cmp(&b.0));
    Quota {
        windows,
        rejected: h.get("status").is_some_and(|s| s == "rejected"),
        reset: at("reset"),
    }
}

pub(super) fn can_query_quota(a: &Account) -> bool {
    a.provider == "codex" || QUOTA_ONLY.contains(&a.provider.as_str()) || peer_source(a).is_some()
}

pub(super) async fn refresh_quota(st: &Shared, a: &Account) -> Result<(), String> {
    if let Some(src) = peer_source(a) {
        return refresh_from_peer(st, a, src).await;
    }
    match a.provider.as_str() {
        "codex" => refresh_codex_quota(st, a).await,
        "devin" => refresh_devin(st, a).await,
        "droid" => refresh_droid(st, a).await,
        _ => Err("此账号不支持主动查询额度".into()),
    }
}

fn peer_source(a: &Account) -> Option<&super::endpoint::QuotaSource> {
    (a.provider == "claude" && a.kind == "endpoint")
        .then(|| a.endpoint.as_ref()?.quota.as_ref())
        .flatten()
}

/// A direct endpoint account (e.g. ep-ama-*, 127.0.0.1:7890 → ali) hands its
/// key to the workspace and talks to the peer hub on its own, so this hub
/// never sees which AMA the traffic leaves through. Before such a session
/// starts, ask the peer: its account must exist, be usable and be bound to an
/// AMA on the peer's enabled roster. Anything else — including not being able
/// to ask — refuses the start. A good answer is remembered for 2 minutes.
static DIRECT_OK: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
    std::sync::OnceLock::new();

/// Tests have no peer hub to ask: record that it vouched for `account`.
#[cfg(test)]
pub fn vouch_direct_egress_for_test(account: &str) {
    if let Ok(mut m) = DIRECT_OK.get_or_init(Default::default).lock() {
        m.insert(account.to_owned(), std::time::Instant::now());
    }
}

pub async fn verify_direct_egress(st: &Shared, a: &Account) -> Result<(), String> {
    use std::time::{Duration, Instant};
    const FRESH: Duration = Duration::from_secs(120);
    let Some(e) = a.endpoint.as_ref().filter(|e| e.direct) else {
        return Ok(());
    };
    if a.provider != "claude" {
        return Ok(());
    }
    let src = e.quota.as_ref().ok_or_else(|| {
        format!(
            "直连端点账号 {} 没有登记对端 hub（quota.node / quota.account），无法核对它从哪台 AMA 出去，已拒绝启动",
            a.id
        )
    })?;
    let cache = DIRECT_OK.get_or_init(Default::default);
    if cache
        .lock()
        .ok()
        .and_then(|m| m.get(&a.id).copied())
        .is_some_and(|at| at.elapsed() < FRESH)
    {
        return Ok(());
    }
    let hubs = crate::api::node_hubs::discover(st, &src.node)
        .await
        .map_err(|e| {
            format!(
                "读不到 {} 上的 hub，无法核对出口，已拒绝启动：{}",
                src.node,
                e.message()
            )
        })?;
    let remote = hubs
        .iter()
        .filter_map(|h| h.accounts.as_array())
        .flatten()
        .find(|v| v["id"].as_str() == Some(src.account.as_str()))
        .ok_or_else(|| {
            format!(
                "{} 上的 hub 里没有账号 {}，已拒绝启动",
                src.node, src.account
            )
        })?;
    peer_egress_verdict(&src.node, remote)?;
    if let Ok(mut m) = cache.lock() {
        m.insert(a.id.clone(), Instant::now());
    }
    Ok(())
}

/// The peer's own word on its account: enabled, not signed out, and bound to
/// an AMA its roster enables (`egress_ama`, from /api/accounts).
fn peer_egress_verdict(node: &str, remote: &Value) -> Result<(), String> {
    let ama = remote["egress_node"].as_str().unwrap_or("?");
    if remote["disabled"] == true {
        return Err(format!("{node} 上的对端账号已停用，已拒绝启动"));
    }
    if remote["status"] == "logged_out" {
        return Err(format!(
            "{node} 上的对端账号已失效（logged_out），已拒绝启动"
        ));
    }
    if remote["egress_ama"] != true {
        return Err(format!(
            "{node} 上的对端账号绑定的 AMA「{ama}」不在那台 hub 的启用名单里（或那台 hub 版本太旧、没有给出出口判断），已拒绝启动，不会改走别的出口"
        ));
    }
    Ok(())
}

/// Copy the windows another Blazar hub has recorded for the subscription
/// behind this endpoint. Only that hub's account listing is read over SSH;
/// no credential is involved on either side.
async fn refresh_from_peer(
    st: &Shared,
    a: &Account,
    src: &super::endpoint::QuotaSource,
) -> Result<(), String> {
    let hubs = crate::api::node_hubs::discover(st, &src.node)
        .await
        .map_err(|e| format!("读不到 {} 上的 hub：{}", src.node, e.message()))?;
    let remote = hubs
        .iter()
        .filter_map(|h| h.accounts.as_array())
        .flatten()
        .find(|v| v["id"].as_str() == Some(src.account.as_str()))
        .ok_or_else(|| format!("{} 上的 hub 里没有账号 {}", src.node, src.account))?;
    let windows = peer_windows(remote);
    let route = peer_route(&src.node, remote);
    let _ = crate::office::kv_put(st, &route_key(&a.id), &json!(route)).await;
    // The peer's CLI-reported model list rides along; no other request is made.
    if remote["cli_models"]["models"]
        .as_array()
        .is_some_and(|m| !m.is_empty())
    {
        let _ = crate::office::kv_put(st, &cli_models_key(&a.id), &remote["cli_models"]).await;
    }
    let mut tx = st.db.pool().begin().await.map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM rate_limit_snapshots WHERE account_id = ?1")
        .bind(&a.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    for w in &windows {
        sqlx::query(
            "INSERT INTO rate_limit_snapshots (account_id, window_name, utilization, resets_at, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(&a.id)
        .bind(&w.0)
        .bind(w.1.clamp(0.0, 1.0))
        .bind(&w.2)
        .bind(&w.3)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    // The peer is the hub that actually talks to the AMA, so its verdict on
    // the account is newer evidence than ours: carry it over, or a mirrored
    // account stays 「密钥无效」 after the peer has recovered.
    if let Some((status, checked_at)) = peer_status(remote, a.checked_at.as_deref()) {
        sqlx::query("UPDATE accounts SET status = ?2, checked_at = ?3 WHERE id = ?1")
            .bind(&a.id)
            .bind(status)
            .bind(checked_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    // When this hub last copied the windows. Each window keeps its own
    // observed_at: when the peer saw that usage, which can be much older.
    let _ = crate::office::kv_put(st, &synced_key(&a.id), &json!(Utc::now().to_rfc3339())).await;
    st.emit(ServerEvent::AccountsChanged);
    Ok(())
}

fn synced_key(account: &str) -> String {
    format!("accounts.quota_synced.{account}")
}

/// When this hub last copied a mirrored account's quota from its peer.
pub(super) async fn synced_at(st: &Shared, account: &str) -> Option<String> {
    crate::office::kv_get(st, &synced_key(account))
        .await
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// Refresh a subscription endpoint's copied quota in the background, at most
/// every few minutes per account, so automatic picking catches up without
/// waiting on SSH itself.
pub(super) fn refresh_peer_soon(st: &Shared, a: &Account) {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static LAST: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    const EVERY: Duration = Duration::from_secs(300);
    if peer_source(a).is_none() {
        return;
    }
    {
        let Ok(mut last) = LAST.get_or_init(Default::default).lock() else {
            return;
        };
        if last.get(&a.id).is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        last.insert(a.id.clone(), Instant::now());
    }
    let services = st.services;
    let (st, a) = (st.clone(), a.clone());
    services.spawn(async move {
        if let Err(e) = refresh_quota(&st, &a).await {
            tracing::debug!(target: "blazar::accounts", "{} 的额度没刷新到：{e}", a.label);
        }
    });
}

fn cli_models_key(account: &str) -> String {
    format!("accounts.cli_models.{account}")
}

/// The model list this account's CLI reported about itself, as-is, with when
/// it was seen. On the hub that runs the account's native sessions it comes
/// from the supervisor's first frame; elsewhere it is copied from that hub.
pub async fn cli_models(st: &Shared, account: &str) -> Option<Value> {
    let v = crate::office::kv_get(st, &cli_models_key(account)).await;
    v["models"]
        .as_array()
        .is_some_and(|m| !m.is_empty())
        .then_some(v)
}

/// Keep the list a native session's CLI reported at startup. Only a session on
/// a subscription account bound to its AMA can report one: the frame is written
/// by the AMA supervisor, never by the model.
pub async fn note_cli_models(st: &Shared, sid: blazar_core_types::SessionId, models: &Value) {
    let Some(list) = models.as_array().filter(|m| !m.is_empty()) else {
        return;
    };
    let account: Option<String> = sqlx::query_scalar(
        "SELECT a.id FROM sessions s JOIN accounts a ON a.id = s.account_id
         WHERE s.id = ?1 AND a.provider = 'claude' AND a.auth_mode = 'token'
           AND s.claude_execution_node IS NOT NULL",
    )
    .bind(sid.to_string())
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten();
    let Some(account) = account else {
        return;
    };
    let value = json!({ "models": list, "observed_at": Utc::now().to_rfc3339() });
    if crate::office::kv_put(st, &cli_models_key(&account), &value)
        .await
        .is_ok()
    {
        st.emit(ServerEvent::AccountsChanged);
    }
}

fn route_key(account: &str) -> String {
    format!("accounts.route.{account}")
}

/// "经 ali → ama-1": the hop to the peer hub, then the AMA its account egresses from.
fn peer_route(node: &str, peer_account: &Value) -> String {
    match peer_account["egress_node"]
        .as_str()
        .filter(|n| !n.is_empty())
    {
        Some(ama) => format!("经 {node} → {ama}"),
        None => format!("经 {node}"),
    }
}

/// A human-readable path for an endpoint account; loopback addresses are an
/// implementation detail of a tunnel and are not shown.
pub(super) async fn route_of(st: &Shared, a: &Account) -> Option<String> {
    let e = a.endpoint.as_ref()?;
    if let Some(src) = &e.quota {
        let saved = crate::office::kv_get(st, &route_key(&a.id)).await;
        return Some(
            saved
                .as_str()
                .filter(|r| !r.is_empty())
                .map_or_else(|| format!("经 {}", src.node), str::to_owned),
        );
    }
    let host = e.host();
    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1") {
        Some("经本机隧道".into())
    } else {
        Some(host)
    }
}

/// The peer's checked status, when it is a definite one and newer than ours.
/// A peer that has not checked (`unknown`) says nothing either way.
fn peer_status<'a>(remote: &'a Value, ours: Option<&str>) -> Option<(&'a str, &'a str)> {
    let status = remote["status"]
        .as_str()
        .filter(|s| matches!(*s, "ok" | "logged_out"))?;
    let at = remote["checked_at"].as_str().filter(|t| !t.is_empty())?;
    let newer = ours.is_none_or(|ours| {
        match (
            chrono::DateTime::parse_from_rfc3339(at),
            chrono::DateTime::parse_from_rfc3339(ours),
        ) {
            (Ok(theirs), Ok(ours)) => theirs > ours,
            (Ok(_), Err(_)) => true,
            _ => false,
        }
    });
    newer.then_some((status, at))
}

/// `(name, utilization, resets_at, observed_at)` from a peer's account JSON.
fn peer_windows(account: &Value) -> Vec<(String, f64, Option<String>, String)> {
    account["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some((
                w["name"].as_str().filter(|n| !n.is_empty())?.to_owned(),
                w["utilization"].as_f64()?,
                w["resets_at"].as_str().map(str::to_owned),
                w["observed_at"]
                    .as_str()
                    .map_or_else(|| Utc::now().to_rfc3339(), str::to_owned),
            ))
        })
        .collect()
}

/// Record the subscription windows Anthropic reports on a response this hub
/// relayed for `account`. Headers only; the body and credentials are untouched.
pub async fn note_quota_headers(st: &Shared, account: &str, raw: &str) {
    let q = parse_quota_headers(raw);
    if q.windows.is_empty() {
        return;
    }
    if let Some(a) = get(st, account).await {
        store_quota(st, &a, &q).await;
    }
}

pub(super) async fn store_quota(st: &Shared, a: &Account, q: &Quota) {
    let _ = sqlx::query("DELETE FROM rate_limit_snapshots WHERE account_id = ?1")
        .bind(&a.id)
        .execute(st.db.pool())
        .await;
    for (name, util, reset) in &q.windows {
        let _ = upsert_window(st.db.pool(), &a.id, name, *util, reset.clone()).await;
    }
    if q.rejected && q.windows.iter().all(|w| w.1 < 1.0) {
        let _ = upsert_window(st.db.pool(), &a.id, "blocked", 1.0, q.reset.clone()).await;
    }
    st.emit(ServerEvent::AccountsChanged);
}

fn codex_window_name(mins: i64) -> String {
    match mins {
        300 => "five_hour".into(),
        10080 => "seven_day".into(),
        m if m % 1440 == 0 => format!("{}_day", m / 1440),
        m if m % 60 == 0 => format!("{}_hour", m / 60),
        m => format!("{m}_min"),
    }
}

#[must_use]
pub fn parse_codex_rate_limits(v: &Value) -> (Quota, Option<String>) {
    let rl = &v["rateLimits"];
    let at = |t: &Value| {
        t.as_i64()
            .and_then(|t| DateTime::from_timestamp(t, 0))
            .map(|t| t.to_rfc3339())
    };
    let mut windows: Vec<(String, f64, Option<String>)> = ["primary", "secondary"]
        .iter()
        .filter_map(|k| {
            let w = rl.get(k).filter(|w| w.is_object())?;
            Some((
                codex_window_name(w["windowDurationMins"].as_i64()?),
                w["usedPercent"].as_f64()? / 100.0,
                at(&w["resetsAt"]),
            ))
        })
        .collect();
    windows.sort_by(|a, b| a.0.cmp(&b.0));
    let rejected =
        !rl["rateLimitReachedType"].is_null() || v["ordinaryUsageAllowed"] == json!(false);
    let reset = windows.iter().filter_map(|w| w.2.clone()).max();
    let plan = rl["planType"]
        .as_str()
        .map(str::to_owned)
        .filter(|p| !p.is_empty());
    (
        Quota {
            windows,
            rejected,
            reset,
        },
        plan,
    )
}

async fn refresh_codex_quota(st: &Shared, a: &Account) -> Result<(), String> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut cmd = tokio::process::Command::new("bash");
    cmd.args(["-lc", &shell("codex", "app-server")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some((k, v)) = a.env() {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("起不了 codex：{e}"))?;
    let mut stdin = child.stdin.take().ok_or("codex 没有 stdin")?;
    let stdout = child.stdout.take().ok_or("codex 没有 stdout")?;
    let hello = [
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "blazar", "version": env!("CARGO_PKG_VERSION") } } }),
        json!({ "method": "initialized" }),
        json!({ "id": 2, "method": "account/rateLimits/read" }),
    ];
    for m in hello {
        stdin
            .write_all(format!("{m}\n").as_bytes())
            .await
            .map_err(|e| format!("写给 codex 失败：{e}"))?;
    }
    let mut lines = BufReader::new(stdout).lines();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["id"] == json!(2)
            {
                return Some(v);
            }
        }
        None
    })
    .await;
    drop(stdin);
    let _ = child.kill().await;
    let v = answer
        .map_err(|_| "codex 查额度超时".to_owned())?
        .ok_or("codex 没有返回额度")?;
    if let Some(err) = v.get("error") {
        let msg = err["message"].as_str().unwrap_or("未知错误");
        if msg.to_ascii_lowercase().contains("not logged in") || msg.contains("auth") {
            mark_logged_out(st, a).await;
        }
        return Err(format!("codex 查额度失败：{msg}"));
    }
    let (q, plan) = parse_codex_rate_limits(&v["result"]);
    if let Some(plan) = plan {
        let _ = sqlx::query("UPDATE accounts SET plan = ?2 WHERE id = ?1")
            .bind(&a.id)
            .bind(plan)
            .execute(st.db.pool())
            .await;
    }
    if q.windows.is_empty() {
        st.emit(ServerEvent::AccountsChanged);
        return Err("codex 没有报告额度窗口".into());
    }
    store_quota(st, a, &q).await;
    Ok(())
}

pub(super) async fn mark_logged_out(st: &Shared, a: &Account) {
    let _ = sqlx::query("UPDATE accounts SET status = 'logged_out', checked_at = ?2 WHERE id = ?1")
        .bind(&a.id)
        .bind(Utc::now().to_rfc3339())
        .execute(st.db.pool())
        .await;
    st.emit(ServerEvent::AccountsChanged);
}

#[must_use]
pub fn parse_oauth_usage(v: &Value) -> Quota {
    let mut windows: Vec<(String, f64, Option<String>)> = v
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.starts_with("five_hour") || k.starts_with("seven_day"))
        .filter_map(|(k, w)| {
            let util = w.get("utilization")?.as_f64()?;
            let reset = w
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc).to_rfc3339());
            Some((k.clone(), (util / 100.0).clamp(0.0, 1.0), reset))
        })
        .collect();
    windows.sort_by(|a, b| a.0.cmp(&b.0));
    Quota {
        rejected: windows.iter().any(|w| w.1 >= 1.0),
        windows,
        reset: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn state() -> (tempfile::TempDir, Shared) {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        (tmp, st)
    }

    async fn session_on(
        st: &Shared,
        account: &str,
        auth: &str,
        execution_node: Option<&str>,
    ) -> blazar_core_types::SessionId {
        let db = st.db.pool();
        sqlx::query("INSERT OR IGNORE INTO nodes (id, name, transport, created_at) VALUES ('n','local','local','0')")
            .execute(db).await.unwrap();
        let ws = uuid::Uuid::now_v7().to_string();
        sqlx::query("INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES (?1,'n','w',?2,'0')")
            .bind(&ws).bind(format!("/w/{ws}")).execute(db).await.unwrap();
        sqlx::query("INSERT OR IGNORE INTO accounts (id, provider, display_name, auth_mode, status, created_at) VALUES (?1,'claude','x',?2,'ok','0')")
            .bind(account).bind(auth).execute(db).await.unwrap();
        let sid = blazar_core_types::SessionId(uuid::Uuid::now_v7());
        sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, account_id, claude_execution_node, created_at) VALUES (?1,?2,'claude',?3,?4,'0')")
            .bind(sid.to_string()).bind(&ws).bind(account).bind(execution_node).execute(db).await.unwrap();
        sid
    }

    #[tokio::test]
    async fn only_a_native_session_on_its_ama_reports_the_cli_model_list() {
        let (_tmp, st) = state().await;
        let models = json!([{"value": "opus", "displayName": "Opus", "description": "Opus 5.5"}]);
        let foreign = session_on(&st, "ep", "endpoint", None).await;
        note_cli_models(&st, foreign, &models).await;
        assert!(
            cli_models(&st, "ep").await.is_none(),
            "an endpoint session has no supervisor"
        );
        let unbound = session_on(&st, "sub", "token", None).await;
        note_cli_models(&st, unbound, &models).await;
        assert!(cli_models(&st, "sub").await.is_none());
        let native = session_on(&st, "sub", "token", Some("ama-1")).await;
        note_cli_models(&st, native, &json!([])).await;
        assert!(
            cli_models(&st, "sub").await.is_none(),
            "an empty list is not kept"
        );
        note_cli_models(&st, native, &models).await;
        let kept = cli_models(&st, "sub").await.unwrap();
        assert_eq!(kept["models"], models, "kept as the CLI said it");
        assert!(kept["observed_at"].is_string());
    }

    #[test]
    fn peer_routes_name_the_hop_and_the_ama() {
        assert_eq!(
            peer_route("ali", &json!({"egress_node": "ama-1"})),
            "经 ali → ama-1"
        );
        assert_eq!(peer_route("ali", &json!({"egress_node": null})), "经 ali");
    }

    #[test]
    fn a_newer_peer_verdict_replaces_a_stale_signed_out_status() {
        let peer = |status: &str, at: &str| json!({"status": status, "checked_at": at});
        let old = Some("2026-12-09T04:53:13Z");
        assert_eq!(
            peer_status(&peer("ok", "2026-12-12T01:00:00Z"), old),
            Some(("ok", "2026-12-12T01:00:00Z"))
        );
        assert_eq!(
            peer_status(&peer("logged_out", "2026-12-12T01:00:00Z"), None),
            Some(("logged_out", "2026-12-12T01:00:00Z"))
        );
        assert_eq!(
            peer_status(&peer("ok", "2026-12-01T00:00:00Z"), old),
            None,
            "older"
        );
        assert_eq!(
            peer_status(&peer("unknown", "2026-12-12T01:00:00Z"), old),
            None
        );
        assert_eq!(
            peer_status(&json!({"status": "ok"}), old),
            None,
            "never checked"
        );
    }

    #[test]
    fn a_direct_endpoint_starts_only_when_the_peer_vouches_for_its_ama() {
        let ok =
            json!({"id": "x", "status": "unknown", "egress_node": "ama-2", "egress_ama": true});
        assert!(peer_egress_verdict("ali", &ok).is_ok());
        for (bad, why) in [
            (
                json!({"egress_node": "ama-2", "egress_ama": false}),
                "启用名单",
            ),
            (json!({"egress_node": "ama-2"}), "版本太旧"),
            (json!({"egress_ama": true, "disabled": true}), "停用"),
            (json!({"egress_ama": true, "status": "logged_out"}), "失效"),
        ] {
            let e = peer_egress_verdict("ali", &bad).unwrap_err();
            assert!(e.contains(why) && e.contains("拒绝"), "{e}");
        }
    }

    #[test]
    fn peer_windows_keep_the_peer_observation_time() {
        let account = json!({"id": "b", "windows": [
            {"name": "seven_day", "utilization": 0.99, "resets_at": "2026-11-20T21:00:00+00:00",
             "observed_at": "2026-11-19T04:34:36+00:00"},
            {"name": "", "utilization": 0.5},
            {"name": "five_hour"},
        ]});
        assert_eq!(
            peer_windows(&account),
            vec![(
                "seven_day".to_owned(),
                0.99,
                Some("2026-11-20T21:00:00+00:00".to_owned()),
                "2026-11-19T04:34:36+00:00".to_owned(),
            )]
        );
        assert!(peer_windows(&json!({"id": "b"})).is_empty());
    }

    #[test]
    fn codex_rate_limits_come_from_app_server() {
        let v = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "primary": { "usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 1_791_163_562 },
                "secondary": { "usedPercent": 40, "windowDurationMins": 300, "resetsAt": 1_790_900_000 },
                "planType": "prolite", "rateLimitReachedType": null
            }
        });
        let (q, plan) = parse_codex_rate_limits(&v);
        let got: Vec<(&str, f64)> = q.windows.iter().map(|w| (w.0.as_str(), w.1)).collect();
        assert_eq!(got, [("five_hour", 0.4), ("seven_day", 0.07)]);
        assert_eq!(plan.as_deref(), Some("prolite"));
        assert!(!q.rejected);

        let v = json!({ "rateLimits": { "primary": { "usedPercent": 100, "windowDurationMins": 10080 },
                                        "secondary": null, "rateLimitReachedType": "primary" } });
        assert!(parse_codex_rate_limits(&v).0.rejected);
        assert_eq!(codex_window_name(1440), "1_day");
    }

    #[test]
    fn oauth_usage_keeps_every_weekly_window() {
        let v = json!({
            "five_hour": { "utilization": 4.0, "resets_at": "2026-10-04T14:00:00+00:00" },
            "seven_day": { "utilization": 14.0, "resets_at": "2026-10-09T10:00:00Z" },
            "seven_day_fable": { "utilization": 37.5, "resets_at": null },
            "seven_day_opus": null,
            "extra_usage": { "is_enabled": false, "utilization": 50.0 },
        });
        let q = parse_oauth_usage(&v);
        let got: Vec<(&str, f64)> = q.windows.iter().map(|w| (w.0.as_str(), w.1)).collect();
        assert_eq!(
            got,
            [
                ("five_hour", 0.04),
                ("seven_day", 0.14),
                ("seven_day_fable", 0.375)
            ]
        );
        assert_eq!(q.windows[1].2.as_deref(), Some("2026-10-09T10:00:00+00:00"));
        assert!(!q.rejected);
    }

    #[test]
    fn quota_is_read_from_rate_limit_headers() {
        let raw = "HTTP/2 429 \r\n\
anthropic-ratelimit-unified-5h-status: allowed\r\n\
anthropic-ratelimit-unified-5h-utilization: 0.0\r\n\
anthropic-ratelimit-unified-5h-reset: 1790857800\r\n\
anthropic-ratelimit-unified-7d-utilization: 1.0\r\n\
anthropic-ratelimit-unified-7d-reset: 1790974800\r\n\
anthropic-ratelimit-unified-7d_opus-utilization: 0.25\r\n\
anthropic-ratelimit-unified-grace-5h-utilization: 0.5\r\n\
anthropic-ratelimit-unified-overage-period-monthly-utilization: 0.3\r\n\
anthropic-ratelimit-unified-status: rejected\r\n\
anthropic-ratelimit-unified-reset: 1790974800\r\n\
\nblazar-status:429\n";
        let q = parse_quota_headers(raw);
        let names: Vec<&str> = q.windows.iter().map(|w| w.0.as_str()).collect();
        assert_eq!(names, ["five_hour", "seven_day", "seven_day_opus"]);
        assert!((q.windows[1].1 - 1.0).abs() < f64::EPSILON);
        assert_eq!(
            q.windows[0].2.as_deref(),
            DateTime::from_timestamp(1_790_857_800, 0)
                .map(|t| t.to_rfc3339())
                .as_deref()
        );
        assert!(q.rejected);
        assert!(parse_quota_headers("HTTP/2 200\r\n").windows.is_empty());
    }
}
