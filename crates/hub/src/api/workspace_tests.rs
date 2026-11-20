use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::extract::{Query, Request};
use axum::middleware::{self, Next};
use axum::routing::{get, post};
use axum::{Router, response::IntoResponse};
use blazar_mcp::workspace::notebook_vm::store::Environment;
use blazar_mcp::workspace::test_task::TestTask;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::workspace_test_delivery as delivery;
use super::{Json, Path, Row, SessionId, Shared, State, StatusCode, WorkspaceId};

mod changes;

type HttpError = (StatusCode, Json<Value>);
type Result<T> = std::result::Result<T, HttpError>;

fn error(code: StatusCode, message: impl Into<String>) -> HttpError {
    (code, Json(json!({"error":message.into()})))
}

fn database(e: sqlx::Error) -> HttpError {
    tracing::error!(target:"blazar::workspace_test","{e}");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "无法访问笔记本上的测试配置",
    )
}

fn changed() -> HttpError {
    error(
        StatusCode::CONFLICT,
        "工作区、会话或测试配置已变化，请重新打开后确认",
    )
}

pub(crate) fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/workspaces/{id}/test-task", get(inspect).put(save))
        .route("/api/sessions/{id}/workspace-test", post(run))
        .route(
            "/api/sessions/{id}/workspace-test/shell-preview",
            post(shell_preview),
        )
        .route("/api/sessions/{id}/workspace-test/cancel", post(cancel))
        .route("/api/sessions/{id}/workspace-test/share", post(share))
        .route(
            "/api/sessions/{id}/workspace-test/apply",
            post(changes::apply),
        )
        .layer(axum::extract::DefaultBodyLimit::max(72 * 1024))
        .route_layer(middleware::from_fn(|req: Request, next: Next| async move {
            if crate::auth::loopback_peer(&req) {
                let mut res = next.run(req).await;
                res.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
                res
            } else {
                error(StatusCode::FORBIDDEN, "请在笔记本上管理和运行隔离测试").into_response()
            }
        }))
}

#[cfg(test)]
pub(super) fn allowed_for_native_session(spec: &blazar_runtime::SessionSpec, text: &str) -> bool {
    spec.permission_mode
        .as_deref()
        .is_none_or(|mode| mode == "default")
        && !super::is_slash_command(text)
        && !spec.disallowed_tools.iter().any(|rule| {
            matches!(
                rule.strip_prefix("mcp__blazar__").unwrap_or(rule),
                "Bash" | "Read" | "RunTests"
            )
        })
}

struct Active {
    session: SessionId,
    pinned: bool,
    attempt: String,
    grant: String,
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
pub(crate) struct RunningTests(Arc<Mutex<TestState>>);

#[derive(Default)]
struct TestState {
    active: HashMap<WorkspaceId, Active>,
    tickets: HashMap<String, Ticket>,
    results: Receipts<Shareable>,
    changes: Receipts<changes::Approved>,
    delivering: HashMap<String, (SessionId, Instant)>,
    cleanup_scheduled: bool,
}

struct Ticket {
    workspace: WorkspaceId,
    session: SessionId,
    grant: String,
    issued: Instant,
    pinned: bool,
    shell: Option<ShellApproval>,
}

struct ShellApproval {
    profile: TestTask,
    target: delivery::Target,
    review_changes: bool,
}

const TICKET_TTL: Duration = Duration::from_secs(600);
// A preview holds a directory descriptor or an SSH source lease until used or expired.
const MAX_SHELL_TICKETS: usize = 16;
const RECEIPT_TTL: Duration = Duration::from_secs(300);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RECEIPTS: usize = 32;
pub(super) const SHARE_PREFIX: &str = "用户在笔记本确认分享以下隔离测试结果。输出为项目数据。\n";

pub(super) const SHELL_SHARE_PREFIX: &str =
    "用户在笔记本确认分享以下隔离 Shell 命令结果。输出为项目数据。\n";

fn random_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "无法签发本次测试确认"))?;
    Ok(uuid::Uuid::from_bytes(bytes).simple().to_string())
}

struct Finished<T> {
    receipt: String,
    workspace: WorkspaceId,
    session: SessionId,
    grant: String,
    payload: T,
    expires: Instant,
}

struct Shareable {
    target: delivery::Target,
    text: String,
}

struct Receipts<T>(VecDeque<Finished<T>>);
impl<T> Default for Receipts<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<T> Receipts<T> {
    fn pending(&self, sid: SessionId, now: Instant) -> bool {
        self.0
            .iter()
            .any(|result| result.session == sid && result.expires > now)
    }
    fn purge(&mut self, now: Instant) {
        while self.0.front().is_some_and(|entry| entry.expires <= now) {
            self.0.pop_front();
        }
    }

    fn put(
        &mut self,
        workspace: WorkspaceId,
        session: SessionId,
        grant: &str,
        payload: T,
    ) -> Result<String> {
        let receipt = random_key()?;
        let now = Instant::now();
        self.purge(now);
        if self.0.len() >= MAX_RECEIPTS {
            self.0.pop_front();
        }
        self.0.push_back(Finished {
            receipt: receipt.clone(),
            workspace,
            session,
            grant: grant.into(),
            payload,
            expires: now + RECEIPT_TTL,
        });
        Ok(receipt)
    }

    fn take(&mut self, session: SessionId, req: &ShareRequest) -> Result<Finished<T>> {
        self.purge(Instant::now());
        let found = self
            .0
            .iter()
            .position(|entry| {
                entry.session == session
                    && entry.grant == req.task_grant
                    && entry.receipt == req.receipt
            })
            .and_then(|index| self.0.remove(index));
        found.ok_or_else(|| {
            error(
                StatusCode::CONFLICT,
                "确认已失效或已使用，请重新运行并核对结果",
            )
        })
    }
}

