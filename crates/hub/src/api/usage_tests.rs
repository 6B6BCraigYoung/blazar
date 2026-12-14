//! Queries that used to scan `events.payload` with `LIKE '%…%'` now read the
//! indexed `type` column or `session_usage`. Each test runs the old query (and
//! the Rust that post-processed it) next to the new one on events written
//! through the real write path, and expects the same answer.

use blazar_core_types::{
    ApprovalDecision, ApprovalId, EntryKind, NormalizedEntry, Outcome, ProviderSessionId,
    SessionId, TokenUsage, ToolId, WorkspaceId,
};
use serde_json::Value;
use sqlx::SqlitePool;

use super::*;

const NOW: &str = "2026-12-10T10:00:00+00:00";
const OLD: &str = "2026-01-01T10:00:00+00:00";

async fn state() -> Shared {
    AppState::with_services(
        blazar_db::Db::open_in_memory().await.unwrap(),
        "local".into(),
        None,
        crate::mesh::MeshCtx::new(None, std::env::temp_dir().join("blazar-usage-tests")),
        crate::services::Services::Isolated,
    )
}

struct Run {
    sid: SessionId,
    ws: WorkspaceId,
    seq: u64,
}

impl Run {
    async fn push(&mut self, st: &Shared, kind: EntryKind) {
        self.seq += 1;
        let entry = NormalizedEntry {
            seq: self.seq,
            ts: chrono::DateTime::parse_from_rfc3339("2026-12-10T10:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc)
                + chrono::Duration::seconds(i64::try_from(self.seq).unwrap() * 3700),
            parent_tool_use_id: None,
            kind,
        };
        st.db.append_event(self.sid, self.ws, &entry).await.unwrap();
    }
}

async fn workspace(st: &Shared, node: &str, name: &str) -> WorkspaceId {
    let ws = WorkspaceId::new();
    sqlx::query(
        "INSERT OR IGNORE INTO nodes (id, name, transport, status, created_at) VALUES (?1, ?1, 'local', 'online', '0')",
    )
    .bind(node)
    .execute(st.db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES (?1, ?2, ?3, '/r/' || ?3, '0')",
    )
    .bind(ws.to_string())
    .bind(node)
    .bind(name)
    .execute(st.db.pool())
    .await
    .unwrap();
    ws
}

#[allow(clippy::too_many_arguments)]
async fn session(
    st: &Shared,
    ws: WorkspaceId,
    runtime: &str,
    profile: Option<&str>,
    node: Option<&str>,
    thread: Option<SessionId>,
    created: &str,
) -> Run {
    let sid = SessionId::new();
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, thread_id, runtime_kind, agent_profile, node, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'done', ?7)",
    )
    .bind(sid.to_string())
    .bind(ws.to_string())
    .bind(thread.map(|t| t.to_string()))
    .bind(runtime)
    .bind(profile)
    .bind(node)
    .bind(created)
    .execute(st.db.pool())
    .await
    .unwrap();
    Run { sid, ws, seq: 0 }
}

fn tokens(input: u64, output: u64, cache_read: u64, cost: Option<f64>) -> EntryKind {
    EntryKind::TokenUsage(TokenUsage {
        input,
        output,
        cache_read,
        cache_creation: input / 3,
        cost_usd: cost,
        context: cost.map(|_| 120_000),
        window: cost.map(|_| 200_000),
    })
}

fn say(text: &str) -> EntryKind {
    EntryKind::AssistantMessage { text: text.into() }
}

fn ask(text: &str) -> EntryKind {
    EntryKind::UserMessage { text: text.into() }
}

