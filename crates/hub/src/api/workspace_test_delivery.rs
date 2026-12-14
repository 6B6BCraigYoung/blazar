use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use blazar_core_types::{EntryKind, NormalizedEntry, SessionId, WorkspaceId};
use blazar_transport::detached::{Appended, RunState};
use sqlx::{Row, SqliteConnection};

use super::workspace_tests::{SHARE_PREFIX, SHELL_SHARE_PREFIX};
use super::{ServerEvent, Shared};
use crate::run::Live;

mod writeback;
#[cfg(test)]
pub(crate) use writeback::{allows_file_edits, capture_for_review};

pub(crate) const HISTORY_NOTICE: &str = "已按用户确认向此 Claude 会话提交隔离测试结果。";
const SHELL_HISTORY_NOTICE: &str = "已按用户确认向此 Claude 会话提交隔离 Shell 命令结果。";
const REPORT_TYPES: [(&str, &str); 2] = [
    (SHARE_PREFIX, HISTORY_NOTICE),
    (SHELL_SHARE_PREFIX, SHELL_HISTORY_NOTICE),
];
const CHANGED: &str = "原 Claude 会话、账号或工作区测试授权已变化";
const UNCONFIRMED: &str = "无法确认原会话是否已收到结果。发送确认已用完，未自动重发";

#[derive(PartialEq, Eq)]
struct Scope {
    workspace: WorkspaceId,
    source: String,
    root: std::path::PathBuf,
    protected: crate::workspace_bridge::Protected,
    profile: String,
    account: String,
    account_tag: String,
    ama: String,
    location: String,
    provider_session: uuid::Uuid,
    run_dir: String,
}

#[derive(Clone)]
pub(crate) struct Target {
    sid: SessionId,
    grant: String,
    scope: Arc<Scope>,
    local_root: Option<Arc<blazar_vfs::WorkspaceDir>>,
    live: Weak<Live>,
    review_files: Option<Arc<writeback::ReviewFiles>>,
    remote_source: Option<Arc<crate::workspace_bridge::VmSource>>,
    used: Arc<AtomicBool>,
}

async fn scope(db: &mut SqliteConnection, sid: SessionId, grant: &str) -> Result<Scope> {
    let row = sqlx::query(
        "SELECT a.*,s.workspace_id AS ws,s.claude_credential_tag AS session_tag,
                s.claude_location_grant AS location,s.provider_session_id AS provider_session,s.run_dir,
                w.path AS workspace_root,n.name AS workspace_source,t.profile AS task_profile
         FROM workspace_test_sessions s JOIN workspace_test_tasks t ON t.workspace_id=s.workspace_id
         JOIN accounts a ON a.id=s.account_id AND a.egress_node=s.claude_execution_node
         JOIN workspaces w ON w.id=s.workspace_id JOIN nodes n ON n.id=w.node_id
         WHERE s.id=? AND t.task_grant=? AND length(CAST(t.profile AS BLOB))<=65536
           AND s.runtime_kind IN ('claude','claude_cli')
           AND a.egress_node IN (SELECT value FROM json_each(?))
           AND ((n.name='local' AND n.transport='local') OR (n.name!='local' AND n.transport='ssh'))",
    )
    .bind(sid.to_string()).bind(grant).bind(crate::link::ama_roster_json()).fetch_optional(&mut *db).await?.context(CHANGED)?;
    let account = crate::accounts::from_row(&row);
    let tag: String = row.try_get("session_tag")?;
    ensure!(
        account.usable() && account.native_binding_tag().as_ref() == Some(&tag),
        "{CHANGED}"
    );
    let source = row.try_get::<String, _>("workspace_source")?;
    let protected = crate::workspace_bridge::protected_source(db, &source).await?;
    Ok(Scope {
        source,
        profile: row.try_get("task_profile")?,
        root: row.try_get::<String, _>("workspace_root")?.into(),
        protected,
        workspace: WorkspaceId(row.try_get::<String, _>("ws")?.parse()?),
        account: account.id,
        account_tag: tag,
        ama: account.egress_node.context(CHANGED)?,
        location: row.try_get("location")?,
        provider_session: row.try_get::<String, _>("provider_session")?.parse()?,
        run_dir: row.try_get("run_dir")?,
    })
}

