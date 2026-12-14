use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use blazar_core_types::api::Ask;
use blazar_core_types::failure::FailureCause;
use blazar_core_types::inbox::{Bucket, bucket_of, waiting_for};
use blazar_core_types::{EntryKind, Outcome, denial};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::api::Shared;
use crate::state::ServerEvent;

pub const KINDS: &[&str] = &[
    "run_done",
    "run_failed",
    "approval",
    "question",
    "denied",
    "autopilot_paused",
    "rate_limit",
    "alert",
    "bot_reply",
    "job",
];

#[derive(Debug, Default, Clone)]
pub struct Item {
    pub kind: &'static str,
    pub title: String,
    pub body: String,
    pub workspace_id: Option<String>,
    pub thread_id: Option<String>,
    pub session_id: Option<String>,
    pub ref_id: Option<String>,
}

fn changed(st: &Shared) {
    st.emit(ServerEvent::InboxChanged);
}

const QUIET: &[&str] = &["report"];

pub async fn push(st: &Shared, it: Item) {
    push_id(st, it).await;
}

pub async fn push_id(st: &Shared, it: Item) -> Option<String> {
    insert(st, it, None).await
}

pub async fn push_ask(st: &Shared, it: Item, ask: &Ask) -> Option<String> {
    insert(st, it, serde_json::to_string(ask).ok()).await
}

async fn insert(st: &Shared, it: Item, ask: Option<String>) -> Option<String> {
    let muted = QUIET.contains(&it.kind)
        || crate::office::prefs(st).await["inbox"]["muted"]
            .as_array()
            .is_some_and(|m| m.iter().any(|k| k == it.kind));
    let id = uuid::Uuid::now_v7().to_string();
    let r = sqlx::query(
        "INSERT INTO inbox (id, kind, title, body, workspace_id, thread_id, session_id, ref_id, created_at, read_at, ask)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, CASE WHEN ?10 THEN ?9 ELSE NULL END, ?11)",
    )
    .bind(&id)
    .bind(it.kind)
    .bind(it.title.chars().take(200).collect::<String>())
    .bind(it.body.chars().take(600).collect::<String>())
    .bind(&it.workspace_id)
    .bind(&it.thread_id)
    .bind(&it.session_id)
    .bind(&it.ref_id)
    .bind(Utc::now().to_rfc3339())
    .bind(muted)
    .bind(ask)
    .execute(st.db.pool())
    .await;
    if let Err(e) = r {
        tracing::warn!(target: "blazar::inbox", "收件箱写入失败: {e}");
        return None;
    }
    changed(st);
    if !muted {
        tokio::spawn(crate::office::forward(
            st.clone(),
            id.clone(),
            it.kind,
            it.title.clone(),
            it.body.clone(),
        ));
    }
    Some(id)
}

