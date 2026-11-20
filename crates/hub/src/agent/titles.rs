use std::process::Stdio;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use blazar_core_types::{SessionId, WorkspaceId};
use serde::Deserialize;

use crate::api::{ApiResult, Shared};
use crate::state::ServerEvent;

const MAX_CHARS: usize = 40;

const ERROR_MARKS: &[&str] = &[
    "not logged in",
    "please run /login",
    "api error",
    "invalid api key",
    "unauthorized",
    "authentication_error",
    "authentication failed",
    "rate limit",
    "usage limit",
    "未登录",
    "登录已失效",
];

#[must_use]
pub fn looks_like_error(text: &str) -> bool {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    ERROR_MARKS.iter().any(|m| first.contains(m))
}

const ECHO_CUES: &[&str] = &[
    "做什么",
    "标题",
    "摘要",
    "概括",
    "总结",
    "一句话",
    "一句",
    "建议",
    "如下",
    "是",
    "summary",
    "title",
];

const CHATTER: &[&str] = &[
    "起标题",
    "起个标题",
    "标签页标题",
    "标签标题",
    "标题任务",
    "只输出标题",
    "这段对话",
    "对话的语言",
    "用户用中文",
    "用户要的是",
    "用户的诉求",
    "我需要",
    "the user's message",
    "the user wants",
    "the user is asking",
    "this conversation",
    "i need to",
    "let me",
];

fn chatter(line: &str) -> bool {
    let low = line.to_lowercase();
    CHATTER.iter().any(|c| low.contains(c))
}

fn leaked(title: &str) -> bool {
    chatter(title) || title.contains("**") || strip_echo(title) != title
}

#[must_use]
pub fn strip_echo(line: &str) -> &str {
    let line = line.trim_start();
    let Some(i) = line.find(['：', ':']) else {
        return line;
    };
    let (head, rest) = line.split_at(i);
    let rest = rest.trim_start_matches(['：', ':']).trim_start();
    let head = head.trim_end().to_lowercase();
    let echoed = head.chars().count() <= 14 && ECHO_CUES.iter().any(|c| head.ends_with(c));
    if echoed && !rest.is_empty() {
        rest
    } else {
        line
    }
}

const OPENERS: [char; 7] = ['（', '(', '「', '『', '【', '《', '['];
const CLOSERS: [char; 7] = ['）', ')', '」', '』', '】', '》', ']'];
const BREAKS: &str = "。！？；，、,;!?: ：";

fn unmatched_opener(chars: &[char]) -> Option<usize> {
    let mut stack: Vec<usize> = Vec::new();
    for (i, c) in chars.iter().enumerate() {
        if OPENERS.contains(c) {
            stack.push(i);
        } else if CLOSERS.contains(c) {
            stack.pop();
        }
    }
    stack.first().copied()
}

#[must_use]
pub fn fit(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_owned();
    }
    let room = max.saturating_sub(1);
    let floor = room / 2;
    let at_break = |i: usize| {
        i > 0
            && i <= chars.len()
            && (BREAKS.contains(chars[i - 1])
                || chars
                    .get(i)
                    .is_some_and(|c| BREAKS.contains(*c) || OPENERS.contains(c)))
    };
    let mut cut = (floor..=room).rev().find(|&i| at_break(i)).unwrap_or(room);
    if cut == room {
        let mut back = room;
        while back > floor
            && chars[back - 1].is_ascii_alphanumeric()
            && chars.get(back).is_some_and(char::is_ascii_alphanumeric)
        {
            back -= 1;
        }
        if back > floor {
            cut = back;
        }
    }
    if let Some(open) = unmatched_opener(&chars[..cut]) {
        cut = open;
    }
    let mut out: String = chars[..cut].iter().collect();
    let trimmed = out
        .trim_end_matches(|c: char| BREAKS.contains(c) || OPENERS.contains(&c))
        .len();
    out.truncate(trimmed);
    out.push('…');
    out
}

fn polish(line: &str) -> &str {
    line.trim_start_matches(['-', '•'])
        .trim_matches(|c: char| c.is_whitespace() || "\"'“”「」『』《》。．.*_`#".contains(c))
}

