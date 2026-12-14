use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use blazar_core_types::SessionId;
use blazar_runtime::McpServerSpec;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::api::Shared;
use crate::bots::Caller;

pub const PATH: &str = "/mcp/fleet";
/// Answered by the relay with this hub's nonce, so a probe through the remote
/// port proves it reaches this very instance and not a tunnel left behind.
const PROBE_PATH: &str = "/mcp/fleet/probe";

const PROTOCOL_VERSION: &str = "2025-06-18";
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(25);
const WATCHDOG_EVERY: Duration = Duration::from_secs(20);
/// How long a successful probe vouches for a tunnel.
const HEALTH_TTL: Duration = Duration::from_secs(45);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(not(test))]
const REOPEN_RETRY: Duration = Duration::from_secs(2);
#[cfg(test)]
const REOPEN_RETRY: Duration = Duration::from_millis(10);

const WORKER_WRITE_TOOLS: &[&str] = &[
    "send_prompt",
    "copy_files",
    "wait_workspace",
    "job_spawn",
    "job_register",
];
/// 只读的调度工具不必让用户逐条批准。
pub const READ_ONLY_TOOLS: &[&str] = &[
    "fleet_status",
    "list_bots",
    "bot_status",
    "list_workspaces",
    "list_nodes",
    "list_tasks",
    "get_task",
    "list_inbox",
    "list_jobs",
    "job_log",
    "list_autopilots",
    "list_files",
    "read_file",
    "get_diff",
    "get_history",
    "get_usage",
    "get_analytics",
    "search_code",
    "facts_get",
    "facts_list",
    "claims",
    "memory_list",
    "memory_read",
    "discover_agents",
    "wait_workspace",
    "wait_reply",
];
const WORKER_OWN_JOB_TOOLS: &[&str] = &["job_log", "job_kill"];
const WORKER_DENIED_TOOLS: &[&str] = &[
    "spawn_bot",
    "create_workspace",
    "update_workspace",
    "tidy_workspaces",
    "create_task",
    "update_task",
    "start_task",
    "run_autopilot",
];

#[derive(Debug, Clone)]
pub struct Grant {
    pub session: SessionId,
    pub node: String,
    pub caller: Option<Caller>,
    /// The remote port written into this session's MCP config.
    pub port: Option<u16>,
}

pub(crate) struct Tunnel {
    port: u16,
    child: Option<tokio::process::Child>,
    /// When a probe last got this hub's nonce back through the remote port.
    checked: Option<Instant>,
    /// Kept apart: `Child::id` is gone once the exit has been reaped.
    pid: Option<u32>,
}

impl Tunnel {
    fn new(port: u16, child: Option<tokio::process::Child>) -> Self {
        Self {
            port,
            pid: child.as_ref().and_then(tokio::process::Child::id),
            child,
            checked: None,
        }
    }

    fn alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        crate::ssh_tunnels::forget(self.pid);
    }
}

/// Opening a reverse tunnel and checking it from the far end. The real one
/// drives ssh; tests stand in a node whose ports can be occupied.
pub(crate) trait TunnelOps: Send + Sync {
    fn open<'a>(
        &'a self,
        node: &'a str,
        relay_port: u16,
        wanted: Option<u16>,
    ) -> BoxFuture<'a, anyhow::Result<Tunnel>>;

    /// Connects to `127.0.0.1:port` on the node and reads [`PROBE_PATH`];
    /// true only if the answer carries `nonce`.
    fn probe<'a>(&'a self, node: &'a str, port: u16, nonce: &'a str) -> BoxFuture<'a, bool>;
}

struct Ssh;

impl TunnelOps for Ssh {
    fn open<'a>(
        &'a self,
        node: &'a str,
        relay_port: u16,
        wanted: Option<u16>,
    ) -> BoxFuture<'a, anyhow::Result<Tunnel>> {
        Box::pin(open_tunnel(node, relay_port, wanted))
    }

    fn probe<'a>(&'a self, node: &'a str, port: u16, nonce: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(probe_tunnel(node, port, nonce))
    }
}

