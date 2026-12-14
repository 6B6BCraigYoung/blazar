use std::sync::Arc;
use std::time::Duration;

use blazar_core_types::{
    ApprovalDecision, ApprovalId, EntryKind, NormalizedEntry, Outcome, ProviderSessionId,
    SessionId, WorkspaceId,
};
use blazar_db::NewApproval;
use blazar_runtime::ImageInput;
use blazar_runtime::cli_runtime::{
    CliRuntime, approval_response_json, control_json, interrupt_json, user_input_line_with_images,
};
use blazar_transport::detached::{DetachedRun, RunState};
use chrono::Utc;
use futures::StreamExt;
use tokio::sync::Mutex;

use crate::state::{AppState, RunningSession, ServerEvent};

#[path = "run_approval.rs"]
mod approval_delivery;
pub(crate) use approval_delivery::{CANCELLED_LOCALLY, Delivery, cancel_if_stale};

type Shared = Arc<AppState>;

pub(crate) fn detached_transport(
    _st: &Shared,
    node: &str,
    native: bool,
    transport_for: impl FnOnce(&str) -> Arc<dyn blazar_transport::NodeTransport>,
) -> Arc<dyn blazar_transport::NodeTransport> {
    if native {
        #[cfg(test)]
        if _st.services == crate::services::Services::Isolated {
            return transport_for("local");
        }
        blazar_transport::detached::isolated_local()
    } else {
        transport_for(node)
    }
}

pub struct Live {
    pub run: DetachedRun,

    pub interactive: bool,
    pub state: Mutex<LiveState>,
}

pub struct LiveState {
    pub next_seq: u64,

    pub pending_user: u32,
    pub unreplayed: Vec<String>,

    pub user_no: u32,
    pub eof_sent: bool,
    pub interrupt_requested: bool,
    pub interrupted_at: Option<String>,

    pub bg: std::collections::HashSet<String>,
    pub idle: bool,
    pub test_review_until: Option<tokio::time::Instant>,

    /// When the last turn reported `finished`; cleared by any new activity or
    /// input. A session whose turn has been over for [`SETTLE_AFTER`] is only
    /// alive for its background tasks (or because a bookkeeping flag stayed
    /// stuck), so it must never keep a user's message waiting.
    pub finished_at: Option<std::time::Instant>,

    pub app: AppTurn,
}

/// How long after `finished` a session counts as settled.
pub const SETTLE_AFTER: Duration = Duration::from_secs(15);

impl LiveState {
    /// The turn has been over for a while and nothing new has started.
    #[must_use]
    pub fn settled(&self) -> bool {
        self.finished_at
            .is_some_and(|t| t.elapsed() >= SETTLE_AFTER)
    }

    /// A message written to this session's stdin would start a new turn
    /// (claude's stream-json input accepts messages while background tasks run).
    #[must_use]
    pub fn takes_input(&self) -> bool {
        !self.eof_sent && !self.interrupt_requested && (self.idle || self.settled())
    }
}

#[derive(Debug, Default, Clone)]
pub struct AppTurn {
    pub enabled: bool,
    pub acp: bool,
    pub thread: Option<String>,
    pub turn: Option<String>,
    pub first: Option<(String, Vec<ImageInput>)>,
    /// ACP: the `session/new`/`session/load` line, held until `initialize` answers.
    pub open: Option<(String, String)>,
    pub steers: std::collections::HashMap<String, (String, Vec<ImageInput>)>,
    /// The session's permission mode now. Codex: every `turn/start` carries it.
    pub mode: Option<String>,
    /// Codex: the sandbox policy the app server reported for the thread.
    pub sandbox: Option<serde_json::Value>,
    pub model: Option<String>,
    pub pending_model_prompt: Option<(String, String)>,
    pub outstanding: u32,
}

impl AppTurn {
    /// Codex: the sandbox and approval policy a new turn starts with.
    #[must_use]
    pub fn turn_policy(&self) -> serde_json::Value {
        blazar_runtime::codex_app::turn_policy(self.mode.as_deref(), self.sandbox.as_ref())
    }
}

/// Only the session's own thread moves its turn: a sub-agent's turn starting
/// or ending must not be steered, interrupted or taken for the end of the turn.
pub fn apply_ids(app: &mut AppTurn, ids: &blazar_runtime::codex_app::Ids) {
    if let Some(t) = &ids.thread {
        app.thread = Some(t.clone());
    }
    if let Some(sandbox) = &ids.sandbox {
        app.sandbox = Some(sandbox.clone());
    }
    if !ids.main_turn(app.thread.as_deref()) {
        return;
    }
    if let Some(t) = &ids.turn {
        app.turn = Some(t.clone());
    }
    if ids.turn_ended {
        app.turn = None;
    }
}

async fn retry_steer(ctx: &Ctx, line: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    let Some(cid) = v
        .get("id")
        .and_then(serde_json::Value::as_str)
        .and_then(|id| id.strip_prefix("blazar-steer-"))
    else {
        return;
    };
    let retry = {
        let mut s = ctx.live.state.lock().await;
        let pending = s.app.steers.remove(cid);
        match (v.get("error").is_some(), pending, s.app.thread.clone()) {
            (true, Some(p), Some(thread)) => Some((thread, p, s.app.turn_policy())),
            _ => None,
        }
    };
    if let Some((thread, (text, images), policy)) = retry {
        let json = blazar_runtime::codex_app::turn_start(&thread, &text, &images, cid, &policy);
        if let Err(e) = ctx.live.run.append(&format!("t-{cid}"), &json).await {
            tracing::warn!(target: "blazar::run", "插话没赶上这一轮，另起一轮也失败了：{e}");
        }
    }
}

async fn drive_app(ctx: &Ctx, line: &str) {
    if line.contains("\"blazar-steer-") {
        retry_steer(ctx, line).await;
    }
    if let Some(reply) = blazar_runtime::codex_app::unsupported_reply(line) {
        let id = format!("r-{}", uuid::Uuid::now_v7());
        if let Err(e) = ctx.live.run.append(&id, &reply).await {
            tracing::warn!(target: "blazar::run", "回不了 Codex 的请求：{e}");
        }
        return;
    }
    let ids = blazar_runtime::codex_app::ids(line);
    if ids == blazar_runtime::codex_app::Ids::default() {
        return;
    }
    let first = {
        let mut s = ctx.live.state.lock().await;
        apply_ids(&mut s.app, &ids);
        match (s.app.thread.clone(), ids.thread.is_some()) {
            (Some(thread), true) => s.app.first.take().map(|f| (thread, f, s.app.turn_policy())),
            _ => None,
        }
    };
    if let Some((thread, (text, images), policy)) = first {
        let json = blazar_runtime::codex_app::first_turn(&thread, &text, &images, "u-1", &policy);
        if let Err(e) = ctx.live.run.append("u-1", &json).await {
            tracing::warn!(target: "blazar::run", "发不出第一轮：{e}");
        }
    }
}

async fn saved_acp_opening(
    st: &Shared,
    sid: SessionId,
) -> anyhow::Result<Option<Vec<(String, String)>>> {
    let saved: Option<String> =
        sqlx::query_scalar("SELECT lines FROM acp_openings WHERE session_id=?")
            .bind(sid.to_string())
            .fetch_optional(st.db.pool())
            .await?;
    Ok(saved.map(|json| serde_json::from_str(&json)).transpose()?)
}

async fn drive_acp(ctx: &Ctx, line: &str) -> anyhow::Result<bool> {
    let ids = blazar_runtime::acp::ids(line);
    if ids.request {
        if let Some(reply) = blazar_runtime::acp::unsupported_reply(line) {
            let id = format!("r-{}", uuid::Uuid::now_v7());
            if let Err(e) = ctx.live.run.append(&id, &reply).await {
                tracing::warn!(target: "blazar::run", "回不了 Devin 的请求：{e}");
            }
        }
        return Ok(true);
    }
    if ids.initialized {
        let open = ctx.live.state.lock().await.app.open.take();
        if let Some((id, json)) = open
            && let Err(e) = ctx.live.run.append(&id, &json).await
        {
            tracing::warn!(target: "blazar::run", "开不了 Devin 会话：{e}");
        }
        return Ok(true);
    }
    if ids.start_failed {
        // No session came up, so nothing will ever reach this process again:
        // end it, or the run stays "running" and blocks the workspace.
        let live = ctx.live.clone();
        let sid = ctx.sid;
        tokio::spawn(async move {
            if let Err(e) = live.run.hard_kill().await {
                tracing::warn!(target: "blazar::run", "{sid} 启动失败后结束进程失败：{e}");
            }
        });
        return Ok(true);
    }
    if let Some(session) = ids.session {
        crate::agent::devin_models::remember(line);
        let mut state = ctx.live.state.lock().await;
        let app = &mut state.app;
        app.thread = Some(session.clone());
        let opening = if let Some((text, images)) = &app.first {
            let lines = blazar_runtime::acp::opening(
                &session,
                app.mode.as_deref(),
                app.model.as_deref(),
                text,
                images,
                &format!("{}u-1", blazar_runtime::acp::PROMPT_PREFIX),
            );
            if lines.iter().any(|(id, _)| id == "model") {
                sqlx::query("INSERT OR REPLACE INTO acp_openings(session_id,lines) VALUES(?,?)")
                    .bind(ctx.sid.to_string())
                    .bind(serde_json::to_string(&lines)?)
                    .execute(ctx.st.db.pool())
                    .await?;
            }
            Some(lines)
        } else {
            saved_acp_opening(&ctx.st, ctx.sid).await?
        };
        if let Some(mut lines) = opening {
            if lines.iter().any(|(id, _)| id == "model") {
                app.pending_model_prompt = lines.pop();
            }
            for (id, json) in lines {
                ctx.live.run.append(&id, &json).await?;
            }
            app.first = None;
            app.outstanding = 1;
        }
        return Ok(true);
    }
    if ids.model_ready || ids.model_rejected {
        let mut state = ctx.live.state.lock().await;
        if ids.model_ready
            && let Some((id, json)) = &state.app.pending_model_prompt
        {
            ctx.live.run.append(id, json).await?;
        }
        sqlx::query("DELETE FROM acp_openings WHERE session_id=?")
            .bind(ctx.sid.to_string())
            .execute(ctx.st.db.pool())
            .await?;
        state.app.pending_model_prompt = None;
    }
    if ids.prompt_done {
        let mut s = ctx.live.state.lock().await;
        s.app.outstanding = s.app.outstanding.saturating_sub(1);
        return Ok(s.app.outstanding == 0);
    }
    crate::agent::devin_models::remember(line);
    Ok(true)
}

pub async fn sessions_in(st: &Shared, ws: WorkspaceId) -> Vec<(SessionId, Option<Arc<Live>>)> {
    st.running
        .read()
        .await
        .iter()
        .filter(|(_, x)| x.workspace_id == ws)
        .map(|(sid, x)| (*sid, x.live.clone()))
        .collect()
}

pub async fn thread_of(st: &Shared, sid: SessionId) -> Option<(String, String)> {
    sqlx::query_as("SELECT COALESCE(thread_id, id), runtime_kind FROM sessions WHERE id = ?1")
        .bind(sid.to_string())
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten()
}