fn usable(line: &str) -> bool {
    !line.is_empty() && !line.starts_with('/') && !looks_like_error(line) && !chatter(line)
}

fn clean(raw: &str) -> Option<String> {
    if looks_like_error(raw) {
        return None;
    }
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let marked = lines.iter().rev().filter_map(|l| {
        let rest = strip_echo(l);
        (rest.len() != l.len()).then_some(rest)
    });
    let line = marked
        .chain(lines.iter().map(|l| strip_echo(l)))
        .map(polish)
        .find(|l| usable(l))?;
    let chars: Vec<char> = line.chars().collect();
    let line = match unmatched_opener(&chars) {
        Some(i) if i > 0 => chars[..i].iter().collect::<String>().trim_end().to_owned(),
        _ => line.to_owned(),
    };
    Some(fit(&line, MAX_CHARS))
}

pub struct Brain {
    pub program: String,
    pub env: Vec<(String, String)>,
}

pub(crate) async fn brain(st: &Shared, session: Option<SessionId>) -> Option<Brain> {
    if st.services == crate::services::Services::Isolated {
        return None;
    }
    let (secret, endpoint) = summary_grant(st, session).await?;
    endpoint_brain(st, secret, &endpoint).await
}

pub(crate) async fn endpoint_brain(
    st: &Shared,
    secret: String,
    endpoint: &crate::accounts::Endpoint,
) -> Option<Brain> {
    let _ = (st, secret, endpoint);
    None
}

async fn summary_grant(
    st: &Shared,
    session: Option<SessionId>,
) -> Option<(String, crate::accounts::Endpoint)> {
    // Only third-party endpoints can be used for auxiliary calls on this machine.
    // Claude source sessions stay pinned to their own endpoint.
    let origin = if let Some(sid) = session {
        let (runtime, id, tag): (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT runtime_kind, account_id, claude_credential_tag FROM sessions_at_current_location WHERE id = ?",
        )
        .bind(sid.to_string())
        .fetch_optional(st.db.pool())
        .await
        .ok()??;
        if matches!(runtime.as_str(), "claude" | "claude_cli") {
            Some((id?, tag))
        } else {
            None
        }
    } else {
        None
    };
    let requested = origin.as_ref().map(|(id, _)| id.as_str());
    let c = crate::accounts::resolve(st, "claude", "local", requested, None, None, &[])
        .await
        .ok()??;
    let endpoint = c.endpoint?;
    if let Some((id, saved)) = origin
        && (id != c.id || saved.is_some())
    {
        return None;
    }
    Some((crate::proxy::secret(st, &c.id).await.ok()?, endpoint))
}

async fn opening(st: &Shared, sid: SessionId) -> Option<(String, String)> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT payload FROM events WHERE session_id = ?1 ORDER BY seq LIMIT 80",
    )
    .bind(sid.to_string())
    .fetch_all(st.db.pool())
    .await
    .ok()?;
    let mut user = None;
    let mut assistant = None;
    for p in rows {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&p) else {
            continue;
        };

        let text = v
            .pointer("/text")
            .and_then(|t| t.as_str())
            .map(|t| t.chars().take(1200).collect::<String>());
        match v.pointer("/type").and_then(|t| t.as_str()) {
            Some("user_message") if user.is_none() => user = text,
            Some("assistant_message" | "finished") if assistant.is_none() => assistant = text,
            _ => {}
        }
        if user.is_some() && assistant.is_some() {
            break;
        }
    }
    let user = user.filter(|u| !u.trim().is_empty() && !u.trim_start().starts_with('/'))?;
    Some((user, assistant.unwrap_or_default()))
}

async fn summarize(brain: &Brain, user: &str, assistant: &str) -> Option<String> {
    let prompt = format!(
        "给下面这段对话起一个标签页标题：用对话本身的语言，\
         不超过 12 个字或 6 个英文单词，说清楚在做什么。\
         \n\n用户：{user}\n\n助手：{assistant}\n\n\
         只回一行「标题：」加标题本身，不要分析、引号、句号或解释。"
    );
    clean(&ask_haiku(brain, &prompt, 45).await?)
}

