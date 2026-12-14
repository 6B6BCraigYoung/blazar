//! Forward Claude subscription API traffic to the account's bound AMA, where
//! the credential lives. The AMA runs `agent.py`, which swaps the Hub-issued
//! `blz-` bearer for the real token purely from local storage, then opens TLS
//! to api.anthropic.com. The token never transits the Hub or any workspace
//! machine, and requests still egress from the account's original host.

use std::ffi::OsStr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::SinkExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::api::Shared;
use crate::workspace_bridge::ssh::Master;

const AGENT: &str = include_str!("ama_egress/agent.py");
const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_LINE: usize = 256 * 1024;
const METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS"];
const DROP_REQUEST: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
    "authorization",
    "x-api-key",
];
const DROP_RESPONSE: &[&str] = &[
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
];

fn deny(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        axum::Json(
            json!({ "type": "error", "error": { "type": "authentication_error", "message": msg.into() } }),
        ),
    )
        .into_response()
}

/// The account is known but its AMA is not an enabled roster entry. Kept
/// apart from `authentication_error` so a checker never reads it as a bad key.
pub const EGRESS_UNAVAILABLE: &str = "blazar_egress_unavailable";

fn egress_unavailable(node: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(json!({ "type": "error", "error": {
            "type": EGRESS_UNAVAILABLE,
            "message": format!(
                "This account is bound to AMA \"{node}\", which is not an enabled entry of the AMA roster; \
                 the request was refused and was not sent through any other egress"
            ),
        } })),
    )
        .into_response()
}

fn egress_refused(why: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(
            json!({ "type": "error", "error": { "type": EGRESS_UNAVAILABLE, "message": why } }),
        ),
    )
        .into_response()
}

/// The AMA a presented key belongs to when that AMA is off the roster.
async fn unlisted_node(st: &Shared, key: &[u8], presented: &str) -> Option<String> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, egress_node FROM accounts WHERE provider = 'claude' AND auth_mode = 'token'
           AND disabled = 0 AND egress_node IS NOT NULL",
    )
    .fetch_all(st.db.pool())
    .await
    .ok()?;
    rows.into_iter()
        .find(|(id, _)| crate::proxy::secret_for(key, id) == presented)
        .and_then(|(_, node)| node)
        .filter(|node| !crate::link::is_ama(node))
}

struct Bound {
    id: String,
    node: String,
}

fn bound_rows() -> &'static str {
    "SELECT id, egress_node, native_config_dir, native_login_email FROM accounts
     WHERE provider = 'claude' AND auth_mode = 'token' AND disabled = 0
       AND status != 'logged_out' AND egress_node IN (SELECT value FROM json_each(?1))
       AND native_config_dir IS NOT NULL"
}

fn enrolled(row: &(String, String, String, Option<String>)) -> bool {
    let (_, node, dir, email) = row;
    crate::link::is_ama(node)
        && crate::accounts::valid_native_identity(dir, email.as_deref().unwrap_or_default())
}

async fn bound_account(st: &Shared, key: &[u8], presented: &str) -> Result<Option<Bound>, String> {
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(bound_rows())
        .bind(crate::link::ama_roster_json())
        .fetch_all(st.db.pool())
        .await
        .map_err(|_| "无法读取账号配置")?;
    Ok(rows
        .into_iter()
        .find(|(id, ..)| crate::proxy::secret_for(key, id) == presented)
        .filter(enrolled)
        .map(|(id, node, ..)| Bound { id, node }))
}

fn presented(req: &Request) -> Option<String> {
    req.headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|s| s.starts_with("blz-"))
        .map(str::to_owned)
}

fn valid_target(path: &str) -> bool {
    path.len() <= 8192
        && path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains("..")
        && path
            .bytes()
            .all(|b| matches!(b, 0x21..=0x7e) && b != b'\\' && b != b'^')
}

