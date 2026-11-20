use anyhow::{Context, Result};
use serde_json::{Value, json};

pub struct Reply {
    pub status: u16,
    pub body: Value,
    pub text: String,
}

pub async fn request(hub: &str, method: &str, path: &str, body: Option<Value>) -> Result<Reply> {
    send(hub, method, path, body.map(|b| b.to_string())).await
}

pub async fn send(hub: &str, method: &str, path: &str, payload: Option<String>) -> Result<Reply> {
    let endpoint = blazar_core_types::connection::resolve(hub)?;
    send_at(&endpoint, method, path, payload).await
}

pub fn check_account_id(account: Option<&str>) -> Result<()> {
    anyhow::ensure!(
        !account.is_some_and(|id| id.contains("sk-ant-oat")),
        "--account 只接受 Blazar 账号 ID；请通过笔记本上的本机窗口导入订阅 token"
    );
    Ok(())
}

pub fn notebook(hub: &str) -> Result<blazar_core_types::connection::Endpoint> {
    let mut endpoint = blazar_core_types::connection::resolve_notebook(hub)?;
    let authority = endpoint
        .url
        .trim_end_matches('/')
        .strip_prefix("http://")
        .context("需要笔记本 Hub 的 HTTP 地址")?;
    let addr: std::net::SocketAddr = if let Some(port) = authority.strip_prefix("localhost:") {
        ([127, 0, 0, 1], port.parse::<u16>()?).into()
    } else {
        authority
            .parse()
            .context("Claude 需要笔记本 Hub 的回环地址")?
    };
    anyhow::ensure!(addr.ip().is_loopback(), "Claude 需要笔记本 Hub 的回环地址");
    anyhow::ensure!(!endpoint.token.is_empty(), "笔记本 Hub 的认证令牌不可用");
    endpoint.url = format!("http://{addr}");
    Ok(endpoint)
}

