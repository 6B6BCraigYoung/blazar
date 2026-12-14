use gloo_net::http::{Request, Response};
use serde::Deserialize;
use serde::de::DeserializeOwned;

thread_local! {
    static SESSION_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn reset_session() {
    SESSION_READY.with(|ready| ready.set(false));
}

pub async fn session() -> Result<(), ApiError> {
    if SESSION_READY.with(std::cell::Cell::get) {
        return Ok(());
    }
    let response = Request::post("/api/auth/session")
        .send()
        .await
        .map_err(|e| ApiError::new(format!("连接 Blazar 失败：{e}")))?;
    if !response.ok() {
        return Err(ApiError::new("连不上本机的 Blazar，请重新打开 Blazar"));
    }
    SESSION_READY.with(|ready| ready.set(true));
    Ok(())
}

pub fn websocket_url(path: &str) -> String {
    let location = leptos::prelude::window().location();
    let scheme = if location.protocol().as_deref() == Ok("https:") {
        "wss"
    } else {
        "ws"
    };
    format!(
        "{scheme}://{}/ws{path}",
        location.host().unwrap_or_default()
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub message: String,
    pub status: Option<u16>,
    pub detail: Option<String>,
    /// The Hub's whole error body, for answers that carry more than a message
    /// (for example `code: "workspace_missing"` with its recovery options).
    pub body: Option<serde_json::Value>,
}

impl ApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            detail: None,
            body: None,
        }
    }

    #[must_use]
    pub fn not_found(&self) -> bool {
        self.status == Some(404)
    }

    /// 首次路径上显示的一句话和折起来的原文，见 [`crate::vocab::explain`]。
    #[must_use]
    pub fn explained(&self) -> (String, Option<String>) {
        match &self.detail {
            Some(d) => (self.message.clone(), Some(d.clone())),
            None => crate::vocab::explain(&self.message, self.status),
        }
    }

    /// The same for a conversation (English). `message` was already turned into Chinese when
    /// the error was read, so the English sentence is made from the original (`detail`) when
    /// that is what got translated.
    #[must_use]
    pub fn explained_en(&self) -> (String, Option<String>) {
        if let Some(d) = &self.detail {
            let why = crate::vocab_en::error(d, self.status);
            if why != *d {
                return (why, Some(d.clone()));
            }
        }
        let (text, detail) = crate::vocab_en::explain(&self.message, self.status);
        (text, self.detail.clone().or(detail))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) async fn read<T: DeserializeOwned>(
    method: &str,
    path: &str,
    resp: Result<Response, gloo_net::Error>,
) -> Result<T, ApiError> {
    let resp = resp.map_err(|_| {
        crate::client_log::api_failed(method, path, None);
        ApiError::new("连不上 Blazar 后台服务，请确认它在运行")
    })?;
    if !resp.ok() {
        crate::client_log::api_failed(method, path, Some(resp.status()));
        if resp.status() == 401 {
            reset_session();
        }
        let body = resp.json::<serde_json::Value>().await.ok();
        let msg = body
            .as_ref()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("HTTP {}", resp.status()));
        let given = body
            .as_ref()
            .and_then(|v| v["detail"].as_str().map(str::to_owned))
            .filter(|d| !d.trim().is_empty());
        let message = crate::vocab::error(&msg, Some(resp.status()));
        return Err(ApiError {
            detail: given.or_else(|| (message != msg && !msg.starts_with("HTTP ")).then_some(msg)),
            message,
            status: Some(resp.status()),
            body,
        });
    }
    if resp.status() == 204 {
        return serde_json::from_value(serde_json::Value::Null)
            .map_err(|e| ApiError::new(format!("服务返回的数据无法识别：{e}")));
    }
    resp.json::<T>()
        .await
        .map_err(|e| ApiError::new(format!("服务返回的数据无法识别：{e}")))
}

/// 请求的 Future 被丢掉（离开页面、被新请求顶掉）时真正取消 fetch。
/// 否则浏览器会把它跑完，占着同一主机仅有的几条连接，别的页面只能排队。
struct AbortOnDrop(Option<web_sys::AbortController>);

impl AbortOnDrop {
    fn new() -> Self {
        Self(web_sys::AbortController::new().ok())
    }

    fn signal(&self) -> Option<web_sys::AbortSignal> {
        self.0.as_ref().map(web_sys::AbortController::signal)
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.abort();
        }
    }
}

