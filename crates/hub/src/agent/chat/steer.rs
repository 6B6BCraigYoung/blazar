use super::*;
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Steer {
    session_id: SessionId,
}

pub(crate) struct Target {
    qid: String,
    workspace: WorkspaceId,
    sid: SessionId,
    pub(crate) live: Arc<crate::run::Live>,
    attempted: AtomicBool,
    pub(crate) controls: Vec<Value>,
}

impl Target {
    pub(crate) fn attempting(&self) {
        self.attempted.store(true, Ordering::Release);
    }

    pub(crate) async fn check(
        &self,
        db: &mut sqlx::SqliteConnection,
        claimed: bool,
    ) -> Result<bool> {
        ensure!(
            !super::binding::legacy_subscription(db, &self.qid).await?,
            "旧队列缺少原订阅账号的凭据绑定，请重新确认消息"
        );
        let row=sqlx::query("SELECT q.request,q.thread_id,q.held,q.claude_credential_tag AS strict_tag,q.claude_auto_credentials,
          q.claude_location_grant AS queued_at,w.claude_location_grant AS location, s.claude_credential_tag AS session_tag,
          s.claude_location_grant AS session_at, s.claude_execution_node IS NOT NULL AS native, s.account_id,s.run_dir,
          COALESCE(s.thread_id,s.id) AS dest, s.runtime_kind FROM queued_messages q JOIN workspaces w ON w.id=q.workspace_id
          JOIN sessions_at_current_location s ON s.workspace_id=w.id WHERE q.id=? AND w.id=? AND s.id=? AND s.status='running' AND w.archived_at IS NULL")
            .bind(&self.qid).bind(self.workspace.to_string()).bind(self.sid.to_string()).fetch_optional(&mut *db).await?.context("排队消息、工作区或原会话已变化")?;
        ensure!(
            (row.try_get::<Option<String>, _>("held")?.as_deref() == Some(CLAIMED)) == claimed,
            "排队消息已开始投递或发生变化"
        );
        let req: PromptRequest = serde_json::from_str(&row.try_get::<String, _>("request")?)?;
        let dest: String = row.try_get("dest")?;
        for t in [
            row.try_get::<Option<String>, _>("thread_id")?,
            req.resume_session,
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        {
            ensure!(t == dest, "排队消息属于另一个会话");
        }
        let profile: Option<(String, Option<String>)> =
            if let Some(p) = req.profile.as_deref().filter(|p| !p.is_empty()) {
                Some(
                    sqlx::query_as(
                        "SELECT runtime,account FROM agents WHERE id=? AND archived_at IS NULL",
                    )
                    .bind(p)
                    .fetch_optional(&mut *db)
                    .await?
                    .context("所选 Agent 已变化")?,
                )
            } else {
                None
            };
        let runtime = profile
            .as_ref()
            .map(|p| p.0.as_str())
            .or(req.agent.as_deref());
        let account = req
            .account
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .or_else(|| profile.as_ref().and_then(|p| p.1.as_deref()));
        ensure!(
            crate::run::session_target_matches_on(db, self.sid, runtime, account).await?,
            "原会话的账号、运行时或授权已变化"
        );
        let strict: Option<String> = row.try_get("strict_tag")?;
        let tag: Option<String> = row.try_get("session_tag")?;
        let native: bool = row.try_get("native")?;
        if native {
            let current = tag.context("原生会话缺少账号凭据绑定")?;
            let id: String = row.try_get("account_id")?;
            let approved: Option<AutoAccounts> = row.try_get("claude_auto_credentials")?;
            let allowed = match strict {
                Some(t) => t == current,
                None => approved.is_some_and(|a| a.get(&id) == Some(&current)),
            };
            ensure!(allowed, "排队消息的订阅凭据绑定已变化，请重新确认");
            let location: String = row.try_get("location")?;
            ensure!(
                row.try_get::<Option<String>, _>("queued_at")?.as_ref() == Some(&location)
                    && row.try_get::<Option<String>, _>("session_at")?.as_ref() == Some(&location),
                "排队消息的工作区位置已变化"
            );
            ensure!(
                self.live.run.is_local()
                    && row.try_get::<Option<String>, _>("run_dir")?.as_deref()
                        == Some(&self.live.run.dir),
                "原生会话的运行目录已变化"
            );
        } else {
            ensure!(strict.is_none(), "原订阅消息无法插入此会话");
        }
        Ok(native)
    }
}

pub async fn steer(
    State(st): State<Shared>,
    Path((id, qid)): Path<(String, String)>,
    Json(b): Json<Steer>,
) -> Response {
    let Ok(ws) = id.parse().map(WorkspaceId) else {
        return fail(StatusCode::BAD_REQUEST, "Invalid workspace id");
    };
    match deliver(st, ws, qid, b.session_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(StatusCode::CONFLICT, e.to_string()),
    }
}

pub(super) async fn deliver(
    st: Shared,
    ws: WorkspaceId,
    qid: String,
    sid: SessionId,
) -> Result<Value> {
    let live = st
        .running
        .read()
        .await
        .get(&sid)
        .filter(|r| r.workspace_id == ws && !r.task.is_finished())
        .and_then(|r| r.live.clone())
        .filter(|live| live.interactive && live.run.accepts_input())
        .context("原会话已结束或不支持插入消息")?;
    let mut target = Target {
        qid,
        workspace: ws,
        sid,
        live,
        attempted: AtomicBool::new(false),
        controls: Vec::new(),
    };
    let mut tx = st.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    target.check(&mut tx, false).await?;
    let raw: String = sqlx::query_scalar(
        "UPDATE queued_messages SET held=? WHERE id=? AND workspace_id=? AND held IS NOT ? RETURNING request",
    ).bind(CLAIMED).bind(&target.qid).bind(ws.to_string()).bind(CLAIMED).fetch_one(&mut *tx).await?;
    let req: crate::api::InputRequest = serde_json::from_str(&raw)?;
    if req.thinking.is_some() {
        target.controls = crate::api::control_requests(crate::api::ControlRequest {
            thinking: req.thinking,
            ..Default::default()
        })
        .map_err(anyhow::Error::msg)?
        .into_iter()
        .map(|(_, value)| value)
        .collect();
    }
    tx.commit().await?;
    // A dropped HTTP response must not interrupt accounting after the append has begun.
    tokio::spawn(deliver_claim(st, target, req, raw)).await?
}

async fn deliver_claim(
    st: Shared,
    target: Target,
    req: crate::api::InputRequest,
    raw: String,
) -> Result<Value> {
    let outcome = crate::api::session_input_for_queue(&st, target.sid, req, Some(&target)).await;
    let why = match outcome {
        Ok(Json(v)) if v["accepted"] == true => {
            sqlx::query("DELETE FROM queued_messages WHERE id=? AND workspace_id=? AND held=?")
                .bind(&target.qid)
                .bind(target.workspace.to_string())
                .bind(CLAIMED)
                .execute(st.db.pool())
                .await?;
            changed(&st, target.workspace);
            return Ok(v);
        }
        Ok(Json(v)) => v["reason"]
            .as_str()
            .unwrap_or("原会话拒绝插入消息")
            .to_owned(),
        Err(e) => e.message(),
    };
    ensure!(!target.attempted.load(Ordering::Acquire), CLAIMED);
    hold(&st, target.workspace, &target.qid, &raw, &why).await;
    anyhow::bail!(why)
}