pub(crate) async fn ask_haiku(brain: &Brain, prompt: &str, secs: u64) -> Option<String> {
    let program = brain.program.as_str();
    let dir = std::env::temp_dir();
    let mut child = tokio::process::Command::new(program)
        .args([
            "-p",
            "--model",
            "haiku",
            "--output-format",
            "text",
            "--tools",
            "",
            "--no-session-persistence",
        ])
        .env_remove("CLAUDE_CODE_USE_VERTEX")
        .env_remove("CLAUDE_CODE_USE_BEDROCK")
        .env_remove("CLAUDE_CODE_USE_FOUNDRY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .envs(brain.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;

    let mut stdin = child.stdin.take()?;
    let text = prompt.to_owned();
    tokio::spawn(async move {
        let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, text.as_bytes()).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut stdin).await;
    });
    let out = tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output()).await;
    let out = match out {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(target: "blazar::titles", "{program} 没跑起来：{e}");
            return None;
        }
        Err(_) => {
            tracing::warn!(target: "blazar::titles", "{program} {secs}s 内没答完，放弃");
            return None;
        }
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() || !out.status.success() {
        let err: String = String::from_utf8_lossy(&out.stderr)
            .chars()
            .take(300)
            .collect();
        tracing::warn!(
            target: "blazar::titles",
            "{program} 没有可用输出（{}）：{} {}",
            out.status,
            text.chars().take(120).collect::<String>(),
            err.trim()
        );
        return None;
    }
    if looks_like_error(&text) {
        tracing::warn!(target: "blazar::titles", "{program} 回了一条报错而不是内容：{}", text.chars().take(160).collect::<String>());
        return None;
    }
    Some(text)
}

async fn root_of(st: &Shared, sid: SessionId) -> Option<SessionId> {
    let root: String =
        sqlx::query_scalar("SELECT COALESCE(thread_id, id) FROM sessions WHERE id = ?1")
            .bind(sid.to_string())
            .fetch_optional(st.db.pool())
            .await
            .ok()??;
    root.parse().ok().map(SessionId)
}

pub async fn maybe_title(st: Shared, sid: SessionId, ws: WorkspaceId) {
    let Some(sid) = root_of(&st, sid).await else {
        return;
    };

    let existing: Option<Option<String>> =
        sqlx::query_scalar::<_, Option<String>>("SELECT title FROM sessions WHERE id = ?1")
            .bind(sid.to_string())
            .fetch_optional(st.db.pool())
            .await
            .ok()
            .flatten();
    match existing {
        None => return,
        Some(Some(ref t)) if !t.is_empty() => return,
        _ => {}
    }
    let Some((user, assistant)) = opening(&st, sid).await else {
        return;
    };
    let title = match brain(&st, Some(sid)).await {
        Some(brain) => summarize(&brain, &user, &assistant).await,
        None => {
            let origin: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT account_id, claude_credential_tag, claude_execution_node
                 FROM sessions_at_current_location WHERE id=?
                 AND runtime_kind IN ('claude','claude_cli') AND account_id IS NOT NULL",
            )
            .bind(sid.to_string())
            .fetch_optional(st.db.pool())
            .await
            .ok()
            .flatten();
            let Some((id, tag, node)) = origin else {
                return;
            };
            let Some(account) = crate::accounts::get(&st, &id).await else {
                return;
            };
            if account.provider != "claude" || account.kind != "token" {
                return;
            }
            if account.native_config_dir.is_some() || node.is_some() {
                let Some(current) = account.native_binding_tag() else {
                    return;
                };
                if tag.as_deref() != Some(&current) || node != account.egress_node {
                    return;
                }
            }
            clean(&user)
        }
    };
    if let Some(title) = title {
        set_title(&st, sid, ws, &title).await;
    }
}

