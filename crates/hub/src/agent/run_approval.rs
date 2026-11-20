use super::*;
use anyhow::{Context, ensure};

pub(crate) const CANCELLED_LOCALLY: &str = "原 Claude 会话或账号授权已失效，此审批已在笔记本取消";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Delivered,
    Cancelled,
}

/// A denial can contain the user's text and can let a waiting model continue.
/// Check the same Claude identity for either decision. Keep the registry and
/// SQLite binding stable through the final input append and acknowledge it once.
pub(super) async fn check_or_deliver(
    st: &Shared,
    approval: &blazar_db::PendingApproval,
    original: Option<&Arc<Live>>,
    reply: Option<(&str, &ApprovalDecision)>,
) -> anyhow::Result<Option<Delivery>> {
    let sid = approval.session_id;
    let is_claude: bool = sqlx::query_scalar(
        "SELECT runtime_kind IN ('claude','claude_cli') FROM sessions WHERE id=?",
    )
    .bind(sid.to_string())
    .fetch_one(st.db.pool())
    .await?;
    if !is_claude {
        return Ok(None);
    }

    let current = st
        .running
        .read()
        .await
        .get(&sid)
        .and_then(|r| r.live.clone());
    let live = current.as_ref();
    let mut state = match live {
        Some(live) => Some(live.state.lock().await),
        None => None,
    };
    let running = st.running.read().await;
    let registered = running.get(&sid).and_then(|r| r.live.as_ref());
    ensure!(
        match (live, registered) {
            (Some(live), Some(now)) => Arc::ptr_eq(live, now),
            (None, None) => true,
            _ => false,
        },
        "会话连接正在交接，请按原决定重试"
    );
    let mut tx = tokio::time::timeout(
        Duration::from_secs(3),
        st.db.pool().begin_with("BEGIN IMMEDIATE"),
    )
    .await
    .context("核验审批授权超时，请按原决定重试")??;
    let (workspace, run_dir, status, decision, delivered, native): (String, Option<String>, String, Option<String>, bool, bool) = sqlx::query_as(
        "SELECT s.workspace_id,s.run_dir,s.status,a.decision,a.delivered_at IS NOT NULL,s.claude_execution_node IS NOT NULL
         FROM sessions s JOIN approvals a ON a.session_id=s.id WHERE s.id=? AND a.id=? AND s.runtime_kind IN ('claude','claude_cli')")
        .bind(sid.to_string()).bind(approval.id.to_string()).fetch_one(&mut *tx).await?;
    if delivered {
        return Ok(Some(Delivery::Delivered));
    }
    if decision.as_deref() == Some("cancelled") {
        return Ok(Some(Delivery::Cancelled));
    }
    ensure!(
        decision
            .as_deref()
            .is_none_or(|v| matches!(v, "allow" | "deny")),
        "审批已经结束"
    );
    ensure!(
        approval
            .workspace_id
            .as_ref()
            .is_none_or(|id| id == &workspace),
        "审批的工作区已变化"
    );
    let ws = WorkspaceId(workspace.parse()?);
    let same_process = original
        .is_none_or(|old| live.is_some_and(|current| Arc::ptr_eq(old, current)))
        && live.is_none_or(|live| {
            running.get(&sid).is_some_and(|r| {
                !r.task.is_finished()
                    && r.workspace_id == ws
                    && r.live.as_ref().is_some_and(|now| Arc::ptr_eq(now, live))
            }) && (!native || live.run.is_local())
                && live.run.accepts_input()
                && live.run.run_id == sid.to_string()
                && run_dir.as_deref() == Some(live.run.dir.as_str())
                && state
                    .as_ref()
                    .is_some_and(|s| !s.eof_sent && !s.interrupt_requested)
        });
    let valid = same_process
        && status == "running"
        && session_target_matches_on(&mut tx, sid, None, None).await?;
    let (outcome, event_decision) = if valid {
        let Some((frame, approved)) = reply else {
            return Ok(None);
        };
        ensure!(
            decision.is_some() && decision == approval.decision,
            "原审批决定已变化"
        );
        let live = live.context("原会话未连接")?;
        tokio::time::timeout(
            Duration::from_secs(8),
            live.run.append(&format!("a-{}", approval.id), frame),
        )
        .await
        .context("未能确认审批是否已写入，仅能使用原决定和同一投递标识重试")??;
        (Delivery::Delivered, approved.clone())
    } else {
        (Delivery::Cancelled, ApprovalDecision::Cancelled)
    };
    let last: Option<i64> = sqlx::query_scalar("SELECT max(seq) FROM events WHERE session_id=?")
        .bind(sid.to_string())
        .fetch_one(&mut *tx)
        .await?;
    let next = u64::try_from(
        last.unwrap_or(-1)
            .checked_add(1)
            .context("无效的会话序号")?,
    )?;
    let event = NormalizedEntry {
        seq: state.as_ref().map_or(next, |s| s.next_seq.max(next)),
        ts: Utc::now(),
        parent_tool_use_id: None,
        kind: EntryKind::ApprovalResolved {
            id: approval.id,
            decision: event_decision,
        },
    };
    let fresh = blazar_db::Db::settle_approval_on(&mut tx, approval.id, sid, ws, &event).await?;
    tx.commit().await?;
    if fresh && let Some(s) = &mut state {
        s.next_seq = event.seq + 1;
    }
    drop(running);
    drop(state);
    if fresh {
        st.emit(ServerEvent::Entry {
            workspace_id: ws,
            session_id: sid,
            entry: Box::new(event),
        });
        st.emit(ServerEvent::WorkspacesChanged);
    }
    crate::inbox::resolve_ref(st, &approval.id.to_string()).await;
    Ok(Some(outcome))
}

pub(crate) async fn cancel_if_stale(
    st: &Shared,
    a: &blazar_db::PendingApproval,
) -> anyhow::Result<bool> {
    Ok(check_or_deliver(st, a, None, None).await? == Some(Delivery::Cancelled))
}