struct Relay {
    port: u16,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn relay_router(st: &Shared) -> axum::Router {
    axum::Router::new()
        .route(PATH, axum::routing::post(remote_mcp))
        .route(PROBE_PATH, axum::routing::get(relay_probe))
        .with_state(Arc::downgrade(st))
}

async fn relay_probe(State(st): State<Weak<crate::state::AppState>>) -> Response {
    match st.upgrade() {
        Some(st) => st.fleet.nonce.clone().into_response(),
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn remote_mcp(
    State(st): State<Weak<crate::state::AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(st) = st.upgrade() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(grant) = grant_of(&st, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    mcp_reply(&st, Some(&grant), &body).await
}

pub struct FleetState {
    relay: tokio::sync::OnceCell<Relay>,
    grants: Mutex<HashMap<String, Grant>>,
    tunnels: tokio::sync::Mutex<HashMap<String, Tunnel>>,
    /// Tunnels on ports that sessions started before a move still have in
    /// their config, kept up beside the node's main tunnel.
    extras: tokio::sync::Mutex<HashMap<(String, u16), Tunnel>>,
    /// Whether the last check of (node, remote port) got through to this hub.
    /// Kept apart from the tunnels so readers never wait behind an ssh call.
    health: Mutex<HashMap<(String, u16), bool>>,
    nonce: String,
    ops: Arc<dyn TunnelOps>,
}

impl Default for FleetState {
    fn default() -> Self {
        Self::with_ops(Arc::new(Ssh))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn tunnel_key(node: &str) -> String {
    format!("fleet.tunnel_port.{node}")
}

impl FleetState {
    pub(crate) fn with_ops(ops: Arc<dyn TunnelOps>) -> Self {
        let mut bytes = [0u8; 16];
        let _ = getrandom::fill(&mut bytes);
        Self {
            relay: tokio::sync::OnceCell::new(),
            grants: Mutex::default(),
            tunnels: tokio::sync::Mutex::default(),
            extras: tokio::sync::Mutex::default(),
            health: Mutex::default(),
            nonce: format!("blazar-fleet-{}", hex(&bytes)),
            ops,
        }
    }

    pub fn issue(
        &self,
        session: SessionId,
        node: &str,
        caller: Option<Caller>,
    ) -> anyhow::Result<String> {
        self.issue_on(session, node, None, caller)
    }

    fn issue_on(
        &self,
        session: SessionId,
        node: &str,
        port: Option<u16>,
        caller: Option<Caller>,
    ) -> anyhow::Result<String> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)
            .map_err(|error| anyhow::anyhow!("生成调度令牌失败：{error}"))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut grants = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
        grants.retain(|_, grant| grant.session != session);
        grants.insert(
            digest(&token),
            Grant {
                session,
                node: node.to_owned(),
                caller,
                port,
            },
        );
        Ok(token)
    }

    #[must_use]
    pub fn grant(&self, token: &str) -> Option<Grant> {
        let grants = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
        grants.get(&digest(token)).cloned()
    }

    fn keep(&self, digest: String, grant: Grant) {
        self.grants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(digest, grant);
    }

    fn remote_nodes(&self) -> Vec<String> {
        let grants = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
        let mut nodes: Vec<String> = grants
            .values()
            .filter(|grant| grant.node != "local")
            .map(|grant| grant.node.clone())
            .collect();
        nodes.sort();
        nodes.dedup();
        nodes
    }

    pub async fn revoke(&self, session: SessionId) {
        let node = {
            let mut grants = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
            let node = grants
                .values()
                .find(|grant| grant.session == session)
                .map(|grant| grant.node.clone());
            grants.retain(|_, grant| grant.session != session);
            let still_used = node
                .as_ref()
                .is_some_and(|n| grants.values().any(|grant| &grant.node == n));
            if still_used { None } else { node }
        };
        if let Some(node) = node
            && node != "local"
        {
            self.tunnels.lock().await.remove(&node);
            self.extras.lock().await.retain(|(n, _), _| n != &node);
            self.health
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(n, _), _| n != &node);
        }
    }

    async fn relay_port(&self, st: &Shared) -> anyhow::Result<u16> {
        let relay = self
            .relay
            .get_or_try_init(|| async {
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
                let port = listener.local_addr()?.port();
                let app = relay_router(st);
                let server = tokio::spawn(async move {
                    if let Err(error) = axum::serve(listener, app).await {
                        tracing::warn!(target: "blazar::fleet", "工作区调度监听结束：{error}");
                    }
                });
                std::io::Result::Ok(Relay { port, server })
            })
            .await?;
        Ok(relay.port)
    }

    async fn tunnel_port(&self, st: &Shared, node: &str) -> anyhow::Result<u16> {
        let relay_port = self.relay_port(st).await?;
        self.working_port(node, relay_port).await
    }

    fn note(&self, node: &str, port: u16, ok: bool) {
        self.health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((node.to_owned(), port), ok);
    }

    /// Whether `tunnel` still carries traffic from the node to this hub.
    /// A probe is an ssh round trip, so a success is trusted for a while.
    async fn healthy(&self, node: &str, tunnel: &mut Tunnel) -> bool {
        if !tunnel.alive() {
            tunnel.checked = None;
            return false;
        }
        if tunnel.checked.is_some_and(|at| at.elapsed() < HEALTH_TTL) {
            return true;
        }
        let ok = self.ops.probe(node, tunnel.port, &self.nonce).await;
        tunnel.checked = ok.then(Instant::now);
        ok
    }

    /// Opens a tunnel and only hands it back once a probe from the node's side
    /// of the port reaches this hub. An ssh that holds the port but forwards
    /// to a dead hub, or one that lost the port to such a leftover, fails here.
    async fn establish(
        &self,
        node: &str,
        relay_port: u16,
        wanted: Option<u16>,
    ) -> anyhow::Result<Tunnel> {
        let mut tunnel = self.ops.open(node, relay_port, wanted).await?;
        if self.ops.probe(node, tunnel.port, &self.nonce).await {
            tunnel.checked = Some(Instant::now());
            return Ok(tunnel);
        }
        let port = tunnel.port;
        drop(tunnel);
        anyhow::bail!(
            "{node} 上的 127.0.0.1:{port} 没有通到这个 Blazar（可能被之前留下的隧道占着）"
        )
    }

    /// A remote port that verifiably reaches this hub, for a session about to
    /// start. Keeps the current port when it works or can be rebuilt; else
    /// moves to a fresh one, and the caller writes that one into the config.
    async fn working_port(&self, node: &str, relay_port: u16) -> anyhow::Result<u16> {
        let mut tunnels = self.tunnels.lock().await;
        let current = match tunnels.get_mut(node) {
            Some(tunnel) => {
                if self.healthy(node, tunnel).await {
                    let port = tunnel.port;
                    self.note(node, port, true);
                    return Ok(port);
                }
                Some(tunnel.port)
            }
            None => None,
        };
        let attempts: Vec<Option<u16>> = match current {
            Some(port) => vec![Some(port), None, None],
            None => vec![None, None],
        };
        let mut errors = Vec::new();
        for wanted in attempts {
            match self.establish(node, relay_port, wanted).await {
                Ok(tunnel) => {
                    let port = tunnel.port;
                    if let Some(old) = current
                        && old != port
                    {
                        tracing::warn!(target: "blazar::fleet", "{node} 的调度回程端口 {old} 用不了，新会话改用 {port}");
                    }
                    tunnels.insert(node.to_owned(), tunnel);
                    self.note(node, port, true);
                    return Ok(port);
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        if let Some(port) = current {
            self.note(node, port, false);
        }
        anyhow::bail!("到 {node} 的调度回程建不起来：{}", errors.join("；"))
    }

    /// Restores the tunnel on the port running sessions already have in their
    /// config. Only that port helps them, so this never moves it; if the port
    /// can't be had, the node is marked down and the watchdog keeps trying.
    async fn reopen(&self, node: &str, relay_port: u16, port: u16) -> anyhow::Result<()> {
        let mut tunnels = self.tunnels.lock().await;
        let tunnel = tunnels
            .entry(node.to_owned())
            .or_insert_with(|| Tunnel::new(port, None));
        if self.healthy(node, tunnel).await {
            self.note(node, tunnel.port, true);
            return Ok(());
        }
        let port = tunnel.port;
        let mut last = None;
        for attempt in 0..3 {
            if attempt > 0 {
                // A leftover just ended needs a moment before sshd frees the port.
                tokio::time::sleep(REOPEN_RETRY).await;
            }
            match self.establish(node, relay_port, Some(port)).await {
                Ok(fresh) => {
                    *tunnel = fresh;
                    self.note(node, port, true);
                    return Ok(());
                }
                Err(error) => last = Some(error),
            }
        }
        *tunnel = Tunnel::new(port, None);
        self.note(node, port, false);
        Err(last.unwrap_or_else(|| anyhow::anyhow!("没能重建")))
    }

    /// Checks every tunnel from the node's side and rebuilds the ones that no
    /// longer reach this hub, on the same port.
    async fn repair_tunnels(&self, relay_port: u16) -> Vec<(String, Result<u16, String>)> {
        let mut tunnels = self.tunnels.lock().await;
        let mut out = Vec::new();
        let nodes: Vec<String> = tunnels.keys().cloned().collect();
        for node in nodes {
            let Some(tunnel) = tunnels.get_mut(&node) else {
                continue;
            };
            let port = tunnel.port;
            if self.healthy(&node, tunnel).await {
                self.note(&node, port, true);
                continue;
            }
            match self.establish(&node, relay_port, Some(port)).await {
                Ok(fresh) => {
                    tunnels.insert(node.clone(), fresh);
                    self.note(&node, port, true);
                    out.push((node, Ok(port)));
                }
                Err(e) => {
                    tunnels.insert(node.clone(), Tunnel::new(port, None));
                    self.note(&node, port, false);
                    out.push((node, Err(e.to_string())));
                }
            }
        }
        let main: Vec<(String, u16)> = tunnels.iter().map(|(n, t)| (n.clone(), t.port)).collect();
        drop(tunnels);
        out.extend(self.repair_extras(relay_port, &main).await);
        out
    }

    /// Keeps a tunnel on every port a running session was given, after the
    /// node's main tunnel had to move (its old port was held by something
    /// else). Once the port is free again those sessions reconnect.
    async fn repair_extras(
        &self,
        relay_port: u16,
        main: &[(String, u16)],
    ) -> Vec<(String, Result<u16, String>)> {
        let mut wanted: Vec<(String, u16)> = self
            .grants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|g| g.node != "local")
            .filter_map(|g| Some((g.node.clone(), g.port?)))
            .filter(|key| !main.contains(key))
            .collect();
        wanted.sort();
        wanted.dedup();
        let mut extras = self.extras.lock().await;
        extras.retain(|key, _| wanted.contains(key));
        let mut out = Vec::new();
        for (node, port) in wanted {
            let key = (node.clone(), port);
            if let Some(tunnel) = extras.get_mut(&key)
                && self.healthy(&node, tunnel).await
            {
                self.note(&node, port, true);
                continue;
            }
            match self.establish(&node, relay_port, Some(port)).await {
                Ok(fresh) => {
                    extras.insert(key, fresh);
                    self.note(&node, port, true);
                    out.push((node, Ok(port)));
                }
                Err(e) => {
                    extras.remove(&key);
                    self.note(&node, port, false);
                    out.push((node, Err(e.to_string())));
                }
            }
        }
        out
    }

    /// The session runs on a remote node whose fleet tunnel doesn't reach this
    /// hub on the port in its config: its blazar-fleet tools won't answer.
    #[must_use]
    pub fn fleet_down(&self, session: SessionId) -> bool {
        let wanted = {
            let grants = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
            grants
                .values()
                .find(|g| g.session == session && g.node != "local")
                .map(|g| (g.node.clone(), g.port))
        };
        let Some((node, port)) = wanted else {
            return false;
        };
        let Some(port) = port else {
            return false;
        };
        let health = self.health.lock().unwrap_or_else(PoisonError::into_inner);
        // Not checked yet since this hub started: don't cry wolf.
        health.get(&(node, port)).is_some_and(|ok| !ok)
    }

    fn down_sessions(&self) -> Vec<SessionId> {
        let sessions: Vec<SessionId> = self
            .grants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|g| g.session)
            .collect();
        let mut down: Vec<SessionId> = sessions
            .into_iter()
            .filter(|s| self.fleet_down(*s))
            .collect();
        down.sort_by_key(|s| s.0);
        down.dedup();
        down
    }

    #[must_use]
    pub fn tunnel_count(&self) -> usize {
        self.tunnels.try_lock().map(|t| t.len()).unwrap_or_default()
    }
}

fn allocated_port(line: &str) -> Option<u16> {
    line.trim()
        .strip_prefix("Allocated port ")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

async fn open_tunnel(node: &str, relay_port: u16, wanted: Option<u16>) -> anyhow::Result<Tunnel> {
    blazar_transport::validate_ssh_target(node).map_err(|error| anyhow::anyhow!("{error}"))?;
    let remote_port = wanted.unwrap_or(0);
    let forward = format!("127.0.0.1:{remote_port}:127.0.0.1:{relay_port}");
    let child = tokio::process::Command::new("ssh")
        .args([
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ControlPath=none",
            "-o",
            "BatchMode=yes",
            "-o",
            "NumberOfPasswordPrompts=0",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ExitOnForwardFailure=yes",
            "-N",
            "-R",
        ])
        .arg(&forward)
        .arg("--")
        .arg(node)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("起不了 ssh")?;
    crate::ssh_tunnels::record(&child, &forward, node);
    let mut child = Recorded(Some(child));
    let stderr = child.get().stderr.take().context("拿不到 ssh 的输出")?;
    let mut lines = BufReader::new(stderr).lines();
    if let Some(port) = wanted {
        let settled = tokio::time::timeout(Duration::from_secs(8), async {
            let mut last = String::new();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) if !line.trim().is_empty() => last = line,
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            last
        })
        .await;
        // ssh closes stderr only when it exits; with ExitOnForwardFailure that
        // means the port was refused (often held by a leftover tunnel). The
        // process may not be reaped yet, so never read EOF as success.
        return match settled {
            Err(_) if matches!(child.get().try_wait(), Ok(None)) => {
                tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
                Ok(Tunnel::new(port, child.take()))
            }
            Err(_) => anyhow::bail!("ssh 按原端口 {port} 重建反向转发时退出了"),
            Ok(last) => anyhow::bail!("ssh 没能按原端口 {port} 重建反向转发：{last}"),
        };
    }
    let port = tokio::time::timeout(TUNNEL_TIMEOUT, async {
        let mut last = String::new();
        while let Some(line) = lines.next_line().await? {
            if let Some(port) = allocated_port(&line) {
                return Ok(port);
            }
            if !line.trim().is_empty() {
                last = line;
            }
        }
        anyhow::bail!("ssh 没有建立反向转发就退出了：{last}")
    })
    .await
    .map_err(|_| anyhow::anyhow!("等 {node} 分配回程端口超时"))??;
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    Ok(Tunnel::new(port, child.take()))
}

/// A tunnel process that hasn't been handed to a [`Tunnel`] yet; dropping it
/// on an error path ends the process and drops it from the record.
struct Recorded(Option<tokio::process::Child>);

impl Recorded {
    fn get(&mut self) -> &mut tokio::process::Child {
        self.0.as_mut().expect("child taken")
    }

    fn take(&mut self) -> Option<tokio::process::Child> {
        self.0.take()
    }
}

impl Drop for Recorded {
    fn drop(&mut self) {
        // Still unreaped here: only error paths before any wait drop it.
        if let Some(child) = &self.0 {
            crate::ssh_tunnels::forget(child.id());
        }
    }
}

/// Reaches the remote port from the node's side with `ssh -W`, which needs
/// nothing installed there, and asks it for this hub's nonce.
async fn probe_tunnel(node: &str, port: u16, nonce: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if blazar_transport::validate_ssh_target(node).is_err() {
        return false;
    }
    let Ok(mut child) = tokio::process::Command::new("ssh")
        .args([
            "-o",
            "ConnectTimeout=10",
            "-o",
            "BatchMode=yes",
            "-o",
            "NumberOfPasswordPrompts=0",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "-W",
        ])
        .arg(format!("127.0.0.1:{port}"))
        .arg("--")
        .arg(node)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    let (Some(mut input), Some(mut output)) = (child.stdin.take(), child.stdout.take()) else {
        return false;
    };
    let exchange = async {
        let request = format!(
            "GET {PROBE_PATH} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        input.write_all(request.as_bytes()).await.ok()?;
        input.flush().await.ok()?;
        let mut reply = Vec::new();
        let mut chunk = [0u8; 1024];
        while reply.len() < 8192 {
            let n = output.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            reply.extend_from_slice(&chunk[..n]);
            if probe_answered(&reply, nonce) {
                break;
            }
        }
        Some(reply)
    };
    let reply = tokio::time::timeout(PROBE_TIMEOUT, exchange)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    drop(input);
    let _ = child.start_kill();
    probe_answered(&reply, nonce)
}

fn probe_answered(reply: &[u8], nonce: &str) -> bool {
    let text = String::from_utf8_lossy(reply);
    text.starts_with("HTTP/1.") && text.contains(" 200 ") && text.contains(nonce)
}

pub async fn watchdog(st: Shared) {
    loop {
        tokio::time::sleep(WATCHDOG_EVERY).await;
        if st.fleet.tunnel_count() == 0 {
            continue;
        }
        let Some(relay) = st.fleet.relay.get() else {
            continue;
        };
        let before = st.fleet.down_sessions();
        for (node, result) in st.fleet.repair_tunnels(relay.port).await {
            match result {
                Ok(p) => {
                    tracing::info!(target: "blazar::fleet", "{node} 的调度回程断了，已按端口 {p} 重建")
                }
                Err(e) => {
                    tracing::warn!(target: "blazar::fleet", "{node} 的调度回程断了，重建失败：{e}")
                }
            }
        }
        if st.fleet.down_sessions() != before {
            // Chat threads carry `fleet_down`; let the UI reload them.
            st.emit(blazar_core_types::api::ServerEvent::WorkspacesChanged);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Child {
    pub id: String,
    pub name: String,
    pub node: String,
    pub path: String,
}

pub async fn children_of(st: &Shared, workspace: &str) -> Vec<Child> {
    sqlx::query(
        "SELECT w.id, w.name, w.path, n.name AS node FROM workspaces w
         JOIN nodes n ON n.id = w.node_id WHERE w.parent_id = ?1 ORDER BY w.created_at",
    )
    .bind(workspace)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
    .iter()
    .map(|r| Child {
        id: r.try_get("id").unwrap_or_default(),
        name: r.try_get("name").unwrap_or_default(),
        node: r.try_get("node").unwrap_or_default(),
        path: r.try_get("path").unwrap_or_default(),
    })
    .collect()
}

#[must_use]
pub fn briefing(parent: &str, children: &[Child]) -> String {
    if children.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "This workspace (id {parent}) has the sub-workspaces below, each a machine you can hand work to. \
         Use the blazar-fleet tools: send_prompt to hand off work (returns immediately), wait_workspace to wait until it stops and get its last reply, \
         get_history / read_file / get_diff to see what it did, copy_files to move files between workspaces; run probe_node first to check a machine's state. \
         Sub-workspaces:\n"
    );
    for c in children {
        out.push_str(&format!(
            "- {}: machine {}, directory {}, workspace id {}\n",
            c.name, c.node, c.path, c.id
        ));
    }
    out
}

/// Told to every session that has the blazar-fleet tools and answers to the user directly.
pub const ASK_RULE: &str = "要用户拍板的事（推不推、装不装、选哪个方案、要不要继续），用 blazar-fleet 的 ask_user 发卡片，\
不要只在回复末尾用文字发问：文字问句不会带选项，用户在「需要你处理」里不好回答。\
一件事一张卡；有几件事就分别发几张。每张给 2～6 个一句话的选项，context 里用一两句写清背景和各选项的后果。\
发完不要停下来等：手上还有不依赖这个回答的活就接着做，没有可做的了才结束这一轮。\
回答会以用户的消息出现在这条对话里，正在干活时也会插进来。\
卡片不会自动关闭，开始新一轮、发新卡片都不会关旧卡：用户在对话里直接用文字回答了某张卡片的问题，\
就用 close_ask 把那张卡片关掉；问题变了就用 ask_user 的 replaces 换掉旧卡，不要留两张。普通的汇报不用发卡片。";

/// Told alongside [`ASK_RULE`]: when a workspace should report to the console on its own.
pub const REPORT_RULE: &str = "到了关键节点，用 blazar-fleet 的 report 主动向中控台汇报，用户不用来翻历史：\
阶段完成（上线了、跑完了、渲完了、方案出来了）、发现异常（机器、磁盘、服务、数据不对）时发 level=info，一句话写清结果，detail 里放要点；\
要用户拍板时发 level=decision，等同于 ask_user。普通的中间进展不用汇报。";

pub async fn has_parent(st: &Shared, workspace: &str) -> bool {
    sqlx::query_scalar::<_, Option<String>>("SELECT parent_id FROM workspaces WHERE id = ?1")
        .bind(workspace)
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten()
        .flatten()
        .is_some()
}

pub async fn enabled(st: &Shared) -> bool {
    crate::office::prefs(st).await["fleet"]["enabled"]
        .as_bool()
        .unwrap_or(false)
}

pub async fn mcp_spec(
    st: &Shared,
    session: SessionId,
    node: &str,
    force: bool,
    caller: Option<Caller>,
) -> anyhow::Result<Option<McpServerSpec>> {
    if !force && !enabled(st).await {
        return Ok(None);
    }
    let (url, port) = if node == "local" {
        let base = crate::office::HUB_URL.get().context("hub 地址还没就绪")?;
        (format!("{base}{PATH}"), None)
    } else {
        // Only a port a probe just got through goes into the config.
        let port = st.fleet.tunnel_port(st, node).await?;
        let _ = crate::office::kv_put(st, &tunnel_key(node), &json!(port)).await;
        (format!("http://127.0.0.1:{port}{PATH}"), Some(port))
    };
    let token = st.fleet.issue_on(session, node, port, caller)?;
    remember(st, &token).await;
    Ok(Some(McpServerSpec {
        name: blazar_mcp::fleet::SERVER_NAME.into(),
        http: true,
        url,
        headers: BTreeMap::from([("Authorization".to_owned(), format!("Bearer {token}"))]),
        own: true,
        ..Default::default()
    }))
}

async fn remember(st: &Shared, token: &str) {
    let Some(grant) = st.fleet.grant(token) else {
        return;
    };
    let caller = grant
        .caller
        .as_ref()
        .and_then(|c| serde_json::to_string(c).ok());
    let saved: Result<(), sqlx::Error> = async {
        let mut tx = st.db.pool().begin().await?;
        sqlx::query("DELETE FROM fleet_grants WHERE session_id = ?1")
            .bind(grant.session.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO fleet_grants (token_sha256, session_id, node, caller, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(digest(token))
        .bind(grant.session.to_string())
        .bind(&grant.node)
        .bind(caller)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    if let Err(error) = saved {
        tracing::warn!(target: "blazar::fleet", "调度令牌没存进库，hub 重启后这轮会用不了调度工具: {error}");
    }
}

pub async fn revoke(st: &Shared, session: SessionId) {
    st.fleet.revoke(session).await;
    if let Err(error) = sqlx::query("DELETE FROM fleet_grants WHERE session_id = ?1")
        .bind(session.to_string())
        .execute(st.db.pool())
        .await
    {
        tracing::warn!(target: "blazar::fleet", "作废调度令牌时没删掉库里的记录: {error}");
    }
}

pub async fn restore(st: &Shared) {
    let pool = st.db.pool();
    if let Err(error) = sqlx::query(
        "DELETE FROM fleet_grants WHERE session_id NOT IN
           (SELECT id FROM sessions WHERE status = 'running' AND run_dir IS NOT NULL)",
    )
    .execute(pool)
    .await
    {
        tracing::warn!(target: "blazar::fleet", "清理过期的调度令牌失败: {error}");
    }
    let rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT g.token_sha256, g.session_id, g.node, g.caller FROM fleet_grants g
            JOIN sessions s ON s.id = g.session_id WHERE s.status = 'running' AND s.run_dir IS NOT NULL")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    let mut ports: HashMap<String, Option<u16>> = HashMap::new();
    for (digest, session, node, caller) in rows {
        let Ok(id) = session.parse() else {
            continue;
        };
        if !ports.contains_key(&node) {
            let saved = crate::office::kv_get(st, &tunnel_key(&node))
                .await
                .as_u64()
                .and_then(|p| u16::try_from(p).ok());
            ports.insert(node.clone(), saved);
        }
        let port = ports
            .get(&node)
            .copied()
            .flatten()
            .filter(|_| node != "local");
        let Ok(caller) = caller.as_deref().map(serde_json::from_str).transpose() else {
            tracing::warn!(target: "blazar::fleet", "会话 {id} 的调度权限记录损坏，跳过恢复");
            continue;
        };
        st.fleet.keep(
            digest,
            Grant {
                session: SessionId(id),
                node,
                caller,
                port,
            },
        );
    }
}

pub async fn reopen_tunnels(st: Shared) {
    let nodes = st.fleet.remote_nodes();
    if nodes.is_empty() {
        return;
    }
    let relay_port = match st.fleet.relay_port(&st).await {
        Ok(port) => port,
        Err(error) => {
            tracing::warn!(target: "blazar::fleet", "无法恢复调度监听：{error}");
            return;
        }
    };
    for node in nodes {
        let Some(port) = crate::office::kv_get(&st, &tunnel_key(&node))
            .await
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
        else {
            tracing::warn!(target: "blazar::fleet", "没记下 {node} 的调度回程端口，重启前在那台机器上跑的会话用不了调度工具");
            continue;
        };
        match st.fleet.reopen(&node, relay_port, port).await {
            Ok(()) => {
                tracing::info!(target: "blazar::fleet", "{node} 的调度回程已按端口 {port} 恢复")
            }
            Err(error) => {
                tracing::warn!(target: "blazar::fleet", "{node} 的调度回程没能按端口 {port} 恢复，那台机器上在跑的会话暂时用不了调度工具: {error}")
            }
        }
    }
    if !st.fleet.down_sessions().is_empty() {
        st.emit(blazar_core_types::api::ServerEvent::WorkspacesChanged);
    }
}

fn grant_of(st: &Shared, headers: &HeaderMap) -> Option<Grant> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|t| st.fleet.grant(t))
}

pub async fn mcp_http(State(st): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let grant = grant_of(&st, &headers);
    if grant.is_none()
        && !st
            .auth
            .get()
            .is_some_and(|session| session.authorized_headers(&headers))
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "调度令牌无效或已过期"})),
        )
            .into_response();
    }
    mcp_reply(&st, grant.as_ref(), &body).await
}

async fn mcp_reply(st: &Shared, grant: Option<&Grant>, body: &[u8]) -> Response {
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return (StatusCode::BAD_REQUEST, "Invalid JSON-RPC").into_response();
    };
    let messages = match request {
        Value::Array(list) => list,
        single => vec![single],
    };
    let mut replies = Vec::new();
    for message in &messages {
        if let Some(reply) = handle(st, grant, message).await {
            replies.push(reply);
        }
    }
    if replies.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    if replies.len() == 1 && !matches!(serde_json::from_slice::<Value>(body), Ok(Value::Array(_))) {
        return Json(replies.remove(0)).into_response();
    }
    Json(Value::Array(replies)).into_response()
}

async fn handle(st: &Shared, grant: Option<&Grant>, req: &Value) -> Option<Value> {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = req.get("id").cloned()?;
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": blazar_mcp::fleet::SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        })),
        "tools/list" => Ok(blazar_mcp::tools::manifest()),
        "tools/call" => call(st, grant, req.get("params")).await,
        "ping" => Ok(json!({})),
        other => Err(format!("Unsupported method: {other}")),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(message) => json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32603, "message": message }
        }),
    })
}