async fn current_live(st: &Shared, sid: SessionId, scope: &Scope) -> Result<Arc<Live>> {
    let running = st.running.read().await;
    let live = running
        .get(&sid)
        .filter(|r| r.workspace_id == scope.workspace && !r.task.is_finished())
        .and_then(|r| r.live.as_ref())
        .context(CHANGED)?;
    ensure!(
        live.interactive
            && live.run.accepts_input()
            && live.run.is_local()
            && live.run.run_id == sid.to_string()
            && live.run.dir == scope.run_dir,
        "{CHANGED}"
    );
    Ok(live.clone())
}

fn input_open(state: &crate::run::LiveState) -> bool {
    !state.eof_sent && !state.interrupt_requested && !state.app.acp && !state.app.enabled
}

pub(crate) async fn capture(st: &Shared, sid: SessionId, task_grant: &str) -> Result<Target> {
    let mut tx = st.db.pool().begin().await?;
    let snapshot = scope(&mut tx, sid, task_grant).await?;
    tx.commit().await?;
    let live = current_live(st, sid, &snapshot).await?;
    ensure!(input_open(&*live.state.lock().await), "{CHANGED}");
    let local_root = if snapshot.source == "local" {
        Some(Arc::new(blazar_mcp::workspace::scoped_dir(
            &snapshot.root,
            &snapshot.protected.paths,
        )?))
    } else {
        None
    };
    Ok(Target {
        sid,
        grant: task_grant.to_owned(),
        scope: Arc::new(snapshot),
        local_root,
        live: Arc::downgrade(&live),
        review_files: None,
        remote_source: None,
        used: Arc::new(AtomicBool::new(false)),
    })
}

impl Target {
    pub(crate) fn workspace(&self) -> WorkspaceId {
        self.scope.workspace
    }

    pub(crate) fn registered_profile(&self) -> &str {
        &self.scope.profile
    }

    pub(crate) fn local_root(&self) -> Option<Arc<blazar_vfs::WorkspaceDir>> {
        self.local_root.clone()
    }

    pub(crate) fn local_source(&self) -> bool {
        self.scope.source == "local"
    }

    async fn checked_live(&self, st: &Shared) -> Result<Arc<Live>> {
        let live = self.live.upgrade().context(CHANGED)?;
        ensure!(
            Arc::ptr_eq(&live, &current_live(st, self.sid, &self.scope).await?),
            "{CHANGED}"
        );
        Ok(live)
    }

    async fn check_scope(&self, db: &mut SqliteConnection) -> Result<()> {
        ensure!(
            scope(db, self.sid, &self.grant).await? == *self.scope,
            "{CHANGED}"
        );
        if let Some(root) = &self.local_root {
            root.checked_root().context(CHANGED)?;
        }
        Ok(())
    }