pub async fn running_in_thread(
    st: &Shared,
    ws: WorkspaceId,
    thread: &str,
) -> Option<(SessionId, Option<Arc<Live>>)> {
    for (sid, live) in sessions_in(st, ws).await {
        if thread_of(st, sid).await.is_some_and(|(t, _)| t == thread) {
            return Some((sid, live));
        }
    }
    None
}

#[must_use]
pub fn take_replayed(unreplayed: &mut Vec<String>, replay: &str) -> u32 {
    let mut rest = replay;
    let mut n = 0;
    unreplayed.retain(|t| match rest.find(t.as_str()).filter(|_| !t.is_empty()) {
        Some(i) => {
            rest = &rest[i + t.len()..];
            n += 1;
            false
        }
        None => true,
    });
    n.max(1)
}

#[must_use]
pub fn bg_alive(status: &str) -> bool {
    matches!(status, "started" | "running" | "pending")
}

const BG_SETTLE: Duration = Duration::from_secs(20);
const TEST_REVIEW_TIME: Duration = Duration::from_secs(300);

async fn has_registered_test(ctx: &Ctx) -> bool {
    if ctx.host_automation.is_some() || !ctx.live.run.accepts_input() {
        return false;
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM workspace_test_sessions s
         JOIN workspace_test_tasks t ON t.workspace_id=s.workspace_id
         JOIN accounts a ON a.id=s.account_id AND a.egress_node=s.claude_execution_node
         WHERE s.id=? AND a.disabled=0 AND a.status!='logged_out' AND a.native_config_dir IS NOT NULL
           AND a.egress_node IN (SELECT value FROM json_each(?)))",
    )
    .bind(ctx.sid.to_string())
    .bind(crate::link::ama_roster_json())
    .fetch_one(ctx.st.db.pool())
    .await
    .unwrap_or(false)
}