fn workspace_args(name: &str, args: &Value) -> Result<Vec<String>, String> {
    let keys: &[&str] = match name {
        "copy_files" => &["from_workspace_id", "to_workspace_id"],
        _ => &["workspace_id"],
    };
    keys.iter()
        .map(|k| {
            args.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    format!("Workers must pass {k} to {name}, and it must be in your claims")
                })
        })
        .collect()
}

pub async fn allowed(st: &Shared, caller: &Caller, name: &str, args: &Value) -> Result<(), String> {
    if caller.is_lead() {
        return Ok(());
    }
    if WORKER_DENIED_TOOLS.contains(&name) {
        return Err(format!(
            "Workers can't use {name}; to hand off work, send_message to the lead bot"
        ));
    }
    if WORKER_OWN_JOB_TOOLS.contains(&name) {
        let id = args
            .get("job_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let job = crate::bots::jobs::get(st, id).await;
        if job.as_ref().and_then(|j| j.bot_id.as_deref()) != Some(caller.bot.as_str()) {
            return Err(format!(
                "Background job {id} wasn't started by you; workers can only view and stop their own background jobs"
            ));
        }
        if name == "job_kill"
            && let Some(j) = &job
        {
            crate::bots::jobs::may_kill(j, Some(caller))?;
        }
    }
    if WORKER_WRITE_TOOLS.contains(&name) {
        for ws in workspace_args(name, args)? {
            crate::bots::claims::may_use(st, caller, &ws).await?;
        }
    }
    Ok(())
}

async fn call(st: &Shared, grant: Option<&Grant>, params: Option<&Value>) -> Result<Value, String> {
    let params = params.ok_or("tools/call is missing params")?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("Missing tool name")?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let caller = grant.and_then(|g| g.caller.clone());
    if let Some(c) = &caller {
        allowed(st, c, name, &args).await?;
    }
    let tool = blazar_mcp::tools::find(name).ok_or_else(|| format!("Unknown tool: {name}"))?;
    let (method, path, mut body) = (tool.build)(&args).map_err(|error| error.to_string())?;
    if let Some(g) = grant
        && caller.is_none()
    {
        inherit(st, g.session, name, &args, &mut body).await;
    }
    let mut extra = Vec::new();
    if let Some(c) = &caller {
        let (k, v) = crate::bots::api::caller_header(c);
        extra.push((k, v));
    }
    if let Some(g) = grant {
        extra.push((
            crate::bots::jobs::SESSION_HEADER.to_owned(),
            g.session.to_string(),
        ));
    }
    let (ok, text) = internal_request(st, method, &path, body, &extra).await?;
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "isError": !ok,
    }))
}