    /// Shell approval retains the original process, account, project and saved profile
    /// from preview through snapshot preparation, execution and optional delivery.
    pub(crate) async fn recheck(&self, st: &Shared) -> Result<()> {
        ensure!(
            self.remote_source
                .as_ref()
                .is_none_or(|source| source.active()),
            "{CHANGED}"
        );
        let live = self.checked_live(st).await?;
        ensure!(input_open(&*live.state.lock().await), "{CHANGED}");
        let mut tx = st.db.pool().begin().await?;
        self.check_scope(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Never let an echoed report enter normal history, summaries or account handoff.
/// The canonical report body is compact JSON on exactly one line. Claude may
/// replay several user messages in one event, so retain unrelated text.
pub(crate) fn mask_replay(text: &mut String) {
    if !REPORT_TYPES.iter().any(|(prefix, _)| text.contains(prefix)) {
        return;
    }
    let mut masked = String::with_capacity(text.len());
    let mut lines = text.split('\n').peekable();
    let mut first = true;
    while let Some(line) = lines.next() {
        if !first {
            masked.push('\n');
        }
        first = false;
        if let Some((_, notice)) = REPORT_TYPES.iter().find(|(prefix, _)| {
            line == prefix.trim_end_matches('\n')
                && lines
                    .peek()
                    .is_some_and(|next| canonical_body(prefix, next))
        }) {
            lines.next();
            masked.push_str(notice);
        } else {
            masked.push_str(line);
        }
    }
    *text = masked;
}

fn canonical_body(prefix: &str, body: &str) -> bool {
    body.len() <= blazar_mcp::workspace::registered_test::MAX_RESULT_BYTES
        && body.starts_with(r#"{"exit_code":"#)
        && serde_json::from_str(body)
            .ok()
            .and_then(|report| super::workspace_tests::share_preview(&report).ok())
            .is_some_and(|preview| preview.strip_prefix(prefix) == Some(body))
}

pub(crate) async fn deliver(st: &Shared, target: &Target, text: &str) -> Result<()> {
    let (_, notice) = REPORT_TYPES
        .iter()
        .find(|(prefix, _)| {
            text.len() <= blazar_mcp::workspace::registered_test::MAX_RESULT_BYTES
                && text
                    .strip_prefix(prefix)
                    .is_some_and(|body| canonical_body(prefix, body))
        })
        .context("报告不符合确认预览格式")?;
    ensure!(
        !target.used.swap(true, Ordering::AcqRel),
        "这份报告的发送确认已用完"
    );
    if let Some(source) = target.remote_vm_source() {
        source
            .check()
            .await
            .context("SSH 工作区的原快照连接已失效")?;
    }
    let live = target.checked_live(st).await?;
    let mut state = live.state.lock().await;
    ensure!(input_open(&state), "{CHANGED}");
    // Probe the notebook's original process and input inode before locking the database.
    let process = tokio::time::timeout(Duration::from_secs(3), live.run.probe()).await??;
    ensure!(
        matches!(
            process,
            RunState::Alive {
                input_replaced: false,
                ..
            }
        ),
        "{CHANGED}"
    );
    let running = st.running.read().await;
    ensure!(
        running
            .get(&target.sid)
            .is_some_and(|r| !r.task.is_finished()
                && r.live.as_ref().is_some_and(|now| Arc::ptr_eq(now, &live))),
        "{CHANGED}"
    );
    let mut tx = tokio::time::timeout(
        Duration::from_secs(3),
        st.db.pool().begin_with("BEGIN IMMEDIATE"),
    )
    .await??;
    target.check_scope(&mut tx).await?;
    ensure!(
        target
            .remote_source
            .as_ref()
            .is_none_or(|source| source.active()),
        "{CHANGED}"
    );
    let event = NormalizedEntry {
        seq: state.next_seq,
        ts: chrono::Utc::now(),
        parent_tool_use_id: None,
        kind: EntryKind::UserMessage {
            text: (*notice).to_owned(),
        },
    };
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM events WHERE session_id=? AND seq>=?)",
    )
    .bind(target.sid.to_string())
    .bind(i64::try_from(event.seq)?)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(!exists, "原会话历史已变化，无法写入发送记录");
    blazar_db::write_event(&mut tx, target.sid, target.scope.workspace, &event).await?;
    let id = format!("report-{}", uuid::Uuid::now_v7());
    let frame = blazar_runtime::cli_runtime::user_input_line(&id, text);
    let (_, json) = frame.split_once('\t').context("无法编码会话输入")?;
    // No model/SSH call under the writer lock. The local input append itself
    // checks the inode and exit marker. A partially failed write is never retried.
    let outcome = tokio::time::timeout(Duration::from_secs(3), live.run.append(&id, json)).await;
    ensure!(
        matches!(outcome, Ok(Ok(Appended::Written))),
        "{UNCONFIRMED}"
    );
    state.idle = false;
    state.user_no += 1;
    state.pending_user += 1;
    state.unreplayed.push((*notice).to_owned());
    state.next_seq += 1;
    tx.commit()
        .await
        .context("结果已提交到原会话，但笔记本历史未确认保存，未自动重发")?;
    drop(running);
    drop(state);
    st.emit(ServerEvent::Entry {
        workspace_id: target.scope.workspace,
        session_id: target.sid,
        entry: Box::new(event),
    });
    Ok(())
}