pub(crate) async fn remind_overdue(st: &Shared, minutes: i64) -> Result<(), sqlx::Error> {
    let rows: Vec<(String,String,String,String)> = sqlx::query_as(
        "UPDATE inbox SET approval_reminded_at=?1, read_at=NULL, title='审批超时提醒 · ' || title
         WHERE kind IN ('question','approval') AND archived_at IS NULL AND resolved_at IS NULL
           AND approval_reminded_at IS NULL AND EXISTS (
             SELECT 1 FROM approvals a JOIN sessions s ON s.id=a.session_id WHERE a.id=inbox.ref_id
               AND a.decision IS NULL AND s.status='running' AND julianday(a.created_at)<=julianday(?2))
         RETURNING id,kind,title,body")
        .bind(Utc::now().to_rfc3339())
        .bind((Utc::now()-chrono::Duration::minutes(minutes)).to_rfc3339())
        .fetch_all(st.db.pool()).await?;
    if !rows.is_empty() {
        changed(st);
    }
    for (id, kind, title, body) in rows {
        let kind = if kind == "question" {
            "question"
        } else {
            "approval"
        };
        tokio::spawn(crate::office::forward(
            st.clone(),
            format!("{id}-reminder"),
            kind,
            title,
            body,
        ));
    }
    Ok(())
}

pub async fn approval_reminders(st: Shared) {
    loop {
        let prefs = crate::office::kv_get(&st, "prefs").await;
        let minutes = prefs["inbox"]["approval_reminder_minutes"]
            .as_i64()
            .unwrap_or(10)
            .clamp(1, 10080);
        if let Err(e) = remind_overdue(&st, minutes).await {
            tracing::warn!("审批超时提醒失败: {e}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

pub async fn mark_resolved(st: &Shared, id: &str) {
    let r = sqlx::query("UPDATE inbox SET resolved_at = ?2 WHERE id = ?1 AND resolved_at IS NULL")
        .bind(id)
        .bind(Utc::now().to_rfc3339())
        .execute(st.db.pool())
        .await;
    if r.is_ok_and(|r| r.rows_affected() > 0) {
        changed(st);
    }
}

pub async fn resolve_ref(st: &Shared, ref_id: &str) {
    let now = Utc::now().to_rfc3339();
    let r = sqlx::query(
        "UPDATE inbox SET read_at = COALESCE(read_at, ?2), archived_at = ?2
         WHERE ref_id = ?1 AND archived_at IS NULL AND kind IN ('approval', 'question', 'denied')",
    )
    .bind(ref_id)
    .bind(now)
    .execute(st.db.pool())
    .await;
    if r.is_ok_and(|r| r.rows_affected() > 0) {
        changed(st);
    }
}

pub async fn resolve_session(st: &Shared, sid: blazar_core_types::SessionId) {
    let now = Utc::now().to_rfc3339();
    let r = sqlx::query(
        "UPDATE inbox SET read_at = COALESCE(read_at, ?2), archived_at = ?2
         WHERE session_id = ?1 AND archived_at IS NULL AND kind IN ('approval', 'question')
           AND (ref_id IS NULL OR ref_id NOT LIKE 'ask:%')",
    )
    .bind(sid.to_string())
    .bind(now)
    .execute(st.db.pool())
    .await;
    if r.is_ok_and(|r| r.rows_affected() > 0) {
        changed(st);
    }
}

pub async fn has_open_ask(st: &Shared, sid: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM inbox WHERE ref_id = ?1 AND archived_at IS NULL AND resolved_at IS NULL",
    )
    .bind(format!("ask:{sid}"))
    .fetch_one(st.db.pool())
    .await
    .unwrap_or(0)
        > 0
}

/// A reply that only points back at cards still waiting must not become another card.
async fn thread_has_open_ask(st: &Shared, thread: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM inbox WHERE thread_id = ?1 AND kind = 'question' AND ref_id LIKE 'ask:%'
           AND archived_at IS NULL AND resolved_at IS NULL",
    )
    .bind(thread)
    .fetch_one(st.db.pool())
    .await
    .unwrap_or(0)
        > 0
}

/// The message a card was asked from: the `ask_user` / `report` call that posted it, so a link
/// can open the conversation right there. Text questions point at the reply that asked them.
pub async fn locate_ask(st: &Shared, card: &str, sid: &str, question: &str) -> bool {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, payload FROM events WHERE session_id = ?1 AND type = 'tool_use'
         ORDER BY seq DESC LIMIT 200",
    )
    .bind(sid)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    let taken: Vec<String> = sqlx::query_scalar(
        "SELECT anchor_tool FROM inbox WHERE session_id = ?1 AND id != ?2 AND anchor_tool IS NOT NULL",
    )
    .bind(sid)
    .bind(card)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    let want: String = question.trim().chars().take(200).collect();
    let hit = rows.iter().find_map(|(seq, payload)| {
        let v: Value = serde_json::from_str(payload).ok()?;
        let name = v["name"].as_str()?;
        let id = v["id"].as_str()?;
        let asked = if name.ends_with("ask_user") {
            v["input"]["question"].as_str()
        } else if name.ends_with("report") && v["input"]["level"] == "decision" {
            v["input"]["text"].as_str()
        } else {
            None
        }?;
        let asked: String = asked.trim().chars().take(200).collect();
        (asked == want && !taken.iter().any(|t| t == id)).then(|| (*seq, id.to_owned()))
    });
    let Some((seq, tool)) = hit else { return false };
    let r = sqlx::query("UPDATE inbox SET anchor_seq = ?2, anchor_tool = ?3 WHERE id = ?1")
        .bind(card)
        .bind(seq)
        .bind(tool)
        .execute(st.db.pool())
        .await;
    if r.is_ok_and(|r| r.rows_affected() > 0) {
        changed(st);
    }
    true
}

/// Without the call itself in the log yet, the card points at the newest event of its turn.
pub async fn anchor_at_tail(st: &Shared, card: &str, sid: &str) {
    let _ = sqlx::query(
        "UPDATE inbox SET anchor_seq = (SELECT MAX(seq) FROM events WHERE session_id = ?2)
         WHERE id = ?1 AND anchor_seq IS NULL",
    )
    .bind(card)
    .bind(sid)
    .execute(st.db.pool())
    .await;
}

/// Closes a card for the session that asked it, or one in the same conversation.
pub async fn withdraw_ask(st: &Shared, sid: &str, card: &str) -> Result<(), &'static str> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT i.ref_id, i.thread_id, i.archived_at FROM inbox i WHERE i.id = ?1 AND i.kind = 'question'",
    )
    .bind(card)
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten();
    let Some((ref_id, thread, archived)) = row else {
        return Err("No such card");
    };
    if !ref_id.as_deref().is_some_and(|r| r.starts_with("ask:")) {
        return Err("That card wasn't posted with ask_user");
    }
    let mine: Option<String> =
        sqlx::query_scalar("SELECT COALESCE(thread_id, id) FROM sessions WHERE id = ?1")
            .bind(sid)
            .fetch_optional(st.db.pool())
            .await
            .ok()
            .flatten();
    if mine.is_none() || mine != thread {
        return Err("That card belongs to another conversation");
    }
    if archived.is_none() {
        resolve_ask(st, card).await;
    }
    Ok(())
}