struct Origin {
    workspace: String,
    assistant: bool,
    mode: Option<String>,
}

async fn origin(st: &Shared, session: SessionId) -> Option<Origin> {
    let row = sqlx::query(
        "SELECT w.id, w.kind, json_extract(s.request, '$.permission_mode') AS requested FROM sessions s
         JOIN workspaces w ON w.id = s.workspace_id
         WHERE s.id = ?1",
    )
    .bind(session.to_string())
    .fetch_optional(st.db.pool())
    .await
    .ok()??;
    let payloads: Vec<String> =
        sqlx::query_scalar("SELECT payload FROM events WHERE session_id = ?1 ORDER BY seq LIMIT 8")
            .bind(session.to_string())
            .fetch_all(st.db.pool())
            .await
            .unwrap_or_default();
    let started = payloads.iter().find_map(|p| {
        match serde_json::from_str::<blazar_core_types::EntryKind>(p).ok()? {
            blazar_core_types::EntryKind::SessionStarted {
                permission_mode, ..
            } => permission_mode,
            _ => None,
        }
    });
    let requested: Option<String> = row.try_get("requested").ok().flatten();
    let mode = inherited_mode(started.as_deref(), requested.as_deref());
    Some(Origin {
        workspace: row.try_get("id").ok()?,
        assistant: row.try_get::<String, _>("kind").ok()? == "assistant",
        mode,
    })
}

