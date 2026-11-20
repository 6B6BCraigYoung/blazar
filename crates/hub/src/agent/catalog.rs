use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::Shared;

const TTL: Duration = Duration::from_secs(600);

static CACHE: Mutex<Option<(String, Instant, Value)>> = Mutex::new(None);

fn pick(resp: &Value) -> Value {
    let list = |k: &str| resp.get(k).cloned().unwrap_or(json!([]));
    json!({
        "commands": list("commands"),
        "models": list("models"),
        "agents": list("agents"),
        "output_styles": list("available_output_styles"),
        "output_style": resp.get("output_style").cloned().unwrap_or(Value::Null),
    })
}

async fn fetch(brain: &super::titles::Brain) -> anyhow::Result<Value> {
    let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, Into::into);
    let mut child = tokio::process::Command::new(&brain.program)
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--no-session-persistence",
        ])
        .env_remove("CLAUDE_CODE_USE_VERTEX")
        .env_remove("CLAUDE_CODE_USE_BEDROCK")
        .env_remove("CLAUDE_CODE_USE_FOUNDRY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .envs(brain.env.iter().map(|(k, v)| (k, v)))
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("无法写入 claude"))?;
    let req = json!({ "type": "control_request", "request_id": "blazar-init", "request": { "subtype": "initialize" } });
    stdin.write_all(format!("{req}\n").as_bytes()).await?;
    stdin.flush().await?;
    let mut lines = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("无法读取 claude"))?,
    )
    .lines();

    async fn answer(
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        id: &str,
    ) -> anyhow::Result<Value> {
        while let Some(line) = lines.next_line().await? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) == Some("control_response") {
                let r = v.get("response").cloned().unwrap_or(Value::Null);
                if r.get("request_id").and_then(Value::as_str) != Some(id) {
                    continue;
                }
                return Ok(r.get("response").cloned().unwrap_or(r));
            }
        }
        anyhow::bail!("claude 没有应答")
    }
    let resp = tokio::time::timeout(Duration::from_secs(20), answer(&mut lines, "blazar-init"))
        .await
        .map_err(|_| anyhow::anyhow!("20 秒内没拿到 claude 的能力清单"))??;
    let mut out = pick(&resp);

    let started = Instant::now();
    let mut mcp = Vec::new();
    for i in 0.. {
        let id = format!("blazar-mcp-{i}");
        let req = json!({ "type": "control_request", "request_id": id, "request": { "subtype": "mcp_status" } });
        if stdin
            .write_all(format!("{req}\n").as_bytes())
            .await
            .is_err()
            || stdin.flush().await.is_err()
        {
            break;
        }
        let Ok(Ok(r)) = tokio::time::timeout(Duration::from_secs(5), answer(&mut lines, &id)).await
        else {
            break;
        };
        mcp = blazar_core_types::McpServerStatus::list_from(r.get("mcpServers"));
        if !mcp.iter().any(|m| m.status == "pending") || started.elapsed() > Duration::from_secs(8)
        {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    out["mcp_servers"] = serde_json::to_value(&mcp).unwrap_or_else(|_| json!([]));
    drop(stdin);
    let _ = child.kill().await;
    Ok(out)
}

pub async fn claude(st: &Shared, refresh: bool) -> Option<Value> {
    catalog_for(st, refresh, None, None, None).await
}

async fn catalog_for(
    st: &Shared,
    refresh: bool,
    account: Option<&str>,
    workspace: Option<&str>,
    thread: Option<&str>,
) -> Option<Value> {
    let workspace = workspace.filter(|id| !id.trim().is_empty());
    let unscoped = workspace.is_none()
        && account.is_none_or(|id| matches!(id.trim(), "" | "auto" | "default"));
    // A background warmup or global model list must not choose a subscription
    // on the user's behalf, including one still awaiting native enrollment.
    if unscoped && crate::accounts::has_ama_accounts(st).await {
        return None;
    }
    let prior = match workspace {
        Some(ws) => {
            if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?)")
                .bind(ws)
                .fetch_one(st.db.pool())
                .await
                .ok()?
            {
                return None;
            }
            super::model_list::prior_account(st, ws, thread)
                .await
                .ok()?
        }
        None => None,
    };
    let chosen =
        crate::accounts::resolve(st, "claude", "local", account, prior.as_deref(), None, &[])
            .await
            .ok()??;
    // The account may have been imported between the registry check and resolve.
    if unscoped && chosen.endpoint.is_none() {
        return None;
    }
    if let Some((node, tag)) = chosen.native {
        // Only report capabilities observed in this workspace under this exact identity.
        let raw: String = sqlx::query_scalar(
            "SELECT e.payload FROM sessions_at_current_location s JOIN events e ON e.session_id=s.id
             WHERE s.workspace_id=? AND s.account_id=? AND s.claude_credential_tag=? AND s.claude_execution_node=?
               AND (? IS NULL OR COALESCE(s.thread_id,s.id)=?)
               AND json_extract(e.payload,'$.type')='session_started'
             ORDER BY s.created_at DESC,e.seq DESC LIMIT 1",
        )
        .bind(workspace?)
        .bind(&chosen.id)
        .bind(tag)
        .bind(node)
        .bind(thread)
        .bind(thread)
        .fetch_optional(st.db.pool())
        .await
        .ok()??;
        let blazar_core_types::EntryKind::SessionStarted {
            output_style,
            mcp_servers,
            ..
        } = serde_json::from_str(&raw).ok()?
        else {
            return None;
        };
        return Some(
            json!({"commands": [], "models": [], "agents": [], "output_styles": [],
            "output_style":output_style,"mcp_servers":mcp_servers,"source":"session"}),
        );
    }
    // This GET is also issued by workspace navigation and slash completion. Only
    // the registered native session above can supply a subscription catalog.
    if chosen.endpoint.is_none() || st.services == crate::services::Services::Isolated {
        return None;
    }
    let grant = crate::proxy::secret(st, &chosen.id).await.ok()?;
    let tag = crate::proxy::session_credential_tag(&grant);
    if !refresh
        && let Ok(g) = CACHE.lock()
        && let Some((cached_tag, at, v)) = g.as_ref()
        && cached_tag == &tag
        && at.elapsed() < TTL
    {
        return Some(v.clone());
    }
    let brain = super::titles::endpoint_brain(st, grant, chosen.endpoint.as_ref()?).await?;
    match fetch(&brain).await {
        Ok(v) => {
            if let Ok(mut g) = CACHE.lock() {
                *g = Some((tag, Instant::now(), v.clone()));
            }
            Some(v)
        }
        Err(e) => {
            tracing::warn!(target: "blazar::catalog", "取 claude 能力清单失败: {e:#}");
            None
        }
    }
}