pub async fn send_at(
    endpoint: &blazar_core_types::connection::Endpoint,
    method: &str,
    path: &str,
    payload: Option<String>,
) -> Result<Reply> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = endpoint
        .url
        .trim_end_matches('/')
        .strip_prefix("http://")
        .context("hub 地址必须以 http:// 开头")?;
    let host_port = addr.split('/').next().unwrap_or(addr);
    let mut stream = tokio::net::TcpStream::connect(host_port)
        .await
        .with_context(|| {
            format!("连不上 hub {host_port}；启动 Blazar，或用 --hub / BLAZAR_HUB 指定地址")
        })?;
    let payload = payload.unwrap_or_default();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if !endpoint.token.is_empty() {
        req.push_str(&format!("Authorization: Bearer {}\r\n", endpoint.token));
    }
    if !payload.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    } else if method != "GET" {
        req.push_str("Content-Length: 0\r\n");
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<Reply> {
    let response = blazar_core_types::http::decode_response(raw)?;
    let body = String::from_utf8(response.body).context("hub 返回的 HTTP 正文不是合法 UTF-8")?;
    Ok(Reply {
        status: response.status,
        body: serde_json::from_str(&body).unwrap_or_else(|_| Value::String(body.clone())),
        text: body,
    })
}

pub fn enc(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn fail_of(r: &Reply) -> anyhow::Error {
    anyhow::anyhow!(
        "hub 返回 {}：{}",
        r.status,
        r.body["error"]
            .as_str()
            .map_or_else(|| r.body.to_string(), str::to_owned)
    )
}

async fn resolve_workspace(hub: &str, name_or_id: &str) -> Result<String> {
    let endpoint = blazar_core_types::connection::resolve(hub)?;
    workspace_at(&endpoint, name_or_id).await
}

async fn workspace_at(
    endpoint: &blazar_core_types::connection::Endpoint,
    name_or_id: &str,
) -> Result<String> {
    let r = send_at(endpoint, "GET", "/api/state", None).await?;
    if !(200..300).contains(&r.status) {
        return Err(fail_of(&r));
    }
    let list = r.body["workspaces"].as_array().cloned().unwrap_or_default();
    if list.iter().any(|w| w["id"] == name_or_id) {
        return Ok(name_or_id.to_owned());
    }
    let hits: Vec<&Value> = list.iter().filter(|w| w["name"] == name_or_id).collect();
    match hits.as_slice() {
        [one] => Ok(one["id"].as_str().unwrap_or_default().to_owned()),
        [] => anyhow::bail!("没有叫「{name_or_id}」的工作区"),
        many => anyhow::bail!(
            "有 {} 个工作区都叫「{name_or_id}」，请用 id：{}",
            many.len(),
            many.iter()
                .map(|w| format!(
                    "{}@{}",
                    w["id"].as_str().unwrap_or_default(),
                    w["node"].as_str().unwrap_or_default()
                ))
                .collect::<Vec<_>>()
                .join("，")
        ),
    }
}

pub async fn wait(hub: &str, workspace: &str, until: &str, timeout: u64) -> Result<i32> {
    let endpoint = blazar_core_types::connection::resolve(hub)?;
    let id = workspace_at(&endpoint, workspace).await?;
    wait_at(&endpoint, &id, until, timeout).await
}

async fn wait_at(
    endpoint: &blazar_core_types::connection::Endpoint,
    id: &str,
    until: &str,
    timeout: u64,
) -> Result<i32> {
    let until = if until == "blocked" {
        "blocked"
    } else {
        "idle"
    };
    let r = send_at(
        endpoint,
        "GET",
        &format!(
            "/api/workspaces/{}/wait?until={until}&timeout={timeout}",
            enc(id)
        ),
        None,
    )
    .await?;
    if r.body["reached"] == json!(true) {
        if let Some(t) = r.body["last_reply"].as_str() {
            println!("{t}");
        }
        eprintln!("[{}]", r.body["activity"].as_str().unwrap_or_default());
        return Ok(0);
    }
    eprintln!("{}", r.body["error"].as_str().unwrap_or("没等到"));
    Ok(match r.body["error_code"].as_str() {
        Some("agent_prompt_stalled") => 2,
        Some("wait_timeout") => 3,
        _ => 1,
    })
}

pub struct PromptOpts<'a> {
    pub workspace: &'a str,
    pub text: &'a str,
    pub agent: Option<&'a str>,
    pub account: Option<&'a str>,
    pub model: Option<&'a str>,
    pub permission_mode: Option<&'a str>,
    pub new_chat: bool,
    pub wait: bool,
    pub until: &'a str,
    pub timeout: u64,
}

pub async fn prompt(hub: &str, o: PromptOpts<'_>) -> Result<i32> {
    check_account_id(o.account)?;
    let needs_account_hub = o.account.is_some()
        || o.agent
            .and_then(blazar_runtime::spec::find)
            .is_none_or(|a| a.id == "claude");
    let endpoint = if needs_account_hub {
        notebook(hub)?
    } else {
        blazar_core_types::connection::resolve(hub)?
    };
    let id = workspace_at(&endpoint, o.workspace).await?;
    let body = json!({
        "text": o.text, "resume": !o.new_chat, "agent": o.agent, "account": o.account, "model": o.model,
        "permission_mode": o.permission_mode, "brain": "local", "wait_secs": 20,
    });
    let action = if needs_account_hub {
        "account-prompt"
    } else {
        "prompt"
    };
    let r = send_at(
        &endpoint,
        "POST",
        &format!("/api/workspaces/{}/{action}", enc(&id)),
        Some(body.to_string()),
    )
    .await?;
    if !(200..300).contains(&r.status) {
        return Err(fail_of(&r));
    }
    if let Some(reason) = r.body["blocked_by_hook"].as_str() {
        anyhow::bail!("Hub 未启动本次会话：{reason}");
    }
    if r.body["admitted"] == json!(false) {
        anyhow::bail!(
            "{}。{}",
            r.body["reason"].as_str().unwrap_or("工作区正忙"),
            r.body["hint"].as_str().unwrap_or_default()
        );
    }
    if r.body["activity"]["started"] == json!(false) {
        anyhow::bail!(
            "agent 没能启动：{}",
            r.body["activity"]["reason"].as_str().unwrap_or_default()
        );
    }
    let session = r.body["session_id"]
        .as_str()
        .context("Hub 未返回会话 ID，请确认笔记本 Hub 版本")?;
    eprintln!("会话 {session} 已开工");
    if o.wait {
        return wait_at(&endpoint, &id, o.until, o.timeout).await;
    }
    Ok(0)
}

pub async fn tasks(
    hub: &str,
    action: &str,
    arg: Option<&str>,
    workspace: Option<&str>,
) -> Result<i32> {
    match action {
        "list" => {
            let r = request(hub, "GET", "/api/tasks", None).await?;
            for t in r.body.as_array().into_iter().flatten() {
                println!(
                    "{:<8} {:<12} {}  {}",
                    t["key"].as_str().unwrap_or_default(),
                    t["status"].as_str().unwrap_or_default(),
                    t["title"].as_str().unwrap_or_default(),
                    t["workspace_name"]
                        .as_str()
                        .map(|w| format!("@{w}"))
                        .unwrap_or_default()
                );
            }
        }
        "create" => {
            let title = arg.context("用法：blazar task create <标题> [--workspace 名字或 id]")?;
            let ws = match workspace {
                Some(w) => Some(resolve_workspace(hub, w).await?),
                None => None,
            };
            let r = request(
                hub,
                "POST",
                "/api/tasks",
                Some(json!({ "title": title, "workspace_id": ws, "runtime": "claude" })),
            )
            .await?;
            if !(200..300).contains(&r.status) {
                return Err(fail_of(&r));
            }
            println!(
                "{} {}",
                r.body["key"].as_str().unwrap_or_default(),
                r.body["id"].as_str().unwrap_or_default()
            );
        }
        "start" => {
            let key = arg.context("用法：blazar task start <BLZ-n 或任务 id>")?;
            let all = request(hub, "GET", "/api/tasks", None).await?;
            let id = all
                .body
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| t["key"] == key || t["id"] == key)
                .and_then(|t| t["id"].as_str())
                .with_context(|| format!("没有任务 {key}"))?
                .to_owned();
            let r = request(hub, "POST", &format!("/api/tasks/{}/start", enc(&id)), None).await?;
            if !(200..300).contains(&r.status) {
                return Err(fail_of(&r));
            }
            println!(
                "已开始：会话 {}",
                r.body["session_id"].as_str().unwrap_or_default()
            );
        }
        _ => anyhow::bail!("task 的动作只有 list / create / start"),
    }
    Ok(0)
}