/// The mode a dispatched send_prompt inherits, in the caller vocabulary.
/// A Codex session reports its sandbox (`readOnly` / `workspaceWrite`), not a
/// permission mode; with remote hands that sandbox is always `readOnly` and
/// says nothing about what the session may do. So a Codex report only counts
/// when the session was started without a mode of its own.
fn inherited_mode(started: Option<&str>, requested: Option<&str>) -> Option<String> {
    let codex_report = started.is_some_and(|m| {
        matches!(
            m,
            "readOnly"
                | "workspaceWrite"
                | "dangerFullAccess"
                | "read-only"
                | "workspace-write"
                | "danger-full-access"
        )
    });
    let requested = requested.and_then(blazar_runtime::permission::neutral);
    if codex_report {
        return requested.map(str::to_owned);
    }
    started
        .and_then(blazar_runtime::permission::neutral)
        .or(requested)
        .map(str::to_owned)
}

/// 会话派出去的活默认跟着派活的会话走：权限模式照搬，新工作区挂在它名下。
async fn inherit(
    st: &Shared,
    session: SessionId,
    name: &str,
    args: &Value,
    body: &mut Option<Value>,
) {
    if !matches!(name, "send_prompt" | "create_workspace") {
        return;
    }
    let Some(o) = origin(st, session).await else {
        return;
    };
    match (name, body.as_mut()) {
        ("send_prompt", Some(b)) if b.get("permission_mode").is_none_or(Value::is_null) => {
            if let Some(mode) = o.mode {
                if mode == "bypassPermissions" {
                    b["inherited_full_access"] = json!(true);
                }
                b["permission_mode"] = json!(mode);
            }
        }
        ("create_workspace", Some(b)) => {
            let standalone = args["standalone"].as_bool().unwrap_or(false);
            b["agent"] = json!(true);
            if let Some(fields) = b.as_object_mut() {
                fields.remove("standalone");
            }
            if !o.assistant && !standalone {
                b["parent"] = json!(o.workspace);
            }
            if standalone
                && !o.assistant
                && b["project"].as_str().is_none_or(str::is_empty)
                && let Some(p) = sqlx::query_scalar::<_, String>(
                    "SELECT p.name FROM workspaces w JOIN projects p ON p.id = w.project_id WHERE w.id = ?1",
                )
                .bind(&o.workspace)
                .fetch_optional(st.db.pool())
                .await
                .ok()
                .flatten()
            {
                b["project"] = json!(p);
            }
        }
        _ => {}
    }
}