/// A turn the way the runtimes write it: start, prompt, work, usage, outcome.
async fn turn(st: &Shared, run: &mut Run, prompt: &str, usages: &[EntryKind], ok: bool) {
    run.push(
        st,
        EntryKind::SessionStarted {
            provider_session_id: ProviderSessionId(format!("p-{}", run.sid)),
            model: Some("opus".into()),
            cwd: Some("/r".into()),
            permission_mode: Some("default".into()),
            output_style: None,
            fast_mode: None,
            fast_mode_reason: None,
            mcp_servers: Vec::new(),
        },
    )
    .await;
    run.push(st, ask(prompt)).await;
    run.push(
        st,
        EntryKind::Thinking {
            text: "planning".into(),
        },
    )
    .await;
    run.push(
        st,
        EntryKind::ToolUse {
            id: ToolId(format!("t{}", run.seq)),
            name: "Bash".into(),
            input: serde_json::json!({"command": "cargo test"}),
        },
    )
    .await;
    run.push(
        st,
        EntryKind::ToolResult {
            id: ToolId(format!("t{}", run.seq - 1)),
            ok: true,
            content: "test result: ok".into(),
            structured: None,
            images: Vec::new(),
        },
    )
    .await;
    run.push(
        st,
        EntryKind::Progress {
            message_id: "m".into(),
            output_tokens: 42,
        },
    )
    .await;
    for u in usages {
        run.push(st, u.clone()).await;
    }
    run.push(st, say(&format!("done: {prompt}"))).await;
    let outcome = if ok {
        Outcome::Success {
            text: Some(format!("result of {prompt}")),
            usage: Some(TokenUsage {
                input: 999,
                output: 999,
                cost_usd: Some(9.99),
                ..TokenUsage::default()
            }),
            denied: Vec::new(),
            denials: Vec::new(),
        }
    } else {
        Outcome::Failed {
            message: "agent exited with code 1".into(),
        }
    };
    run.push(st, EntryKind::Finished(outcome)).await;
}

/// Several nodes, workspaces, runtimes, profiles and threads; token_usage in
/// every shape the runtimes produce (with and without cost / cache / context),
/// plus `finished` carrying its own nested usage that must not be counted.
async fn seed(st: &Shared) -> Vec<SessionId> {
    let w1 = workspace(st, "local", "app").await;
    let w2 = workspace(st, "mini", "lib").await;
    let mut a = session(st, w1, "claude", Some("ag1"), None, None, NOW).await;
    turn(
        st,
        &mut a,
        "fix login",
        &[
            tokens(1200, 300, 800, Some(0.0123)),
            tokens(50, 7, 0, Some(0.25)),
        ],
        true,
    )
    .await;
    let mut b = session(st, w1, "claude", Some("ag1"), None, Some(a.sid), NOW).await;
    turn(
        st,
        &mut b,
        "and the tests",
        &[tokens(10, 2, 1, Some(1.0))],
        false,
    )
    .await;
    let mut c = session(st, w1, "codex", Some("ag2"), Some("local"), None, NOW).await;
    turn(
        st,
        &mut c,
        "codex work",
        &[tokens(70, 30, 40, None), tokens(5, 5, 0, None)],
        true,
    )
    .await;
    let mut d = session(st, w2, "droid", Some("ag1"), Some("mini"), None, NOW).await;
    turn(st, &mut d, "remote", &[tokens(3, 4, 5, Some(0.5))], true).await;
    let mut e = session(st, w2, "claude", Some("ag1"), None, None, OLD).await;
    turn(
        st,
        &mut e,
        "old run",
        &[tokens(100, 100, 100, Some(2.0))],
        true,
    )
    .await;
    // No usage at all.
    let mut f = session(st, w1, "claude", Some("ag2"), None, None, NOW).await;
    turn(st, &mut f, "quiet", &[], true).await;
    // Events of other kinds the runtimes write.
    f.push(
        st,
        EntryKind::ApprovalResolved {
            id: ApprovalId::from_provider("req-1"),
            decision: ApprovalDecision::Allow,
        },
    )
    .await;
    f.push(
        st,
        EntryKind::InputConsumed {
            text: "next".into(),
        },
    )
    .await;
    f.push(
        st,
        EntryKind::Error {
            message: "boom".into(),
        },
    )
    .await;
    vec![a.sid, b.sid, c.sid, d.sid, e.sid, f.sid]
}