pub async fn repair(st: Shared) {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, workspace_id, title FROM sessions WHERE title IS NOT NULL AND title <> ''",
    )
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default();
    for (id, ws, title) in rows.into_iter().filter(|(_, _, t)| leaked(t)) {
        let (Some(sid), Some(ws)) = (
            id.parse().ok().map(SessionId),
            ws.parse().ok().map(WorkspaceId),
        ) else {
            continue;
        };
        // Startup repairs only the stored label. A damaged label never causes a
        // historical conversation to be sent to a model just for opening Blazar.
        let fixed = clean(&title).filter(|text| !leaked(text));
        let changed = sqlx::query("UPDATE sessions SET title = ? WHERE id = ? AND title = ?")
            .bind(&fixed)
            .bind(&id)
            .bind(&title)
            .execute(st.db.pool())
            .await;
        if changed.is_ok_and(|r| r.rows_affected() > 0) {
            st.emit(ServerEvent::SessionTitled {
                workspace_id: ws,
                session_id: sid,
                title: fixed.unwrap_or_default(),
            });
        }
    }
}

async fn set_title(st: &Shared, sid: SessionId, ws: WorkspaceId, title: &str) {
    let _ = sqlx::query("UPDATE sessions SET title = ?2 WHERE id = ?1")
        .bind(sid.to_string())
        .bind(title)
        .execute(st.db.pool())
        .await;
    st.emit(ServerEvent::SessionTitled {
        workspace_id: ws,
        session_id: sid,
        title: title.to_owned(),
    });
}

#[derive(Deserialize)]
pub struct TitleBody {
    pub title: String,
}

pub async fn rename(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<TitleBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let sid = SessionId(id.parse()?);
    let sid = root_of(&st, sid).await.unwrap_or(sid);
    let Some(title) = clean(&b.title) else {
        return Ok(Json(
            serde_json::json!({ "ok": false, "reason": "标题不能为空" }),
        ));
    };
    let ws: Option<String> = sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id = ?1")
        .bind(sid.to_string())
        .fetch_optional(st.db.pool())
        .await?;
    let Some(ws) = ws.and_then(|w| w.parse().ok()).map(WorkspaceId) else {
        return Ok(Json(
            serde_json::json!({ "ok": false, "reason": "没有这个会话" }),
        ));
    };
    set_title(&st, sid, ws, &title).await;
    Ok(Json(serde_json::json!({ "ok": true, "title": title })))
}

#[cfg(test)]
mod tests {
    use blazar_core_types::{SessionId, WorkspaceId};