pub async fn get<T: DeserializeOwned>(path: &str) -> Result<T, ApiError> {
    session().await?;
    let guard = AbortOnDrop::new();
    let signal = guard.signal();
    let out = read(
        "GET",
        path,
        Request::get(path)
            .abort_signal(signal.as_ref())
            .send()
            .await,
    )
    .await;
    guard.disarm();
    out
}

pub async fn send<T: DeserializeOwned>(
    method: &str,
    path: &str,
    body: &serde_json::Value,
) -> Result<T, ApiError> {
    if crate::account_input::blocked_account_request(path, body) {
        return Err(ApiError::new(crate::account_input::IMPORT_HELP));
    }
    session().await?;
    let b = match method {
        "PUT" => Request::put(path),
        "PATCH" => Request::patch(path),
        "DELETE" => Request::delete(path),
        _ => Request::post(path),
    };
    let req = b
        .json(body)
        .map_err(|e| ApiError::new(format!("请求编不出来：{e}")))?;
    read(method, path, req.send().await).await
}

pub async fn post_text<T: DeserializeOwned>(path: &str, body: String) -> Result<T, ApiError> {
    session().await?;
    let req = Request::post(path)
        .header("Content-Type", "application/json")
        .body(body)
        .map_err(|e| ApiError::new(format!("请求编不出来：{e}")))?;
    read("POST", path, req.send().await).await
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Machine {
    pub hostname: String,
    #[serde(default)]
    pub blazar_version: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Runtime {
    pub id: String,
    pub label: String,
    pub version: Option<String>,
    pub authed: Option<bool>,
    pub installed: bool,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub auth_hint: Option<String>,
    #[serde(default)]
    pub remote_hands: bool,
    #[serde(default)]
    pub cost_7d: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Runtimes {
    pub machine: Machine,
    pub runtimes: Vec<Runtime>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QuotaWindow {
    pub name: String,
    pub utilization: f64,
    pub resets_at: Option<String>,
    #[serde(default)]
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub native_config_dir: Option<String>,
    #[serde(default)]
    pub native_login_email: Option<String>,
    #[serde(default)]
    pub workspace_grant_revision: i64,
    pub egress_node: Option<String>,
    /// Hub verdict: `egress_node` is on its AMA roster. Older Hubs omit it.
    #[serde(default)]
    pub egress_ama: Option<bool>,
    pub id: String,
    pub provider: String,
    pub label: String,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub status: String,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub linked: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub builtin: bool,
    pub kind: String,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    pub last_used_at: Option<String>,
    /// Newest model output seen on this account in the last couple of hours.
    #[serde(default)]
    pub last_ok_at: Option<String>,
    /// Endpoint accounts: the path requests take, e.g. "经 ali → ama-1".
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub config_dir: Option<String>,
    #[serde(default)]
    pub model_blocks: Vec<ModelBlock>,
    #[serde(default)]
    pub endpoint: Option<AccountEndpoint>,
    #[serde(default)]
    pub balance: Option<AccountBalance>,
    /// Mirrored accounts: when this hub last copied the quota from its peer.
    /// Each window's `observed_at` is when the usage itself was seen.
    #[serde(default)]
    pub quota_synced_at: Option<String>,
    /// The Hub can run 「重新验证」 on this account. Older Hubs omit it.
    #[serde(default)]
    pub can_verify: bool,
    /// The last 「重新验证」 result.
    #[serde(default)]
    pub verify: Option<Verdict>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Verdict {
    /// `ok`, `auth_failed`, `rate_limited` or `unreachable`.
    pub outcome: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub http_status: Option<u16>,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Verified {
    pub verdict: Verdict,
    #[serde(default)]
    pub account: Option<Account>,
}

/// `POST /api/accounts/{id}/verify`: re-check the account's credential
/// without changing it.
pub async fn verify_account(id: &str) -> Result<Verified, ApiError> {
    send(
        "POST",
        &format!("/api/accounts/{}/verify", enc(id)),
        &serde_json::json!({}),
    )
    .await
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct AccountBalance {
    pub currency: String,
    pub total: String,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub checked_at: String,
}

impl AccountBalance {
    pub fn money(&self) -> String {
        match self.currency.as_str() {
            "CNY" => format!("¥{}", self.total),
            "USD" => format!("${}", self.total),
            other => format!("{} {other}", self.total),
        }
    }

    pub fn short(&self) -> bool {
        !self.available || self.total.parse::<f64>().is_ok_and(|t| t <= 0.0)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct AccountEndpoint {
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default = "sees_images")]
    pub images: bool,
    #[serde(default)]
    pub direct: bool,
    /// Another hub's subscription account whose recorded windows this
    /// endpoint mirrors. Present only for endpoints set up that way.
    #[serde(default)]
    pub quota: Option<EndpointQuota>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct EndpointQuota {
    pub node: String,
    pub account: String,
}

impl Account {
    /// Endpoint accounts that mirror another hub's quota show windows and a
    /// refresh action instead of a balance.
    /// The last 「重新验证」 failed and nothing newer has replaced it.
    pub fn failed_verdict(&self) -> Option<&Verdict> {
        let v = self.verify.as_ref().filter(|v| v.outcome != "ok")?;
        let at = chrono::DateTime::parse_from_rfc3339(&v.at).ok()?;
        let after = |t: &str| chrono::DateTime::parse_from_rfc3339(t).is_ok_and(|t| t > at);
        // A later check or a failed session moves checked_at past it, and a
        // request that went through since then says more than the check did.
        let superseded = self.checked_at.as_deref().is_some_and(after)
            || self.last_ok_at.as_deref().is_some_and(after);
        (!superseded).then_some(v)
    }

    pub fn mirrors_quota(&self) -> bool {
        self.endpoint.as_ref().is_some_and(|e| e.quota.is_some())
    }
}

const fn sees_images() -> bool {
    true
}

impl AccountEndpoint {
    pub fn host(&self) -> String {
        let rest = self
            .base_url
            .split_once("://")
            .map_or(self.base_url.as_str(), |(_, r)| r);
        rest.split(['/', '?', '#'])
            .next()
            .unwrap_or(rest)
            .to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct EndpointPreset {
    pub id: String,
    pub label: String,
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub default_model: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelBlock {
    pub model: String,
    #[serde(default)]
    pub observed_at: String,
}

impl Account {
    pub fn claude_ama(&self) -> Option<&str> {
        if self.provider != "claude" || self.kind != "token" || self.linked.is_some() {
            return None;
        }
        // Only the Hub knows its roster; without its verdict the AMA is unknown.
        self.egress_node
            .as_deref()
            .filter(|_| self.egress_ama == Some(true))
    }

    pub fn native_claude(&self) -> bool {
        self.claude_ama().is_some() && self.native_config_dir.is_some()
    }

    pub fn registration_needed(&self) -> Option<&'static str> {
        if self.provider != "claude"
            || self.kind != "token"
            || self.linked.is_some()
            || self.native_claude()
        {
            return None;
        }
        Some(if self.claude_ama().is_none() {
            "请选择签发此账号 token 的原 AMA，并登记该账号的 CLI 配置目录和登录邮箱。"
        } else if self.native_config_dir.is_none() {
            "请登记原 AMA 上此账号已有的 CLI 配置目录和登录邮箱。"
        } else {
            "请补登记该 CLI 配置目录中已登录的邮箱。"
        })
    }

    pub fn registration_url(&self) -> String {
        format!("/runtimes/claude?account={}", enc(&self.id))
    }

    pub fn usable(&self) -> bool {
        !self.disabled
            && self.status != "logged_out"
            && (self.provider != "claude"
                || self.native_claude()
                || self.endpoint.as_ref().is_some_and(|e| e.direct))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Accounts {
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub cli: Vec<Account>,
    #[serde(default)]
    pub modes: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub endpoint_presets: Vec<EndpointPreset>,
    /// AMA machines an account may be bound to, from the Hub's roster.
    #[serde(default = "default_ama_nodes")]
    pub ama_nodes: Vec<String>,
}

/// An older Hub that sends no roster offers no AMA to bind to.
pub fn default_ama_nodes() -> Vec<String> {
    Vec::new()
}

impl Accounts {
    pub fn selected_claude(
        &self,
        requested: Option<&str>,
        prior: Option<&str>,
    ) -> Option<&Account> {
        let account = |id: &str| {
            self.accounts
                .iter()
                .find(|a| a.id == id && a.provider == "claude")
        };
        if requested.is_none() && prior.is_some_and(|id| account(id).is_none()) {
            // History without a surviving account row cannot identify which
            // subscription is usable. The Hub resolves the stored session.
            return None;
        }
        let prior = prior.filter(|id| account(id).is_some_and(|a| a.kind == "token"));
        let configured = self.modes.get("claude").map(String::as_str);
        crate::chat_model::claude_picker_account(requested, prior, configured).and_then(account)
    }

    pub fn active(&self, provider: &str) -> Option<String> {
        match self.modes.get(provider).map(String::as_str).unwrap_or("") {
            "" => Some(format!("{provider}-default")),
            "auto" => None,
            id => Some(id.to_owned()),
        }
    }
}

pub async fn refresh_quota(id: &str) -> Result<serde_json::Value, ApiError> {
    send(
        "POST",
        &format!("/api/accounts/{id}/quota"),
        &serde_json::json!({}),
    )
    .await
}

pub use blazar_core_types::api::{ChangeKind, DiffStat, DirItems, FileContent, TreeEntry, Written};

pub const MAX_DIR_ITEMS: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct WorkspaceDetail {
    pub id: String,
    pub name: String,
    pub node: String,
    pub path: String,
    pub activity: String,
    #[serde(default)]
    pub isolated: bool,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ChatThread {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub ask: Option<blazar_core_types::api::Ask>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub last_at: Option<String>,
    #[serde(default)]
    pub handled: bool,
}

impl ChatThread {
    pub fn line(&self) -> String {
        match (&self.ask, self.state()) {
            (Some(a), "done" | "idle" | "completed") => format!("在问你：{}", a.question),
            (_, "failed") if !self.summary.is_empty() => self.summary.clone(),
            _ => self.summary.clone(),
        }
    }

    pub fn when(&self) -> &str {
        self.last_at
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.created_at)
    }

    pub fn state(&self) -> &str {
        match self.status.as_deref().unwrap_or_default() {
            "failed" if self.handled => "done",
            "done" | "completed" | "idle" if self.ask.is_some() => "asking",
            s => s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct Assistant {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub threads: Vec<ChatThread>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Tree {
    pub entries: Vec<TreeEntry>,
    #[serde(default)]
    pub truncated: bool,
    pub stat: Option<DiffStat>,
}

pub fn enc(s: &str) -> String {
    String::from(js_sys::encode_uri_component(s))
}

pub async fn read_file(ws: &str, path: &str) -> Result<FileContent, ApiError> {
    get(&format!("/api/workspaces/{ws}/file?path={}", enc(path))).await
}

pub async fn write_file(
    ws: &str,
    path: &str,
    content: &str,
    expect_mtime: Option<u64>,
    expect_version: Option<&str>,
) -> Result<Written, ApiError> {
    send(
        "PUT",
        &format!("/api/workspaces/{ws}/file"),
        &serde_json::json!({ "path": path, "content": content, "expect_mtime": expect_mtime, "expect_version": expect_version }),
    )
    .await
}

pub async fn put_editor_context(ws: &str, path: &str) {
    let _ = send::<serde_json::Value>(
        "PUT",
        &format!("/api/workspaces/{ws}/context/editor"),
        &serde_json::json!({ "file": path }),
    )
    .await;
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DiffResp {
    #[serde(default)]
    pub diff: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GitFile {
    pub code: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GitCommit {
    pub sha: String,
    pub author: String,
    pub at: i64,
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PrRef {
    pub url: String,
    pub number: Option<i64>,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct WebLinks {
    #[serde(default)]
    pub new_pr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct GitStatus {
    pub repo: bool,
    pub reason: String,
    pub branch: String,
    pub detached: bool,
    pub head: String,
    pub target: String,
    pub target_guess: bool,
    pub target_ok: bool,
    pub target_local: bool,
    pub same: bool,
    pub ahead: i64,
    pub behind: i64,
    pub upstream: String,
    pub up_ahead: i64,
    pub up_behind: i64,
    pub remote: String,
    pub web: Option<WebLinks>,
    pub op: Option<String>,
    pub gh: bool,
    pub uncommitted: i64,
    pub conflicts: Vec<String>,
    pub files: Vec<GitFile>,
    pub commits: Vec<GitCommit>,
    pub running: i64,
    pub pr: Option<PrRef>,
}

impl GitStatus {
    pub fn has_target(&self) -> bool {
        self.target_ok && !self.on_target()
    }

    /// 当前就在要合到的那条分支上（`main` 对 `main` 或 `origin/main`）：没有「合到哪里」可言。
    pub fn on_target(&self) -> bool {
        self.same || crate::git_policy::on_target(&self.branch, &self.target)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct GitOpResult {
    pub ok: bool,
    pub output: String,
    pub status: Option<GitStatus>,
    pub needs_force: bool,
    pub tasks_done: i64,
    pub changed: bool,
    pub commit: Option<String>,
    pub url: Option<String>,
    pub existing: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct PrChecks {
    pub pass: i64,
    pub failed: i64,
    pub pending: i64,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct PrDetail {
    pub url: String,
    pub number: Option<i64>,
    pub state: String,
    pub title: String,
    pub draft: bool,
    pub mergeable: String,
    pub review: String,
    pub checks: PrChecks,
}
