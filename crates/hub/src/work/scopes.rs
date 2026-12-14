//! Verification scopes: an agent lists the exact commands one check will run,
//! the user reviews the whole list once on a card, and while that approval is
//! live only the same thread's identical commands skip the approval card.
//!
//! A scope never widens into a prefix or a tool-wide grant: a command that
//! differs by one character, any other tool, another thread, or a run after the
//! deadline still asks. Only the user can approve one (by answering its card);
//! agents can propose and nothing else.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;

use crate::api::Shared;

pub const APPROVE: &str = "批准这个核验范围";
pub const DECLINE: &str = "不批准，逐条问我";

const TITLE_MAX: usize = 80;
const WHY_MAX: usize = 120;
const COMMAND_MAX: usize = 4000;
const STEPS_MAX: usize = 20;
const MINUTES_DEFAULT: i64 = 60;
const MINUTES_MAX: i64 = 240;
const BODY_MAX: usize = 12_000;

fn fail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Step {
    pub command: String,
    #[serde(default)]
    pub why: String,
}

#[derive(Debug, Deserialize)]
pub struct ScopeRequest {
    pub title: String,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub minutes: Option<i64>,
}

/// The reviewed form of a request, or why it can't be offered for review.
pub(crate) fn check(req: &ScopeRequest) -> Result<(String, Vec<Step>, i64), String> {
    let title = req.title.trim();
    if title.is_empty() || title.chars().count() > TITLE_MAX {
        return Err(format!("title 不能为空，最多 {TITLE_MAX} 个字"));
    }
    if req.steps.is_empty() || req.steps.len() > STEPS_MAX {
        return Err(format!("steps 要有 1～{STEPS_MAX} 步"));
    }
    let mut steps: Vec<Step> = Vec::new();
    for (i, step) in req.steps.iter().enumerate() {
        let command = step.command.trim();
        if command.is_empty() || command.len() > COMMAND_MAX {
            return Err(format!(
                "第 {} 步的命令为空或超过 {COMMAND_MAX} 字节",
                i + 1
            ));
        }
        if command
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Err(format!("第 {} 步的命令里有控制字符", i + 1));
        }
        let why: String = step.why.trim().chars().take(WHY_MAX).collect();
        if steps.iter().any(|s| s.command == command) {
            continue;
        }
        steps.push(Step {
            command: command.to_owned(),
            why,
        });
    }
    let minutes = req.minutes.unwrap_or(MINUTES_DEFAULT).clamp(5, MINUTES_MAX);
    Ok((title.to_owned(), steps, minutes))
}

/// The card text: everything the user approves, spelled out.
pub(crate) fn card_body(steps: &[Step], minutes: i64) -> String {
    let mut out = format!(
        "有效期：批准后 {minutes} 分钟，到期自动失效；只对发起这张卡的这条对话有效，别的对话、别的工作区不受影响。\n\
         匹配：命令和下面某一步逐字相同（首尾空白除外）才自动放行，可以重复执行；改一个字、多一个参数、换一条命令，或改文件、调别的工具，仍会单独请你批准。\n\
         选「{DECLINE}」或打字回复都不会放行任何一步。\n"
    );
    for (i, step) in steps.iter().enumerate() {
        out.push('\n');
        if step.why.is_empty() {
            out.push_str(&format!("{}.\n", i + 1));
        } else {
            out.push_str(&format!("{}. {}\n", i + 1, step.why));
        }
        out.push_str(&format!("$ {}\n", step.command));
    }
    out.chars().take(BODY_MAX).collect()
}