async fn internal_request(
    st: &Shared,
    method: &str,
    path: &str,
    body: Option<Value>,
    extra_headers: &[(String, String)],
) -> Result<(bool, String), String> {
    let base = crate::office::HUB_URL
        .get()
        .ok_or("Hub address is not ready yet")?;
    let token = st.auth.get().ok_or("Hub session is not ready yet")?.token();
    let method: reqwest::Method = method
        .parse()
        .map_err(|_| format!("Unsupported method {method}"))?;
    let mut request = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?
        .request(method, format!("{base}{path}"))
        .bearer_auth(token);
    for (k, v) in extra_headers {
        request = request.header(k, v);
    }
    if let Some(body) = body {
        request = request
            .header("Content-Type", "application/json")
            .body(body.to_string());
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Can't reach the hub: {error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("Failed to read the hub response: {error}"))?;
    if status.is_success() {
        Ok((true, text))
    } else {
        Ok((false, format!("Hub returned {status}: {}", text.trim())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_mode_never_passes_on_a_codex_sandbox() {
        // A Codex dispatcher reports its sandbox; with remote hands always readOnly.
        assert_eq!(
            inherited_mode(Some("readOnly"), Some("auto")).as_deref(),
            Some("auto")
        );
        assert_eq!(inherited_mode(Some("workspaceWrite"), None), None);
        assert_eq!(
            inherited_mode(Some("readOnly"), Some("workspaceWrite")).as_deref(),
            Some("acceptEdits")
        );
        // Claude reports its permission mode, which wins over the request.
        assert_eq!(
            inherited_mode(Some("acceptEdits"), Some("plan")).as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(
            inherited_mode(None, Some("bypassPermissions")).as_deref(),
            Some("bypassPermissions")
        );
        assert_eq!(inherited_mode(Some("yolo"), None), None);
    }

    #[test]
    fn briefing_lists_every_child_with_its_id() {
        assert!(briefing("p", &[]).is_empty());
        let text = briefing(
            "parent-1",
            &[Child {
                id: "child-1".into(),
                name: "orbit @ gpu-1".into(),
                node: "gpu-1".into(),
                path: "/data/orbit".into(),
            }],
        );
        assert!(text.contains("parent-1") && text.contains("child-1"));
        assert!(text.contains("gpu-1") && text.contains("/data/orbit"));
        assert!(text.contains("send_prompt") && text.contains("copy_files"));
    }

    #[tokio::test]
    async fn failed_reopen_preserves_the_port_for_the_next_retry() {
        let fleet = FleetState::default();
        // The invalid alias fails validation before an ssh process can start.
        assert!(fleet.reopen("-invalid", 4242, 30000).await.is_err());
        for _ in 0..2 {
            let attempts = fleet.repair_tunnels(4242).await;
            assert_eq!(attempts.len(), 1);
            assert!(attempts[0].1.is_err());
            assert_eq!(fleet.tunnels.lock().await["-invalid"].port, 30000);
        }
    }

    /// A node whose remote ports may still be held by a tunnel the previous
    /// hub left behind: such a port takes connections and forwards them to a
    /// local port nobody listens on any more.
    #[derive(Default)]
    struct Node {
        /// Remote port -> the local port it forwards to.
        ports: Mutex<HashMap<u16, u16>>,
        /// Ports a leftover tunnel holds; ssh can't bind them.
        leftovers: Mutex<Vec<u16>>,
        /// Like the old race: report the old port as rebuilt even though ssh
        /// lost it to the leftover.
        claims_success: bool,
        next: Mutex<u16>,
        /// The local port this hub's relay listens on now.
        relay: u16,
    }

    impl Node {
        fn leftover(&self, remote: u16, dead_local: u16) {
            self.ports.lock().unwrap().insert(remote, dead_local);
            self.leftovers.lock().unwrap().push(remote);
        }

        fn leftover_ends(&self, remote: u16) {
            self.ports.lock().unwrap().remove(&remote);
            self.leftovers.lock().unwrap().retain(|p| *p != remote);
        }
    }

    fn waiting_child() -> tokio::process::Child {
        tokio::process::Command::new("sleep")
            .arg("600")
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    impl TunnelOps for Node {
        fn open<'a>(
            &'a self,
            _node: &'a str,
            relay_port: u16,
            wanted: Option<u16>,
        ) -> BoxFuture<'a, anyhow::Result<Tunnel>> {
            Box::pin(async move {
                let port = match wanted {
                    Some(p) => p,
                    None => {
                        let mut next = self.next.lock().unwrap();
                        *next += 1;
                        40000 + *next
                    }
                };
                if self.leftovers.lock().unwrap().contains(&port) {
                    if !self.claims_success {
                        anyhow::bail!("remote port forwarding failed for listen port {port}");
                    }
                } else {
                    self.ports.lock().unwrap().insert(port, relay_port);
                }
                Ok(Tunnel::new(port, Some(waiting_child())))
            })
        }

        fn probe<'a>(&'a self, _node: &'a str, port: u16, nonce: &'a str) -> BoxFuture<'a, bool> {
            Box::pin(async move {
                !nonce.is_empty() && self.ports.lock().unwrap().get(&port) == Some(&self.relay)
            })
        }
    }

    fn running_on(fleet: &FleetState, node: &str, port: u16) -> SessionId {
        let session = SessionId::new();
        fleet.issue_on(session, node, Some(port), None).unwrap();
        session
    }

    /// 2026-11-23, sim-pro6000x8-1: the desktop restarted while the old ssh
    /// still held remote 46177 → 57251 (dead). The new hub kept writing
    /// 46177 into new sessions' MCP config and every one failed.
    #[tokio::test]
    async fn after_a_restart_a_leftover_tunnels_port_is_never_handed_out() {
        for claims_success in [true, false] {
            let node = Arc::new(Node {
                claims_success,
                relay: 51650,
                ..Node::default()
            });
            node.leftover(46177, 57251);
            let fleet = FleetState::with_ops(node.clone());
            let before = running_on(&fleet, "sim", 46177);

            // Restoring the running sessions' port fails instead of pretending.
            assert!(fleet.reopen("sim", 51650, 46177).await.is_err());
            assert!(fleet.fleet_down(before), "the UI flags the running session");

            // A new session gets a port that verifiably reaches this hub.
            let port = fleet.working_port("sim", 51650).await.unwrap();
            assert_ne!(port, 46177);
            assert!(node.probe("sim", port, &fleet.nonce).await);
            let after = running_on(&fleet, "sim", port);
            assert!(!fleet.fleet_down(after));
            assert!(fleet.fleet_down(before));

            // Once the leftover is gone the old port comes back for the
            // sessions that were started on it.
            node.leftover_ends(46177);
            fleet.repair_tunnels(51650).await;
            assert!(!fleet.fleet_down(before), "claims_success={claims_success}");
            assert!(!fleet.fleet_down(after));
        }
    }

    /// With the leftover ended at start (see `ssh_tunnels::reap`), the port
    /// the running sessions were given is restored and nothing is flagged.
    #[tokio::test]
    async fn after_a_restart_the_old_port_is_restored_once_the_leftover_is_ended() {
        let node = Arc::new(Node {
            relay: 51650,
            ..Node::default()
        });
        let fleet = FleetState::with_ops(node.clone());
        let before = running_on(&fleet, "sim", 46177);
        fleet.reopen("sim", 51650, 46177).await.unwrap();
        assert!(!fleet.fleet_down(before));
        assert_eq!(fleet.working_port("sim", 51650).await.unwrap(), 46177);
    }

    /// A tunnel that is up but forwards somewhere else (the relay moved, the
    /// far end got rebound) is caught by the probe and rebuilt.
    #[tokio::test]
    async fn a_live_tunnel_that_no_longer_reaches_this_hub_is_rebuilt() {
        let node = Arc::new(Node {
            relay: 51650,
            ..Node::default()
        });
        let fleet = FleetState::with_ops(node.clone());
        let port = fleet.working_port("sim", 51650).await.unwrap();
        let session = running_on(&fleet, "sim", port);
        node.ports.lock().unwrap().insert(port, 57251);
        // Pretend the last good probe has gone stale.
        fleet.tunnels.lock().await.get_mut("sim").unwrap().checked = None;
        fleet.repair_tunnels(51650).await;
        assert_eq!(node.ports.lock().unwrap()[&port], 51650);
        assert!(!fleet.fleet_down(session));
    }

    /// Live check of the real ssh path against a node in `~/.ssh/config`:
    /// `BLAZAR_TEST_SSH_NODE=host cargo test -p blazar-hub -- --ignored live_`.
    /// A leftover tunnel (forwarding to a dead local port) holds a remote
    /// port; the hub must not hand that port out and must move to one that a
    /// probe from the node proves reaches its relay.
    #[tokio::test]
    #[ignore = "needs an ssh host"]
    async fn live_leftover_tunnel_is_detected_over_ssh() {
        let Ok(node) = std::env::var("BLAZAR_TEST_SSH_NODE") else {
            return;
        };
        let fleet = Arc::new(FleetState::default());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let relay = listener.local_addr().unwrap().port();
        let nonce = fleet.nonce.clone();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                PROBE_PATH,
                axum::routing::get(move || {
                    let n = nonce.clone();
                    async move { n }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        // The leftover: forwards to a local port nobody listens on.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let leftover = open_tunnel(&node, dead_port, None).await.unwrap();
        let held = leftover.port;
        assert!(!probe_tunnel(&node, held, &fleet.nonce).await);
        // ssh can't take the held port, and says so instead of pretending.
        assert!(open_tunnel(&node, relay, Some(held)).await.is_err());
        assert!(fleet.reopen(&node, relay, held).await.is_err());
        let port = fleet.working_port(&node, relay).await.unwrap();
        assert_ne!(port, held);
        assert!(probe_tunnel(&node, port, &fleet.nonce).await);
        // With the leftover gone, the held port is restored for old sessions.
        let old = running_on(&fleet, &node, held);
        drop(leftover);
        tokio::time::sleep(Duration::from_secs(2)).await;
        fleet.repair_tunnels(relay).await;
        assert!(!fleet.fleet_down(old));
        assert!(probe_tunnel(&node, held, &fleet.nonce).await);
    }

    #[test]
    fn a_probe_only_counts_with_this_hubs_nonce() {
        let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 20\r\n\r\nblazar-fleet-abc";
        assert!(probe_answered(ok, "blazar-fleet-abc"));
        assert!(!probe_answered(ok, "blazar-fleet-def"));
        assert!(!probe_answered(b"", "blazar-fleet-abc"));
        assert!(!probe_answered(
            b"HTTP/1.1 405 Method Not Allowed\r\n\r\nblazar-fleet-abc",
            "blazar-fleet-abc"
        ));
    }

    #[test]
    fn reads_the_port_ssh_allocated() {
        assert_eq!(
            allocated_port("Allocated port 43211 for remote forward to 127.0.0.1:50870"),
            Some(43211)
        );
        assert_eq!(
            allocated_port("Warning: Permanently added 'x' to the list of known hosts."),
            None
        );
        assert_eq!(allocated_port("Allocated port x for remote forward"), None);
    }

    #[test]
    fn tokens_are_per_session_and_can_be_revoked() {
        let fleet = FleetState::default();
        let a = SessionId::new();
        let b = SessionId::new();
        let first = fleet.issue(a, "gpu-1", None).unwrap();
        let second = fleet.issue(a, "gpu-1", None).unwrap();
        assert_ne!(first, second);
        assert!(fleet.grant(&first).is_none(), "重新签发后旧令牌作废");
        assert_eq!(fleet.grant(&second).unwrap().node, "gpu-1");
        let caller = Caller {
            bot: "b1".into(),
            handle: "trainer".into(),
            role: "worker".into(),
            session: Some(b.to_string()),
        };
        let other = fleet.issue(b, "gpu-2", Some(caller.clone())).unwrap();
        assert!(fleet.grant(&other[..63]).is_none());
        assert!(fleet.grant(&format!("{other}0")).is_none());
        assert_eq!(fleet.grant(&other).unwrap().caller, Some(caller));
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(fleet.revoke(a));
        assert!(fleet.grant(&second).is_none());
        assert!(fleet.grant(&other).is_some());
    }

    #[tokio::test]
    async fn grants_of_running_sessions_survive_a_hub_restart() {
        let root = tempfile::tempdir().unwrap();
        crate::ensure_private_dir(root.path()).unwrap();
        let path = root.path().join("hub.sqlite");
        let open = |db: blazar_db::Db| {
            crate::state::AppState::with_services(
                db,
                "local".into(),
                None,
                crate::mesh::MeshCtx::new(None, root.path().to_path_buf()),
                crate::services::Services::Isolated,
            )
        };
        let st = open(blazar_db::Db::open(&path).await.unwrap());
        let live = SessionId::new();
        let done = SessionId::new();
        for setup in [
            "INSERT INTO nodes (id, name, transport, status, created_at)
             VALUES ('n', 'local', 'local', 'online', 't')",
            "INSERT INTO workspaces (id, node_id, name, path, created_at)
             VALUES ('w', 'n', 'w', '/w', 't')",
        ] {
            sqlx::query(setup).execute(st.db.pool()).await.unwrap();
        }
        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, runtime_kind, status, created_at, run_dir)
             VALUES (?1, 'w', 'claude_cli', 'running', 't', '/tmp/run'),
                    (?2, 'w', 'claude_cli', 'done', 't', NULL)",
        )
        .bind(live.to_string())
        .bind(done.to_string())
        .execute(st.db.pool())
        .await
        .unwrap();
        let caller = Caller {
            bot: "b1".into(),
            handle: "trainer".into(),
            role: "lead".into(),
            session: Some(live.to_string()),
        };
        let token = st.fleet.issue(live, "local", Some(caller.clone())).unwrap();
        remember(&st, &token).await;
        let gone = st.fleet.issue(done, "gpu-1", None).unwrap();
        remember(&st, &gone).await;
        let stored: Vec<String> = sqlx::query_scalar("SELECT token_sha256 FROM fleet_grants")
            .fetch_all(st.db.pool())
            .await
            .unwrap();
        assert_eq!(stored.len(), 2);
        assert!(!stored.contains(&token) && !stored.contains(&gone));
        drop(st);

        let st = open(blazar_db::Db::open(&path).await.unwrap());
        assert!(st.fleet.grant(&token).is_none());
        restore(&st).await;
        let back = st.fleet.grant(&token).unwrap();
        assert_eq!(
            (back.session, back.node.as_str(), back.caller),
            (live, "local", Some(caller))
        );
        assert!(st.fleet.grant(&gone).is_none());
        let count = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM fleet_grants")
                .fetch_one(st.db.pool())
                .await
                .unwrap()
        };
        assert_eq!(count().await, 1);
        revoke(&st, live).await;
        assert!(st.fleet.grant(&token).is_none());
        assert_eq!(count().await, 0);
    }

    #[tokio::test]
    async fn workers_are_scoped_and_leads_are_not() {
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let st = crate::state::AppState::with_services(
            db,
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, root.path().to_path_buf()),
            crate::services::Services::Isolated,
        );
        sqlx::query(
            "INSERT INTO agents (id, name, runtime, created_at, updated_at)
             VALUES ('a', 'x', 'claude', '2026-10-13T00:00:00Z', '2026-10-13T00:00:00Z')",
        )
        .execute(st.db.pool())
        .await
        .unwrap();
        let bot = crate::bots::create(
            &st,
            crate::bots::NewBot {
                handle: "w".into(),
                agent_id: "a".into(),
                home_path: Some(root.path().join("w").display().to_string()),
                ..crate::bots::NewBot::default()
            },
        )
        .await
        .unwrap();
        let worker = Caller {
            bot: bot.id.clone(),
            handle: "w".into(),
            role: "worker".into(),
            session: None,
        };
        let lead = Caller {
            role: "lead".into(),
            ..worker.clone()
        };
        assert!(
            allowed(&st, &worker, "fleet_status", &json!({}))
                .await
                .is_ok()
        );
        assert!(
            allowed(&st, &worker, "send_message", &json!({ "to": "x" }))
                .await
                .is_ok()
        );
        assert!(
            allowed(&st, &worker, "create_task", &json!({}))
                .await
                .is_err()
        );
        assert!(
            allowed(
                &st,
                &worker,
                "send_prompt",
                &json!({ "workspace_id": "other" })
            )
            .await
            .is_err()
        );
        assert!(
            allowed(
                &st,
                &worker,
                "send_prompt",
                &json!({ "workspace_id": bot.home_ws_id })
            )
            .await
            .is_ok(),
            "自己的家工作区可以"
        );
        assert!(
            allowed(
                &st,
                &lead,
                "send_prompt",
                &json!({ "workspace_id": "other" })
            )
            .await
            .is_ok()
        );
        crate::bots::claims::create(
            &st,
            crate::bots::claims::NewClaim {
                scope: "repo".into(),
                workspace_id: Some(bot.home_ws_id.clone()),
                ..crate::bots::claims::NewClaim::default()
            },
            Some(&worker),
        )
        .await
        .unwrap();
        assert!(
            allowed(
                &st,
                &worker,
                "copy_files",
                &json!({ "from_workspace_id": bot.home_ws_id, "to_workspace_id": "elsewhere" })
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn remote_relay_exposes_only_authorized_session_tools() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let root = tempfile::tempdir().unwrap();
        let st = crate::state::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, root.path().to_owned()),
            crate::services::Services::Isolated,
        );
        let relay = relay_router(&st);
        let sid = SessionId::new();
        let token = st.fleet.issue(sid, "fixture", None).unwrap();
        let post = |path: &str, auth: Option<&str>| {
            let mut request = Request::post(path);
            if let Some(token) = auth {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            relay.clone().oneshot(
                request
                    .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
                    .unwrap(),
            )
        };
        assert_eq!(
            post(PATH, None).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(PATH, Some(&token)).await.unwrap().status(),
            StatusCode::OK
        );
        for path in ["/api/accounts", "/api/auth/session", "/"] {
            assert_eq!(
                post(path, Some(&token)).await.unwrap().status(),
                StatusCode::NOT_FOUND
            );
        }
        st.fleet.revoke(sid).await;
        assert_eq!(
            post(PATH, Some(&token)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn http_endpoint_speaks_json_rpc() {
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let st = crate::state::AppState::with_services(
            db,
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, root.path().to_path_buf()),
            crate::services::Services::Isolated,
        );
        let token = st.fleet.issue(SessionId::new(), "fixture", None).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let post = |body: Value| {
            let headers = headers.clone();
            let st = st.clone();
            async move {
                let response = mcp_http(State(st), headers, Bytes::from(body.to_string())).await;
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };
        let (status, init) = post(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "blazar-fleet");
        let (status, _) =
            post(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (_, list) = post(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"copy_files") && names.contains(&"send_prompt"));
        assert!(names.contains(&"send_message") && names.contains(&"fleet_status"));
        assert!(names.contains(&"spawn_bot"));
        let (_, unknown) = post(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "nope" } })).await;
        assert_eq!(unknown["error"]["code"], -32603);
        let (_, batch) = post(json!([
            { "jsonrpc": "2.0", "id": 4, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" }
        ]))
        .await;
        assert_eq!(batch.as_array().unwrap().len(), 1);
        assert_eq!(batch[0]["id"], 4);
    }
}