/// Closes one question card; the session counts as still asking while any of its other cards is open.
pub async fn resolve_ask(st: &Shared, id: &str) {
    let now = Utc::now().to_rfc3339();
    let session: Option<String> = sqlx::query_scalar(
        "UPDATE inbox SET read_at = COALESCE(read_at, ?2), archived_at = COALESCE(archived_at, ?2),
                resolved_at = COALESCE(resolved_at, ?2) WHERE id = ?1 RETURNING session_id",
    )
    .bind(id)
    .bind(&now)
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten()
    .flatten();
    if let Some(sid) = session
        && !has_open_ask(st, &sid).await
    {
        let cleared =
            sqlx::query("UPDATE sessions SET ask = NULL WHERE id = ?1 AND ask IS NOT NULL")
                .bind(sid)
                .execute(st.db.pool())
                .await;
        if cleared.is_ok_and(|r| r.rows_affected() > 0) {
            st.emit(ServerEvent::WorkspacesChanged);
        }
    }
    changed(st);
}

pub async fn resolve_one(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    let now = Utc::now().to_rfc3339();
    let row = sqlx::query("SELECT ref_id, session_id FROM inbox WHERE id = ?1")
        .bind(&id)
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten();
    let Some(row) = row else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "没有这条消息" })),
        )
            .into_response();
    };
    let ref_id: Option<String> = row.try_get("ref_id").ok().flatten();
    if ref_id.as_deref().is_some_and(|r| r.starts_with("ask:")) {
        resolve_ask(&st, &id).await;
        return Json(json!({ "ok": true })).into_response();
    }
    let _ = sqlx::query(
        "UPDATE inbox SET read_at = COALESCE(read_at, ?2), archived_at = COALESCE(archived_at, ?2),
                resolved_at = COALESCE(resolved_at, ?2) WHERE id = ?1",
    )
    .bind(&id)
    .bind(&now)
    .execute(st.db.pool())
    .await;
    changed(&st);
    Json(json!({ "ok": true })).into_response()
}