async fn sessions(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM sessions ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The `/api/usage` handler before 0072.
async fn old_usage(pool: &SqlitePool) -> Value {
    let rows = sqlx::query(
        "SELECT e.payload, s.runtime_kind, n.name AS node, w.name AS workspace, w.id AS ws_id
         FROM events e
         JOIN sessions s ON s.id = e.session_id
         JOIN workspaces w ON w.id = s.workspace_id
         JOIN nodes n ON n.id = w.node_id
         WHERE e.payload LIKE '%token_usage%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    #[derive(Default, Clone)]
    struct Agg {
        input: u64,
        output: u64,
        cache_read: u64,
        cost: f64,
        calls: u64,
    }
    let mut total = Agg::default();
    let mut by_agent: std::collections::BTreeMap<String, Agg> = Default::default();
    let mut by_node: std::collections::BTreeMap<String, Agg> = Default::default();
    let mut by_ws: std::collections::BTreeMap<String, (String, Agg)> = Default::default();
    for r in &rows {
        let payload: String = r.try_get("payload").unwrap_or_default();
        let Ok(v) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("token_usage") {
            continue;
        }
        let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        let cost = v.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        let add = |a: &mut Agg| {
            a.input += n("input");
            a.output += n("output");
            a.cache_read += n("cache_read");
            a.cost += cost;
            a.calls += 1;
        };
        add(&mut total);
        add(by_agent
            .entry(r.try_get("runtime_kind").unwrap())
            .or_default());
        add(by_node.entry(r.try_get("node").unwrap()).or_default());
        let ws_name = blazar_core_types::api::workspace_label(
            &r.try_get::<String, _>("workspace").unwrap(),
            &r.try_get::<String, _>("node").unwrap(),
        );
        add(&mut by_ws
            .entry(r.try_get("ws_id").unwrap())
            .or_insert((ws_name, Agg::default()))
            .1);
    }
    let dump = |a: &Agg| {
        serde_json::json!({
            "input": a.input, "output": a.output, "cache_read": a.cache_read,
            "cost_usd": a.cost, "calls": a.calls,
        })
    };
    serde_json::json!({
        "total": dump(&total),
        "by_agent": by_agent.iter().map(|(k, v)| (k.clone(), dump(v))).collect::<serde_json::Map<_, _>>(),
        "by_node": by_node.iter().map(|(k, v)| (k.clone(), dump(v))).collect::<serde_json::Map<_, _>>(),
        "by_workspace": by_ws.values()
            .map(|(name, a)| serde_json::json!({ "workspace": name, "usage": dump(a) }))
            .collect::<Vec<_>>(),
    })
}

/// Equal JSON, with floats compared to summation-order rounding.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_f64() || y.is_f64() => {
            (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() < 1e-9
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same(v, w))
        }
        _ => a == b,
    }
}

#[tokio::test]
async fn usage_totals_match_the_payload_scan() {
    let st = state().await;
    seed(&st).await;
    let before = old_usage(st.db.pool()).await;
    let Ok(Json(after)) = usage(State(st.clone())).await else {
        panic!("usage failed")
    };
    assert!(same(&before, &after), "{before}\n{after}");
    assert_eq!(after["total"]["calls"], 7);
    assert_eq!(after["total"]["input"], 1200 + 50 + 10 + 70 + 5 + 3 + 100);
}

#[tokio::test]
async fn per_session_and_per_thread_lookups_match() {
    let st = state().await;
    seed(&st).await;
    let pool = st.db.pool();
    for sid in sessions(pool).await {
        // usage.rs: the thread's opening message.
        let q = |filter: &str| {
            format!(
                "SELECT e.payload FROM events e WHERE e.session_id = ?1 AND {filter} ORDER BY e.seq LIMIT 1"
            )
        };
        let old: Option<String> = sqlx::query_scalar(&q("e.payload LIKE '%user_message%'"))
            .bind(&sid)
            .fetch_optional(pool)
            .await
            .unwrap();
        let new: Option<String> = sqlx::query_scalar(&q("e.type = 'user_message'"))
            .bind(&sid)
            .fetch_optional(pool)
            .await
            .unwrap();
        assert_eq!(old, new);
        assert!(new.is_some());

        // tasks.rs: the run's last token_usage.
        let q = |filter: &str| {
            format!(
                "SELECT e.payload FROM events e WHERE e.session_id = ?1 AND {filter} ORDER BY e.seq DESC LIMIT 1"
            )
        };
        let old: Option<String> = sqlx::query_scalar(&q("e.payload LIKE '%token_usage%'"))
            .bind(&sid)
            .fetch_optional(pool)
            .await
            .unwrap();
        let new: Option<String> = sqlx::query_scalar(&q("e.type = 'token_usage'"))
            .bind(&sid)
            .fetch_optional(pool)
            .await
            .unwrap();
        assert_eq!(old, new);

        // tasks.rs: the reply posted as a comment when a run finishes.
        let q = |filter: &str| {
            format!(
                "SELECT payload FROM events WHERE session_id = ?1 AND {filter} ORDER BY seq DESC LIMIT 6"
            )
        };
        let old: Vec<String> = sqlx::query_scalar(&q(
            "(payload LIKE '%assistant_message%' OR payload LIKE '%\"finished\"%')",
        ))
        .bind(&sid)
        .fetch_all(pool)
        .await
        .unwrap();
        let new: Vec<String> = sqlx::query_scalar(&q("type IN ('assistant_message', 'finished')"))
            .bind(&sid)
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(old, new);
        assert_eq!(new.len(), 2);
    }
}