fn wait_for_test_review(ctx: &Ctx, state: &mut LiveState, until: tokio::time::Instant) {
    state.test_review_until = Some(until);
    let (hub, process, sid) = (Arc::downgrade(&ctx.st), Arc::downgrade(&ctx.live), ctx.sid);
    tokio::spawn(async move {
        tokio::time::sleep_until(until).await;
        // Cover a run started just before expiry and the subsequent five-minute
        // preview, while bounding repeated confirmations in the same idle turn.
        let limit = until + Duration::from_secs(480);
        loop {
            let (Some(st), Some(live)) = (hub.upgrade(), process.upgrade()) else {
                return;
            };
            let mut s = live.state.lock().await;
            if s.test_review_until != Some(until) {
                return;
            }
            if !s.idle
                || s.eof_sent
                || s.interrupt_requested
                || !s.bg.is_empty()
                || s.pending_user > 0
            {
                s.test_review_until = None;
                return;
            }
            #[cfg(unix)]
            let active = st.workspace_tests.awaiting_share(sid);
            #[cfg(not(unix))]
            let active = {
                let _ = (&st, sid);
                false
            };
            if !active || tokio::time::Instant::now() >= limit {
                s.test_review_until = None;
                match live.run.eof().await {
                    Ok(_) => s.eof_sent = true,
                    Err(e) => {
                        tracing::warn!(target: "blazar::run", "隔离测试等待结束，关闭输入失败: {e}")
                    }
                }
                return;
            }
            drop(s);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

/// A finished turn normally ends its process, and that is when queued messages
/// go out. A process kept alive by background tasks never ends, so after the
/// settle period the queue is flushed into it (or into a fresh turn) instead of
/// waiting for the tasks forever.
fn flush_queue_when_settled(ctx: &Ctx) {
    let (st, sid, ws, live) = (ctx.st.clone(), ctx.sid, ctx.ws, ctx.live.clone());
    ctx.st.services.spawn(async move {
        let (finished, delay) = {
            let s = live.state.lock().await;
            // Idle with known background tasks takes input right away; only
            // guard against the CLI starting a follow-up turn on its own.
            let quick = s.idle && !s.bg.is_empty();
            (
                s.finished_at,
                if quick {
                    Duration::from_secs(1)
                } else {
                    SETTLE_AFTER + Duration::from_millis(500)
                },
            )
        };
        tokio::time::sleep(delay).await;
        let still_over = {
            let s = live.state.lock().await;
            s.finished_at == finished && s.takes_input()
        };
        if !still_over || !st.running.read().await.contains_key(&sid) {
            return;
        }
        let thread = thread_of(&st, sid).await.map(|(t, _)| t);
        crate::chat::dispatch(st, ws, thread).await;
    });
}

fn settle_later(live: Arc<Live>) {
    tokio::spawn(async move {
        let seq = live.state.lock().await.next_seq;
        tokio::time::sleep(BG_SETTLE).await;
        let mut s = live.state.lock().await;
        if s.idle
            && s.bg.is_empty()
            && s.pending_user == 0
            && !s.eof_sent
            && s.next_seq == seq
            && s.test_review_until.is_none()
        {
            match live.run.eof().await {
                Ok(_) => s.eof_sent = true,
                Err(e) => tracing::warn!(target: "blazar::run", "发 EOF 失败: {e}"),
            }
        }
    });
}

/// Whether a message can be written into a running session right now. Every
/// path that sends a message (a new prompt, an interjection, the queue) asks
/// this one question, so they can't disagree about the same session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// No process for this session.
    NotRunning,
    /// Registered but not attached yet, or an agent that can't take input
    /// while it runs.
    Busy,
    /// Between turns and still reading input: the message starts the next
    /// turn in the same process right away.
    Open,
    /// Mid-turn and still reading input: the message can join the turn.
    MidTurn,
    /// An interrupt is on its way; the message has to start a new turn.
    Interrupting,
    /// Input is already closed but the process lives on, normally for
    /// background tasks. Nothing can be written to it; a second `--resume`
    /// process beside it would interleave two writers on one conversation, so
    /// messages wait for it to exit (or for [`end_background`]).
    Closed { background: usize },
}

impl Gate {
    #[must_use]
    pub fn of(live: &Live, s: &LiveState) -> Self {
        if !live.interactive || s.app.pending_model_prompt.is_some() {
            return Self::Busy;
        }
        if s.eof_sent {
            return Self::Closed {
                background: s.bg.len(),
            };
        }
        if s.interrupt_requested {
            return Self::Interrupting;
        }
        if s.takes_input() {
            Self::Open
        } else {
            Self::MidTurn
        }
    }

    /// The reason a message can't go into this session now, in the same words
    /// whichever way it was sent.
    #[must_use]
    pub fn refusal(self) -> Option<String> {
        match self {
            Self::Open | Self::MidTurn => None,
            Self::NotRunning => Some("Session is not running".into()),
            Self::Busy => Some("This agent doesn't support messages mid-turn".into()),
            Self::Interrupting => {
                Some("This turn is being interrupted; the message will start a new turn".into())
            }
            Self::Closed { background: 0 } => Some(
                "This session's turn is over and its input is closed; the message is sent once its process exits"
                    .into(),
            ),
            Self::Closed { background } => Some(format!(
                "This session's turn is over and its input is closed; its process only waits for {background} background task{} to finish. \
                 The message is sent once they finish, or end the background tasks to send it now",
                if background == 1 { "" } else { "s" }
            )),
        }
    }
}

pub async fn gate(st: &Shared, sid: SessionId) -> Gate {
    let entry = {
        let r = st.running.read().await;
        r.get(&sid).map(|x| x.live.clone())
    };
    match entry {
        None => Gate::NotRunning,
        Some(None) => Gate::Busy,
        Some(Some(live)) => {
            let s = live.state.lock().await;
            Gate::of(&live, &s)
        }
    }
}

/// A session whose turn ended a while ago and whose input is closed, yet whose
/// process hasn't exited: something it started in the background keeps it
/// alive. Returns how many of those tasks the Hub knows about (possibly 0 when
/// the CLI never reported them).
pub async fn lingering(st: &Shared, sid: SessionId) -> Option<usize> {
    let live = {
        let r = st.running.read().await;
        r.get(&sid).and_then(|x| x.live.clone())
    }?;
    let s = live.state.lock().await;
    match Gate::of(&live, &s) {
        Gate::Closed { background } if background > 0 || s.settled() => Some(background),
        _ => None,
    }
}

pub async fn between_turns(st: &Shared, sid: &str) -> bool {
    let Ok(sid) = sid.parse().map(SessionId) else {
        return false;
    };
    gate(st, sid).await == Gate::Open
}

/// A session whose input closed while background tasks still keep its
/// process alive can never take another message. Ending it (and so its
/// background tasks) lets queued messages go out through a fresh `--resume`
/// process. Only allowed once its last turn has finished, so no turn is cut.
pub async fn end_background(st: &Shared, sid: SessionId) -> Result<usize, String> {
    let live = {
        let r = st.running.read().await;
        r.get(&sid).and_then(|x| x.live.clone())
    };
    let Some(live) = live else {
        return Err("Session is not running".into());
    };
    let n = {
        let s = live.state.lock().await;
        match Gate::of(&live, &s) {
            Gate::Closed { background } => background,
            Gate::Open => {
                return Err(
                    "This session still reads input; send the message instead of ending its background tasks"
                        .into(),
                );
            }
            _ => return Err("A turn is still in progress in this session".into()),
        }
    };
    if !last_event_is_finished(st, sid).await {
        return Err("A turn is still in progress in this session".into());
    }
    live.run
        .hard_kill()
        .await
        .map_err(|e| format!("Couldn't end the background tasks: {e}"))?;
    // The supervisor notices the exit, records the session as done and sends
    // what is queued; wait for that so the caller can send right after.
    let until = tokio::time::Instant::now() + Duration::from_secs(20);
    while st.running.read().await.contains_key(&sid) {
        if tokio::time::Instant::now() >= until {
            return Err("The process was told to stop but hasn't exited yet".into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(n)
}

async fn last_event_is_finished(st: &Shared, sid: SessionId) -> bool {
    sqlx::query_scalar::<_, String>(
        "SELECT payload FROM events WHERE session_id = ?1
           AND type IN ('finished', 'user_message', 'assistant_message', 'tool_use')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(sid.to_string())
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten()
    .is_some_and(|p| p.starts_with(r#"{"type":"finished""#))
}

/// Whether the session is in the middle of a turn: its process is alive and
/// has produced neither `finished` nor gone idle, and its input is still open.
/// A process that only lives on for background tasks is not mid-turn.
pub async fn turn_in_progress(st: &Shared, sid: SessionId) -> bool {
    let entry = {
        let r = st.running.read().await;
        r.get(&sid).map(|x| x.live.clone())
    };
    match entry {
        None => false,
        // Registered but not attached yet: treat as starting a turn.
        Some(None) => true,
        Some(Some(live)) => {
            let s = live.state.lock().await;
            !s.idle && s.finished_at.is_none() && !s.eof_sent
        }
    }
}

/// How many background tasks the session still has running, once its turn is over.
pub async fn background_tasks(st: &Shared, sid: &str) -> usize {
    let Ok(sid) = sid.parse().map(SessionId) else {
        return 0;
    };
    let live = {
        let r = st.running.read().await;
        r.get(&sid).and_then(|x| x.live.clone())
    };
    match live {
        Some(l) => l.state.lock().await.bg.len(),
        None => 0,
    }
}

pub async fn release_idle(st: &Shared, sid: SessionId) -> bool {
    release_idle_input(st, sid, false).await
}

pub(crate) async fn release_idle_input(
    st: &Shared,
    sid: SessionId,
    test_review_only: bool,
) -> bool {
    let live = {
        let r = st.running.read().await;
        r.get(&sid).and_then(|x| x.live.clone())
    };
    let Some(live) = live else {
        return false;
    };
    let mut s = live.state.lock().await;
    if !live.interactive || !s.idle || s.eof_sent || !s.bg.is_empty() || s.pending_user > 0 {
        return false;
    }
    // A new conversation can end this optional wait. Its receipt stays bound
    // to the old process, which rejects a share after EOF.
    if test_review_only && s.test_review_until.is_none() {
        return false;
    }
    match live.run.eof().await {
        Ok(_) => {
            s.eof_sent = true;
            s.idle = false;
            s.test_review_until = None;
            true
        }
        Err(e) => {
            tracing::warn!(target: "blazar::run", "发 EOF 失败: {e}");
            false
        }
    }
}

pub(crate) async fn session_target_matches(
    st: &Shared,
    sid: SessionId,
    requested_runtime: Option<&str>,
    requested: Option<&str>,
) -> bool {
    let Ok(mut db) = st.db.pool().acquire().await else {
        return false;
    };
    session_target_matches_on(&mut db, sid, requested_runtime, requested)
        .await
        .unwrap_or(false)
}

pub(crate) async fn session_target_matches_on(
    db: &mut sqlx::SqliteConnection,
    sid: SessionId,
    requested_runtime: Option<&str>,
    requested: Option<&str>,
) -> sqlx::Result<bool> {
    let Some((runtime, account, credential_tag, execution_node)) =
        sqlx::query_as::<_, (String, Option<String>, Option<String>, Option<String>)>(
            "SELECT runtime_kind, account_id, claude_credential_tag, claude_execution_node FROM sessions_at_current_location WHERE id = ?1",
        )
        .bind(sid.to_string())
        .fetch_optional(&mut *db)
        .await?
    else {
        return Ok(false);
    };
    let runtime = match runtime.as_str() {
        "claude_cli" => "claude",
        runtime => runtime,
    };
    if requested_runtime.is_some_and(|r| !r.is_empty() && r != crate::routing::AUTO && r != runtime)
    {
        return Ok(false);
    }
    let requested = requested
        .map(str::trim)
        .filter(|m| !matches!(*m, "" | "auto"));
    if runtime != "claude" && requested.is_none() {
        return Ok(true);
    }
    let Some(id) = account else { return Ok(false) };
    if requested.is_some_and(|m| {
        if m == "default" {
            id != format!("{runtime}-default")
        } else {
            id != m
        }
    }) {
        return Ok(false);
    }
    let Some(row) = sqlx::query("SELECT * FROM accounts WHERE id=?")
        .bind(&id)
        .fetch_optional(&mut *db)
        .await?
    else {
        return Ok(false);
    };
    // Native enrollment also rejects a linked credential store. Its metadata may
    // be on a slow mount; don't block an approval writer while it is checked.
    let account = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || crate::accounts::from_row(&row)),
    )
    .await
    .map_err(|_| sqlx::Error::Protocol("账号元数据核验超时".into()))?
    .map_err(|_| sqlx::Error::Protocol("账号元数据核验中断".into()))?;
    if account.provider != runtime || !account.usable() {
        return Ok(false);
    }
    if runtime == "claude" {
        // An endpoint account carries no subscription binding: its sessions are
        // this hub's own processes, started with the account's key. Requiring a
        // credential tag here made every such session look foreign after a hub
        // restart, so it was rejoined read-only: no input, and no EOF when its
        // turn ended, which left the CLI waiting on stdin forever.
        if account.kind == "endpoint" {
            return Ok(credential_tag.is_none() && execution_node.is_none());
        }
        let Some(saved_tag) = credential_tag else {
            return Ok(false);
        };
        return Ok(execution_node.is_some()
            && execution_node == account.egress_node
            && account.native_binding_tag().as_ref() == Some(&saved_tag));
    }
    Ok(true)
}

pub(crate) enum IdleTarget<'a> {
    Thread(Option<&'a str>),
    Session(SessionId),
}

pub async fn send_to_idle(
    st: &Shared,
    ws: WorkspaceId,
    thread: Option<&str>,
    runtime: Option<&str>,
    account: Option<&str>,
    text: &str,
    sent: &str,
    images: &[ImageInput],
) -> crate::api::ApiResult<Option<(SessionId, String)>> {
    send_to_idle_target(
        st,
        ws,
        IdleTarget::Thread(thread),
        runtime,
        account,
        text,
        sent,
        images,
    )
    .await
}

pub(crate) async fn send_to_idle_target(
    st: &Shared,
    ws: WorkspaceId,
    target: IdleTarget<'_>,
    runtime: Option<&str>,
    account: Option<&str>,
    text: &str,
    sent: &str,
    images: &[ImageInput],
) -> crate::api::ApiResult<Option<(SessionId, String)>> {
    let Ok(_guard) = st.quiesce(ws) else {
        return Ok(None);
    };
    for (sid, live) in sessions_in(st, ws).await {
        if matches!(target, IdleTarget::Session(wanted) if wanted != sid) {
            continue;
        }
        let Some(live) = live else {
            continue;
        };
        {
            let s = live.state.lock().await;
            if !live.interactive || !s.takes_input() {
                continue;
            }
        }
        let Some((its_thread, actual_runtime)) = thread_of(st, sid).await else {
            continue;
        };
        if matches!(target, IdleTarget::Thread(Some(t)) if t != its_thread)
            || !session_target_matches(st, sid, runtime, account).await
        {
            continue;
        }
        if matches!(actual_runtime.as_str(), "claude" | "claude_cli")
            && crate::api::is_claude_auth_command(sent)
        {
            return Ok(None);
        }
        return match interject(st, sid, text, sent, images).await {
            Ok(_) => Ok(Some((sid, its_thread))),
            Err(why) => match why.strip_prefix(HOOK_BLOCKED) {
                Some(reason) => Err(crate::api::ApiError::bad_request(reason)),
                None => Ok(None),
            },
        };
    }
    Ok(None)
}

// Marks rule rejections so callers can tell them apart from ordinary write
// failures, which fall through to starting a fresh session.
pub(crate) const HOOK_BLOCKED: &str = "hook-blocked:";

// An accepted input starts a fresh turn on an idle session, so blocking
// `turn_start` rules are evaluated first — mid-turn steers already fired them.
async fn blocked_turn(st: &Shared, sid: SessionId, ws: WorkspaceId) -> Option<String> {
    let (node, cwd) = sqlx::query_as::<_, (String, String)>(
        "SELECT s.node, w.path FROM sessions s
         JOIN workspaces w ON w.id = s.workspace_id WHERE s.id = ?1",
    )
    .bind(sid.to_string())
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten()?;
    crate::api::fire_hooks(
        st,
        blazar_hooks::HookEvent::TurnStart,
        blazar_hooks::HookContext {
            workspace: ws.to_string(),
            node: node.clone(),
            cwd,
            session_id: sid.to_string(),
            tool_name: None,
            extra: Default::default(),
        },
        Some(st.transport(&node)),
    )
    .await
}

impl Live {
    pub async fn take_seq(&self) -> u64 {
        let mut s = self.state.lock().await;
        let n = s.next_seq;
        s.next_seq += 1;
        n
    }
}

#[derive(Clone)]
pub struct Ctx {
    pub st: Shared,
    pub sid: SessionId,
    pub ws: WorkspaceId,
    pub node: String,
    pub live: Arc<Live>,
    pub runtime: Arc<CliRuntime>,
    // Only ordinary runs may dispatch workspace hooks and cleanup commands.
    pub host_automation: Option<blazar_hooks::HookContext>,
}

impl Ctx {
    fn spawn_host_automation<Fut>(
        &self,
        action: impl FnOnce(Shared, blazar_hooks::HookContext) -> Fut,
    ) where
        Fut: Future<Output = ()> + Send + 'static,
    {
        if self.live.run.accepts_input()
            && let Some(hook) = &self.host_automation
        {
            self.st
                .services
                .spawn(action(self.st.clone(), hook.clone()));
        }
    }
}

#[must_use]
pub fn chain_uuid(line: &str) -> Option<String> {
    if !line.contains(r#""uuid""#) {
        return None;
    }
    let v = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if !matches!(v["type"].as_str(), Some("assistant" | "user"))
        || !v["parent_tool_use_id"].is_null()
        || !v["error"].is_null()
        || v["message"]["model"] == "<synthetic>"
        || v["isApiErrorMessage"] == true
    {
        return None;
    }
    v["uuid"].as_str().map(str::to_owned)
}

async fn note_chain_uuid(ctx: &Ctx, line: &str) {
    if let Some(uuid) = chain_uuid(line) {
        let _ = sqlx::query("UPDATE sessions SET last_uuid = ?2 WHERE id = ?1")
            .bind(ctx.sid.to_string())
            .bind(uuid)
            .execute(ctx.st.db.pool())
            .await;
    }
}

enum Line {
    Done,

    Partial,

    Exit,
}

struct Progress {
    started: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    saw_finished: bool,

    partial_at: Option<(u64, u32)>,
}

fn carries_cost(kind: &EntryKind) -> bool {
    match kind {
        EntryKind::TokenUsage(u) | EntryKind::Finished(Outcome::Success { usage: Some(u), .. }) => {
            u.cost_usd.is_some()
        }
        _ => false,
    }
}

fn drop_cost(kind: &mut EntryKind) {
    if let EntryKind::TokenUsage(u) | EntryKind::Finished(Outcome::Success { usage: Some(u), .. }) =
        kind
    {
        u.cost_usd = None;
    }
}

async fn process_line(ctx: &Ctx, line: &str, at: u64, p: &mut Progress) -> Line {
    let next = at + line.len() as u64 + 1;
    let t = line.trim();
    if t.is_empty() {
        return Line::Done;
    }
    if t.contains(r#""type":"blazar_exit""#) {
        return Line::Exit;
    }
    if t.starts_with(r#"{"type":"blazar_models""#) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
            crate::accounts::note_cli_models(&ctx.st, ctx.sid, &v["models"]).await;
        }
        return Line::Done;
    }

    if t.starts_with('{') && serde_json::from_str::<serde_json::Value>(t).is_err() {
        let n = match p.partial_at {
            Some((a, n)) if a == at => n + 1,
            _ => 1,
        };
        p.partial_at = Some((at, n));
        if n < 3 {
            return Line::Partial;
        }
        tracing::warn!(target: "blazar::run", "偏移 {at} 处的行反复解析失败，跳过");
    }

    let turn_over = if ctx.runtime.acp() {
        match drive_acp(ctx, t).await {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(target:"blazar::run","Devin input at offset {at} will be retried: {error}");
                return Line::Partial;
            }
        }
    } else {
        if ctx.runtime.app_server() {
            drive_app(ctx, t).await;
        }
        true
    };
    let mut parsed = ctx.runtime.parse_line(line);
    if !turn_over {
        parsed.retain(|(k, _)| !matches!(k, EntryKind::Finished(_)));
    }
    if parsed.iter().any(|(k, _)| carries_cost(k))
        && crate::accounts::endpoint::unpriced(&ctx.st, ctx.sid).await
    {
        for (k, _) in &mut parsed {
            drop_cost(k);
        }
    }
    let mut entries = Vec::with_capacity(parsed.len());
    let mut approvals = Vec::new();
    let mut state = ctx.live.state.lock().await;
    // Entries that trail a finished turn (Codex reports the cancelled approval
    // and the aborted tool after `turn/completed`) must not revive the workspace.
    let mut turn_done = state.finished_at.is_some();
    let mut settled = Vec::new();
    for (mut kind, parent) in parsed {
        if ctx.runtime.app_server()
            && let EntryKind::Finished(Outcome::Failed { message }) | EntryKind::Error { message } =
                &mut kind
            && message.starts_with("workspace routing discovery timed out")
        {
            message.push_str(&format!(" [Codex run_node={}]", ctx.node));
        }
        if state.interrupt_requested
            && matches!(&kind, EntryKind::BackgroundTask { status, .. }
                if matches!(status.as_str(), "killed" | "stopped"))
        {
            continue;
        }
        if let EntryKind::Approval { id, .. } | EntryKind::ApprovalResolved { id, .. } = &mut kind {
            // Provider request IDs are only unique within one agent process, so
            // every runtime's approvals are scoped to the session. Runs that
            // straddle an upgrade may still hold one under its unscoped ID.
            match ctx.st.db.session_has_approval(ctx.sid, *id).await {
                Ok(true) => {}
                Ok(false) => *id = id.scoped(ctx.sid),
                Err(e) => {
                    tracing::error!(target: "blazar::run", "读取审批失败，稍后重读: {e}");
                    return Line::Partial;
                }
            }
        }
        #[cfg(unix)]
        if ctx.host_automation.is_none()
            && let EntryKind::InputConsumed { text } = &mut kind
        {
            crate::api::workspace_test_delivery::mask_replay(text);
        }
        match &kind {
            EntryKind::Approval { id, request } => approvals.push(NewApproval {
                id: *id,
                provider_request_id: request["provider_request_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                src_offset: at,
                request: request.clone(),
            }),
            EntryKind::Finished(_) if state.interrupt_requested => {
                kind = EntryKind::Finished(Outcome::Interrupted);
            }
            _ => {}
        }
        let seq = state.next_seq + entries.len() as u64;
        match &kind {
            EntryKind::Finished(_) => turn_done = true,
            EntryKind::ToolResult { .. } | EntryKind::ApprovalResolved { .. } if turn_done => {
                settled.push(seq);
            }
            EntryKind::AssistantMessage { .. }
            | EntryKind::ToolUse { .. }
            | EntryKind::Thinking { .. }
            | EntryKind::InputConsumed { .. }
            | EntryKind::UserMessage { .. } => turn_done = false,
            _ => {}
        }
        entries.push(NormalizedEntry {
            seq,
            ts: Utc::now(),
            parent_tool_use_id: parent,
            kind,
        });
    }

    if let Err(e) = ctx
        .st
        .db
        .record_line_settled(ctx.sid, ctx.ws, &entries, &approvals, next, &settled)
        .await
    {
        tracing::error!(target: "blazar::run", "落库失败，稍后重读: {e}");
        return Line::Partial;
    }
    state.next_seq += entries.len() as u64;
    for entry in &entries {
        match &entry.kind {
            EntryKind::InputConsumed { text } => {
                let n = take_replayed(&mut state.unreplayed, text);
                state.pending_user = state.pending_user.saturating_sub(n);
            }
            EntryKind::Finished(_) => {
                p.saw_finished = true;
                state.finished_at = Some(std::time::Instant::now());
            }
            EntryKind::BackgroundTask {
                task_id, status, ..
            } => {
                if bg_alive(status) {
                    state.bg.insert(task_id.clone());
                } else if state.bg.remove(task_id) && state.bg.is_empty() && state.idle {
                    settle_later(ctx.live.clone());
                }
            }
            EntryKind::AssistantMessage { .. }
            | EntryKind::ToolUse { .. }
            | EntryKind::Thinking { .. } => {
                state.idle = false;
                state.finished_at = None;
            }
            _ => {}
        }
    }
    drop(state);
    note_chain_uuid(ctx, t).await;
    for entry in &entries {
        if let EntryKind::SessionStarted {
            provider_session_id,
            ..
        } = &entry.kind
        {
            // Native sessions have a notebook-assigned provider UUID before launch.
            // An SDK or subagent event cannot replace it for tests or later resumes.
            let _ = sqlx::query("UPDATE sessions SET provider_session_id = ?1 WHERE id = ?2 AND claude_execution_node IS NULL")
                .bind(&provider_session_id.0)
                .bind(ctx.sid.to_string())
                .execute(ctx.st.db.pool())
                .await;
        }
    }

    if ctx.live.run.accepts_input() {
        triage_approvals(ctx, &approvals).await;
    }
    for e in &entries {
        match &e.kind {
            EntryKind::ApprovalResolved { id, .. } => {
                crate::inbox::resolve_ref(&ctx.st, &id.to_string()).await;
            }
            EntryKind::RateLimit(rl) => {
                crate::accounts::note_rate_limit(&ctx.st, ctx.sid, rl).await;
            }
            EntryKind::Finished(Outcome::Failed { message }) | EntryKind::Error { message } => {
                crate::accounts::note_failure(&ctx.st, ctx.sid, message).await;
            }
            _ => {}
        }
    }

    let awaiting_model = if p.started.is_some() && ctx.runtime.acp() {
        let state = ctx.live.state.lock().await;
        state.app.pending_model_prompt.is_some()
            || (state.app.model.is_some() && state.app.first.is_some())
    } else {
        false
    };
    for e in &entries {
        if awaiting_model
            && !matches!(
                e.kind,
                EntryKind::Error { .. } | EntryKind::Finished(Outcome::Failed { .. })
            )
        {
            continue;
        }
        if let Some(tx) = p.started.take() {
            let verdict = match &e.kind {
                EntryKind::Finished(Outcome::Failed { message }) | EntryKind::Error { message } => {
                    Err(message.clone())
                }
                _ => Ok(()),
            };
            let _ = tx.send(verdict);
        }
    }
    if p.started.is_some()
        && ctx.runtime.acp()
        && blazar_runtime::acp::ids(t).model_ready
        && let Some(tx) = p.started.take()
    {
        let _ = tx.send(Ok(()));
    }
    let finished = entries
        .iter()
        .any(|e| matches!(e.kind, EntryKind::Finished(_)));
    let successful = entries.iter().any(|e| {
        e.parent_tool_use_id.is_none()
            && matches!(e.kind, EntryKind::Finished(Outcome::Success { .. }))
    });
    let activity_changed = entries
        .iter()
        .any(|e| blazar_core_types::ActivityState::from_entry(&e.kind).is_some());
    for e in entries {
        ctx.st.emit(ServerEvent::Entry {
            workspace_id: ctx.ws,
            session_id: ctx.sid,
            entry: Box::new(e),
        });
    }
    if activity_changed {
        ctx.st.emit(ServerEvent::WorkspacesChanged);
    }

    if finished {
        if ctx.live.interactive {
            let hot = crate::bots::is_hot(&ctx.st, ctx.ws).await;
            let review = successful && !hot && has_registered_test(ctx).await;
            let mut s = ctx.live.state.lock().await;
            if s.pending_user == 0 && !s.eof_sent {
                s.test_review_until = None;
                if review && !s.interrupt_requested {
                    s.idle = true;
                    wait_for_test_review(
                        ctx,
                        &mut s,
                        tokio::time::Instant::now() + TEST_REVIEW_TIME,
                    );
                } else if s.bg.is_empty() && !hot {
                    match ctx.live.run.eof().await {
                        Ok(_) => s.eof_sent = true,
                        Err(e) => tracing::warn!(target: "blazar::run", "发 EOF 失败: {e}"),
                    }
                } else {
                    s.idle = true;
                }
            }
        }
        flush_queue_when_settled(ctx);
        let node = ctx.node.clone();
        ctx.spawn_host_automation(|st, hook| async move {
            let t = st.transport(&node);
            crate::api::fire_hooks(&st, blazar_hooks::HookEvent::TurnEnd, hook, Some(t)).await;
        });
    }
    Line::Done
}

pub async fn register(
    ctx: Ctx,
    offset: u64,
    started: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
) {
    let st = ctx.st.clone();
    let sid = ctx.sid;
    let ws = ctx.ws;
    let live = ctx.live.clone();
    let retry_inputs = live.run.accepts_input();
    let mut running = st.running.write().await;
    let task = tokio::spawn(async move {
        tokio::select! {
            () = supervise(ctx.clone(), offset, started) => {},
            () = retry_approvals(ctx), if retry_inputs => {},
        }
    });
    running.insert(
        sid,
        RunningSession {
            workspace_id: ws,
            task,
            killer: None,
            live: Some(live),
        },
    );
}

/// 远端跟读这么久没有新输出，就探一下机器还在不在。
pub const QUIET_CHECK: Duration = Duration::from_secs(12);

/// 跟读时探测机器最多等多久；加上 [`QUIET_CHECK`]，断线约 20 秒内就能发现。
pub const LINK_TIMEOUT: Duration = Duration::from_secs(8);

async fn probe_link(ctx: &Ctx) -> Result<RunState, String> {
    match tokio::time::timeout(LINK_TIMEOUT, ctx.live.run.probe()).await {
        Ok(Ok(state)) => Ok(state),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer within {} s", LINK_TIMEOUT.as_secs())),
    }
}

/// 跟读连不上机器了：会话还在远端跑，记成“重连中”而不是失败。
pub(crate) fn link_lost(st: &Shared, sid: SessionId, node: &str, why: &str) {
    if st.health.set_reconnecting(sid, node) {
        tracing::info!(target: "blazar::run", "{node} 暂时连不上，{sid} 重连中: {why}");
        st.emit(ServerEvent::WorkspacesChanged);
    }
}

/// 跟读重新连上了。
pub(crate) fn link_back(st: &Shared, sid: SessionId) {
    if st.health.clear_reconnecting(sid) {
        tracing::info!(target: "blazar::run", "{sid} 重新连上");
        st.emit(ServerEvent::WorkspacesChanged);
    }
}

pub async fn supervise(
    ctx: Ctx,
    mut offset: u64,
    started: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
) {
    let mut p = Progress {
        started,
        saw_finished: false,
        partial_at: None,
    };
    let remote = ctx.node != "local";
    let mut backoff = 1u64;
    let mut lost_before = false;
    loop {
        match ctx.live.run.follow(offset).await {
            Ok(mut stream) => loop {
                let line = if remote {
                    match tokio::time::timeout(QUIET_CHECK, stream.stdout.next()).await {
                        Ok(line) => line,
                        Err(_) => match probe_link(&ctx).await {
                            Ok(_) => {
                                link_back(&ctx.st, ctx.sid);
                                continue;
                            }
                            Err(e) => {
                                link_lost(&ctx.st, ctx.sid, &ctx.node, &e);
                                break;
                            }
                        },
                    }
                } else {
                    stream.stdout.next().await
                };
                let Some(line) = line else {
                    break;
                };
                link_back(&ctx.st, ctx.sid);
                let at = offset;
                match process_line(&ctx, &line, at, &mut p).await {
                    Line::Done => {
                        offset = at + line.len() as u64 + 1;
                        backoff = 1;
                    }
                    Line::Exit => offset = at + line.len() as u64 + 1,
                    Line::Partial => break,
                }
            },
            Err(e) => tracing::warn!(target: "blazar::run", "跟读 {} 失败: {e}", ctx.sid),
        }

        let terminal = match probe_link(&ctx).await {
            Ok(state) => {
                link_back(&ctx.st, ctx.sid);
                let lost = matches!(state, RunState::Lost { .. });
                let confirmed = std::mem::replace(&mut lost_before, lost) && lost;
                match state {
                    RunState::Alive { .. } => None,
                    RunState::Exited { code, size } => Some((Some(code), size)),
                    RunState::Lost { .. } if !confirmed => {
                        tracing::info!(target: "blazar::run", "{} 的进程这次没认出来，稍后再核实一次", ctx.sid);
                        None
                    }
                    RunState::Lost { size } => {
                        abandon(&ctx).await;
                        Some((None, size))
                    }
                    RunState::Missing => Some((None, offset)),
                }
            }
            Err(e) => {
                link_lost(&ctx.st, ctx.sid, &ctx.node, &e);
                None
            }
        };
        if let Some((code, size)) = terminal
            && drain_remaining(&ctx, &mut offset, size, &mut p).await
        {
            match finalize(&ctx, code, &mut p).await {
                Ok(()) => {
                    link_back(&ctx.st, ctx.sid);
                    return;
                }
                Err(e) => tracing::error!(target: "blazar::run", "收尾落库失败，保留日志重试: {e}"),
            }
        }
        let wait = if ctx.st.health.reconnecting(ctx.sid).is_some() {
            backoff.min(10)
        } else {
            backoff
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
        backoff = (backoff * 2).min(30);
    }
}

async fn abandon(ctx: &Ctx) {
    match tokio::time::timeout(ABANDON_TIMEOUT, ctx.live.run.hard_kill()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::info!(target: "blazar::run", "{} 认不出进程，没有清理它的进程组: {e}", ctx.sid);
        }
        Err(_) => tracing::warn!(target: "blazar::run", "{} 清理进程组超时", ctx.sid),
    }
}

const ABANDON_TIMEOUT: Duration = Duration::from_secs(20);

/// 最后一轮已经正常收尾、之后也没有新消息：进程随后怎么退出的（hub 重启、被杀）
/// 都不算这段会话失败，否则重试会把干完的活整段回卷。
async fn last_turn_succeeded(ctx: &Ctx) -> Option<bool> {
    sqlx::query_scalar::<_, String>(
        "SELECT payload FROM events WHERE session_id = ?1
           AND type IN ('finished', 'user_message')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(ctx.sid.to_string())
    .fetch_optional(ctx.st.db.pool())
    .await
    .ok()
    .flatten()
    .filter(|p| p.starts_with(r#"{"type":"finished""#))
    .map(|p| !p.starts_with(r#"{"type":"finished","status":"failed""#))
}

async fn drain_remaining(ctx: &Ctx, offset: &mut u64, size: u64, p: &mut Progress) -> bool {
    if *offset == size {
        return true;
    }
    if *offset > size {
        tracing::error!(target: "blazar::run", "原始日志长度小于已提交位置，保留会话待恢复");
        return false;
    }
    let rest = match ctx.live.run.drain(*offset).await {
        Ok(rest) => rest,
        Err(e) => {
            tracing::warn!(target: "blazar::run", "重读剩余日志失败，稍后重试: {e}");
            return false;
        }
    };
    for chunk in rest.split_inclusive('\n') {
        let Some(line) = chunk.strip_suffix('\n') else {
            return false;
        };
        if matches!(process_line(ctx, line, *offset, p).await, Line::Partial) {
            return false;
        }
        *offset += chunk.len() as u64;
    }
    *offset >= size
}

async fn finalize(ctx: &Ctx, code: Option<i32>, p: &mut Progress) -> Result<(), String> {
    let interrupted = ctx.live.state.lock().await.interrupt_requested;

    if !p.saw_finished {
        p.saw_finished = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND type = 'finished')",
        )
        .bind(ctx.sid.to_string())
        .fetch_one(ctx.st.db.pool())
        .await
        .map_err(|e| e.to_string())?;
    }
    if !p.saw_finished {
        let outcome = if interrupted {
            Outcome::Interrupted
        } else {
            let tail = ctx.live.run.stderr_tail().await.unwrap_or_default();
            let tail = tail.trim();
            let gone_dir = if code == Some(96) {
                crate::api::locate(&ctx.st, &ctx.ws.to_string())
                    .await
                    .map(|(_, path)| path)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            Outcome::Failed {
                message: match code {
                    Some(c) => format!(
                        "agent exited unexpectedly (exit code {c}){}{}",
                        if tail.is_empty() {
                            String::new()
                        } else {
                            format!(". stderr: {tail}")
                        },
                        if c == 96 {
                            // run.sh's `cd <workspace> || exit 96`.
                            format!(". {}", crate::api::workspace_missing_message(&ctx.node, &gone_dir))
                        } else if c == 127 && tail.contains("not found") {
                            let program = ctx.runtime.spec().label;
                            if ctx.node == "local" {
                                format!(". {program} was not found on this machine: install it, or pick another agent")
                            } else {
                                format!(
                                    ". {program} is not installed on {}: install it under Machines → {}, or pick another machine or agent",
                                    ctx.node, ctx.node
                                )
                            }
                        } else if ctx.node != "local" && tail.contains("unknown option") {
                            format!(
                                ". The CLI on {} is older than the local one and does not accept this option: update it under Machines → {} to match this machine",
                                ctx.node, ctx.node
                            )
                        } else {
                            String::new()
                        }
                    ),
                    None => "agent process is gone (machine rebooted, process group killed, or directory removed); \
                             resume the previous conversation to try again"
                        .to_owned(),
                },
            }
        };
        let mut state = ctx.live.state.lock().await;
        let e = NormalizedEntry {
            seq: state.next_seq,
            ts: Utc::now(),
            parent_tool_use_id: None,
            kind: EntryKind::Finished(outcome),
        };
        ctx.st
            .db
            .append_event(ctx.sid, ctx.ws, &e)
            .await
            .map_err(|e| e.to_string())?;
        state.next_seq += 1;
        p.saw_finished = true;
        drop(state);
        if let EntryKind::Finished(Outcome::Failed { message }) = &e.kind {
            crate::accounts::note_failure(&ctx.st, ctx.sid, message).await;
            if let Some(tx) = p.started.take() {
                let _ = tx.send(Err(message.clone()));
            }
        }
        ctx.st.emit(ServerEvent::Entry {
            workspace_id: ctx.ws,
            session_id: ctx.sid,
            entry: Box::new(e),
        });
    }
    let status = if interrupted {
        "interrupted"
    } else if last_turn_succeeded(ctx).await.unwrap_or(code == Some(0)) {
        "done"
    } else {
        "failed"
    };
    let mut tx = ctx
        .st
        .db
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    let voided: Vec<String> =
        sqlx::query_scalar("SELECT id FROM approvals WHERE session_id = ?1 AND decision IS NULL")
            .bind(ctx.sid.to_string())
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE approvals SET decision = 'aborted', decided_at = ?1
         WHERE session_id = ?2 AND decision IS NULL",
    )
    .bind(Utc::now().to_rfc3339())
    .bind(ctx.sid.to_string())
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let observe_only = !ctx.live.run.accepts_input();
    sqlx::query("UPDATE sessions SET status = ?1, exit_code = ?2,
                 handled_at = CASE WHEN ?4 AND ?1 = 'failed' THEN COALESCE(handled_at, ?5) ELSE handled_at END
                 WHERE id = ?3")
        .bind(status)
        .bind(code)
        .bind(ctx.sid.to_string())
        .bind(observe_only)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let held_queue = if observe_only {
        // Without the admitting Hub's lease, a recovered run only settles its
        // history. Keep pending messages available for explicit user delivery.
        sqlx::query("UPDATE queued_messages SET held = ?3 WHERE workspace_id = ?1 AND held IS NULL
                     AND (thread_id IS NULL OR thread_id = (SELECT COALESCE(thread_id, id) FROM sessions WHERE id = ?2))")
            .bind(ctx.ws.to_string()).bind(ctx.sid.to_string())
            .bind("原 AMA 会话的 Hub 连接已结束，请手动发送这条消息")
            .execute(&mut *tx).await.map_err(|e| e.to_string())?.rows_affected() > 0
    } else {
        false
    };
    tx.commit().await.map_err(|e| e.to_string())?;
    if held_queue {
        ctx.st.emit(ServerEvent::QueueChanged {
            workspace_id: ctx.ws,
        });
    }
    if !voided.is_empty() {
        let decision = voided_decision(interrupted, code);
        let mut state = ctx.live.state.lock().await;
        for id in voided {
            let Ok(uuid) = id.parse::<uuid::Uuid>() else {
                continue;
            };
            let e = NormalizedEntry {
                seq: state.next_seq,
                ts: Utc::now(),
                parent_tool_use_id: None,
                kind: EntryKind::ApprovalResolved {
                    id: ApprovalId(uuid),
                    decision: decision.clone(),
                },
            };
            if ctx.st.db.append_event(ctx.sid, ctx.ws, &e).await.is_ok() {
                state.next_seq += 1;
                ctx.st.emit(ServerEvent::Entry {
                    workspace_id: ctx.ws,
                    session_id: ctx.sid,
                    entry: Box::new(e),
                });
            }
        }
    }
    ctx.st.emit(ServerEvent::WorkspacesChanged);
    if status == "failed" {
        crate::failures::record_with_link_check(&ctx.st, ctx.sid, !observe_only).await;
    }
    crate::inbox::resolve_session(&ctx.st, ctx.sid).await;
    ctx.st.running.write().await.remove(&ctx.sid);
    crate::fleet::revoke(&ctx.st, ctx.sid).await;
    if !observe_only {
        schedule_after_run(ctx, status).await;
    }
    if code.is_some()
        && let Err(e) = ctx.live.run.remove().await
    {
        tracing::warn!(target: "blazar::run", "清理已保存的日志失败: {e}");
    }
    ctx.st.emit(ServerEvent::WorkspacesChanged);
    Ok(())
}

async fn schedule_after_run(ctx: &Ctx, status: &'static str) {
    ctx.st
        .services
        .spawn(crate::titles::maybe_title(ctx.st.clone(), ctx.sid, ctx.ws));

    ctx.st.services.spawn(crate::tasks::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        status,
    ));
    ctx.st.services.spawn(crate::brief::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        ctx.ws,
        status,
    ));
    ctx.spawn_host_automation(|st, _| crate::scripts::on_run_finished(st, ctx.ws, status));
    ctx.st.services.spawn(crate::autopilot::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        status,
    ));

    ctx.st.services.spawn(crate::bots::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        status,
    ));
    ctx.st.services.spawn(crate::accounts::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        status,
    ));

    let interrupted_at = ctx.live.state.lock().await.interrupted_at.clone();
    ctx.st.services.spawn(crate::chat::on_run_finished(
        ctx.st.clone(),
        ctx.ws,
        ctx.sid,
        status,
        interrupted_at,
    ));
    ctx.st.services.spawn(crate::auto_resume::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        status,
    ));
    ctx.st.services.spawn(crate::resume::on_run_finished(
        ctx.st.clone(),
        ctx.sid,
        status,
    ));
}

pub(crate) async fn check_session_auth_command(
    st: &Shared,
    sid: SessionId,
    text: &str,
) -> Result<(), &'static str> {
    if crate::api::is_claude_auth_command(text) {
        let (_, runtime) = thread_of(st, sid).await.ok_or("无法确定会话的运行时")?;
        if matches!(runtime.as_str(), "claude" | "claude_cli") {
            return Err(crate::api::CLAUDE_AUTH_COMMAND_DENIED);
        }
    }
    Ok(())
}

pub(crate) async fn check_input_account(st: &Shared, sid: SessionId) -> Result<(), String> {
    if !session_target_matches(st, sid, None, None).await {
        return Err("此会话的账号凭据已变更或不可用，请重新开始会话".into());
    }
    Ok(())
}

async fn revoke_workspace_tests(st: &Shared, sid: SessionId) -> Result<(), String> {
    sqlx::query(
        "UPDATE sessions SET workspace_test_allowed=0 WHERE id=? AND workspace_test_allowed=1",
    )
    .bind(sid.to_string())
    .execute(st.db.pool())
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn interject(
    st: &Shared,
    sid: SessionId,
    text: &str,
    sent: &str,
    images: &[ImageInput],
) -> Result<u64, String> {
    interject_guarded(st, sid, text, sent, images, None).await
}

pub(crate) async fn interject_guarded(
    st: &Shared,
    sid: SessionId,
    text: &str,
    sent: &str,
    images: &[ImageInput],
    target: Option<&crate::chat::steer::Target>,
) -> Result<u64, String> {
    let (live, ws) = {
        let r = st.running.read().await;
        let run = r.get(&sid).ok_or("Session is not running")?;
        (
            run.live
                .clone()
                .ok_or("This session is not persistent, so messages can't be sent mid-turn")?,
            run.workspace_id,
        )
    };
    if !live.interactive {
        return Err("This agent doesn't support messages mid-turn".into());
    }
    check_session_auth_command(st, sid, sent).await?;
    if crate::api::is_slash_command(sent) || crate::api::is_slash_command(text) {
        revoke_workspace_tests(st, sid).await?;
    }
    let seq = {
        let mut s = live.state.lock().await;

        if let Some(why) = Gate::of(&live, &s).refusal() {
            return Err(why);
        }
        // An inserted queue entry retains its original running process and native authority through the append.
        let registry;
        let mut authorized = None;
        if let Some(target) = target {
            registry = st.running.read().await;
            if !Arc::ptr_eq(&target.live, &live)
                || !registry.get(&sid).is_some_and(|r| {
                    !r.task.is_finished()
                        && r.workspace_id == ws
                        && r.live.as_ref().is_some_and(|l| Arc::ptr_eq(l, &live))
                })
            {
                return Err("原会话连接已变化，请重新确认".into());
            }
            let mut tx = tokio::time::timeout(
                Duration::from_secs(3),
                st.db.pool().begin_with("BEGIN IMMEDIATE"),
            )
            .await
            .map_err(|_| "核验排队消息超时".to_owned())?
            .map_err(|e| e.to_string())?;
            if target
                .check(&mut tx, true)
                .await
                .map_err(|e| e.to_string())?
            {
                authorized = Some(tx);
            }
        } else if !s.app.enabled && !s.app.acp {
            check_input_account(st, sid).await?;
        }
        if s.idle
            && let Some(reason) = blocked_turn(st, sid, ws).await
        {
            return Err(format!("{HOOK_BLOCKED}{reason}"));
        }
        s.user_no += 1;
        let id = format!("u-{}", s.user_no);

        let json = if s.app.acp {
            let Some(session) = s.app.thread.clone() else {
                return Err("Devin hasn't opened this session yet; try again in a moment".into());
            };
            s.app.outstanding += 1;
            blazar_runtime::acp::prompt(
                &session,
                sent,
                images,
                &format!("{}{id}", blazar_runtime::acp::PROMPT_PREFIX),
            )
        } else if s.app.enabled {
            if crate::api::is_slash_command(text) {
                return Err(
                    "Codex can't run slash commands mid-turn; send it after this turn ends".into(),
                );
            }
            let (Some(thread), Some(turn)) = (s.app.thread.clone(), s.app.turn.clone()) else {
                return Err("Codex hasn't started this turn yet; try again in a moment".into());
            };
            s.app
                .steers
                .insert(id.clone(), (sent.to_owned(), images.to_vec()));
            blazar_runtime::codex_app::steer(&thread, &turn, sent, images, &id)
        } else {
            let line = user_input_line_with_images(&id, sent, images);
            line.split_once('\t').map_or("", |x| x.1).to_owned()
        };
        if let Some(target) = target {
            let timeout = if authorized.is_some() { 3 } else { 15 };
            let append = async {
                if !s.app.enabled && !s.app.acp {
                    for control in &target.controls {
                        let key = format!("c-{}", uuid::Uuid::now_v7());
                        live.run
                            .append(&key, &control_json(&key, control.clone()))
                            .await?;
                    }
                }
                target.attempting();
                live.run.append(&id, &json).await
            };
            tokio::time::timeout(Duration::from_secs(timeout), append)
                .await
                .map_err(|_| "会话输入回执超时".to_owned())?
                .map_err(|e| format!("Write failed: {e}"))?;
            if let Some(tx) = authorized {
                tx.commit().await.map_err(|e| e.to_string())?;
            }
        } else {
            live.run
                .append(&id, &json)
                .await
                .map_err(|e| format!("Write failed: {e}"))?;
        }
        s.idle = false;
        s.finished_at = None;
        if !crate::api::is_slash_command(text) {
            s.pending_user += 1;
            s.unreplayed.push(sent.trim().to_owned());
        }
        let n = s.next_seq;
        s.next_seq += 1;
        n
    };
    let e = NormalizedEntry {
        seq,
        ts: Utc::now(),
        parent_tool_use_id: None,
        kind: EntryKind::UserMessage {
            text: crate::api::with_image_note(text, images.len()),
        },
    };
    st.db
        .append_event(sid, ws, &e)
        .await
        .map_err(|e| e.to_string())?;
    st.emit(ServerEvent::Entry {
        workspace_id: ws,
        session_id: sid,
        entry: Box::new(e),
    });
    Ok(seq)
}

pub async fn deliver_approval(
    st: &Shared,
    a: &blazar_db::PendingApproval,
    allow: bool,
    message: &str,
    answers: Option<&serde_json::Value>,
) -> Result<(), String> {
    deliver_approval_as(st, a, allow, message, answers, None).await
}

pub async fn deliver_approval_as(
    st: &Shared,
    a: &blazar_db::PendingApproval,
    allow: bool,
    message: &str,
    answers: Option<&serde_json::Value>,
    auto_rule: Option<String>,
) -> Result<(), String> {
    if let Some(saved) = &a.response
        && (a.decision.as_deref() != Some(if allow { "allow" } else { "deny" })
            || saved.message != message
            || saved.answers.as_ref() != answers
            || saved.auto_rule != auto_rule)
    {
        return Err(
            "Delivery doesn't match the saved approval decision; retry with the original decision"
                .into(),
        );
    }
    match deliver_saved_approval(st, a).await? {
        Delivery::Delivered => Ok(()),
        Delivery::Cancelled => Err(CANCELLED_LOCALLY.into()),
    }
}

pub(crate) async fn deliver_saved_approval(
    st: &Shared,
    a: &blazar_db::PendingApproval,
) -> Result<Delivery, String> {
    if let Some(done) = approval_delivery::check_or_deliver(st, a, None, None)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(done);
    }
    let response = a
        .response
        .as_ref()
        .ok_or("This approval has no saved reply to recover, so it can't be retried safely. Interrupt the session and make the request again")?;
    let allow = match a.decision.as_deref() {
        Some("allow") => true,
        Some("deny") => false,
        _ => return Err("No decision has been saved for this approval".into()),
    };
    let (live, ws) = {
        let r = st.running.read().await;
        let run = r
            .get(&a.session_id)
            .ok_or("Session is no longer running; this approval is void")?;
        (
            run.live
                .clone()
                .ok_or("Session doesn't support approvals")?,
            run.workspace_id,
        )
    };
    let off = a
        .src_offset
        .ok_or("Missing the location of the original request")?;
    let raw = live
        .run
        .line_at(off)
        .await
        .map_err(|e| format!("Failed to read the original request: {e}"))?
        .ok_or("The original request is no longer on the node")?;
    let v: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let msg = if v.get("request_id").is_none() && v.get("method").is_some() && v.get("id").is_some()
    {
        let rid = blazar_runtime::codex_app::request_id_text(&v)
            .ok_or("The original request has no id")?;
        if a.provider_request_id.as_deref() != Some(rid.as_str()) {
            return Err("The original approval request has changed; interrupt the session and make the request again".into());
        }
        blazar_runtime::acp::permission_reply(&raw, allow)
            .or_else(|| {
                blazar_runtime::codex_app::approval_reply(
                    &raw,
                    blazar_runtime::codex_app::Answer {
                        allow,
                        remember_session: response.remember_session,
                        cancel: response.cancel,
                    },
                )
            })
            .ok_or("This agent didn't send an approval request here")?
    } else {
        let rid = v["request_id"]
            .as_str()
            .ok_or("The original request has no request_id")?;
        if a.provider_request_id.as_deref() != Some(rid) {
            return Err("The original approval request has changed; interrupt the session and make the request again".into());
        }
        let mut input = v["request"]["input"].clone();
        if let (true, Some(ans)) = (allow, response.answers.as_ref()) {
            let obj = input
                .as_object_mut()
                .ok_or("The original approval input is incomplete; can't write the reply")?;
            obj.insert("answers".into(), ans.clone());
        }
        approval_response_json(rid, allow, Some(&input), &response.message)
    };
    let decision = if let (true, Some(rule)) = (allow, response.auto_rule.as_ref()) {
        ApprovalDecision::AutoAllowed { rule: rule.clone() }
    } else if allow {
        ApprovalDecision::Allow
    } else {
        ApprovalDecision::Deny {
            message: response.message.clone(),
        }
    };
    if let Some(done) =
        approval_delivery::check_or_deliver(st, a, Some(&live), Some((&msg, &decision)))
            .await
            .map_err(|e| e.to_string())?
    {
        return Ok(done);
    }
    let mut state = live.state.lock().await;
    if allow {
        check_input_account(st, a.session_id).await?;
    }
    live.run
        .append(&format!("a-{}", a.id), &msg)
        .await
        .map_err(|e| format!("Failed to write agent input: {e}"))?;
    let e = NormalizedEntry {
        seq: state.next_seq,
        ts: Utc::now(),
        parent_tool_use_id: None,
        kind: EntryKind::ApprovalResolved { id: a.id, decision },
    };
    let fresh = st
        .db
        .acknowledge_approval(a.id, a.session_id, ws, &e)
        .await
        .map_err(|e| {
            format!("Input was written, but confirming delivery failed; safe to retry: {e}")
        })?;
    if fresh {
        state.next_seq += 1;
    }
    drop(state);
    if fresh {
        st.emit(ServerEvent::Entry {
            workspace_id: ws,
            session_id: a.session_id,
            entry: Box::new(e),
        });
        st.emit(ServerEvent::WorkspacesChanged);
    }
    crate::inbox::resolve_ref(st, &a.id.to_string()).await;
    Ok(Delivery::Delivered)
}

async fn retry_approvals(ctx: Ctx) {
    loop {
        match ctx.st.db.undelivered_approvals(ctx.sid).await {
            Ok(list) => {
                for approval in list {
                    if let Err(error) = deliver_saved_approval(&ctx.st, &approval).await {
                        tracing::warn!(target: "blazar::run", "审批 {} 暂未送达: {error}", approval.id);
                        let updated = sqlx::query(
                            "UPDATE inbox SET body = ?2 WHERE ref_id = ?1 AND archived_at IS NULL AND body <> ?2",
                        ).bind(approval.id.to_string()).bind(&error).execute(ctx.st.db.pool()).await;
                        if updated.is_ok_and(|result| result.rows_affected() > 0) {
                            ctx.st.emit(ServerEvent::InboxChanged);
                        }
                    }
                }
            }
            Err(error) => tracing::warn!(target: "blazar::run", "读取待投递审批失败: {error}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn triage_approvals(ctx: &Ctx, approvals: &[NewApproval]) {
    for ap in approvals {
        let ws = ctx.ws.to_string();
        let manual = ap.request["manual_only"] == true;
        let auto = if manual {
            None
        } else if let Some(hit) =
            crate::scopes::find(&ctx.st, &ctx.sid.to_string(), &ap.request).await
        {
            Some((
                format!("核验范围「{}」第 {} 步", hit.title, hit.step),
                format!("scope:{}", hit.id),
            ))
        } else if let Some(rule) =
            crate::rules::find(&ctx.st, &ws, ctx.runtime.spec().id, &ap.request).await
        {
            let label = if rule.pattern.is_empty() {
                rule.tool.clone()
            } else {
                format!("{} {}", rule.tool, rule.pattern)
            };
            Some((label, format!("rule:{}", rule.id)))
        } else {
            None
        };
        if let Some((label, by)) = auto
            && check_input_account(&ctx.st, ctx.sid).await.is_ok()
        {
            let response = blazar_db::ApprovalResponse {
                auto_rule: Some(label.clone()),
                ..Default::default()
            };
            if let Ok(Some(a)) = ctx
                .st
                .db
                .decide_approval_with_response(ap.id, "allow", Some(&by), &response)
                .await
            {
                match deliver_saved_approval(&ctx.st, &a).await {
                    Ok(_) => continue,
                    Err(e) => tracing::warn!(target: "blazar::run", "自动批准没送到: {e}"),
                }
            }
        }
        let tool = ap.request["tool_name"].as_str().unwrap_or_default();
        let short = tool.rsplit("__").next().unwrap_or(tool);
        let question = short == "AskUserQuestion";
        let input = &ap.request["input"];
        let what = if question {
            input["questions"][0]["question"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        } else {
            input["command"]
                .as_str()
                .or_else(|| input["file_path"].as_str())
                .or_else(|| input["path"].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let thread: Option<String> =
            sqlx::query_scalar("SELECT COALESCE(thread_id, id) FROM sessions WHERE id = ?1")
                .bind(ctx.sid.to_string())
                .fetch_optional(ctx.st.db.pool())
                .await
                .ok()
                .flatten();
        crate::inbox::push(
            &ctx.st,
            crate::inbox::Item {
                kind: if question { "question" } else { "approval" },
                title: if question {
                    format!("在问你：{what}")
                } else {
                    format!("等你批准：{}", approval_line(short, input))
                },
                body: what,
                workspace_id: Some(ws),
                thread_id: thread,
                session_id: Some(ctx.sid.to_string()),
                ref_id: Some(ap.id.to_string()),
            },
        )
        .await;
    }
}

fn basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

pub(crate) fn approval_line(short: &str, input: &serde_json::Value) -> String {
    let field = |k: &str| {
        input[k]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| v.lines().next().unwrap_or_default().to_owned())
    };
    if blazar_core_types::denial::is_shell(short) {
        return match (field("description"), field("command")) {
            (Some(d), _) => d,
            (None, Some(c)) => format!("运行 {}", c.chars().take(60).collect::<String>()),
            (None, None) => "运行一条命令".to_owned(),
        };
    }
    let file = field("file_path")
        .or_else(|| field("notebook_path"))
        .or_else(|| field("path"));
    match short {
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => match file {
            Some(f) => format!("改 {}", basename(&f)),
            None => "改一个文件".to_owned(),
        },
        "Read" => match file {
            Some(f) => format!("读 {}", basename(&f)),
            None => "读一个文件".to_owned(),
        },
        "WebFetch" | "WebSearch" => "访问网页".to_owned(),
        "send_prompt" | "start_task" => "给工作区派活".to_owned(),
        "job_spawn" | "job_register" => "启动后台任务".to_owned(),
        "create_workspace" => "新建工作区".to_owned(),
        other => format!("使用 {other}"),
    }
}

pub async fn control(
    st: &Shared,
    sid: SessionId,
    request: serde_json::Value,
) -> Result<(), String> {
    control_with_effect(st, sid, request).await.map(|_| ())
}

pub(crate) fn valid_control_mode(mode: &str) -> bool {
    mode == "ask"
        || blazar_runtime::permission::NEUTRAL.contains(&mode)
        || blazar_runtime::codex_app::SANDBOXES.contains(&mode)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ControlEffect {
    Requested,
    NextTurn,
}

pub(crate) async fn control_with_effect(
    st: &Shared,
    sid: SessionId,
    request: serde_json::Value,
) -> Result<ControlEffect, String> {
    let (live, ws) = {
        let r = st.running.read().await;
        let run = r.get(&sid).ok_or("Session is not running")?;
        (
            run.live.clone().ok_or("This session is not persistent")?,
            run.workspace_id,
        )
    };
    if !live.interactive || !live.run.accepts_input() {
        return Err("This agent doesn't support switching mid-turn".into());
    }
    let mut s = live.state.lock().await;
    if s.eof_sent {
        return Err("This turn has already finished".into());
    }
    if request["subtype"] == "set_permission_mode" {
        if s.interrupt_requested {
            return Err("This turn is being interrupted".into());
        }
        let mode = request["mode"].as_str().ok_or("Missing permission mode")?;
        if !valid_control_mode(mode) {
            return Err("Unknown permission mode".into());
        }
        if !s.app.enabled && blazar_runtime::codex_app::SANDBOXES.contains(&mode) {
            return Err("This permission mode is only available in a Codex session".into());
        }
        let (runtime, native) = sqlx::query_as::<_, (String, bool)>(
            "SELECT runtime_kind, claude_execution_node IS NOT NULL OR claude_credential_tag IS NOT NULL
             FROM sessions_at_current_location WHERE id=? AND workspace_id=? AND status='running'",
        )
        .bind(sid.to_string())
        .bind(ws.to_string())
        .fetch_optional(st.db.pool())
        .await
        .map_err(|_| "Unable to verify the session's runtime")?
        .ok_or("This session is no longer running in the original workspace")?;
        if s.app.enabled != (runtime == "codex") || (s.app.enabled && s.app.acp) {
            return Err("The live runtime does not match this session".into());
        }
        if native && (s.app.enabled || !matches!(mode, "default" | "plan" | "acceptEdits")) {
            return Err("Native AMA sessions only support default, plan and acceptEdits".into());
        }
        check_input_account(st, sid).await?;
        if !st.running.read().await.get(&sid).is_some_and(|r| {
            !r.task.is_finished()
                && r.workspace_id == ws
                && r.live.as_ref().is_some_and(|l| Arc::ptr_eq(l, &live))
        }) {
            return Err("The live session has ended or changed".into());
        }
        if s.app.enabled {
            // A steer never changes the current turn. Only another turn/start
            // on this process can consume the staged mode. After completion,
            // the next prompt normally launches a new process with its own mode.
            if s.idle || s.finished_at.is_some() || s.app.turn.is_none() || s.app.thread.is_none() {
                return Err("No active Codex turn. Send the mode with the next prompt".into());
            }
            if blazar_runtime::permission::codex_sandbox(mode).is_none() {
                return Err("Codex doesn't know this permission mode".into());
            }
            revoke_workspace_tests(st, sid).await?;
            s.app.mode = Some(mode.to_owned());
            return Ok(ControlEffect::NextTurn);
        }
    }
    let id = format!("c-{}", uuid::Uuid::now_v7());
    if s.app.acp {
        if s.app.pending_model_prompt.is_some() || s.app.thread.is_none() {
            return Err("Devin is still opening the session".into());
        }
        let session = s
            .app
            .thread
            .clone()
            .ok_or("Devin hasn't opened this session yet")?;
        let line = match request["subtype"].as_str() {
            Some("set_permission_mode") => request["mode"]
                .as_str()
                .and_then(|m| blazar_runtime::acp::set_mode(&session, m, &id)),
            Some("set_model") => request["model"]
                .as_str()
                .and_then(|m| blazar_runtime::acp::set_model_with_id(&session, m, &id)),
            _ => None,
        }
        .ok_or("Devin can't switch this mid-turn; the next message will use the new settings")?;
        return live
            .run
            .append(&id, &line)
            .await
            .map(|_| ControlEffect::Requested)
            .map_err(|e| format!("Write failed: {e}"));
    }
    if s.app.enabled {
        return Err(
            "Codex can't switch mid-turn; the next message will use the new settings".into(),
        );
    }
    let changes_access = match request["subtype"].as_str() {
        Some("mcp_reconnect") => true,
        Some("mcp_toggle") => request["enabled"] != serde_json::Value::Bool(false),
        _ => false,
    };
    if changes_access {
        check_input_account(st, sid).await?;
    }
    if request["subtype"] == "set_permission_mode" {
        // Revoke before delivery, including when the outcome of a write is unknown.
        revoke_workspace_tests(st, sid).await?;
    }
    live.run
        .append(&id, &control_json(&id, request))
        .await
        .map(|_| ControlEffect::Requested)
        .map_err(|e| format!("Write failed: {e}"))
}

pub async fn interrupt(st: &Shared, live: Arc<Live>, sid: SessionId) {
    let soft = {
        let mut s = live.state.lock().await;
        s.interrupt_requested = true;
        s.interrupted_at
            .get_or_insert_with(|| Utc::now().to_rfc3339());
        if live.interactive && !s.eof_sent {
            let id = format!("i-{}", uuid::Uuid::now_v7());
            if s.app.acp {
                match s.app.thread.clone() {
                    Some(session) => live
                        .run
                        .append(&id, &blazar_runtime::acp::cancel(&session))
                        .await
                        .is_ok(),
                    None => false,
                }
            } else if s.app.enabled {
                match (s.app.thread.clone(), s.app.turn.clone()) {
                    (Some(thread), Some(turn)) => live
                        .run
                        .append(
                            &id,
                            &blazar_runtime::codex_app::interrupt(&thread, &turn, &id),
                        )
                        .await
                        .is_ok(),
                    _ => false,
                }
            } else {
                live.run.append(&id, &interrupt_json(&id)).await.is_ok()
            }
        } else {
            false
        }
    };
    if soft {
        let st = st.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            if st.running.read().await.contains_key(&sid) {
                let _ = live.run.hard_kill().await;
            }
        });
    } else {
        let _ = live.run.hard_kill().await;
    }
}

/// A run that dies with an approval still open: when the agent process simply vanished (no exit
/// code, and the user did not stop it) the approval was cut off by a restart or a kill, so it is
/// marked interrupted and the chat can offer to continue; anything else just ended the session.
#[must_use]
pub fn voided_decision(interrupted: bool, code: Option<i32>) -> ApprovalDecision {
    if !interrupted && code.is_none() {
        ApprovalDecision::Interrupted
    } else {
        ApprovalDecision::Aborted
    }
}

/// Older builds voided open approvals only in the approvals table, so the chat kept offering them
/// as pending and a click failed. Give each such approval its resolution in the conversation.
pub async fn settle_voided_approvals(st: &Shared) {
    let rows: Vec<(String, String, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT a.id, a.session_id, s.workspace_id, s.status, s.exit_code
         FROM approvals a JOIN sessions s ON s.id = a.session_id
         WHERE a.decision = 'aborted' AND s.status <> 'running'
           AND NOT EXISTS (SELECT 1 FROM events e WHERE e.session_id = a.session_id
               AND e.type = 'approval_resolved' AND json_extract(e.payload, '$.id') = a.id)",
    )
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    for (id, sid, ws, status, code) in rows {
        let (Ok(id), Ok(sid), Ok(ws)) = (
            id.parse::<uuid::Uuid>(),
            sid.parse::<uuid::Uuid>(),
            ws.parse::<uuid::Uuid>(),
        ) else {
            continue;
        };
        let (sid, ws) = (SessionId(sid), WorkspaceId(ws));
        let Ok(seq) = st.db.max_seq(sid).await else {
            continue;
        };
        let code = code.map(|c| i32::try_from(c).unwrap_or(i32::MAX));
        let e = NormalizedEntry {
            seq: seq + 1,
            ts: Utc::now(),
            parent_tool_use_id: None,
            kind: EntryKind::ApprovalResolved {
                id: ApprovalId(id),
                decision: voided_decision(status == "interrupted", code),
            },
        };
        if st.db.append_event(sid, ws, &e).await.is_ok() {
            st.emit(ServerEvent::Entry {
                workspace_id: ws,
                session_id: sid,
                entry: Box::new(e),
            });
        }
    }
}

pub async fn reattach_all(st: Shared) {
    let rows: Vec<(String, String, String, String, i64, String, bool)> = match sqlx::query_as(
        "SELECT s.id, s.workspace_id, s.node, s.run_dir, s.out_offset, s.runtime_kind,
                s.claude_execution_node IS NOT NULL
         FROM sessions s WHERE s.status = 'running' AND s.run_dir IS NOT NULL",
    )
    .fetch_all(st.db.pool())
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(target: "blazar::run", "读取待重连会话失败: {e}");
            return;
        }
    };
    for (sid, ws, node, dir, off, agent, native) in rows {
        let (Ok(sid_u), Ok(ws_u)) = (sid.parse(), ws.parse()) else {
            continue;
        };
        rejoin(
            &st,
            Rejoin {
                sid: SessionId(sid_u),
                ws: WorkspaceId(ws_u),
                node,
                dir,
                offset: u64::try_from(off).unwrap_or(0),
                agent,
                native,
            },
            false,
        )
        .await;
    }
}

pub(crate) struct Rejoin {
    pub sid: SessionId,
    pub ws: WorkspaceId,
    pub node: String,
    pub dir: String,
    pub offset: u64,
    pub agent: String,
    pub native: bool,
}

const LAST_EVENT: &str =
    "SELECT payload FROM events WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1";

const LAST_TURN_MARK: &str = "SELECT payload FROM events WHERE session_id = ?1
       AND type IN ('finished', 'user_message')
       AND payload NOT LIKE '{\"type\":\"finished\",\"status\":\"failed\",\"message\":\"agent process is gone%'
     ORDER BY seq DESC LIMIT 1";

pub(crate) async fn rejoin(st: &Shared, r: Rejoin, adopted: bool) -> bool {
    let Rejoin {
        sid,
        ws,
        node,
        dir,
        offset: off,
        agent,
        native,
    } = r;
    let node = if native { "local".to_owned() } else { node };
    // Upgraded notebook runs can predate the native execution-node column. They
    // have no proof of a currently authorized subscription process. Watch the
    // original run directory for its exit, with all input and host automation off.
    let observe_only = native
        || (matches!(agent.as_str(), "claude" | "claude_cli")
            && !session_target_matches(st, sid, Some("claude"), None).await);
    let t = if native || (observe_only && node == "local") {
        blazar_transport::detached::isolated_local()
    } else {
        st.transport(&node)
    };
    let runtime_id = if observe_only && agent == "claude_cli" {
        "claude"
    } else {
        &agent
    };
    let Some(runtime) = CliRuntime::by_id(t.clone(), runtime_id) else {
        return false;
    };
    let run = DetachedRun::attach(t, dir, sid.to_string());
    let run = if observe_only {
        run.observe_only()
    } else {
        run
    };
    let next_seq = st.db.max_seq(sid).await.unwrap_or(0) + 1;
    let mut recovered = AppTurn {
        enabled: runtime.app_server(),
        acp: runtime.acp(),
        ..AppTurn::default()
    };
    if recovered.enabled {
        let seen = run.drain(0).await.unwrap_or_default();
        for line in seen.lines() {
            apply_ids(&mut recovered, &blazar_runtime::codex_app::ids(line));
        }
        // The parser must know the main thread and its sub-agents again
        // before it reads the lines that are still unread.
        let done = usize::try_from(off).unwrap_or(usize::MAX).min(seen.len());
        for line in seen.get(..done).unwrap_or_default().lines() {
            runtime.recover(line);
        }
    }
    if recovered.acp {
        match saved_acp_opening(st, sid).await {
            Ok(Some(mut lines)) => {
                recovered.pending_model_prompt = lines.pop();
                recovered.outstanding = 1;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!("无法恢复 Devin 待发输入: {error}");
                return false;
            }
        }
        let seen = run.drain(0).await.unwrap_or_default();
        let done = usize::try_from(off).unwrap_or(usize::MAX).min(seen.len());
        for line in seen.get(..done).unwrap_or_default().lines() {
            runtime.recover(line);
            if let Some(session) = blazar_runtime::acp::ids(line).session {
                recovered.thread = Some(session);
            }
        }
    }

    let count = |kind: &'static str, pat: Option<&'static str>| {
        let st = st.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM events WHERE session_id = ?1 AND type = ?2
                   AND (?3 IS NULL OR payload LIKE ?3)",
            )
            .bind(sid.to_string())
            .bind(kind)
            .bind(pat)
            .fetch_one(st.db.pool())
            .await
            .unwrap_or(0)
        }
    };
    let users = count("user_message", None).await;

    let slash = count("user_message", Some(r#"{"type":"user_message","text":"/%"#)).await;
    let consumed = count("input_consumed", None).await;
    let mut bg = std::collections::HashSet::new();
    for p in sqlx::query_scalar::<_, String>(
        "SELECT payload FROM events WHERE session_id = ?1
           AND type = 'background_task' ORDER BY seq",
    )
    .bind(sid.to_string())
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
    {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&p) else {
            continue;
        };
        if let (Some(id), Some(status)) = (v["task_id"].as_str(), v["status"].as_str()) {
            if bg_alive(status) {
                bg.insert(id.to_owned());
            } else {
                bg.remove(id);
            }
        }
    }
    let live = Arc::new(Live {
        interactive: !observe_only && runtime.interactive(),
        run,
        state: Mutex::new(LiveState {
            next_seq,
            pending_user: u32::try_from((users - slash - consumed).max(0)).unwrap_or(0),
            unreplayed: Vec::new(),
            user_no: u32::try_from(users).unwrap_or(0),
            eof_sent: observe_only,
            interrupt_requested: false,
            interrupted_at: None,
            bg,
            idle: false,
            test_review_until: None,
            finished_at: None,
            app: recovered,
        }),
    });
    let host_automation = (!observe_only).then(|| blazar_hooks::HookContext {
        workspace: ws.to_string(),
        node: node.clone(),
        cwd: String::new(),
        session_id: sid.to_string(),
        tool_name: None,
        extra: Default::default(),
    });
    let ctx = Ctx {
        st: st.clone(),
        sid,
        ws,
        node,
        live: live.clone(),
        runtime: Arc::new(runtime),
        host_automation,
    };
    register(ctx, off, None).await;

    let last_finished =
        sqlx::query_scalar::<_, String>(if adopted { LAST_TURN_MARK } else { LAST_EVENT })
            .bind(sid.to_string())
            .fetch_optional(st.db.pool())
            .await
            .ok()
            .flatten()
            .is_some_and(|p| p.starts_with(r#"{"type":"finished""#));
    if last_finished && live.interactive {
        let mut s = live.state.lock().await;
        s.pending_user = 0;
        s.finished_at = Some(std::time::Instant::now());
        if !s.eof_sent {
            if !s.bg.is_empty() {
                s.idle = true;
            } else if live.run.eof().await.is_ok() {
                s.eof_sent = true;
            }
        }
    }
    tracing::info!(target: "blazar::run", "已重新附着会话 {sid}（偏移 {off}）");
    true
}

#[must_use]
pub fn new_provider_session_id() -> ProviderSessionId {
    ProviderSessionId(uuid::Uuid::now_v7().to_string())
}

pub fn parse_approval_id(s: &str) -> Option<ApprovalId> {
    s.parse().ok().map(ApprovalId)
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;

/// Feed CLI output lines to a registered session as its supervisor would.
#[cfg(test)]
pub(crate) async fn feed_for_test(
    st: &Shared,
    sid: SessionId,
    transport: Arc<dyn blazar_transport::NodeTransport>,
    lines: &[&str],
) {
    let (ws, live) = {
        let r = st.running.read().await;
        let x = &r[&sid];
        (x.workspace_id, x.live.clone().expect("attached"))
    };
    let ctx = Ctx {
        st: st.clone(),
        sid,
        ws,
        node: "local".into(),
        live,
        runtime: Arc::new(CliRuntime::by_id(transport, "claude").expect("claude runtime")),
        host_automation: None,
    };
    let mut p = Progress {
        started: None,
        saw_finished: false,
        partial_at: None,
    };
    let mut at = sqlx::query_scalar::<_, i64>("SELECT out_offset FROM sessions WHERE id = ?1")
        .bind(sid.to_string())
        .fetch_one(st.db.pool())
        .await
        .unwrap_or(0) as u64;
    for line in lines {
        assert!(
            matches!(process_line(&ctx, line, at, &mut p).await, Line::Done),
            "line not taken: {line}"
        );
        at += line.len() as u64 + 1;
    }
}