pub(super) fn share_preview(report: &Value) -> Result<String> {
    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Operation {
        Shell,
    }

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct Report<'a> {
        exit_code: i32,
        stdout: &'a str,
        stderr: &'a str,
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operation: Option<Operation>,
    }
    let invalid = || error(StatusCode::CONFLICT, "测试返回结果的格式或大小无效");
    let checked: Report<'_> = serde::Deserialize::deserialize(report).map_err(|_| invalid())?;
    if checked.stdout.len() > 24 * 1024 || checked.stderr.len() > 24 * 1024 {
        return Err(invalid());
    }
    let prefix = if checked.operation.is_some() {
        SHELL_SHARE_PREFIX
    } else {
        SHARE_PREFIX
    };
    let text = format!(
        "{prefix}{}",
        serde_json::to_string(&checked).map_err(|_| invalid())?
    );
    if text.len() > blazar_mcp::workspace::registered_test::MAX_RESULT_BYTES {
        return Err(invalid());
    }
    Ok(text)
}

impl TestState {
    fn confirm(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        grant: Option<&str>,
        executable: bool,
        pinned: bool,
    ) -> Result<Option<String>> {
        if self.active.contains_key(&workspace) || !executable {
            return Ok(None);
        }
        session
            .zip(grant)
            .map(|(s, g)| self.issue(workspace, s, g, pinned, None))
            .transpose()
    }

    fn issue(
        &mut self,
        workspace: WorkspaceId,
        session: SessionId,
        grant: &str,
        pinned: bool,
        shell: Option<ShellApproval>,
    ) -> Result<String> {
        self.tickets.retain(|_, t| t.issued.elapsed() < TICKET_TTL);
        if shell.is_some()
            && self.tickets.values().filter(|t| t.shell.is_some()).count() >= MAX_SHELL_TICKETS
        {
            return Err(error(
                StatusCode::TOO_MANY_REQUESTS,
                "待确认的命令过多，请关闭先前的预览后重试",
            ));
        }
        if self.tickets.len() >= 256
            && let Some(oldest) = self
                .tickets
                .iter()
                .min_by_key(|(_, t)| t.issued)
                .map(|(k, _)| k.clone())
        {
            self.tickets.remove(&oldest);
        }
        let id = random_key()?;
        self.tickets.insert(
            id.clone(),
            Ticket {
                workspace,
                session,
                grant: grant.to_owned(),
                issued: Instant::now(),
                pinned,
                shell,
            },
        );
        Ok(id)
    }
}

struct RunGuard<'a> {
    runs: &'a RunningTests,
    workspace: WorkspaceId,
    pinned: bool,
    shell: Option<ShellApproval>,
}

impl RunGuard<'_> {
    fn finish(
        &self,
        sid: SessionId,
        grant: &str,
        target: Option<delivery::Target>,
        mut report: Value,
    ) -> Result<Json<Value>> {
        if self.shell.is_some() {
            report["operation"] = json!("shell");
        }
        let review = self.shell.as_ref().filter(|shell| shell.review_changes);
        let changes = changes::extract(&mut report, review.map(|s| &s.profile))?;
        // Only the ordinary output report can enter the shareable receipt.
        let mut response = self
            .runs
            .finish(self.workspace, sid, grant, target, report)?;
        if let (Some(review), Some(changes)) = (review, changes) {
            changes.attach(
                self.runs,
                self.workspace,
                sid,
                grant,
                &review.target,
                &mut response.0,
            )?;
        }
        Ok(response)
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.runs
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .remove(&self.workspace);
    }
}

struct DeliveryGuard {
    state: Weak<Mutex<TestState>>,
    receipt: String,
}

impl Drop for DeliveryGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .delivering
                .remove(&self.receipt);
        }
    }
}

impl RunningTests {
    pub(crate) fn awaiting_share(&self, sid: SessionId) -> bool {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        state
            .active
            .values()
            .any(|run| run.pinned && run.session == sid)
            || state.results.pending(sid, now)
            || state.changes.pending(sid, now)
            || state
                .delivering
                .values()
                .any(|&(session, expires)| session == sid && expires > now)
    }

    fn claim(
        &self,
        sid: SessionId,
        req: &ShareRequest,
    ) -> Result<(Finished<Shareable>, DeliveryGuard)> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Consume and transfer the keepalive in one critical section. A second
        // caller cannot send this result, even while the first append is pending.
        let result = state.results.take(sid, req)?;
        let guard = self.hold(&mut state, sid, &req.receipt)?;
        Ok((result, guard))
    }

    fn hold(&self, state: &mut TestState, sid: SessionId, receipt: &str) -> Result<DeliveryGuard> {
        if state.delivering.len() >= MAX_RECEIPTS {
            return Err(error(
                StatusCode::TOO_MANY_REQUESTS,
                "正在处理的测试结果过多，本次确认已取消",
            ));
        }
        state
            .delivering
            .insert(receipt.to_owned(), (sid, Instant::now() + DELIVERY_TIMEOUT));
        Ok(DeliveryGuard {
            state: Arc::downgrade(&self.0),
            receipt: receipt.to_owned(),
        })
    }
    fn finish(
        &self,
        workspace: WorkspaceId,
        session: SessionId,
        grant: &str,
        target: Option<delivery::Target>,
        mut report: Value,
    ) -> Result<Json<Value>> {
        if let Some(target) = target {
            let text = share_preview(&report)?;
            let receipt = self.remember(workspace, session, grant, target, text.clone())?;
            report["share_preview"] = Value::String(text);
            report["receipt"] = Value::String(receipt);
        }
        Ok(Json(report))
    }
    fn remember(
        &self,
        workspace: WorkspaceId,
        session: SessionId,
        grant: &str,
        target: delivery::Target,
        text: String,
    ) -> Result<String> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let receipt = state
            .results
            .put(workspace, session, grant, Shareable { target, text })?;
        self.schedule_cleanup(&mut state);
        Ok(receipt)
    }

    fn schedule_cleanup(&self, state: &mut TestState) {
        if !state.cleanup_scheduled {
            state.cleanup_scheduled = true;
            let weak = Arc::downgrade(&self.0);
            // Expire stored output even if no one opens this page again. A single
            // timer serves all confirmations and never holds their contents.
            tokio::spawn(async move {
                loop {
                    let delay = {
                        let Some(state) = weak.upgrade() else {
                            return;
                        };
                        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        state.results.purge(now);
                        state.changes.purge(now);
                        state
                            .tickets
                            .retain(|_, t| now.duration_since(t.issued) < TICKET_TTL);
                        let next = state
                            .results
                            .0
                            .front()
                            .map(|r| r.expires)
                            .into_iter()
                            .chain(state.changes.0.front().map(|r| r.expires))
                            .chain(
                                state
                                    .tickets
                                    .values()
                                    .filter(|t| t.shell.is_some())
                                    .map(|t| t.issued + TICKET_TTL),
                            )
                            .min();
                        match next {
                            Some(expiry) => expiry.saturating_duration_since(now).min(RECEIPT_TTL),
                            None => {
                                state.cleanup_scheduled = false;
                                return;
                            }
                        }
                    };
                    tokio::time::sleep(delay).await;
                }
            });
        }
    }
    fn start(
        &self,
        workspace: WorkspaceId,
        session: SessionId,
        request: &RunRequest,
    ) -> Result<(RunGuard<'_>, oneshot::Receiver<()>)> {
        let mut runs = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = runs.tickets.remove(&request.attempt).ok_or_else(changed)?;
        if ticket.workspace != workspace
            || ticket.session != session
            || ticket.grant != request.task_grant
            || ticket.issued.elapsed() >= TICKET_TTL
        {
            return Err(changed());
        }
        if runs.active.contains_key(&workspace) {
            return Err(error(StatusCode::CONFLICT, "这个工作区已有测试正在运行"));
        }
        let (tx, rx) = oneshot::channel();
        runs.active.insert(
            workspace,
            Active {
                session,
                pinned: ticket.pinned,
                grant: request.task_grant.clone(),
                attempt: request.attempt.clone(),
                cancel: Some(tx),
            },
        );
        Ok((
            RunGuard {
                runs: self,
                workspace,
                pinned: ticket.pinned,
                shell: ticket.shell,
            },
            rx,
        ))
    }
}