#[tokio::test]
async fn cost_rollups_match() {
    let st = state().await;
    seed(&st).await;
    let pool = st.db.pool();
    let since = "2026-06-01T00:00:00+00:00";

    // agents.rs: an agent's cost since a date.
    for profile in ["ag1", "ag2", "none"] {
        let old: f64 = sqlx::query_scalar::<_, String>(
            "SELECT e.payload FROM events e JOIN sessions s ON s.id = e.session_id
             WHERE s.agent_profile = ?1 AND s.created_at >= ?2 AND e.payload LIKE '%token_usage%'",
        )
        .bind(profile)
        .bind(since)
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .filter_map(|p| serde_json::from_str::<Value>(p).ok())
        .filter_map(|v| v.get("cost_usd").and_then(Value::as_f64))
        .fold(0.0, |total, cost| total + cost);
        let new: f64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(u.cost_usd), 0.0) FROM session_usage u JOIN sessions s ON s.id = u.session_id
             WHERE s.agent_profile = ?1 AND s.created_at >= ?2",
        )
        .bind(profile)
        .bind(since)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!((old - new).abs() < 1e-9, "{profile}: {old} vs {new}");
    }

    // hooks.rs: local cost per runtime.
    let rows = sqlx::query(
        "SELECT s.runtime_kind AS kind, e.payload AS payload
         FROM sessions s LEFT JOIN events e
           ON e.session_id = s.id AND e.payload LIKE '%token_usage%'
         WHERE COALESCE(s.node, 'local') = 'local' AND s.created_at >= ?1",
    )
    .bind(since)
    .fetch_all(pool)
    .await
    .unwrap();
    let mut old: std::collections::HashMap<String, f64> = Default::default();
    for r in &rows {
        let kind: String = r.try_get("kind").unwrap();
        let payload: Option<String> = r.try_get("payload").unwrap();
        if let Some(v) = payload.and_then(|p| serde_json::from_str::<Value>(&p).ok()) {
            *old.entry(kind).or_default() +=
                v.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        }
    }
    let new: std::collections::HashMap<String, f64> = sqlx::query_as(
        "SELECT s.runtime_kind, SUM(u.cost_usd)
         FROM sessions s JOIN session_usage u ON u.session_id = s.id
         WHERE COALESCE(s.node, 'local') = 'local' AND s.created_at >= ?1
         GROUP BY s.runtime_kind",
    )
    .bind(since)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(old.len(), new.len());
    for (k, v) in &old {
        assert!((v - new[k]).abs() < 1e-9, "{k}: {v} vs {}", new[k]);
    }
    assert!((new["claude"] - (0.0123 + 0.25 + 1.0)).abs() < 1e-9);
    assert!(new["codex"].abs() < 1e-12);

    // analytics.rs: the per-runner cost on the board.
    let board = |cost: &str| {
        format!(
            "SELECT s.runtime_kind, COALESCE(SUM({cost}), 0.0) FROM sessions s
             WHERE s.created_at >= ?1 GROUP BY s.runtime_kind ORDER BY s.runtime_kind"
        )
    };
    let old: Vec<(String, f64)> = sqlx::query_as(&board(
        "(SELECT SUM(json_extract(e.payload, '$.cost_usd')) FROM events e
          WHERE e.session_id = s.id AND e.payload LIKE '{\"type\":\"token_usage\"%')",
    ))
    .bind(since)
    .fetch_all(pool)
    .await
    .unwrap();
    let new: Vec<(String, f64)> = sqlx::query_as(&board(
        "(SELECT u.cost_usd FROM session_usage u WHERE u.session_id = s.id)",
    ))
    .bind(since)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(old.len(), new.len());
    for ((k1, v1), (k2, v2)) in old.iter().zip(&new) {
        assert_eq!(k1, k2);
        assert!((v1 - v2).abs() < 1e-9);
    }
}

