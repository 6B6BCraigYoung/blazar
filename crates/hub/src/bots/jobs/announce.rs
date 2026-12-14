use blazar_core_types::{SessionId, WorkspaceId};
use chrono::{DateTime, Utc};

use crate::api::Shared;

use super::{Job, Owner, SUMMARY_LINES};

#[must_use]
pub fn took(from: &str, to: Option<&str>) -> String {
    let secs = elapsed(from, to);
    match secs {
        0..60 => format!("{secs} 秒"),
        60..3600 => format!("{} 分 {} 秒", secs / 60, secs % 60),
        _ => format!("{} 小时 {} 分", secs / 3600, secs % 3600 / 60),
    }
}

fn took_en(from: &str, to: Option<&str>) -> String {
    let secs = elapsed(from, to);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

fn elapsed(from: &str, to: Option<&str>) -> i64 {
    let parse = |t: &str| {
        DateTime::parse_from_rfc3339(t)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    let end = to.and_then(parse).unwrap_or_else(Utc::now);
    parse(from).map_or(0, |start| (end - start).num_seconds().max(0))
}

fn headline(job: &Job) -> String {
    let how = match job.status.as_str() {
        "done" => "跑完了",
        "failed" => "失败了",
        "killed" => "被结束了",
        "lost" => "失联了",
        _ => "还在跑",
    };
    format!("后台任务「{}」{how}", job.label)
}

fn headline_en(job: &Job) -> String {
    let how = match job.status.as_str() {
        "done" => "finished",
        "failed" => "failed",
        "killed" => "was killed",
        "lost" => "was lost",
        _ => "is still running",
    };
    format!("Background job \"{}\" {how}", job.label)
}

#[must_use]
pub fn summary(job: &Job, tail: &str) -> String {
    let code = match (job.exit_code, job.status.as_str()) {
        (Some(c), _) => format!("退出码：{c}"),
        (None, "killed") => "退出码：无（被结束）".into(),
        (None, "lost") => "退出码：无（任务目录或进程不见了）".into(),
        (None, _) => "退出码未知（登记的进程拿不到退出码）".into(),
    };
    let lines: Vec<&str> = tail.lines().collect();
    let tail = lines[lines.len().saturating_sub(SUMMARY_LINES)..].join("\n");
    let mut out = format!(
        "{}。\n任务 id：{}\n机器：{}\n{code}\n耗时：{}\n",
        headline(job),
        job.id,
        job.node,
        took(&job.created_at, job.ended_at.as_deref()),
    );
    if let Some(c) = &job.command {
        out.push_str(&format!("命令：{c}\n"));
    }
    if tail.trim().is_empty() {
        out.push_str("日志最后 20 行：（没有输出）\n");
    } else {
        out.push_str(&format!("日志最后 20 行：\n```\n{tail}\n```\n"));
    }
    out
}

#[must_use]
pub fn summary_en(job: &Job, tail: &str) -> String {
    let code = match (job.exit_code, job.status.as_str()) {
        (Some(c), _) => format!("Exit code: {c}"),
        (None, "killed") => "Exit code: none (killed)".into(),
        (None, "lost") => "Exit code: none (job directory or process is gone)".into(),
        (None, _) => "Exit code: unknown (registered processes don't report one)".into(),
    };
    let lines: Vec<&str> = tail.lines().collect();
    let tail = lines[lines.len().saturating_sub(SUMMARY_LINES)..].join("\n");
    let mut out = format!(
        "{}.\nJob id: {}\nMachine: {}\n{code}\nDuration: {}\n",
        headline_en(job),
        job.id,
        job.node,
        took_en(&job.created_at, job.ended_at.as_deref()),
    );
    if tail.trim().is_empty() {
        out.push_str("Last 20 log lines: (no output)\n");
    } else {
        out.push_str(&format!("Last 20 log lines:\n```\n{tail}\n```\n"));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Resume,
    Interject,
    Busy,
}

pub async fn route(st: &Shared, ws: WorkspaceId, thread: &str) -> Wake {
    let running = crate::run::sessions_in(st, ws).await;
    if running.is_empty() {
        return Wake::Resume;
    }
    match crate::run::running_in_thread(st, ws, thread).await {
        Some((_, live)) if live.as_ref().is_some_and(|l| l.interactive) => Wake::Interject,
        Some(_) => Wake::Busy,
        None if crate::api::assistant::is_assistant(st, &ws.to_string()).await => Wake::Resume,
        None => Wake::Busy,
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct Recipient {
    id: String,
    workspace_id: String,
    runtime: String,
    agent_profile: Option<String>,
    node: Option<String>,
    account_id: Option<String>,
    location: String,
}

pub(super) async fn recipient(
    st: &Shared,
    thread: &str,
    source: Option<&str>,
) -> Result<Recipient, String> {
    let recipient: Recipient = sqlx::query_as(
        "SELECT s.id,s.workspace_id,
                CASE s.runtime_kind WHEN 'claude_cli' THEN 'claude' ELSE s.runtime_kind END AS runtime,
                s.agent_profile,s.node,s.account_id,w.claude_location_grant AS location
         FROM sessions_at_current_location origin
         JOIN workspaces w ON w.id=origin.workspace_id AND w.archived_at IS NULL
         JOIN sessions_at_current_location s ON s.id=(
             SELECT id FROM sessions WHERE workspace_id=w.id AND COALESCE(thread_id,id)=?1
             ORDER BY created_at DESC,rowid DESC LIMIT 1)
         JOIN sessions original ON original.id=origin.id
         WHERE origin.id=?2 AND COALESCE(origin.thread_id,origin.id)=?1
           AND NOT EXISTS (
               SELECT 1 FROM sessions hop WHERE hop.workspace_id=w.id AND COALESCE(hop.thread_id,hop.id)=?1
                 AND (hop.created_at,hop.rowid)>(original.created_at,original.rowid)
                 AND (hop.agent_profile IS NOT origin.agent_profile OR hop.account_id IS NOT origin.account_id
                      OR (hop.runtime_kind != origin.runtime_kind AND NOT (
                          hop.runtime_kind IN ('claude','claude_cli') AND origin.runtime_kind IN ('claude','claude_cli')))))
           AND origin.rewound_at IS NULL AND s.rewound_at IS NULL
           AND (s.runtime_kind=origin.runtime_kind OR
                (s.runtime_kind IN ('claude','claude_cli') AND origin.runtime_kind IN ('claude','claude_cli')))
           AND s.account_id IS origin.account_id AND s.claude_credential_tag IS origin.claude_credential_tag
           AND s.claude_execution_node IS origin.claude_execution_node
           AND s.claude_location_grant IS origin.claude_location_grant
           AND (origin.claude_location_grant IS NULL OR origin.claude_location_grant=w.claude_location_grant)",
    )
    .bind(thread)
    .bind(source)
    .fetch_optional(st.db.pool())
    .await
    .map_err(|e| e.to_string())?
    .ok_or("The originating job session or its account or workspace has changed")?;
    if !crate::run::session_target_matches(
        st,
        recipient.session_id()?,
        Some(&recipient.runtime),
        recipient.account_id.as_deref(),
    )
    .await
    {
        return Err("The originating job session no longer has a usable account".into());
    }
    Ok(recipient)
}

impl Recipient {
    pub(super) fn session_id(&self) -> Result<SessionId, String> {
        self.id
            .parse()
            .map(SessionId)
            .map_err(|_| "Invalid job session id".to_owned())
    }
}

async fn wake_session(
    st: &Shared,
    thread: &str,
    source: Option<&str>,
    text: &str,
) -> Result<(), String> {
    let target = recipient(st, thread, source).await?;
    let sid = target.session_id()?;
    let wsid = WorkspaceId(
        target
            .workspace_id
            .parse()
            .map_err(|_| "Invalid workspace id")?,
    );
    let text = format!("(Hub notice) A background job you started has ended.\n\n{text}");
    match route(st, wsid, thread).await {
        Wake::Busy => return Err("The workspace is running another conversation".into()),
        Wake::Interject => {
            // A foreground account switch can start after the initial lookup.
            // Hold workspace admission from the final check through the append.
            let _admission = st.quiesce(wsid)?;
            if recipient(st, thread, source).await?.id != target.id {
                return Err("The originating job session changed before delivery".into());
            }
            return crate::run::interject(st, sid, &text, &text, &[])
                .await
                .map(|_| ());
        }
        Wake::Resume => {}
    }
    let mut req = crate::api::PromptRequest {
        text,
        resume: true,
        resume_session: Some(thread.to_owned()),
        job_target_session: Some(sid),
        required_location_grant: Some(target.location),
        agent: Some(target.runtime),
        account: target.account_id,
        profile: target.agent_profile,
        brain: Some(if target.node.as_deref().is_none_or(|n| n == "local") {
            "local".into()
        } else {
            "node".into()
        }),
        ..crate::api::PromptRequest::default()
    };
    crate::auto_resume::bind_replay(st, sid, &mut req).await?;
    let out = crate::api::prompt_for_bot(st.clone(), target.workspace_id, req).await?;
    if out["admitted"] == false {
        return Err(out["reason"]
            .as_str()
            .unwrap_or("The workspace is busy")
            .to_owned());
    }
    if let Some(reason) = out["blocked_by_hook"].as_str() {
        return Err(reason.to_owned());
    }
    Ok(())
}

async fn to_inbox(st: &Shared, job: &Job, text: String) {
    let thread = job
        .session_id
        .clone()
        .filter(|_| job.owner_kind == "session");
    let home: Option<String> = match &thread {
        Some(t) => sqlx::query_scalar(
            "SELECT workspace_id FROM sessions WHERE COALESCE(thread_id, id) = ?1
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(t)
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten(),
        None => None,
    };
    crate::inbox::push(
        st,
        crate::inbox::Item {
            kind: "job",
            title: headline(job),
            body: text,
            workspace_id: home.clone().or_else(|| job.workspace_id.clone()),
            thread_id: thread.filter(|_| home.is_some()),
            session_id: None,
            ref_id: Some(job.id.clone()),
        },
    )
    .await;
}

pub async fn announce(st: &Shared, job: &Job, tail: &str) {
    if job.status == "lost" {
        crate::inbox::push(
            st,
            crate::inbox::Item {
                kind: "alert",
                title: headline(job),
                body: format!(
                    "机器 {} 上的任务目录或进程不见了，结果没有保存下来，跑了 {}。看一下要不要重跑。",
                    job.node,
                    took(&job.created_at, job.ended_at.as_deref())
                ),
                workspace_id: job.workspace_id.clone(),
                thread_id: None,
                session_id: None,
                ref_id: Some(format!("job-lost:{}", job.id)),
            },
        )
        .await;
    }
    if job.notify == "none" {
        return;
    }
    let text = summary(job, tail);
    if job.notify == "wake" {
        let en = summary_en(job, tail);
        match job.owner() {
            Owner::Bot { bot, thread } => {
                let hint = match thread {
                    Some(t) => crate::bots::thread_by_session_thread(st, &t)
                        .await
                        .filter(|th| th.bot_id == bot)
                        .map(|th| th.id),
                    None => None,
                };
                let sent = crate::bots::send(
                    st,
                    &bot,
                    crate::bots::NewMail {
                        body: en.clone(),
                        subject: Some(headline_en(job)),
                        thread: hint,
                        from_kind: "system".into(),
                        from_ref: format!("job:{}", job.id),
                        ..crate::bots::NewMail::default()
                    },
                )
                .await;
                match sent {
                    Ok(_) => return,
                    Err(e) => {
                        tracing::warn!(target: "blazar::jobs", "给 bot 发后台任务通知失败，改进收件箱: {e}");
                    }
                }
            }
            Owner::Session { thread, source, .. } => {
                match wake_session(st, &thread, source.as_deref(), &en).await {
                    Ok(()) => return,
                    Err(e) => {
                        tracing::info!(target: "blazar::jobs", "没能唤醒发起任务的会话，改进收件箱: {e}");
                    }
                }
            }
            Owner::User => {}
        }
    }
    to_inbox(st, job, text).await;
}