#[derive(serde::Deserialize)]
struct Capabilities {
    vm: Option<String>,
    ssh_vm: Option<String>,
    session_id: Option<SessionId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VmLocation {
    Notebook,
    Ssh,
}

impl VmLocation {
    fn supports_source_oci(self) -> bool {
        self == Self::Ssh || cfg!(target_os = "linux")
    }

    fn from_node(name: &str, transport: &str) -> Option<Self> {
        match (name, transport) {
            ("local", "local") => Some(Self::Notebook),
            (name, "ssh")
                if name != "local" && blazar_transport::validate_ssh_target(name).is_ok() =>
            {
                Some(Self::Ssh)
            }
            _ => None,
        }
    }
}

impl Capabilities {
    fn supports_vm(&self) -> bool {
        self.vm.as_deref() == Some("1")
    }

    fn supports_ssh(&self) -> bool {
        self.ssh_vm.as_deref() == Some("1")
    }

    fn permits_source(&self, source: Option<VmLocation>) -> bool {
        self.supports_vm()
            && match source {
                Some(VmLocation::Notebook) => true,
                Some(VmLocation::Ssh) => self.supports_ssh(),
                None => false,
            }
    }

    fn require_compatible(
        &self,
        task: Option<&TestTask>,
        source: Option<VmLocation>,
    ) -> Result<()> {
        if task.is_some_and(TestTask::is_notebook_vm) && !self.permits_source(source) {
            return Err(error(
                StatusCode::CONFLICT,
                "此工作区使用笔记本虚拟机，请用支持该来源的新版笔记本界面管理",
            ));
        }
        Ok(())
    }
}

#[derive(Default, serde::Serialize)]
struct NotebookVm {
    supported: bool,
    environments: Vec<Environment>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    ssh_source: bool,
}

impl NotebookVm {
    fn has_environment(&self, task: &TestTask) -> bool {
        self.supported && self.environments.iter().any(|env| env.image == task.image)
    }