#[derive(Deserialize)]
pub struct CatalogQuery {
    #[serde(default)]
    refresh: bool,
    account: Option<String>,
    profile: Option<String>,
    workspace: Option<String>,
    thread: Option<String>,
}

pub async fn claude_catalog(
    State(st): State<Shared>,
    Query(q): Query<CatalogQuery>,
) -> Json<Value> {
    let mut account = q.account;
    if account.is_none()
        && let Some(profile) = q.profile
    {
        let Some(p) = crate::agents::get(&st, &profile).await else {
            return Json(unavailable());
        };
        account = p.account;
    }
    Json(
        catalog_for(
            &st,
            q.refresh,
            account.as_deref(),
            q.workspace.as_deref(),
            q.thread.as_deref(),
        )
        .await
        .unwrap_or_else(unavailable),
    )
}

fn unavailable() -> Value {
    json!({ "commands": [], "models": [], "agents": [], "output_styles": [], "mcp_servers": [], "unavailable": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn global_warmup_never_opens_the_proxy_for_an_imported_subscription() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open(tmp.path().join("fixture.db"))
                .await
                .unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Interactive,
        );
        // No token file exists: even a regression cannot start a real CLI or
        // contact an account. The private proxy key records any attempted grant.
        let config = tmp.path().join("fixture-account");
        std::fs::create_dir(&config).unwrap();
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-0',status='unknown',config_dir=? WHERE id='claude-default'")
            .bind(config.to_str().unwrap()).execute(st.db.pool()).await.unwrap();
        assert!(
            !crate::accounts::get(&st, "claude-default")
                .await
                .unwrap()
                .usable()
        );
        assert!(claude(&st, false).await.is_none());
        for account in [None, Some(""), Some("auto"), Some("default")] {
            assert!(
                catalog_for(&st, true, account, Some(" "), None)
                    .await
                    .is_none()
            );
        }
        assert!(
            catalog_for(&st, false, None, Some("missing-workspace"), None)
                .await
                .is_none()
        );
        assert!(!tmp.path().join("proxy.key").exists());
        assert!(
            catalog_for(&st, true, Some("claude-default"), None, None)
                .await
                .is_none()
        );
        let db = st.db.pool();
        sqlx::query(
            "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
        )
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES ('w','n','fixture','.','0')").execute(db).await.unwrap();
        for refresh in [false, true] {
            assert!(
                catalog_for(&st, refresh, Some("claude-default"), Some("w"), None)
                    .await
                    .is_none()
            );
        }
        assert!(!tmp.path().join("proxy.key").exists());
    }

    #[tokio::test]
    async fn native_catalog_reports_only_current_identity_workspace_and_thread() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        let db = st.db.pool();
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-1',status='unknown',config_dir=?,native_config_dir='/native',native_login_email='fixture@example.test' WHERE id='claude-default'")
            .bind(tmp.path().to_str().unwrap()).execute(db).await.unwrap();
        let account = crate::accounts::get(&st, "claude-default").await.unwrap();
        sqlx::query(
            "INSERT INTO nodes(id,name,transport,created_at) VALUES('n','local','local','0')",
        )
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES('w','n','work','.','0')").execute(db).await.unwrap();
        sqlx::query("INSERT INTO sessions (id,workspace_id,runtime_kind,created_at,account_id,claude_credential_tag,claude_execution_node,claude_location_grant) SELECT 's',id,'claude','0','claude-default',?,'ama-1',claude_location_grant FROM workspaces WHERE id='w'")
            .bind(account.native_binding_tag().unwrap()).execute(db).await.unwrap();
        let observed = json!({"type":"session_started","provider_session_id":"fake","output_style":"default","mcp_servers":[{"name":"workspace","status":"connected","config":{"token":"fixture-secret"}}]});
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES('s',1,'0',?)")
            .bind(observed.to_string())
            .execute(db)
            .await
            .unwrap();
        let read = async |ws, thread| {
            catalog_for(&st, false, Some("claude-default"), Some(ws), Some(thread)).await
        };
        let found = read("w", "s").await.unwrap();
        assert_eq!(found["output_style"], "default");
        assert_eq!(found["mcp_servers"][0]["name"], "workspace");
        assert!(!found.to_string().contains("fixture-secret"));
        assert!(read("different", "s").await.is_none());
        assert!(read("w", "other").await.is_none());
        assert!(claude(&st, false).await.is_none());
        sqlx::query("UPDATE workspaces SET path='replacement' WHERE id='w'")
            .execute(db)
            .await
            .unwrap();
        assert!(read("w", "s").await.is_none());
        sqlx::query("UPDATE sessions SET claude_location_grant=(SELECT claude_location_grant FROM workspaces WHERE id='w') WHERE id='s'").execute(db).await.unwrap();
        assert!(read("w", "s").await.is_some());
        sqlx::query("UPDATE accounts SET workspace_grant_revision=workspace_grant_revision+1 WHERE id='claude-default'").execute(db).await.unwrap();
        assert!(read("w", "s").await.is_none());
    }

    #[test]
    fn account_info_is_dropped() {
        let resp = json!({
            "commands": [{ "name": "review", "description": "d", "argumentHint": "" }],
            "models": [], "agents": [], "available_output_styles": ["default"],
            "account": { "email": "someone@example.com" }, "pid": 1,
        });
        let v = pick(&resp);
        assert!(
            !v.to_string().contains("someone@example.com"),
            "账号信息不能经 API 流出"
        );
        assert_eq!(v["commands"][0]["name"], "review");
    }

    #[test]
    fn mcp_config_is_dropped() {
        let raw = json!([{ "name": "github", "status": "connected", "source": "user",
            "config": { "type": "http", "url": "https://x", "headers": { "Authorization": "Bearer sekret" } } }]);
        let v = serde_json::to_string(&blazar_core_types::McpServerStatus::list_from(Some(&raw)))
            .unwrap();
        assert!(!v.contains("sekret") && !v.contains("https://x"), "{v}");
        assert!(v.contains("github") && v.contains("connected"));
    }
}