fn kept_headers(req: &Request) -> Vec<Vec<String>> {
    req.headers()
        .iter()
        .filter(|(name, _)| !DROP_REQUEST.contains(&name.as_str()))
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .filter(|v| v.len() <= 16 * 1024)
                .map(|v| vec![name.as_str().to_owned(), v.to_owned()])
        })
        .collect()
}

fn remote_command() -> String {
    let q = blazar_transport::shell_quote;
    format!(
        "py=$(command -v python3) || exit 2; case \"$py\" in /*) ;; *) exit 2 ;; esac; \
         py=$(\"$py\" -I -S -c 'import sys; print(sys.executable)') || exit 2; \
         case \"$py\" in /*) ;; *) exit 2 ;; esac; exec \"$py\" -I -S -c {}",
        q(AGENT)
    )
}

async fn master_for(st: &Shared, node: &str) -> Result<Arc<Mutex<Master>>, String> {
    let mut map = st.proxy.egress.lock().await;
    if let Some(existing) = map.get(node) {
        let alive = matches!(existing.lock().await.child.try_wait(), Ok(None));
        if alive {
            return Ok(existing.clone());
        }
        map.remove(node);
    }
    let master = Master::start(
        OsStr::new(blazar_transport::AMA_SSH_PROGRAM),
        node,
        "exec cat",
    )
    .map_err(|e| format!("无法连接 {node}：{e}"))?;
    let master = Arc::new(Mutex::new(master));
    map.insert(node.to_owned(), master.clone());
    Ok(master)
}

async fn channel(st: &Shared, node: &str) -> Result<tokio::process::Child, String> {
    let command = remote_command();
    let mut last = String::new();
    for _ in 0..2 {
        let master = master_for(st, node).await?;
        let result = master
            .lock()
            .await
            .exec(OsStr::new(blazar_transport::AMA_SSH_PROGRAM), &command);
        match result {
            Ok(child) => return Ok(child),
            Err(e) => {
                last = e.to_string();
                st.proxy.egress.lock().await.remove(node);
            }
        }
    }
    Err(format!("无法打开到 {node} 的出口通道：{last}"))
}