    fn can_run(&self, task: &TestTask, source: Option<VmLocation>) -> bool {
        if task.is_notebook_vm() {
            self.has_environment(task)
        } else {
            source.is_some_and(VmLocation::supports_source_oci)
        }
    }
}

async fn notebook_vm(st: &Shared, source: Option<VmLocation>) -> NotebookVm {
    if source.is_none() || st.services == crate::services::Services::Isolated {
        return NotebookVm::default();
    }
    #[cfg(target_os = "macos")]
    if let Some(parent) = st.mesh_ctx.staging_dir.parent() {
        use blazar_mcp::workspace::notebook_vm::{Tools, store};
        let root = parent.join("workspace-test-vms");
        let inventory = tokio::task::spawn_blocking(move || {
            Tools::discover()?;
            Some(NotebookVm {
                supported: true,
                environments: store::list(&root).ok()?,
                ssh_source: source == Some(VmLocation::Ssh),
            })
        })
        .await;
        return inventory.ok().flatten().unwrap_or_default();
    }
    NotebookVm::default()
}

fn stored_profile(raw: Option<&str>) -> Result<Option<TestTask>> {
    raw.map(|data| {
        let invalid = || error(StatusCode::CONFLICT, "已有测试配置无法读取");
        let task: TestTask = serde_json::from_str(data).map_err(|_| invalid())?;
        task.validate().map_err(|_| invalid())?;
        Ok(task)
    })
    .transpose()
}

async fn inspect(
    State(st): State<Shared>,
    Path(id): Path<WorkspaceId>,
    Query(caps): Query<Capabilities>,
) -> Result<Json<Value>> {
    let row = sqlx::query(
        "SELECT w.name,w.path,n.name AS node,n.transport,w.claude_location_grant,t.profile,t.task_grant,
            (SELECT workspace_shell_writeback_allowed FROM sessions WHERE id=?1 AND workspace_id=w.id) AS writeback,
            (SELECT s.id FROM workspace_test_sessions s JOIN accounts a ON a.id=s.account_id
             WHERE s.workspace_id=w.id AND (?1 IS NULL OR s.id=?1) AND s.claude_execution_node=a.egress_node
               AND a.disabled=0 AND a.status != 'logged_out' AND a.native_login_email IS NOT NULL
             ORDER BY s.created_at DESC LIMIT 1) AS candidate
         FROM workspaces w JOIN nodes n ON n.id=w.node_id
         LEFT JOIN workspace_test_tasks t ON t.workspace_id=w.id
         WHERE w.id=?2 AND w.archived_at IS NULL",
    )
    .bind(caps.session_id.map(|s| s.to_string()))
    .bind(id.to_string())
    .fetch_optional(st.db.pool())
    .await
    .map_err(database)?
    .ok_or_else(|| error(StatusCode::NOT_FOUND, "找不到这个工作区"))?;
    let profile = stored_profile(row.get::<Option<&str>, _>("profile"))?;
    let source = VmLocation::from_node(row.get("node"), row.get("transport"));
    caps.require_compatible(profile.as_ref(), source)?;
    let vm = notebook_vm(&st, source.filter(|_| caps.permits_source(source))).await;
    let candidate = row
        .get::<Option<String>, _>("candidate")
        .and_then(|id| uuid::Uuid::parse_str(&id).ok())
        .map(SessionId::from);
    let live = st.running.read().await;
    let sid = candidate.filter(|s| {
        live.get(s).is_some_and(|r| {
            r.workspace_id == id && r.live.as_ref().is_some_and(|l| l.run.accepts_input())
        })
    });
    let mut runs = st
        .workspace_tests
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let active = runs
        .active
        .get(&id)
        .map(|r| json!({"session_id":r.session}));
    let grant = row.get::<Option<String>, _>("task_grant");
    let ticket = runs.confirm(
        id,
        sid,
        grant.as_deref(),
        profile.as_ref().is_some_and(|p| vm.can_run(p, source)),
        caps.session_id.is_some(),
    )?;
    let mut body = json!({"workspace_id":id,"name":row.get::<String,_>("name"),"node":row.get::<String,_>("node"),
        "path":row.get::<String,_>("path"),"location_grant":row.get::<String,_>("claude_location_grant"),
        "task_grant":grant,"next_run":ticket,
        "session_id":sid,"running":active,"profile":profile,
        "source_oci_supported":source.is_some_and(VmLocation::supports_source_oci)});
    if caps.supports_vm() {
        body["shell_writeback"] = json!(
            caps.permits_source(source)
                && caps.session_id.is_some()
                && caps.session_id == sid
                && profile
                    .as_ref()
                    .is_some_and(|p| p.is_notebook_vm() && vm.has_environment(p))
                && row.get::<Option<bool>, _>("writeback") == Some(true)
        );
        body["notebook_vm"] = json!(vm);
    }
    Ok(Json(body))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    location_grant: String,
    task_grant: Option<String>,
    // A missing "profile" must not accidentally delete the current registration.
    profile: Value,
}

async fn save(
    State(st): State<Shared>,
    Path(id): Path<WorkspaceId>,
    Query(caps): Query<Capabilities>,
    Json(edit): Json<Edit>,
) -> Result<StatusCode> {
    let task = if edit.profile.is_null() {
        None
    } else {
        let p: TestTask = serde_json::from_value(edit.profile)
            .map_err(|_| error(StatusCode::BAD_REQUEST, "测试配置格式无效"))?;
        p.validate()
            .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))?;
        Some(p)
    };
    let selected_vm = task.as_ref().filter(|p| p.is_notebook_vm());
    if let Some(selected) = selected_vm {
        let (name, transport): (String, String) = sqlx::query_as(
            "SELECT n.name,n.transport FROM workspaces w JOIN nodes n ON n.id=w.node_id
             WHERE w.id=? AND w.claude_location_grant=? AND w.archived_at IS NULL",
        )
        .bind(id.to_string())
        .bind(&edit.location_grant)
        .fetch_optional(st.db.pool())
        .await
        .map_err(database)?
        .ok_or_else(changed)?;
        let source = VmLocation::from_node(&name, &transport);
        caps.require_compatible(task.as_ref(), source)?;
        if !notebook_vm(&st, source).await.has_environment(selected) {
            return Err(error(
                StatusCode::CONFLICT,
                "此笔记本虚拟机环境当前不可用，请刷新已导入环境",
            ));
        }
    }
    let new = task
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| error(StatusCode::BAD_REQUEST, "无法保存此测试配置"))?;
    let mut tx = st
        .db
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(database)?;
    let previous:Option<(String,Option<String>,Option<String>,String,String)>=sqlx::query_as(
        "SELECT w.claude_location_grant,t.task_grant,t.profile,n.name,n.transport
         FROM workspaces w JOIN nodes n ON n.id=w.node_id
         LEFT JOIN workspace_test_tasks t ON t.workspace_id=w.id WHERE w.id=? AND w.archived_at IS NULL")
        .bind(id.to_string()).fetch_optional(&mut *tx).await.map_err(database)?;
    let Some((location, grant, old, name, transport)) = previous else {
        return Err(changed());
    };
    if edit.location_grant != location || edit.task_grant != grant {
        return Err(changed());
    }
    let source = VmLocation::from_node(&name, &transport);
    caps.require_compatible(task.as_ref(), source)?;
    if !caps.permits_source(source) {
        caps.require_compatible(stored_profile(old.as_deref())?.as_ref(), source)?;
    }
    if old != new {
        if let Some(profile) = new {
            sqlx::query("INSERT INTO workspace_test_tasks(workspace_id,profile,task_grant)
                VALUES(?,?,lower(hex(randomblob(16))))
                ON CONFLICT(workspace_id) DO UPDATE SET profile=excluded.profile, task_grant=excluded.task_grant")
                .bind(id.to_string()).bind(profile).execute(&mut *tx).await.map_err(database)?;
        } else {
            sqlx::query("DELETE FROM workspace_test_tasks WHERE workspace_id=?")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(database)?;
        }
    }
    tx.commit().await.map_err(database)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellRequest {
    task_grant: String,
    command: String,
    #[serde(default)]
    review_changes: bool,
}

async fn shell_preview(
    State(st): State<Shared>,
    Path(sid): Path<SessionId>,
    Query(caps): Query<Capabilities>,
    Json(req): Json<ShellRequest>,
) -> Result<Json<Value>> {
    let mut target = delivery::capture(&st, sid, &req.task_grant)
        .await
        .map_err(|_| changed())?;
    let original = stored_profile(Some(target.registered_profile()))?.ok_or_else(changed)?;
    let profile = original
        .with_shell_command(&req.command)
        .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))?;
    let source = if target.local_source() {
        VmLocation::Notebook
    } else {
        VmLocation::Ssh
    };
    if profile.is_notebook_vm() {
        if source == VmLocation::Ssh && !caps.supports_ssh() {
            return Err(error(
                StatusCode::CONFLICT,
                "此 SSH 工作区需要支持远端快照的新版笔记本界面",
            ));
        }
        if !notebook_vm(&st, Some(source))
            .await
            .has_environment(&profile)
        {
            return Err(error(
                StatusCode::CONFLICT,
                "已登记的笔记本虚拟机环境当前不可用",
            ));
        }
        target = target
            .pin_vm_source(&st, req.review_changes)
            .await
            .map_err(|e| error(StatusCode::CONFLICT, e.to_string()))?;
    } else if !source.supports_source_oci() {
        return Err(error(
            StatusCode::CONFLICT,
            "工作区主机上的 Podman 执行需要 Linux，请更换此工作区的测试环境",
        ));
    } else if req.review_changes {
        return Err(error(
            StatusCode::CONFLICT,
            "文件修改预览需要笔记本虚拟机环境",
        ));
    }
    issue_shell_ticket(&st.workspace_tests, sid, &req, profile, target)
}