pub async fn on_run_finished(
    st: Shared,
    sid: blazar_core_types::SessionId,
    status: &'static str,
    brief: &crate::brief::Brief,
) {
    if status == "interrupted" {
        return;
    }
    if status == "failed"
        && crate::failures::cause_of(&st, &sid.to_string()).await
            == Some(blazar_core_types::failure::FailureCause::Resume)
    {
        return;
    }
    let row = sqlx::query(
        "SELECT s.workspace_id, COALESCE(s.thread_id, s.id) AS thread, w.parent_id
         FROM sessions s JOIN workspaces w ON w.id = s.workspace_id WHERE s.id = ?1",
    )
    .bind(sid.to_string())
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten();
    let Some(row) = row else { return };
    if row
        .try_get::<Option<String>, _>("parent_id")
        .ok()
        .flatten()
        .is_some()
    {
        return;
    }
    let thread: String = row.try_get("thread").unwrap_or_default();

    let reply: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM events WHERE session_id = ?1
           AND type IN ('assistant_message', 'finished')
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(sid.to_string())
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten()
    .and_then(|p: String| serde_json::from_str::<Value>(&p).ok())
    .and_then(|v| {
        v["text"]
            .as_str()
            .or_else(|| v["message"].as_str())
            .map(str::to_owned)
    });
    let ok = status == "done";
    let workspace_id: Option<String> = row.try_get("workspace_id").ok();
    if ok && let Some(ws) = workspace_id.as_deref() {
        let _ = crate::failures::recovered_by(&st, ws, &sid.to_string()).await;
    }
    let title = if brief.summary.is_empty() {
        if ok { "跑完了" } else { "没跑成" }.to_owned()
    } else {
        brief.summary.clone()
    };
    push(
        &st,
        Item {
            kind: if ok { "run_done" } else { "run_failed" },
            title,
            body: reply.unwrap_or_default(),
            workspace_id: workspace_id.clone(),
            thread_id: Some(thread.clone()),
            session_id: Some(sid.to_string()),
            ref_id: None,
        },
    )
    .await;
    if ok
        && !brief.asks.is_empty()
        && !has_open_ask(&st, &sid.to_string()).await
        && !thread_has_open_ask(&st, &thread).await
    {
        let n = brief.asks.len();
        for (i, ask) in brief.asks.iter().enumerate() {
            let title = if n > 1 {
                format!("在问你（{}/{n}）：{}", i + 1, ask.question)
            } else {
                format!("在问你：{}", ask.question)
            };
            let item = Item {
                kind: "question",
                title,
                body: String::new(),
                workspace_id: workspace_id.clone(),
                thread_id: Some(thread.clone()),
                session_id: Some(sid.to_string()),
                ref_id: Some(format!("ask:{sid}")),
            };
            if let Some(card) = push_ask(&st, item, ask).await {
                anchor_at_reply(&st, &card, &sid.to_string()).await;
            }
        }
    }
    if ok {
        push_denials(&st, sid, workspace_id, &thread).await;
    }
}

async fn anchor_at_reply(st: &Shared, card: &str, sid: &str) {
    let _ = sqlx::query(
        "UPDATE inbox SET anchor_seq = (SELECT MAX(seq) FROM events WHERE session_id = ?2
             AND type = 'assistant_message')
         WHERE id = ?1",
    )
    .bind(card)
    .bind(sid)
    .execute(st.db.pool())
    .await;
    anchor_at_tail(st, card, sid).await;
}