async fn send_op(
    child: &mut tokio::process::Child,
    op: &Value,
    frame: &Value,
    body: &[u8],
) -> Result<(), String> {
    let mut stdin = child.stdin.take().ok_or("出口通道输入不可用")?;
    let write = async {
        stdin.write_all(op.to_string().as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.write_all(frame.to_string().as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.write_all(body).await?;
        stdin.shutdown().await?;
        Ok::<_, std::io::Error>(())
    };
    write.await.map_err(|e| format!("出口通道写入失败：{e}"))
}

/// Read the response head line and return any body bytes already received.
async fn read_head(stdout: &mut tokio::process::ChildStdout) -> Result<(Value, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(at) = buf.iter().position(|&b| b == b'\n') {
            let rest = buf.split_off(at + 1);
            let line: Value =
                serde_json::from_slice(&buf[..at]).map_err(|_| "出口代理的响应格式无效")?;
            return Ok((line, rest));
        }
        if buf.len() > MAX_LINE {
            return Err("出口代理的响应头过大".into());
        }
        let n = stdout
            .read(&mut chunk)
            .await
            .map_err(|e| format!("出口通道读取失败：{e}"))?;
        if n == 0 {
            return Err("出口代理没有响应".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn head_response(head: &Value) -> Result<StatusCode, String> {
    let status = head["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .and_then(|s| StatusCode::from_u16(s).ok())
        .ok_or("出口代理的状态码无效")?;
    Ok(status)
}

fn head_headers(head: &Value) -> Vec<(String, String)> {
    head["headers"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|pair| {
                    let name = pair[0].as_str()?;
                    let value = pair[1].as_str()?;
                    (!DROP_RESPONSE.contains(&name.to_ascii_lowercase().as_str()))
                        .then(|| (name.to_owned(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn respond(mut child: tokio::process::Child, head: &Value, rest: Vec<u8>) -> Response {
    let status = head_response(head).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for (name, value) in head_headers(head) {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::try_from(name),
            axum::http::HeaderValue::from_str(&value),
        ) {
            builder = builder.header(name, value);
        }
    }
    let Some(mut stdout) = child.stdout.take() else {
        return deny(StatusCode::BAD_GATEWAY, "出口通道输出不可用");
    };
    let (mut tx, rx) =
        futures::channel::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
    tokio::spawn(async move {
        let mut buf = [0u8; 65536];
        if !rest.is_empty() && tx.send(Ok(axum::body::Bytes::from(rest))).await.is_err() {
            return;
        }
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx
                        .send(Ok(axum::body::Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        // `child` holds kill_on_drop; it is dropped here once the stream ends.
        drop(child);
    });
    builder
        .body(Body::from_stream(rx))
        .unwrap_or_else(|_| deny(StatusCode::BAD_GATEWAY, "无法转发出口代理的响应"))
}

pub async fn forward(st: &Shared, key: &[u8], req: Request) -> Response {
    let Some(presented) = presented(&req) else {
        return deny(
            StatusCode::UNAUTHORIZED,
            "Blazar credential proxy did not recognize this Claude account",
        );
    };
    let bound = match bound_account(st, key, &presented).await {
        Ok(Some(bound)) => bound,
        Ok(None) => {
            if let Some(node) = unlisted_node(st, key, &presented).await {
                return egress_unavailable(&node);
            }
            return deny(
                StatusCode::UNAUTHORIZED,
                "Blazar does not recognize this account key (the account may have been deleted or disabled)",
            );
        }
        Err(e) => return deny(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Some(e) = blazar_transport::ama_route_error() {
        return egress_refused(&e);
    }
    let method = req.method().clone();
    if !METHODS.contains(&method.as_str()) {
        return deny(StatusCode::BAD_REQUEST, "Unsupported request method");
    }
    let path = req
        .uri()
        .path_and_query()
        .map_or("/", |pq| pq.as_str())
        .to_owned();
    if !valid_target(&path) {
        return deny(StatusCode::BAD_REQUEST, "Unsupported request path");
    }
    let headers = kept_headers(&req);
    let body = match axum::body::to_bytes(req.into_body(), MAX_BODY).await {
        Ok(b) => b,
        Err(e) => return deny(StatusCode::PAYLOAD_TOO_LARGE, &e.to_string()),
    };
    let mut child = match channel(st, &bound.node).await {
        Ok(child) => child,
        Err(e) => return deny(StatusCode::BAD_GATEWAY, e),
    };
    let op = json!({"op": "egress", "account": bound.id});
    let frame = json!({
        "method": method.as_str(), "path": path, "headers": headers, "body": body.len(),
    });
    if let Err(e) = send_op(&mut child, &op, &frame, &body).await {
        return deny(StatusCode::BAD_GATEWAY, e);
    }
    let mut stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => return deny(StatusCode::BAD_GATEWAY, "出口通道输出不可用"),
    };
    match read_head(&mut stdout).await {
        Ok((head, rest)) => {
            let raw: String = head_headers(&head)
                .iter()
                .map(|(k, v)| format!("{k}: {v}\n"))
                .collect();
            if raw.contains("anthropic-ratelimit-unified-") {
                let (st, id) = (st.clone(), bound.id.clone());
                tokio::spawn(async move {
                    crate::accounts::note_quota_headers(&st, &id, &raw).await;
                });
            }
            // Hand the stdout back for streaming after parsing the head.
            child.stdout = Some(stdout);
            respond(child, &head, rest)
        }
        Err(e) => deny(StatusCode::BAD_GATEWAY, e),
    }
}

/// What one authenticated probe through an account's AMA came back with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Probed {
    pub status: u16,
    /// Anthropic answered. `false` means the AMA agent answered for itself
    /// (no stored credential, a refused or rate-limited refresh, a dead
    /// upstream), which it does with an empty header list.
    pub upstream: bool,
    pub body: Value,
}

/// Endpoint the verification probe asks for: it needs a valid credential but
/// spends no model usage.
pub(crate) const VERIFY_PATH: &str = "/v1/models?limit=1";

/// Send one `GET /v1/models` for `account` through its bound AMA. The AMA
/// agent supplies the stored credential exactly as for model traffic; nothing
/// is written and no credential crosses the channel. `Err` means the AMA or
/// the channel could not be reached.
pub(crate) async fn probe_credential(
    st: &Shared,
    account: &str,
    node: &str,
) -> Result<Probed, String> {
    if !crate::link::is_ama(node) {
        return Err(format!("{node} 不在 AMA 清单里"));
    }
    let run = async {
        let mut child = channel(st, node).await?;
        let op = json!({"op": "egress", "account": account});
        let frame = json!({
            "method": "GET", "path": VERIFY_PATH, "body": 0,
            "headers": [
                ["anthropic-version", "2023-06-01"],
                ["anthropic-beta", "oauth-2025-04-20"],
            ],
        });
        send_op(&mut child, &op, &frame, &[]).await?;
        let mut stdout = child.stdout.take().ok_or("出口通道输出不可用")?;
        let (head, mut body) = read_head(&mut stdout).await?;
        let status = head_response(&head)?.as_u16();
        stdout
            .take(64 * 1024)
            .read_to_end(&mut body)
            .await
            .map_err(|e| format!("出口通道读取失败：{e}"))?;
        drop(child);
        Ok(Probed {
            status,
            upstream: head["headers"].as_array().is_some_and(|h| !h.is_empty()),
            body: serde_json::from_slice(&body).unwrap_or_default(),
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .map_err(|_| format!("{node} 60 秒内没有回应"))?
}

/// Deposit a credential on the bound AMA's private account directory. The
/// credential travels over the SSH channel only; the Hub never stores it.
pub async fn store(st: &Shared, account: &str, kind: &str, data: &[u8]) -> Result<(), String> {
    let node: Option<String> = sqlx::query_scalar(
        "SELECT egress_node FROM accounts
         WHERE id = ?1 AND provider = 'claude' AND auth_mode = 'token' AND disabled = 0
           AND egress_node IN (SELECT value FROM json_each(?2))",
    )
    .bind(account)
    .bind(crate::link::ama_roster_json())
    .fetch_optional(st.db.pool())
    .await
    .map_err(|e| e.to_string())?
    .flatten();
    let node = node.ok_or("该账号没有绑定的 AMA")?;
    #[cfg(test)]
    if st.services == crate::services::Services::Isolated {
        // No SSH host exists under isolated services; simulate the AMA-side
        // private store locally so the import flow still validates bindings.
        let root = st.mesh_ctx.staging_dir.join("egress").join(account);
        blazar_db::ensure_private_dir(&root).map_err(|e| e.to_string())?;
        std::fs::write(root.join(format!("{kind}.json")), data).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut child = channel(st, &node).await?;
    let op = json!({"op": "store", "account": account});
    let frame = json!({"kind": kind, "body": data.len()});
    send_op(&mut child, &op, &frame, data).await?;
    let mut stdout = child.stdout.take().ok_or("出口通道输出不可用")?;
    let (head, mut rest) = read_head(&mut stdout).await?;
    let status = head_response(&head)?;
    let mut body = Vec::new();
    body.append(&mut rest);
    stdout
        .take((MAX_BODY) as u64)
        .read_to_end(&mut body)
        .await
        .map_err(|e| format!("出口通道读取失败：{e}"))?;
    if status != StatusCode::OK {
        let message = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "出口代理拒绝了凭据存储".into());
        return Err(message);
    }
    Ok(())
}

#[cfg(test)]
#[path = "ama_egress/tests.rs"]
mod tests;