pub async fn autopilots(hub: &str, action: &str, arg: Option<&str>) -> Result<i32> {
    let all = request(hub, "GET", "/api/autopilots", None).await?;
    match action {
        "list" => {
            for a in all.body.as_array().into_iter().flatten() {
                println!(
                    "{:<8} {:<24} {:<16} next={}",
                    a["status"].as_str().unwrap_or_default(),
                    a["name"].as_str().unwrap_or_default(),
                    a["cron"].as_str().unwrap_or("-"),
                    a["next_run_at"].as_str().unwrap_or("-")
                );
            }
        }
        "run" => {
            let name = arg.context("用法：blazar autopilot run <名字或 id>")?;
            let id = all
                .body
                .as_array()
                .into_iter()
                .flatten()
                .find(|a| a["name"] == name || a["id"] == name)
                .and_then(|a| a["id"].as_str())
                .with_context(|| format!("没有自动化 {name}"))?
                .to_owned();
            let r = request(
                hub,
                "POST",
                &format!("/api/autopilots/{}/run", enc(&id)),
                None,
            )
            .await?;
            println!(
                "{} {}",
                r.body["status"].as_str().unwrap_or_default(),
                r.body["reason"].as_str().unwrap_or_default()
            );
        }
        _ => anyhow::bail!("autopilot 的动作只有 list / run"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_bodies_are_reassembled() {
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").unwrap().body,
            json!("hello world")
        );
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\n\r\nplain")
                .unwrap()
                .body,
            json!("plain")
        );
    }

    #[test]
    fn chunked_response_preserves_split_utf8() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n\xe4\r\n2\r\n\xb8\xad\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap().body, json!("中"));
    }

    #[test]
    fn truncated_chunked_response_is_an_error() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhi";
        assert!(parse_response(raw).is_err());
    }

    #[test]
    fn path_segments_are_escaped() {
        assert_eq!(enc("a b/c"), "a%20b%2Fc");
        assert_eq!(enc("01a0-ba2f"), "01a0-ba2f");
    }
}