fn caller(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(crate::bots::jobs::SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// An agent proposes a scope; it waits on a card until the user answers.
pub async fn request(
    State(st): State<Shared>,
    headers: HeaderMap,
    Json(req): Json<ScopeRequest>,
) -> Response {
    let Some(sid) = caller(&headers) else {
        return fail(StatusCode::BAD_REQUEST, "只有会话能申请核验范围");
    };
    let (title, steps, minutes) = match check(&req) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e),
    };
    let home = sqlx::query(
        "SELECT workspace_id, COALESCE(thread_id, id) AS thread FROM sessions WHERE id = ?1",
    )
    .bind(sid)
    .fetch_optional(st.db.pool())
    .await;
    let Ok(Some(home)) = home else {
        return fail(StatusCode::NOT_FOUND, "会话不存在");
    };
    let workspace: String = home.try_get("workspace_id").unwrap_or_default();
    let thread: String = home.try_get("thread").unwrap_or_default();

    // A newer proposal from the same thread replaces one still waiting.
    let stale: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, card_id, session_id FROM approval_scopes WHERE thread_id = ?1 AND status = 'pending'",
    )
    .bind(&thread)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    for (id, card, owner) in stale {
        let _ = sqlx::query("UPDATE approval_scopes SET status = 'revoked' WHERE id = ?1")
            .bind(&id)
            .execute(st.db.pool())
            .await;
        if let Some(card) = card {
            let _ = crate::inbox::withdraw_ask(&st, &owner, &card).await;
        }
    }

    let id = uuid::Uuid::now_v7().to_string();
    let body = card_body(&steps, minutes);
    let inserted = sqlx::query(
        "INSERT INTO approval_scopes (id, workspace_id, thread_id, session_id, title, steps, minutes, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(&id)
    .bind(&workspace)
    .bind(&thread)
    .bind(sid)
    .bind(&title)
    .bind(serde_json::to_string(&steps).unwrap_or_default())
    .bind(minutes)
    .bind(Utc::now().to_rfc3339())
    .execute(st.db.pool())
    .await;
    if let Err(e) = inserted {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let ask = blazar_core_types::api::Ask {
        question: format!("审阅核验范围：{title}（{} 步）", steps.len()),
        options: vec![APPROVE.to_owned(), DECLINE.to_owned()],
    };
    let card = match crate::api::post_ask(&st, sid, &ask, &body).await {
        Ok(card) => card,
        Err(e) => {
            let _ = sqlx::query("DELETE FROM approval_scopes WHERE id = ?1")
                .bind(&id)
                .execute(st.db.pool())
                .await;
            return fail(StatusCode::INTERNAL_SERVER_ERROR, e.message());
        }
    };
    // The inbox clips bodies for previews; a scope card must show every step.
    let _ = sqlx::query("UPDATE inbox SET body = ?2 WHERE id = ?1")
        .bind(&card)
        .bind(&body)
        .execute(st.db.pool())
        .await;
    let _ = sqlx::query("UPDATE approval_scopes SET card_id = ?2 WHERE id = ?1")
        .bind(&id)
        .bind(&card)
        .execute(st.db.pool())
        .await;
    Json(json!({
        "id": id,
        "card": card,
        "steps": steps.len(),
        "minutes": minutes,
        "hint": "等用户在卡片上审阅。批准前每一步照常单独请求批准；批准后只有和清单逐字相同的命令自动放行，清单外的照常弹卡。用户的回答会作为新消息出现在这条对话里。",
    }))
    .into_response()
}

/// The user answered a card. If it was a scope card, the answer decides the
/// scope: only the exact approve option turns it on.
pub async fn answered(st: &Shared, card: &str, text: &str) -> Option<bool> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT id, minutes FROM approval_scopes WHERE card_id = ?1 AND status = 'pending'",
    )
    .bind(card)
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten();
    let (id, minutes) = row?;
    let approve = text.trim() == APPROVE;
    let now = Utc::now();
    let r = if approve {
        sqlx::query(
            "UPDATE approval_scopes SET status = 'approved', approved_at = ?2, expires_at = ?3
             WHERE id = ?1 AND status = 'pending'",
        )
        .bind(&id)
        .bind(now.to_rfc3339())
        .bind((now + Duration::minutes(minutes)).to_rfc3339())
        .execute(st.db.pool())
        .await
    } else {
        sqlx::query(
            "UPDATE approval_scopes SET status = 'declined' WHERE id = ?1 AND status = 'pending'",
        )
        .bind(&id)
        .execute(st.db.pool())
        .await
    };
    r.ok().filter(|r| r.rows_affected() == 1).map(|_| approve)
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: String,
    pub title: String,
    pub step: usize,
}