    #[cfg(unix)]
    #[tokio::test]
    async fn background_calls_leave_no_session_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let args = dir.path().join("args");
        let fake = dir.path().join("claude");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat > /dev/null\necho 修复登录\n",
                args.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let brain = super::Brain {
            program: fake.display().to_string(),
            env: Vec::new(),
        };
        assert_eq!(
            super::ask_haiku(&brain, "起个标题", 10).await.as_deref(),
            Some("修复登录")
        );
        let seen = std::fs::read_to_string(&args).unwrap();
        assert!(
            seen.lines().any(|a| a == "--no-session-persistence"),
            "{seen}"
        );
        assert!(seen.lines().any(|a| a == "-p"), "{seen}");
    }

    use super::*;

    #[tokio::test]
    async fn imported_only_sessions_get_local_titles_and_briefs_without_a_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Interactive,
        );
        let pool = st.db.pool();
        std::fs::write(
            tmp.path().join(crate::accounts::TOKEN_FILE),
            "sk-ant-oat01-old-fixture",
        )
        .unwrap();
        sqlx::query("UPDATE accounts SET auth_mode='token', egress_node='ama-0', status='unknown', config_dir=? WHERE id='claude-default'")
            .bind(tmp.path().to_str().unwrap()).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
        )
        .execute(pool)
        .await
        .unwrap();
        let ws = WorkspaceId::new();
        sqlx::query("INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES (?,'n','work','.','0')")
            .bind(ws.to_string()).execute(pool).await.unwrap();
        for tag in [None, Some("legacy-grant-tag")] {
            let sid = SessionId::new();
            sqlx::query("INSERT INTO sessions (id,workspace_id,runtime_kind,status,created_at,account_id,claude_credential_tag) VALUES (?,?,'claude','done','0','claude-default',?)")
                .bind(sid.to_string()).bind(ws.to_string()).bind(tag).execute(pool).await.unwrap();
            for (seq, kind, text) in [
                (1, "user_message", "整理编译结果"),
                (2, "assistant_message", "编译通过。"),
            ] {
                let payload = serde_json::json!({"type":kind,"text":text});
                sqlx::query("INSERT INTO events (session_id,seq,ts,payload) VALUES (?,?,'0',?)")
                    .bind(sid.to_string())
                    .bind(seq)
                    .bind(payload.to_string())
                    .execute(pool)
                    .await
                    .unwrap();
            }
            assert!(summary_grant(&st, Some(sid)).await.is_none());
            maybe_title(st.clone(), sid, ws).await;
            crate::brief::on_run_finished(st.clone(), sid, ws, "done").await;
            let (title, summary): (String, String) =
                sqlx::query_as("SELECT title,summary FROM sessions WHERE id=?")
                    .bind(sid.to_string())
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(title, "整理编译结果");
            assert!(!summary.is_empty());
        }
        assert!(summary_grant(&st, None).await.is_none());
        assert!(summary_grant(&st, Some(SessionId::new())).await.is_none());
        assert!(!tmp.path().join("proxy.key").exists());
    }

    #[test]
    fn clean_strips_noise_and_limits_length() {
        assert_eq!(
            clean("  “修复登录超时”。\n多余的解释").as_deref(),
            Some("修复登录超时")
        );
        assert_eq!(clean("\n\n").as_deref(), None);
        assert_eq!(clean("/context").as_deref(), None);
        assert_eq!(clean("Not logged in · Please run /login").as_deref(), None);
        assert!(looks_like_error("API Error: 401 unauthorized\n"));
        assert!(!looks_like_error("修复登录超时"));
        let long = "很".repeat(100);
        assert_eq!(clean(&long).unwrap().chars().count(), MAX_CHARS);
    }

    #[test]
    fn echoed_prompt_prefixes_are_dropped_before_storing() {
        assert_eq!(
            strip_echo("这段对话在做什么：在 lab-3.invalid 上为真机试验做准备"),
            "在 lab-3.invalid 上为真机试验做准备"
        );
        assert_eq!(strip_echo("标题: 修复登录超时"), "修复登录超时");
        assert_eq!(strip_echo("Summary: paginate users"), "paginate users");
        assert_eq!(strip_echo("标题改好了：测试通过"), "标题改好了：测试通过");
        assert_eq!(strip_echo("摘要："), "摘要：");
        assert_eq!(
            clean("这段对话在做什么：在 lab-3.invalid 上为真机试验做准备").as_deref(),
            Some("在 lab-3.invalid 上为真机试验做准备")
        );
    }

    #[test]
    fn model_chatter_never_becomes_a_title() {
        assert_eq!(
            clean("需要为这段对话起标题。用户用中文，我用中文起标题\n修复登录超时").as_deref(),
            Some("修复登录超时")
        );
        assert_eq!(
            clean("需要给这段对话起标题。用户用中文，所以标题用中文…"),
            None
        );
        assert_eq!(clean("Note: the user's message is a title…"), None);
        assert_eq!(
            clean("任务标题可以用这样一句：**中控台三段分工与展示站 null 修复**").as_deref(),
            Some("中控台三段分工与展示站 null 修复")
        );
        assert_eq!(
            clean("先看看对话讲了什么。\n标题：修复登录超时").as_deref(),
            Some("修复登录超时")
        );
        assert_eq!(
            clean("- **paginate users**").as_deref(),
            Some("paginate users")
        );
        assert_eq!(
            clean("这段对话在做什么：请求在 lab-3 上为真机试验做准备（方案丙，A/B/C").as_deref(),
            Some("请求在 lab-3 上为真机试验做准备")
        );
        assert_eq!(
            clean("修复登录（超时）").as_deref(),
            Some("修复登录（超时）")
        );
        for t in ["修复登录超时", "标题改好了：测试通过", "让用户用飞书派活"]
        {
            assert!(!leaked(t), "{t}");
        }
        for t in [
            "标签标题：Blazar 自迭代构建验证",
            "每个 agent 的提问卡要有选项（标签页标题任务）",
            "用户要的是给对话起标题，我只输出标题本身",
        ] {
            assert!(leaked(t), "{t}");
        }
    }

    #[tokio::test]
    async fn startup_repairs_or_clears_historical_titles_without_an_account_request() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Interactive,
        );
        let pool = st.db.pool();
        sqlx::query("INSERT INTO nodes (id, name, transport, status, created_at) VALUES ('n0', 'local', 'local', 'online', '0')")
            .execute(pool)
            .await
            .unwrap();
        let ws = WorkspaceId::new();
        sqlx::query("INSERT INTO workspaces (id, node_id, name, path, activity, created_at) VALUES (?1, 'n0', 'repo', '/home/me/repo', 'idle', '0')")
            .bind(ws.to_string())
            .execute(pool)
            .await
            .unwrap();
        let titles = [
            "标签标题：Blazar 自迭代构建验证",
            "需要为这段对话起标题。用户用中文，我用中文起标题…",
            "修复登录超时",
        ];
        let mut ids = Vec::new();
        for (i, t) in titles.iter().enumerate() {
            let sid = SessionId::new();
            sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, status, created_at, title) VALUES (?1, ?2, 'claude', 'done', ?3, ?4)")
                .bind(sid.to_string())
                .bind(ws.to_string())
                .bind(i.to_string())
                .bind(t)
                .execute(pool)
                .await
                .unwrap();
            ids.push(sid);
        }
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-0',status='unknown',config_dir=? WHERE id='claude-default'")
            .bind(tmp.path().join("missing-fixture-token").to_str().unwrap()).execute(pool).await.unwrap();
        sqlx::query("UPDATE sessions SET account_id='claude-default',claude_credential_tag='fixture' WHERE id=?")
            .bind(ids[1].to_string()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES(?,1,'0',?)")
            .bind(ids[1].to_string())
            .bind(r#"{"type":"user_message","text":"fixture private history"}"#)
            .execute(pool)
            .await
            .unwrap();
        repair(st.clone()).await;
        assert!(!tmp.path().join("proxy.key").exists());
        let mut now = Vec::new();
        for sid in &ids {
            let t: Option<String> = sqlx::query_scalar("SELECT title FROM sessions WHERE id = ?1")
                .bind(sid.to_string())
                .fetch_one(pool)
                .await
                .unwrap();
            now.push(t);
        }
        assert_eq!(
            now,
            [
                Some("Blazar 自迭代构建验证".to_owned()),
                None,
                Some("修复登录超时".to_owned()),
            ]
        );
    }

    #[test]
    fn long_titles_end_on_a_whole_word_with_brackets_paired() {
        let text = "在 lab-3.invalid 上为真机试验做准备（方案丙，A/B/C 三组对照）再汇总结果";
        assert_eq!(fit(text, 100), text);
        let cut = fit(text, 30);
        assert_eq!(cut, "在 lab-3.invalid 上为真机试验做准备…");
        assert!(fit(text, 40).chars().count() <= 40);
        assert_eq!(
            fit("请求在 lab-3.invalid 上跑 benchmark-suite 然后汇总", 24),
            "请求在 lab-3.invalid 上跑…"
        );
        assert_eq!(
            fit("改好了分页，测试通过，没有推送", 12),
            "改好了分页，测试通过…"
        );
        let cjk = "很".repeat(100);
        assert_eq!(fit(&cjk, MAX_CHARS).chars().count(), MAX_CHARS);
        for s in [fit(text, 30), fit(text, 36), fit(text, 44)] {
            assert_eq!(
                s.chars().filter(|c| OPENERS.contains(c)).count(),
                s.chars().filter(|c| CLOSERS.contains(c)).count(),
                "{s}"
            );
        }
    }
}
