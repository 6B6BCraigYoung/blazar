use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use blazar_core_types::connection::Endpoint;
use blazar_core_types::{ActivityState, EntryKind, NormalizedEntry, Outcome, SessionId};
use serde_json::{Value, json};

use crate::hub;

async fn json_at(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    let reply = hub::send_at(endpoint, method, path, body.map(|v| v.to_string())).await?;
    if !(200..300).contains(&reply.status) {
        return Err(hub::fail_of(&reply));
    }
    Ok(reply.body)
}

async fn workspace(endpoint: &Endpoint, host: &str, cwd: &Path) -> Result<String> {
    let state = json_at(endpoint, "GET", "/api/state", None).await?;
    ensure!(
        state["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes.iter().any(|n| n["name"] == host)),
        "Hub 上没有登记机器 {host}"
    );
    let path = if host == "local" {
        let path = cwd.canonicalize().context("解析本地工作目录失败")?;
        ensure!(path.is_dir(), "本地工作区需要目录");
        path
    } else if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        // Shells started by SSH begin in the account's home. Ask the Hub for
        // that directory without ever running SSH or a provider CLI here.
        let listing = json_at(
            endpoint,
            "GET",
            &format!("/api/nodes/{}/browse", hub::enc(host)),
            None,
        )
        .await?;
        let home = Path::new(listing["home"].as_str().context("Hub 未返回远端主目录")?);
        ensure!(home.is_absolute(), "远端主目录无效");
        let mut path = home.to_path_buf();
        for component in cwd.strip_prefix("~").unwrap_or(cwd).components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    path.pop();
                }
                std::path::Component::Normal(name) => path.push(name),
                _ => bail!("远端工作目录无效"),
            }
        }
        path
    };
    let path = path.to_str().context("工作区路径需要 UTF-8")?;
    let workspaces = state["workspaces"]
        .as_array()
        .context("Hub 未返回工作区列表")?;
    if let Some(found) = workspaces.iter().find(|w| {
        w["node"] == host
            && w["path"]
                .as_str()
                .is_some_and(|p| Path::new(p) == Path::new(path))
    }) {
        return Ok(found["id"]
            .as_str()
            .context("Hub 返回的工作区缺少 ID")?
            .to_owned());
    }
    let placed = json_at(
        endpoint,
        "POST",
        "/api/workspaces",
        Some(json!({"node":host,"path":path})),
    )
    .await?;
    Ok(placed["id"]
        .as_str()
        .context("Hub 未返回工作区 ID")?
        .to_owned())
}

fn environment(items: Vec<String>) -> Result<BTreeMap<String, String>> {
    let mut environment = BTreeMap::new();
    for item in items {
        let (key, value) = item.split_once('=').unwrap_or((&item, ""));
        blazar_transport::validate_env_key(key)
            .map_err(|_| anyhow::anyhow!("--env 的变量名无效"))?;
        ensure!(
            !matches!(
                key.to_ascii_uppercase().as_str(),
                "CLAUDE_CODE_OAUTH_TOKEN" | "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN"
            ) && !value.contains("sk-ant-oat"),
            "请在 Blazar 账号页管理 Claude 凭据，无法通过 --env 提交"
        );
        environment.insert(key.to_owned(), value.to_owned());
    }
    Ok(environment)
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    hub: &str,
    host: &str,
    cwd: &Path,
    text: &str,
    account: Option<&str>,
    tools: Vec<String>,
    deny: Vec<String>,
    env: Vec<String>,
) -> Result<()> {
    hub::check_account_id(account)?;
    let env = environment(env)?;
    let endpoint = hub::notebook(hub)?;
    for rule in tools.iter().chain(&deny) {
        ensure!(
            !rule.is_empty() && !rule.starts_with('-') && !rule.chars().any(char::is_control),
            "工具规则无效"
        );
    }
    let ws = workspace(&endpoint, host, cwd).await?;
    let reply = json_at(&endpoint, "POST", &format!("/api/workspaces/{}/account-prompt", hub::enc(&ws)), Some(json!({
        "text":text, "agent":"claude", "account":account, "resume":false, "wait_secs":0,
        "allowed_tools":tools, "disallowed_tools":deny, "require_env":!env.is_empty(), "env":env,
    }))).await?;
    if reply["admitted"] == false
        || reply["activity"]["started"] == false
        || reply["blocked_by_hook"].is_string()
    {
        bail!(
            "{}",
            reply["reason"]
                .as_str()
                .or_else(|| reply["activity"]["reason"].as_str())
                .or_else(|| reply["blocked_by_hook"].as_str())
                .unwrap_or("Hub 未启动这次会话")
        );
    }
    let sid = reply["session_id"].as_str().context("Hub 未返回会话 ID")?;
    let sid = SessionId(sid.parse().context("Hub 返回的会话 ID 无效")?);
    println!("workspace {ws}\nsession   {sid}\n");
    let mut after = 0;
    loop {
        for entry in events(&endpoint, sid, after).await? {
            ensure!(entry.seq > after, "Hub 事件顺序无效");
            after = entry.seq;
            println!("{}", crate::render(&entry.seq, &entry.kind));
            if let EntryKind::Finished(outcome) = &entry.kind {
                let activity =
                    ActivityState::from_entry(&entry.kind).unwrap_or(ActivityState::Idle);
                println!("\n工作区状态: {}", crate::badge(activity));
                ensure!(matches!(outcome, Outcome::Success { .. }), "会话未成功完成");
                return Ok(());
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
}

async fn events(
    endpoint: &Endpoint,
    session: SessionId,
    after: u64,
) -> Result<Vec<NormalizedEntry>> {
    let rows = json_at(
        endpoint,
        "GET",
        &format!("/api/sessions/{session}/events?after={after}"),
        None,
    )
    .await?;
    Ok(serde_json::from_value(rows)?)
}

pub async fn replay(db: Option<&Path>, hub: Option<&str>, session: &str, after: u64) -> Result<()> {
    let sid = SessionId(session.parse().context("session id 不是合法 UUID")?);
    if let Some(path) = db {
        let db = blazar_db::Db::open_read_only(path)
            .await
            .with_context(|| format!("打开数据库 {} 失败", path.display()))?;
        return crate::replay(&db, session, after).await;
    }
    let legacy = Path::new("blazar.sqlite");
    if hub.is_none() && legacy.is_file() {
        let db = blazar_db::Db::open_read_only(legacy).await?;
        let known: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?)")
            .bind(session)
            .fetch_one(db.pool())
            .await?;
        if known {
            return crate::replay(&db, session, after).await;
        }
    }
    let endpoint = hub::notebook(hub.unwrap_or("auto"))?;
    let rows = events(&endpoint, sid, after).await?;
    println!("自 seq={after} 起共 {} 条事件\n", rows.len());
    for entry in rows {
        println!("{}", crate::render(&entry.seq, &entry.kind));
    }
    Ok(())
}