async fn push_denials(
    st: &Shared,
    sid: blazar_core_types::SessionId,
    workspace_id: Option<String>,
    thread: &str,
) {
    let Ok(events) = st.db.events_since(sid, 0).await else {
        return;
    };
    let auto = events.iter().any(|e| {
        matches!(&e.kind, EntryKind::SessionStarted { permission_mode, .. } if permission_mode.as_deref() == Some("auto"))
    });
    if !auto {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    let denials: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Finished(Outcome::Success { denials, .. }) => Some(denials),
            _ => None,
        })
        .flatten()
        .filter(|d| seen.insert(d.tool_use_id.clone()))
        .cloned()
        .collect();
    for d in denials {
        if st
            .db
            .denial_decision(sid, &d.tool_use_id)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            continue;
        }
        let listed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM inbox WHERE kind = 'denied' AND session_id = ?1 AND ref_id = ?2",
        )
        .bind(sid.to_string())
        .bind(&d.tool_use_id)
        .fetch_one(st.db.pool())
        .await
        .unwrap_or(0);
        if listed > 0 {
            continue;
        }
        let what = d.what();
        let allowed_before: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM denial_decisions WHERE workspace_id = ?1 AND what = ?2 AND allow = 1",
        )
        .bind(workspace_id.as_deref().unwrap_or_default())
        .bind(&what)
        .fetch_one(st.db.pool())
        .await
        .unwrap_or(0);
        if allowed_before > 0 {
            continue;
        }
        let reason = events.iter().find_map(|e| match &e.kind {
            EntryKind::ToolResult { id, content, .. } if id.0 == d.tool_use_id => {
                denial::reason_of(content)
            }
            _ => None,
        });
        push(
            st,
            Item {
                kind: "denied",
                title: match reason {
                    Some(r) => format!("被拦下：{}", denial::reason_label(&r)),
                    None => "安全检查拦下了一条命令".to_owned(),
                },
                body: what,
                workspace_id: workspace_id.clone(),
                thread_id: Some(thread.to_owned()),
                session_id: Some(sid.to_string()),
                ref_id: Some(d.tool_use_id.clone()),
            },
        )
        .await;
    }
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub kind: String,
}

pub async fn list(State(st): State<Shared>, Query(q): Query<ListQuery>) -> Response {
    let cond = match q.filter.as_str() {
        "unread" => "i.archived_at IS NULL AND i.read_at IS NULL",
        "archived" => "i.archived_at IS NOT NULL",
        _ => "i.archived_at IS NULL",
    };
    let kind = Some(q.kind.as_str()).filter(|k| KINDS.contains(k));
    let resets = crate::failures::RESETS_AT;
    let rows = sqlx::query(&format!(
        "SELECT i.*, w.name AS workspace_name, n.name AS node, n.status AS node_status, s.runtime_kind, s.account_id,
                s.failure_cause, s.handled_at, COALESCE(i.ask, s.ask) AS card_ask, {resets} AS resets_at
         FROM inbox i LEFT JOIN workspaces w ON w.id = i.workspace_id
         LEFT JOIN nodes n ON n.id = w.node_id
         LEFT JOIN sessions s ON s.id = i.session_id
         WHERE {cond} AND (?1 IS NULL OR i.kind = ?1) ORDER BY i.created_at DESC LIMIT 200"
    ))
    .bind(kind)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    let unread: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM inbox WHERE archived_at IS NULL AND read_at IS NULL",
    )
    .fetch_one(st.db.pool())
    .await
    .unwrap_or(0);
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox")
        .fetch_one(st.db.pool())
        .await
        .unwrap_or(0);
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let s = |k: &str| r.try_get::<Option<String>, _>(k).ok().flatten();
            let (kind, ref_id) = (s("kind").unwrap_or_default(), s("ref_id").unwrap_or_default());
            let bucket = classify(
                &kind,
                &ref_id,
                s("failure_cause").as_deref(),
                s("body").as_deref(),
            );
            json!({
                "id": s("id"), "kind": s("kind"), "title": s("title"), "body": s("body"),
                "workspace_id": s("workspace_id"), "workspace_name": s("workspace_name"),
                "thread_id": s("thread_id"), "session_id": s("session_id"), "ref_id": s("ref_id"),
                "read": s("read_at").is_some(), "archived": s("archived_at").is_some(),
                "resolved_at": s("resolved_at"), "created_at": s("created_at"),
                "node": s("node"), "node_status": s("node_status"),
                "runtime": s("runtime_kind"), "account": s("account_id"),
                "cause": s("failure_cause"), "handled": s("handled_at").is_some(),
                "resets_at": s("resets_at"),
                "ask": crate::brief::ask_from_row(r, "card_ask"),
                "anchor_seq": r.try_get::<Option<i64>, _>("anchor_seq").ok().flatten(),
                "anchor_tool": s("anchor_tool"),
                "bucket": bucket.as_str(),
                "waiting_for": (bucket == Bucket::Needs).then(|| waiting_for(&kind, &ref_id)).flatten(),
            })
        })
        .collect();
    let needs = needs(&st).await;
    Json(json!({ "unread": unread, "needs": needs, "total": total, "items": items }))
        .into_response()
}