/// Every `payload LIKE '{"type":"x"%'` became `type = 'x'`: on what the write
/// path stores they select exactly the same rows, for every kind.
#[tokio::test]
async fn type_column_selects_what_the_prefix_did() {
    let st = state().await;
    seed(&st).await;
    let pool = st.db.pool();
    let kinds: Vec<String> = sqlx::query_scalar("SELECT DISTINCT type FROM events ORDER BY 1")
        .fetch_all(pool)
        .await
        .unwrap();
    assert!(kinds.len() >= 12, "{kinds:?}");
    for kind in &kinds {
        let keys = |filter: &str| {
            let sql =
                format!("SELECT session_id || ':' || seq FROM events WHERE {filter} ORDER BY 1");
            async move {
                sqlx::query_scalar::<_, String>(&sql)
                    .bind(kind)
                    .fetch_all(pool)
                    .await
                    .unwrap()
            }
        };
        let old = keys("payload LIKE '{\"type\":\"' || ?1 || '\"%'").await;
        let new = keys("type = ?1").await;
        assert_eq!(old, new, "{kind}");
    }
    let untyped: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE type IS NULL")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(untyped, 0);
}

/// The one intended difference: text that merely mentions an event kind (a
/// grep of this repo, a reply quoting a payload) no longer passes for one.
#[tokio::test]
async fn text_mentioning_a_kind_is_not_that_kind() {
    let st = state().await;
    let ws = workspace(&st, "local", "app").await;
    let mut run = session(&st, ws, "claude", Some("ag1"), None, None, NOW).await;
    run.push(
        &st,
        say("the \"finished\" event follows token_usage and user_message"),
    )
    .await;
    run.push(&st, tokens(1, 2, 3, Some(0.5))).await;
    let Ok(Json(after)) = usage(State(st.clone())).await else {
        panic!("usage failed")
    };
    assert_eq!(after["total"]["calls"], 1);
    let first: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM events WHERE session_id = ?1 AND type = 'user_message' ORDER BY seq LIMIT 1",
    )
    .bind(run.sid.to_string())
    .fetch_optional(st.db.pool())
    .await
    .unwrap();
    assert_eq!(first, None);
}

#[tokio::test]
async fn rejected_replays_and_malformed_payloads_leave_totals_alone() {
    let st = state().await;
    let ws = workspace(&st, "local", "app").await;
    let mut run = session(&st, ws, "claude", None, None, None, NOW).await;
    run.push(&st, tokens(10, 1, 0, Some(0.1))).await;
    // The same seq again (a replay) is ignored by ON CONFLICT DO NOTHING.
    run.seq -= 1;
    run.push(&st, tokens(10, 1, 0, Some(0.1))).await;
    sqlx::query("INSERT INTO events (session_id, seq, ts, payload) VALUES (?1, 99, '0', 'not json token_usage')")
        .bind(run.sid.to_string())
        .execute(st.db.pool())
        .await
        .unwrap();
    let row: (i64, i64, f64) =
        sqlx::query_as("SELECT calls, input, cost_usd FROM session_usage WHERE session_id = ?1")
            .bind(run.sid.to_string())
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    assert_eq!((row.0, row.1), (1, 10));
    assert!((row.2 - 0.1).abs() < 1e-12);
    let before = old_usage(st.db.pool()).await;
    let Ok(Json(after)) = usage(State(st.clone())).await else {
        panic!("usage failed")
    };
    assert!(same(&before, &after), "{before}\n{after}");
}