/// Index of the step `request` runs, if it is a shell command identical to one.
#[must_use]
pub fn step_of(steps: &[Step], request: &Value) -> Option<usize> {
    let tool = request["tool_name"].as_str().unwrap_or_default();
    if tool.rsplit("__").next() != Some("Bash") {
        return None;
    }
    let command = request["input"]["command"].as_str()?.trim();
    steps.iter().position(|s| s.command == command)
}

/// The live scope of this session's thread that covers `request`, if any.
pub async fn find(st: &Shared, session: &str, request: &Value) -> Option<Hit> {
    let rows = sqlx::query(
        "SELECT a.id, a.title, a.steps FROM approval_scopes a
         JOIN sessions s ON s.id = ?1
         WHERE a.status = 'approved' AND a.expires_at > ?2
           AND a.thread_id = COALESCE(s.thread_id, s.id) AND a.workspace_id = s.workspace_id
         ORDER BY a.approved_at DESC",
    )
    .bind(session)
    .bind(Utc::now().to_rfc3339())
    .fetch_all(st.db.pool())
    .await
    .ok()?;
    for row in rows {
        let steps: Vec<Step> =
            serde_json::from_str(&row.try_get::<String, _>("steps").unwrap_or_default())
                .unwrap_or_default();
        if let Some(i) = step_of(&steps, request) {
            let id: String = row.try_get("id").unwrap_or_default();
            let _ = sqlx::query("UPDATE approval_scopes SET hits = hits + 1 WHERE id = ?1")
                .bind(&id)
                .execute(st.db.pool())
                .await;
            return Some(Hit {
                id,
                title: row.try_get("title").unwrap_or_default(),
                step: i + 1,
            });
        }
    }
    None
}

pub async fn list(State(st): State<Shared>) -> Response {
    let rows = sqlx::query(
        "SELECT id, workspace_id, thread_id, title, steps, minutes, status, hits, created_at, approved_at, expires_at
         FROM approval_scopes ORDER BY created_at DESC LIMIT 200",
    )
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    let now = Utc::now().to_rfc3339();
    Json(
        rows.iter()
            .map(|r| {
                let s = |k: &str| r.try_get::<Option<String>, _>(k).ok().flatten();
                let live = s("status").as_deref() == Some("approved")
                    && s("expires_at").is_some_and(|e| e > now);
                json!({
                    "id": s("id"), "workspace_id": s("workspace_id"), "thread_id": s("thread_id"),
                    "title": s("title"),
                    "steps": serde_json::from_str::<Value>(&s("steps").unwrap_or_default()).unwrap_or(Value::Null),
                    "minutes": r.try_get::<i64, _>("minutes").unwrap_or(0),
                    "status": s("status"), "live": live,
                    "hits": r.try_get::<i64, _>("hits").unwrap_or(0),
                    "created_at": s("created_at"), "approved_at": s("approved_at"), "expires_at": s("expires_at"),
                })
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// Turns a scope off at once. Sessions can't revoke on the user's behalf any
/// more than they can approve.
pub async fn revoke(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if caller(&headers).is_some() {
        return fail(StatusCode::FORBIDDEN, "核验范围只能由用户撤销");
    }
    let _ = sqlx::query(
        "UPDATE approval_scopes SET status = 'revoked' WHERE id = ?1 AND status IN ('pending', 'approved')",
    )
    .bind(&id)
    .execute(st.db.pool())
    .await;
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
#[path = "scopes_tests.rs"]
mod tests;