/// The list an entry goes in, from what it is rather than anything stored with it, so rows
/// written before the split are sorted the same way.
#[must_use]
pub fn classify(kind: &str, ref_id: &str, cause: Option<&str>, body: Option<&str>) -> Bucket {
    let cause = (kind == "run_failed").then(|| {
        cause
            .and_then(FailureCause::parse)
            .unwrap_or_else(|| FailureCause::of(body.unwrap_or_default(), true))
    });
    bucket_of(kind, ref_id, cause)
}

/// Open entries that wait on the user: the number on the 「需要你处理」 badge. Reminders
/// (timeouts, failures, alerts) are left out even while they are open.
pub async fn needs(st: &Shared) -> i64 {
    type Row = (String, Option<String>, Option<String>, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT i.kind, i.ref_id, s.failure_cause, i.body FROM inbox i
         LEFT JOIN sessions s ON s.id = i.session_id
         WHERE i.archived_at IS NULL AND i.resolved_at IS NULL
           AND i.kind IN ('approval', 'question', 'denied', 'run_failed')
           AND (i.kind != 'run_failed' OR s.handled_at IS NULL)",
    )
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    let n = rows
        .iter()
        .filter(|(k, r, c, b)| {
            classify(
                k,
                r.as_deref().unwrap_or_default(),
                c.as_deref(),
                b.as_deref(),
            ) == Bucket::Needs
        })
        .count();
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub async fn unread(st: &Shared) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM inbox WHERE archived_at IS NULL AND read_at IS NULL")
        .fetch_one(st.db.pool())
        .await
        .unwrap_or(0)
}

pub async fn count(State(st): State<Shared>) -> Response {
    Json(json!({ "unread": unread(&st).await, "needs": needs(&st).await })).into_response()
}

#[derive(Deserialize, Default)]
pub struct MarkBody {
    pub action: String,

    #[serde(default)]
    pub ids: Vec<String>,
}

pub async fn mark(State(st): State<Shared>, Json(b): Json<MarkBody>) -> Response {
    let now = Utc::now().to_rfc3339();
    let set = match b.action.as_str() {
        "read" => "read_at = COALESCE(read_at, ?1)",
        "unread" => "read_at = NULL",
        "archive" => "archived_at = ?1, read_at = COALESCE(read_at, ?1)",
        "unarchive" => "archived_at = NULL",
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "不认识的操作" })),
            )
                .into_response();
        }
    };
    if b.ids.is_empty() {
        let scope = if b.action == "archive" {
            "archived_at IS NULL AND read_at IS NOT NULL"
        } else {
            "archived_at IS NULL"
        };
        let _ = sqlx::query(&format!(
            "UPDATE inbox SET {set} WHERE {scope} AND ?1 IS NOT NULL"
        ))
        .bind(&now)
        .execute(st.db.pool())
        .await;
    } else {
        for id in b.ids.iter().take(500) {
            let _ = sqlx::query(&format!(
                "UPDATE inbox SET {set} WHERE id = ?2 AND ?1 IS NOT NULL"
            ))
            .bind(&now)
            .bind(id)
            .execute(st.db.pool())
            .await;
        }
    }
    changed(&st);
    count(State(st)).await
}

pub async fn seen_thread(State(st): State<Shared>, Path(thread): Path<String>) -> Response {
    let r = sqlx::query(
        "UPDATE inbox SET read_at = ?2 WHERE thread_id = ?1 AND read_at IS NULL
           AND kind IN ('run_done', 'run_failed')",
    )
    .bind(&thread)
    .bind(Utc::now().to_rfc3339())
    .execute(st.db.pool())
    .await;
    if r.is_ok_and(|r| r.rows_affected() > 0) {
        changed(&st);
    }
    count(State(st)).await
}