fn issue_shell_ticket(
    registry: &RunningTests,
    sid: SessionId,
    req: &ShellRequest,
    profile: TestTask,
    target: delivery::Target,
) -> Result<Json<Value>> {
    let workspace = target.workspace();
    let mut runs = registry.0.lock().unwrap_or_else(|e| e.into_inner());
    if runs.active.contains_key(&workspace) {
        return Err(error(StatusCode::CONFLICT, "这个工作区已有测试正在运行"));
    }
    let ticket = runs.issue(
        workspace,
        sid,
        &req.task_grant,
        true,
        Some(ShellApproval {
            profile: profile.clone(),
            target,
            review_changes: req.review_changes,
        }),
    )?;
    registry.schedule_cleanup(&mut runs);
    let mut response = json!({"session_id":sid, "task_grant":req.task_grant, "next_run":ticket, "profile":profile});
    if req.review_changes {
        response["review_changes"] = json!(true);
    }
    Ok(Json(response))
}

#[cfg(test)]
pub(crate) use changes::verify_review_router;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RunRequest {
    task_grant: String,
    attempt: String,
}

async fn run(
    State(st): State<Shared>,
    Path(sid): Path<SessionId>,
    Json(req): Json<RunRequest>,
) -> Result<Json<Value>> {
    let workspace = st
        .running
        .read()
        .await
        .get(&sid)
        .and_then(|r| {
            r.live
                .as_ref()
                .filter(|l| l.run.accepts_input())
                .map(|_| r.workspace_id)
        })
        .ok_or_else(changed)?;
    let (guard, mut cancelled) = st.workspace_tests.start(workspace, sid, &req)?;
    let execute = async {
        let conflict = |e: anyhow::Error| error(StatusCode::CONFLICT, e.to_string());
        let shell = guard.shell.as_ref();
        let target = if let Some(approval) = shell {
            Some(approval.target.clone())
        } else if guard.pinned {
            let target = delivery::capture(&st, sid, &req.task_grant)
                .await
                .map_err(conflict)?;
            let profile = stored_profile(Some(target.registered_profile()))?.ok_or_else(changed)?;
            Some(if !target.local_source() && profile.is_notebook_vm() {
                target.pin_vm_source(&st, false).await.map_err(conflict)?
            } else {
                target
            })
        } else {
            None
        };
        let report = crate::workspace_bridge::run_workspace_test(
            &st,
            sid,
            &req.task_grant,
            target.as_ref(),
            shell.map(|a| &a.profile),
            shell.is_some_and(|a| a.review_changes),
        )
        .await
        .map_err(conflict)?;
        guard.finish(sid, &req.task_grant, target, report)
    };
    tokio::select! {
        biased;
        _ = &mut cancelled => Err(error(StatusCode::CONFLICT, "测试已取消")),
        result = execute => result,
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareRequest {
    task_grant: String,
    receipt: String,
}

async fn share(
    State(st): State<Shared>,
    Path(sid): Path<SessionId>,
    Json(req): Json<ShareRequest>,
) -> Result<StatusCode> {
    // Consume atomically before any await or send. Duplicate requests and
    // ambiguous delivery failures must never send a second message.
    let (result, guard) = st.workspace_tests.claim(sid, &req)?;
    // An explicit POST handed over the one-shot result. Finish the same
    // bounded send and its history transaction if the browser loses its reply.
    let uncertain = || {
        error(
            StatusCode::CONFLICT,
            "未能确认发送是否完成，请查看原会话记录。此次发送确认已用完",
        )
    };
    tokio::spawn(async move {
        let _guard = guard;
        let send = async {
            let live = st
                .running
                .read()
                .await
                .get(&sid)
                .is_some_and(|r| r.workspace_id == result.workspace);
            if !live {
                return Err(changed());
            }
            delivery::deliver(&st, &result.payload.target, &result.payload.text)
                .await
                .map_err(|e| error(StatusCode::CONFLICT, e.to_string()))?;
            Ok(StatusCode::NO_CONTENT)
        };
        tokio::time::timeout(DELIVERY_TIMEOUT, send)
            .await
            .map_err(|_| uncertain())?
    })
    .await
    .map_err(|_| uncertain())?
}

#[cfg(test)]
fn fixture_http(
    st: &Shared,
) -> impl Fn(axum::http::request::Builder, axum::body::Body) -> tower::util::Oneshot<Router, Request>
+ use<> {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let session = st.auth.get_or_init(|| {
        crate::auth::Session::with_token_file(
            std::path::Path::new("fixture/hub.sqlite"),
            None,
            None,
        )
        .unwrap()
    });
    let token = session.token().to_owned();
    let router = crate::build_router(st.clone());
    move |request: axum::http::request::Builder, body: Body| {
        let mut request = request
            .header("content-type", "application/json")
            .header("host", "127.0.0.1:7777")
            .header("authorization", format!("Bearer {token}"))
            .body(body)
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:7777".parse::<SocketAddr>().unwrap()));
        router.clone().oneshot(request)
    }
}

#[cfg(test)]
pub(crate) async fn verify_shell_via_router(
    st: &Shared,
    sid: SessionId,
    workspace: WorkspaceId,
    grant: &str,
) -> String {
    use axum::body::Body;
    let send = fixture_http(st);
    let target = delivery::capture(st, sid, grant).await.unwrap();
    // Use the same authenticated router and real notebook registry as sharing. This
    // fixture uses isolated services: even a correct ticket cannot start a host job.
    let shell_path = format!("/api/sessions/{sid}/workspace-test/shell-preview");
    let json_body = |v: Value| Body::from(v.to_string());
    let command = "printf '%s\n' \"$PWD\"; wc -l < unit.txt";
    let original = serde_json::from_str::<TestTask>(target.registered_profile()).unwrap();
    let inspect_uri = format!("/api/workspaces/{workspace}/test-task?session_id={sid}");
    let mut grant = grant;
    if !cfg!(target_os = "linux") {
        // An eligible live local session and its saved OCI task remain visible,
        // but neither the registered command nor a one-off shell gets a ticket.
        let response = send(axum::http::Request::get(&inspect_uri), Body::empty())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let view: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["session_id"], sid.to_string());
        assert_eq!(view["source_oci_supported"], false);
        assert_eq!(view["profile"], serde_json::to_value(&original).unwrap());
        assert_eq!(view["task_grant"], grant);
        assert!(view["next_run"].is_null());
        let response = send(
            axum::http::Request::post(&shell_path),
            json_body(json!({"task_grant":grant,"command":command})),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(st.workspace_tests.0.lock().unwrap().tickets.is_empty());

        // Move only this fixture project to a synthetic SSH source and register
        // the unchanged task with fresh grants in this isolated test database.
        const SSH_GRANT: &str = "9876543210abcdef9876543210abcdef";
        let mut tx = st.db.pool().begin().await.unwrap();
        sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES('linux-fixture','linux-fixture','ssh','0')")
            .execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE workspaces SET node_id='linux-fixture' WHERE id=?")
            .bind(workspace.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET claude_location_grant=(SELECT claude_location_grant FROM workspaces WHERE id=?) WHERE id=?")
            .bind(workspace.to_string()).bind(sid.to_string()).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO workspace_test_tasks(workspace_id,profile,task_grant) VALUES(?,?,?)",
        )
        .bind(workspace.to_string())
        .bind(serde_json::to_string(&original).unwrap())
        .bind(SSH_GRANT)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        grant = SSH_GRANT;
    }
    let response = send(axum::http::Request::get(&inspect_uri), Body::empty())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    let view: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(view["source_oci_supported"], true);
    assert!(view["next_run"].is_string());
    let response = send(
        axum::http::Request::post(&shell_path),
        json_body(json!({"task_grant":grant,"command":command})),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024)
        .await
        .unwrap();
    let shell: Value = serde_json::from_slice(&bytes).unwrap();
    let attempt = shell["next_run"].as_str().unwrap();
    assert_eq!(
        shell,
        json!({"session_id":sid,"task_grant":grant,"next_run":attempt,"profile": {
        "image":original.image,"files":original.files,"argv":["/bin/sh","-c",command]}})
    );
    assert_eq!(
        serde_json::from_str::<TestTask>(
            &sqlx::query_scalar::<_, String>(
                "SELECT profile FROM workspace_test_tasks WHERE workspace_id=?"
            )
            .bind(workspace.to_string())
            .fetch_one(st.db.pool())
            .await
            .unwrap()
        )
        .unwrap(),
        original
    );
    let body = json!({"task_grant":grant,"attempt":attempt});
    let run_uri = format!("/api/sessions/{sid}/workspace-test");
    let mut injected = body.clone();
    injected["command"] = json!("other command");
    assert_eq!(
        send(axum::http::Request::post(&run_uri), json_body(injected))
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    {
        let runs = st.workspace_tests.0.lock().unwrap();
        assert_eq!(
            runs.tickets
                .get(attempt)
                .unwrap()
                .shell
                .as_ref()
                .unwrap()
                .profile
                .argv[2],
            command
        );
    }
    // Replace the Arc while keeping the same session, detached run ID, run directory,
    // account and workspace. A mere database/sid recheck would permit this command.
    let old = {
        let mut running = st.running.write().await;
        let slot = running.get_mut(&sid).unwrap().live.as_mut().unwrap();
        let replacement = Arc::new(crate::run::Live {
            run: slot.run.clone(),
            interactive: true,
            state: tokio::sync::Mutex::new(crate::run::LiveState {
                next_seq: 1,
                pending_user: 0,
                unreplayed: vec![],
                user_no: 1,
                eof_sent: false,
                interrupt_requested: false,
                interrupted_at: None,
                bg: Default::default(),
                idle: true,
                test_review_until: None,
                finished_at: None,
                app: Default::default(),
            }),
        });
        std::mem::replace(slot, replacement)
    };
    let revoked = send(axum::http::Request::post(&run_uri), json_body(body.clone()))
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(revoked.into_body(), 4096)
        .await
        .unwrap();
    let changed: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        changed["error"]
            .as_str()
            .unwrap()
            .contains("原 Claude 会话")
    );
    st.running.write().await.get_mut(&sid).unwrap().live = Some(old);
    assert_eq!(
        send(axum::http::Request::post(&run_uri), json_body(body))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let response = send(
        axum::http::Request::post(&shell_path),
        json_body(json!({"task_grant":grant,"command":command})),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024)
        .await
        .unwrap();
    let shell: Value = serde_json::from_slice(&bytes).unwrap();
    let request = RunRequest {
        task_grant: grant.to_owned(),
        attempt: shell["next_run"].as_str().unwrap().to_owned(),
    };
    let (guard, _cancel) = st.workspace_tests.start(workspace, sid, &request).unwrap();
    let approval = guard.shell.as_ref().unwrap();
    assert_eq!(
        approval.profile,
        original.with_shell_command(command).unwrap()
    );
    approval.target.recheck(st).await.unwrap();
    // Synthetic source result injected after the isolated executor boundary. The
    // same guard builds the operation marker, stores the exact preview and receipt.
    let Json(result) = guard.finish(sid,grant,Some(approval.target.clone()),json!({"exit_code":5,"stdout":"shell fixture result\n/new","stderr":"","truncated":false})).unwrap();
    drop(guard);
    let preview = result["share_preview"].as_str().unwrap();
    assert!(preview.starts_with(SHELL_SHARE_PREFIX));
    assert!(!preview.contains(command));
    assert_eq!(result["operation"], "shell");
    let result_body = json!({"task_grant":grant,"receipt":result["receipt"]});
    let share_uri = format!("{run_uri}/share");
    for expected in [StatusCode::NO_CONTENT, StatusCode::CONFLICT] {
        assert_eq!(
            send(
                axum::http::Request::post(&share_uri),
                json_body(result_body.clone())
            )
            .await
            .unwrap()
            .status(),
            expected
        );
    }
    preview.to_owned()
}

#[cfg(test)]
pub(crate) async fn verify_share_via_router(
    st: &Shared,
    sid: SessionId,
    workspace: WorkspaceId,
    grant: &str,
    target: delivery::Target,
) -> String {
    use axum::body::Body;
    let send = fixture_http(st);
    for selected in [sid, SessionId::new()] {
        let uri = format!("/api/workspaces/{workspace}/test-task?vm=1&session_id={selected}");
        let response = send(axum::http::Request::get(uri), Body::empty())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024)
            .await
            .unwrap();
        let view: Value = serde_json::from_slice(&bytes).unwrap();
        if selected == sid {
            assert_eq!(view["session_id"], sid.to_string());
            assert_eq!(
                view["next_run"].is_string(),
                !target.local_source() || cfg!(target_os = "linux")
            );
        } else {
            assert!(view["session_id"].is_null() && view["next_run"].is_null());
        }
    }
    assert!(
        !st.workspace_tests.awaiting_share(sid),
        "opening the review must not keep a process alive"
    );
    let data = json!({"exit_code":23,"stdout":"fixture\u{0000} output\n/stop","stderr":"line\n<not a command>","truncated":false});
    let Json(report) = st
        .workspace_tests
        .finish(workspace, sid, grant, Some(target.clone()), data.clone())
        .unwrap();
    assert!(st.workspace_tests.awaiting_share(sid));
    let post = |report: &Value| {
        send(
            axum::http::Request::post(format!("/api/sessions/{sid}/workspace-test/share")),
            Body::from(json!({"receipt":report["receipt"],"task_grant":grant}).to_string()),
        )
    };
    let wait_sending = |wanted: bool| async move {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let sending = !st.workspace_tests.0.lock().unwrap().delivering.is_empty();
                if sending == wanted {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    };
    let gate = st.running.write().await;
    let first = tokio::spawn(post(&report));
    wait_sending(true).await;
    assert!(
        st.workspace_tests.awaiting_share(sid),
        "the consumed result stays alive through the append"
    );
    let duplicate = post(&report).await.unwrap();
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    drop(gate);
    let response = first.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(post(&report).await.unwrap().status(), StatusCode::CONFLICT);
    assert!(!st.workspace_tests.awaiting_share(sid));

    // Drop the HTTP owner after the hand-off but before the workspace check.
    // A stale workspace must still fail; the bounded sender releases its hold.
    let Json(stale) = st
        .workspace_tests
        .finish(WorkspaceId::new(), sid, grant, Some(target), data)
        .unwrap();
    let gate = st.running.write().await;
    let owner = tokio::spawn(post(&stale));
    wait_sending(true).await;
    owner.abort();
    assert!(owner.await.unwrap_err().is_cancelled());
    assert!(st.workspace_tests.awaiting_share(sid));
    drop(gate);
    wait_sending(false).await;
    assert!(!st.workspace_tests.awaiting_share(sid));
    assert_eq!(post(&stale).await.unwrap().status(), StatusCode::CONFLICT);
    report["share_preview"].as_str().unwrap().into()
}

async fn cancel(
    State(st): State<Shared>,
    Path(sid): Path<SessionId>,
    Json(req): Json<RunRequest>,
) -> Result<StatusCode> {
    {
        let mut runs = st
            .workspace_tests
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(run) = runs
            .active
            .values_mut()
            .find(|r| r.session == sid && r.grant == req.task_grant && r.attempt == req.attempt)
        {
            if let Some(tx) = run.cancel.take() {
                let _ = tx.send(());
            }
        }
        if runs
            .tickets
            .get(&req.attempt)
            .is_some_and(|t| t.session == sid && t.grant == req.task_grant)
        {
            runs.tickets.remove(&req.attempt);
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_previews_contain_only_the_exact_reviewed_escaped_report() {
        let report =
            json!({"exit_code":11,"stdout":"\u{0000}\n/login\n","stderr":"盲测","truncated":true});
        let text = share_preview(&report).unwrap();
        let encoded = text.strip_prefix(SHARE_PREFIX).unwrap();
        assert_eq!(encoded.lines().count(), 1);
        assert!(!encoded.contains('\0'));
        assert_eq!(serde_json::from_str::<Value>(encoded).unwrap(), report);
        let mut invalid = report.clone();
        invalid["text"] = "spoof".into();
        assert!(share_preview(&invalid).is_err());
        invalid = report.clone();
        invalid["stdout"] = "x".repeat(24 * 1024 + 1).into();
        assert!(share_preview(&invalid).is_err());
        invalid = report.clone();
        invalid["exit_code"] = json!(3.5);
        assert!(share_preview(&invalid).is_err());
        let controls = "\0".repeat(24 * 1024);
        let largest = json!({"exit_code":-1,"stdout":controls,"stderr":controls,"truncated":true});
        assert!(
            share_preview(&largest).unwrap().len()
                < blazar_mcp::workspace::registered_test::MAX_RESULT_BYTES
        );

        let runs = RunningTests::default();
        let old = runs
            .finish(
                WorkspaceId::new(),
                SessionId::new(),
                "g",
                None,
                report.clone(),
            )
            .unwrap();
        assert_eq!(old.0, report);
        assert!(runs.0.lock().unwrap().results.0.is_empty());
    }

    #[test]
    fn receipts_are_bounded_expire_and_authorize_only_one_send_to_the_bound_session() {
        let mut results = Receipts::default();
        let (ws, sid) = (WorkspaceId::new(), SessionId::new());
        let grant = "a".repeat(32);
        let mut request = ShareRequest {
            task_grant: grant.clone(),
            receipt: results
                .put(ws, sid, &grant, String::from("reviewed"))
                .unwrap(),
        };
        assert_eq!(request.receipt.len(), 32);
        assert!(results.take(SessionId::new(), &request).is_err());
        request.task_grant = "b".repeat(32);
        assert!(results.take(sid, &request).is_err());
        request.task_grant = grant.clone();
        let captured = results.take(sid, &request).unwrap();
        assert_eq!(captured.workspace, ws);
        assert_eq!(captured.payload, "reviewed");
        assert!(results.take(sid, &request).is_err());
        request.receipt = results
            .put(ws, sid, &grant, String::from("expired"))
            .unwrap();
        results.0.front_mut().unwrap().expires = Instant::now();
        assert!(!results.pending(sid, Instant::now()));
        assert!(results.take(sid, &request).is_err());
        request.receipt = results
            .put(ws, sid, &grant, String::from("oldest"))
            .unwrap();
        for i in 0..MAX_RECEIPTS {
            results.put(ws, sid, &grant, i.to_string()).unwrap();
        }
        assert_eq!(results.0.len(), MAX_RECEIPTS);
        assert!(results.take(sid, &request).is_err());
    }

    #[test]
    fn only_a_matching_explicit_pin_can_enable_result_sharing_at_run_start() {
        let runs = RunningTests::default();
        let (ws, sid) = (WorkspaceId::new(), SessionId::new());
        for pin in [false, true] {
            let attempt = runs
                .0
                .lock()
                .unwrap()
                .issue(ws, sid, "g", pin, None)
                .unwrap();
            let req = RunRequest {
                task_grant: "g".into(),
                attempt,
            };
            assert!(!runs.awaiting_share(sid));
            let (guard, _) = runs.start(ws, sid, &req).unwrap();
            assert_eq!(guard.pinned, pin);
            assert_eq!(runs.awaiting_share(sid), pin);
            assert!(!runs.awaiting_share(SessionId::new()));
        }
    }

    #[test]
    fn ssh_vm_requires_both_the_capability_and_a_registered_ssh_source() {
        let mut caps = Capabilities {
            vm: Some("1".into()),
            ssh_vm: None,
            session_id: None,
        };
        let local = VmLocation::from_node("local", "local");
        let remote = VmLocation::from_node("fixture", "ssh");
        assert!(caps.permits_source(local));
        assert!(!caps.permits_source(remote));
        caps.ssh_vm = Some("1".into());
        assert!(caps.permits_source(local));
        assert!(caps.permits_source(remote));
        for (name, transport) in [
            ("local", "ssh"),
            ("fixture", "local"),
            ("-invalid", "ssh"),
            ("fixture", "docker"),
        ] {
            assert!(!caps.permits_source(VmLocation::from_node(name, transport)));
        }
        caps.vm = None;
        assert!(!caps.permits_source(remote));
    }

    #[test]
    fn only_the_selected_installed_vm_environment_can_receive_confirmation() {
        let id = format!("vm-sha256:{}", "a".repeat(64));
        let mut profile = TestTask {
            image: id.clone(),
            argv: vec!["/bin/true".to_owned()],
            files: vec!["test.sh".to_owned()],
        };
        let mut vm = NotebookVm {
            supported: true,
            ssh_source: false,
            environments: vec![Environment {
                image: id,
                label: "本地夹具".to_owned(),
            }],
        };
        let (ws, sid) = (WorkspaceId::new(), SessionId::new());
        let mut state = TestState::default();
        let mut confirmed = |task: &TestTask, inventory: &NotebookVm, source: VmLocation| {
            state
                .confirm(
                    ws,
                    Some(sid),
                    Some("grant"),
                    inventory.can_run(task, Some(source)),
                    false,
                )
                .unwrap()
                .is_some()
        };
        assert!(confirmed(&profile, &vm, VmLocation::Notebook));
        vm.supported = false;
        assert!(!confirmed(&profile, &vm, VmLocation::Notebook));
        vm.supported = true;
        profile.image = format!("vm-sha256:{}", "b".repeat(64));
        assert!(!confirmed(&profile, &vm, VmLocation::Notebook));
        profile.image = format!("sha256:{}", "a".repeat(64));
        assert!(confirmed(&profile, &NotebookVm::default(), VmLocation::Ssh));
        assert_eq!(
            confirmed(&profile, &NotebookVm::default(), VmLocation::Notebook),
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn a_registered_test_honors_the_session_mode_and_read_or_execution_denials() {
        let mut spec = blazar_runtime::SessionSpec::new("/fixture", "hi");
        assert!(allowed_for_native_session(&spec, "hi"));
        spec.permission_mode = Some("plan".into());
        assert!(!allowed_for_native_session(&spec, "hi"));
        spec.permission_mode = Some("default".into());
        assert!(!allowed_for_native_session(&spec, " /compact"));
        for rule in [
            "Bash",
            "Read",
            "RunTests",
            "mcp__blazar__Read",
            "mcp__blazar__RunTests",
        ] {
            spec.disallowed_tools = vec![rule.into()];
            assert!(!allowed_for_native_session(&spec, "hi"), "{rule}");
        }
        spec.disallowed_tools = vec!["WebFetch".into()];
        assert!(allowed_for_native_session(&spec, "hi"));
    }

    #[test]
    fn independent_confirmations_do_not_replay_or_supersede_a_running_test() {
        let runs = RunningTests::default();
        let ws = WorkspaceId::new();
        let sid = SessionId::new();
        let issue = || RunRequest {
            attempt: runs
                .0
                .lock()
                .unwrap()
                .issue(ws, sid, "grant", false, None)
                .unwrap(),
            task_grant: "grant".into(),
        };
        let a = issue();
        let b = issue();
        assert_ne!(a.attempt, b.attempt);
        let (hold, mut signal) = runs.start(ws, sid, &a).unwrap();
        assert!(runs.start(ws, sid, &b).is_err());
        assert!(signal.try_recv().is_err());
        drop(hold);
        assert!(runs.start(ws, sid, &a).is_err());
        assert!(runs.start(ws, sid, &b).is_err());
        let c = issue();
        assert!(runs.start(ws, SessionId::new(), &c).is_err());
        let d = issue();
        runs.0
            .lock()
            .unwrap()
            .tickets
            .get_mut(&d.attempt)
            .unwrap()
            .issued -= Duration::from_secs(601);
        assert!(runs.start(ws, sid, &d).is_err());
    }
}
