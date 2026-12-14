use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
#[cfg(test)]
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use blazar_transport::ExecSpec;
use futures::TryStreamExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OnceCell};

use crate::api::Shared;

pub struct Proxy {
    port: u16,
    key: Vec<u8>,
    /// Codex upstream; may need the machine's own proxy to reach its API.
    client: reqwest::Client,
    /// Claude endpoint upstream. Ignores every proxy setting: Claude traffic
    /// leaves only the way its endpoint says (the AMA tunnel), never through a
    /// proxy this process happened to inherit.
    claude_client: reqwest::Client,
    ca_pem: Option<String>,
}

/// The HTTP client for anything that carries Claude traffic: no proxy from
/// the environment or the system is ever used.
pub fn claude_upstream_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("建 HTTP 客户端失败：{e}"))
}

struct Tunnel {
    port: u16,
    child: tokio::process::Child,
    /// Kept apart: `Child::id` is gone once the exit has been reaped.
    pid: Option<u32>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        crate::ssh_tunnels::forget(self.pid);
    }
}

type NetEnv = Vec<(String, String)>;

#[derive(Default)]
pub struct ProxyState {
    proxy: OnceCell<Arc<Proxy>>,
    /// Why the proxy is not listening, while it is not. Cleared once it is.
    start_error: std::sync::Mutex<Option<String>>,
    tunnels: Mutex<HashMap<String, Tunnel>>,
    watched: Mutex<std::collections::HashSet<String>>,
    net_env: Mutex<HashMap<String, (std::time::Instant, NetEnv)>>,
    #[cfg(unix)]
    pub(crate) egress: Mutex<HashMap<String, Arc<Mutex<crate::workspace_bridge::ssh::Master>>>>,
}

const NET_KEYS: &[&str] = &["http_proxy", "https_proxy", "all_proxy", "no_proxy"];
const NET_ENV_TTL: Duration = Duration::from_secs(600);

// The bootstrap redirects the output of both login and interactive startup
// files on the source machine. Descriptor 3 carries only the framed result.
const NET_ENV_BOOTSTRAP: &str = r#"exec 3>&1 </dev/null >/dev/null 2>&1
exec "$@""#;

// Bash 3 (macOS) supports compgen -e and indirect expansion. Enumerate names
// on the source: only expand the value after matching a proxy variable.
const NET_ENV_FILTER: &str = r#"builtin set +x
LC_ALL=C
builtin shopt -s nocasematch || exit 1
builtin printf 'blazar-net-env/1\0' >&3 || exit 1
blazar_proxy_bytes=0
while IFS= builtin read -r blazar_proxy_key; do
    case "$blazar_proxy_key" in
        http_proxy|https_proxy|all_proxy|no_proxy)
            blazar_proxy_value=${!blazar_proxy_key}
            case "$blazar_proxy_value" in ''|*[[:cntrl:]]*) continue ;; esac
            (( blazar_proxy_bytes += ${#blazar_proxy_key} + ${#blazar_proxy_value} + 2 ))
            (( blazar_proxy_bytes <= 524288 )) || exit 1
            builtin printf '%s=%s\n' "$blazar_proxy_key" "$blazar_proxy_value" >&3 || exit 1
            ;;
    esac
done < <(builtin compgen -e)
builtin printf '\0end' >&3"#;

fn net_env_probe(remote: bool) -> ExecSpec {
    // A Windows notebook can use its existing Bash installation. SSH workspace
    // nodes and POSIX notebooks use the system interpreter.
    let program = if cfg!(windows) && !remote {
        "bash"
    } else {
        "/bin/bash"
    };
    let spec = ExecSpec::new(program).args([
        "--noprofile",
        "--norc",
        "-p",
        "-c",
        NET_ENV_BOOTSTRAP,
        "blazar",
        "/bin/bash",
    ]);
    if remote {
        spec.args([
            "-lc",
            r#"exec /bin/bash -ic "$1""#,
            "blazar",
            NET_ENV_FILTER,
        ])
    } else {
        spec.args(["-ic", NET_ENV_FILTER])
    }
}

fn parse_net_env_frame(stdout: &str) -> Option<NetEnv> {
    let payload = stdout
        .strip_prefix("blazar-net-env/1\0")?
        .strip_suffix("\0end")?;
    if payload.len() > 524_288
        || payload.contains('\0')
        || (!payload.is_empty() && !payload.ends_with('\n'))
        || !payload.split_terminator('\n').all(|line| {
            line.split_once('=').is_some_and(|(k, v)| {
                NET_KEYS.contains(&k.to_ascii_lowercase().as_str())
                    && !v.is_empty()
                    && !v.chars().any(char::is_control)
            })
        })
    {
        return None;
    }
    Some(parse_net_env(payload))
}

#[must_use]
pub fn parse_net_env(env_dump: &str) -> NetEnv {
    let mut out: NetEnv = env_dump
        .lines()
        .filter_map(|l| l.split_once('='))
        .filter(|(k, v)| NET_KEYS.contains(&k.to_ascii_lowercase().as_str()) && !v.is_empty())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn point_at_proxy(
    env: &mut std::collections::BTreeMap<String, String>,
    port: u16,
    secret: String,
) {
    env.insert(
        "ANTHROPIC_BASE_URL".into(),
        format!("http://127.0.0.1:{port}"),
    );
    env.insert("ANTHROPIC_AUTH_TOKEN".into(), secret);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("CLAUDE_CODE_OAUTH_TOKEN");
    // Nothing but the base URL may leave: no bootstrap, telemetry or update
    // call from this machine's own egress.
    env.extend(
        crate::accounts::endpoint::QUIET_ENV
            .iter()
            .map(|k| ((*k).to_owned(), "1".to_owned())),
    );
}

/// Variables a Claude session may never carry: a proxy would give the CLI a
/// second way out besides its AMA-backed base URL, and a key or OAuth token
/// would let it reach Anthropic on its own. Matched case-insensitively.
pub const CLAUDE_FORBIDDEN_ENV: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// Strips what a Claude session may not carry, marks it unset for cmd.sh (so
/// nothing inherited from the machine's login shell survives either), and
/// then checks the result. An error means a forbidden variable is still
/// there (for example handed in as an env file); the session must not start.
pub fn guard_claude_env(
    env: &mut std::collections::BTreeMap<String, String>,
    env_files: &std::collections::BTreeMap<String, std::path::PathBuf>,
    unset: &mut std::collections::BTreeSet<String>,
) -> Result<(), String> {
    let forbidden = |k: &str| {
        CLAUDE_FORBIDDEN_ENV
            .iter()
            .any(|f| f.eq_ignore_ascii_case(k))
    };
    env.retain(|k, _| !forbidden(k));
    for k in CLAUDE_FORBIDDEN_ENV {
        unset.insert(k.to_owned());
        unset.insert(k.to_ascii_lowercase());
    }
    let left: Vec<&str> = env
        .keys()
        .chain(env_files.keys())
        .map(String::as_str)
        .filter(|k| forbidden(k))
        .collect();
    if !left.is_empty() {
        return Err(format!(
            "Claude 会话不能带 {}：Claude 只能经账号绑定的 AMA 出去",
            left.join("、")
        ));
    }
    match env.get("ANTHROPIC_BASE_URL") {
        Some(url) if loopback_url(url) => Ok(()),
        Some(url) => Err(format!(
            "Claude 会话的 ANTHROPIC_BASE_URL 必须是本机隧道（127.0.0.1 / localhost），现在是 {url}"
        )),
        None => Err("Claude 会话没有指向 AMA 隧道的 ANTHROPIC_BASE_URL，不能启动".into()),
    }
}

fn loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"));
    rest.is_some_and(|r| {
        let host = r.split(['/', '?', '#']).next().unwrap_or_default();
        let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
        matches!(host, "127.0.0.1" | "localhost" | "[::1]")
    })
}

/// Whether a session's environment needs loopback kept off any proxy: it
/// carries proxy settings (for example a workspace machine's shell proxy), or
/// its Claude endpoint is a loopback tunnel. Claude Code does not exempt
/// 127.0.0.1 or localhost by itself, so without NO_PROXY a request for
/// http://127.0.0.1:7890 would go to the workspace proxy instead of the tunnel.
#[must_use]
pub fn needs_loopback_bypass(
    env: &std::collections::BTreeMap<String, String>,
    base_url: Option<&str>,
) -> bool {
    let proxied = env.iter().any(|(k, v)| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "http_proxy" | "https_proxy" | "all_proxy"
        ) && !v.trim().is_empty()
    });
    let loopback = base_url
        .and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|h| matches!(h.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1"));
    proxied || loopback
}

pub fn bypass_loopback(env: &mut std::collections::BTreeMap<String, String>) {
    let mut list: Vec<String> = ["NO_PROXY", "no_proxy"]
        .iter()
        .filter_map(|k| env.get(*k))
        .flat_map(|v| v.split(','))
        .map(|x| x.trim().to_owned())
        .filter(|x| !x.is_empty())
        .collect();
    for h in ["127.0.0.1", "localhost"] {
        if !list.iter().any(|x| x == h) {
            list.push(h.to_owned());
        }
    }
    let mut seen = std::collections::HashSet::new();
    list.retain(|x| seen.insert(x.clone()));
    let v = list.join(",");
    env.insert("NO_PROXY".into(), v.clone());
    env.insert("no_proxy".into(), v);
}

pub async fn node_net_env(st: &Shared, node: &str) -> NetEnv {
    if let Some((at, env)) = st.proxy.net_env.lock().await.get(node)
        && at.elapsed() < NET_ENV_TTL
    {
        return env.clone();
    }
    let t = st.transport(node);
    let probe = t.exec_without_login_shell(net_env_probe(node != "local"));
    let env = match tokio::time::timeout(Duration::from_secs(20), probe).await {
        Ok(Ok(out)) if out.code == 0 => parse_net_env_frame(&out.stdout),
        _ => None,
    };
    let Some(env) = env else { return Vec::new() };
    st.proxy
        .net_env
        .lock()
        .await
        .insert(node.to_owned(), (std::time::Instant::now(), env.clone()));
    env
}

fn data_dir(st: &Shared) -> PathBuf {
    st.mesh_ctx
        .staging_dir
        .parent()
        .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf)
}

fn load_ca_key(dir: &std::path::Path) -> Result<String, String> {
    let path = dir.join("proxy-ca.key");
    if let Ok(k) = std::fs::read_to_string(&path)
        && rcgen::KeyPair::from_pem(&k).is_ok()
    {
        return Ok(k);
    }
    let k = rcgen::KeyPair::generate()
        .map_err(|e| format!("生成代理证书密钥失败：{e}"))?
        .serialize_pem();
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    blazar_core_types::private_storage::open(&path, &opts)
        .and_then(|mut f| f.write_all(k.as_bytes()))
        .map_err(|e| format!("保存代理证书密钥失败：{e}"))?;
    Ok(k)
}

async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use hyper_util::service::TowerToHyperService;
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let (app, tls) = (app.clone(), tls.clone());
        tokio::spawn(async move {
            let mut first = [0u8; 1];
            let is_tls = matches!(tcp.peek(&mut first).await, Ok(1) if first[0] == 0x16);
            let svc = TowerToHyperService::new(app);
            let conn = Builder::new(TokioExecutor::new());
            if !is_tls {
                let _ = conn.serve_connection(TokioIo::new(tcp), svc).await;
            } else if let Some(Ok(stream)) = match tls {
                Some(t) => Some(t.accept(tcp).await),
                None => None,
            } {
                let _ = conn.serve_connection(TokioIo::new(stream), svc).await;
            }
        });
    }
}

fn load_key(dir: &std::path::Path) -> Result<Vec<u8>, String> {
    let path = dir.join("proxy.key");
    #[cfg(windows)]
    {
        blazar_core_types::private_storage::protect_directory(dir)
            .map_err(|error| error.to_string())?;
        match std::fs::symlink_metadata(&path) {
            Ok(_) => blazar_core_types::private_storage::protect_file(&path)
                .map_err(|error| error.to_string())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    if let Ok(k) = std::fs::read(&path)
        && k.len() == 32
    {
        return Ok(k);
    }
    let mut k = vec![0u8; 32];
    getrandom::fill(&mut k).map_err(|e| format!("生成代理密钥失败：{e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    blazar_core_types::private_storage::open(&path, &opts)
        .and_then(|mut f| f.write_all(&k))
        .map_err(|e| format!("保存代理密钥失败：{e}"))?;
    Ok(k)
}

#[must_use]
pub fn secret_for(key: &[u8], account: &str) -> String {
    let mut h = Sha256::new();
    h.update(key);
    h.update(b":");
    h.update(account.as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("blz-{hex}")
}

/// A session can compare grant generations without storing a usable proxy credential.
#[must_use]
pub fn session_credential_tag(grant: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"blazar/claude/session-credential-tag/v1\0");
    hash.update(grant.as_bytes());
    format!("{:x}", hash.finalize())
}

fn configured_port() -> u16 {
    std::env::var("BLAZAR_PROXY_PORT")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(0)
}

async fn proxy(st: &Shared) -> Result<Arc<Proxy>, String> {
    proxy_on(st, configured_port()).await
}

/// Whether the credential proxy is listening, and if not, why.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProxyStatus {
    pub listening: bool,
    pub port: Option<u16>,
    pub error: Option<String>,
}

#[must_use]
pub fn status(st: &Shared) -> ProxyStatus {
    ProxyStatus {
        listening: st.proxy.proxy.get().is_some(),
        port: st.proxy.proxy.get().map(|p| p.port),
        error: st.proxy.start_error.lock().ok().and_then(|e| e.clone()),
    }
}

/// Bring the proxy up when the hub starts instead of waiting for the first
/// session that needs it, and keep trying if it cannot (for example the port
/// is still held by the hub being replaced). Every failure is logged at ERROR
/// and shows up in `status`, so a hub without a proxy is never silent.
pub async fn start(st: Shared) {
    start_on(
        st,
        configured_port(),
        Duration::from_secs(2),
        Duration::from_secs(30),
    )
    .await;
}

async fn start_on(st: Shared, port: u16, first_delay: Duration, max_delay: Duration) {
    let mut delay = first_delay;
    loop {
        match proxy_on(&st, port).await {
            Ok(_) => return,
            Err(e) => {
                tracing::error!(target: "blazar::proxy", "凭据代理没能启动，{}秒后重试：{e}", delay.as_secs_f32());
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(max_delay);
            }
        }
    }
}

async fn proxy_on(st: &Shared, port: u16) -> Result<Arc<Proxy>, String> {
    let res = proxy_init(st, port).await;
    if let Ok(mut e) = st.proxy.start_error.lock() {
        *e = res.as_ref().err().cloned();
    }
    res
}

async fn proxy_init(st: &Shared, port: u16) -> Result<Arc<Proxy>, String> {
    st.proxy
        .proxy
        .get_or_try_init(|| async {
            let key = load_key(&data_dir(st))?;
            let tls = match load_ca_key(&data_dir(st)).and_then(|k| crate::codex_proxy::tls(&k)) {
                Ok(t) => Some(t),
                Err(e) => {
                    tracing::warn!(target: "blazar::proxy", "代理的 HTTPS 起不来，远端 Codex 用不了本机账号：{e}");
                    None
                }
            };
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .build()
                .map_err(|e| format!("建 HTTP 客户端失败：{e}"))?;
            let claude_client = claude_upstream_client()?;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|e| format!("代理监听 127.0.0.1:{port} 失败：{e}"))?;
            let port = listener.local_addr().map_err(|e| e.to_string())?.port();
            let app = Router::new().fallback(forward).with_state(st.clone());
            let ca_pem = tls.as_ref().map(|t| t.ca_pem.clone());
            tokio::spawn(serve(listener, app, tls.map(|t| t.acceptor)));
            tracing::info!(target: "blazar::proxy", "凭据代理在 127.0.0.1:{port}");
            Ok(Arc::new(Proxy {
                port,
                key,
                client,
                claude_client,
                ca_pem,
            }))
        })
        .await
        .cloned()
}

pub async fn secret(st: &Shared, account: &str) -> Result<String, String> {
    let a = crate::accounts::get(st, account)
        .await
        .ok_or("找不到选定账号")?;
    if a.provider == "claude" {
        match a.kind.as_str() {
            "endpoint" => {}
            "token" if a.native_binding_tag().is_some() => {}
            "token" => {
                return Err("Claude 订阅账号需要先登记原 AMA、已有 CLI 配置目录和登录邮箱".into());
            }
            _ => return Err("所选账号不可用".into()),
        }
    }
    if a.disabled {
        return Err("所选账号不可用".into());
    }
    Ok(secret_for(&load_key(&data_dir(st))?, &a.id))
}

pub async fn ca_pem(st: &Shared) -> Result<String, String> {
    proxy(st)
        .await?
        .ca_pem
        .clone()
        .ok_or_else(|| "凭据代理的 HTTPS 没起来".to_owned())
}

fn deny(status: StatusCode, msg: &str) -> Response {
    (
        status,
        axum::Json(
            json!({ "type": "error", "error": { "type": "authentication_error", "message": msg } }),
        ),
    )
        .into_response()
}

struct Upstream {
    client: reqwest::Client,
    token: String,
    base: String,
}

async fn upstream_for(
    st: &Shared,
    proxy: &Proxy,
    presented: &str,
) -> Result<Option<Upstream>, String> {
    // Subscription grants from earlier Hub releases must never be redeemed.
    // An endpoint key identifies just its configured API, independent of the workspace.
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, config_dir, endpoint FROM accounts
         WHERE provider = 'claude' AND auth_mode = 'endpoint' AND disabled = 0
           AND config_dir IS NOT NULL AND endpoint IS NOT NULL",
    )
    .fetch_all(st.db.pool())
    .await
    .map_err(|_| "无法读取账号配置")?;
    let Some((_, dir, endpoint)) = rows
        .into_iter()
        .find(|(id, _, _)| secret_for(&proxy.key, id) == presented)
    else {
        return Ok(None);
    };
    let e: crate::accounts::Endpoint =
        serde_json::from_str(&endpoint).map_err(|_| "接口配置无效")?;
    if crate::accounts::endpoint::points_at_anthropic(&e.base_url) {
        return Err(crate::accounts::endpoint::ANTHROPIC_DIRECT.into());
    }
    let token =
        crate::accounts::endpoint::read_key(&PathBuf::from(dir).join(crate::accounts::KEY_FILE))
            .await?;
    Ok(Some(Upstream {
        token,
        base: e.base_url,
        client: proxy.claude_client.clone(),
    }))
}

fn proxy_boxed(st: &Shared) -> futures::future::BoxFuture<'_, Result<Arc<Proxy>, String>> {
    Box::pin(proxy(st))
}

async fn forward_endpoint(up: Upstream, req: Request) -> Response {
    let method = req.method().clone();
    let path = req
        .uri()
        .path_and_query()
        .map_or("/", |x| x.as_str())
        .to_owned();
    let mut headers = req.headers().clone();
    for h in [
        "host",
        "authorization",
        "x-api-key",
        "content-length",
        "connection",
        "proxy-authorization",
        "transfer-encoding",
        "cookie",
    ] {
        headers.remove(h);
    }
    let body = match axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return deny(StatusCode::PAYLOAD_TOO_LARGE, &e.to_string()),
    };
    let url = format!("{}{}", up.base.trim_end_matches('/'), path);
    let up = match up
        .client
        .request(method, &url)
        .headers(headers)
        .bearer_auth(up.token)
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return deny(
                StatusCode::BAD_GATEWAY,
                &format!("Blazar could not reach the endpoint: {e}"),
            );
        }
    };
    let mut out = Response::builder().status(up.status());
    for (k, v) in up.headers() {
        if !matches!(
            k.as_str(),
            "connection" | "transfer-encoding" | "content-length"
        ) {
            out = out.header(k, v);
        }
    }
    let stream = up.bytes_stream().map_err(std::io::Error::other);
    out.body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| deny(StatusCode::BAD_GATEWAY, "Failed to forward the response"))
}

pub(super) async fn forward(State(st): State<Shared>, req: Request) -> Response {
    let Ok(p) = proxy_boxed(&st).await else {
        return deny(
            StatusCode::SERVICE_UNAVAILABLE,
            "Blazar credential proxy is not running",
        );
    };
    if crate::codex_proxy::is_codex_path(req.uri().path()) {
        return crate::codex_proxy::forward(&st, &p.client, &p.key, req).await;
    }
    let presented = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    if let Some(presented) = presented {
        match upstream_for(&st, &p, &presented).await {
            Err(e) => return deny(StatusCode::SERVICE_UNAVAILABLE, &e),
            Ok(Some(up)) => return forward_endpoint(up, req).await,
            Ok(None) => {}
        }
    }
    #[cfg(unix)]
    {
        crate::agent::ama_egress::forward(&st, &p.key, req).await
    }
    #[cfg(not(unix))]
    {
        deny(
            StatusCode::FORBIDDEN,
            "Claude requests must originate on the bound AMA",
        )
    }
}

fn pick_port() -> u16 {
    let mut b = [0u8; 2];
    let _ = getrandom::fill(&mut b);
    20000 + u16::from_le_bytes(b) % 40000
}

fn port_key(node: &str) -> String {
    format!("proxy.tunnel_port.{node}")
}

async fn open_tunnel(node: &str, remote: u16, local: u16) -> Result<tokio::process::Child, String> {
    use std::process::Stdio;
    blazar_transport::validate_ssh_target(node).map_err(|e| e.to_string())?;
    let resolved = blazar_transport::ssh_opts_without_forwards(node).await;
    let forward = format!("127.0.0.1:{remote}:127.0.0.1:{local}");
    let mut child = tokio::process::Command::new("ssh")
        .args([
            "-N",
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ControlPath=none",
            "-R",
            &forward,
        ])
        .args(&resolved)
        .arg("--")
        .arg(node)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("起不了 ssh：{e}"))?;
    crate::ssh_tunnels::record(&child, &forward, node);
    let pid = child.id();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(Some(_)) = child.try_wait() {
            crate::ssh_tunnels::forget(pid);
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                use tokio::io::AsyncReadExt;
                let _ = e.read_to_string(&mut err).await;
            }
            return Err(err.trim().chars().take(300).collect());
        }
    }
    Ok(child)
}

fn probe_script(port: u16) -> String {
    format!(
        "command -v curl >/dev/null 2>&1 || {{ echo nocurl; exit 0; }}\n\
         curl -s -o /dev/null -m 8 -w '%{{http_code}}' http://127.0.0.1:{port}/v1/blazar-ping 2>/dev/null || true"
    )
}

/// `nocurl` 时没法判断，当作还通着；否则取末尾的 HTTP 码，
/// 代理没带有效账号密钥会回 401，拿得到任何回应就说明隧道还活着；连不上是 `000`。
fn probe_says_up(stdout: &str) -> bool {
    let last = stdout.split_whitespace().next_back().unwrap_or("");
    last == "nocurl" || last == "401" || (last.len() == 3 && last.starts_with('2'))
}

async fn tunnel_works(st: &Shared, node: &str, port: u16) -> bool {
    match st
        .transport(node)
        .exec(ExecSpec::new("bash").arg("-lc").arg(probe_script(port)))
        .await
    {
        Ok(out) => probe_says_up(&out.stdout),
        Err(_) => false,
    }
}

pub async fn ensure_tunnel(st: &Shared, node: &str) -> Result<u16, String> {
    let local = proxy(st).await?.port;
    if node == "local" {
        return Ok(local);
    }
    #[cfg(test)]
    if st.services == crate::services::Services::Isolated {
        // Remote tunnels need a live SSH host; isolated tests stand in at the
        // notebook proxy port so launch/env assertions still exercise the path.
        return Ok(local);
    }
    let mut tunnels = st.proxy.tunnels.lock().await;
    if let Some(t) = tunnels.get_mut(node)
        && matches!(t.child.try_wait(), Ok(None))
    {
        return Ok(t.port);
    }
    tunnels.remove(node);
    let saved = crate::office::kv_get(st, &port_key(node))
        .await
        .as_u64()
        .and_then(|p| u16::try_from(p).ok());
    let mut last = String::new();
    for (i, port) in saved
        .into_iter()
        .chain(std::iter::repeat_with(pick_port))
        .take(4)
        .enumerate()
    {
        match open_tunnel(node, port, local).await {
            Ok(child) => {
                if !tunnel_works(st, node, port).await {
                    crate::ssh_tunnels::forget(child.id());
                    last = "隧道建好了但在远端访问不到".into();
                    continue;
                }
                let _ = crate::office::kv_put(st, &port_key(node), &json!(port)).await;
                let pid = child.id();
                tunnels.insert(node.to_owned(), Tunnel { port, child, pid });
                drop(tunnels);
                watch(st, node).await;
                if i > 0 {
                    tracing::info!(target: "blazar::proxy", "{node} 的隧道换到了端口 {port}");
                }
                return Ok(port);
            }
            Err(e) => last = e,
        }
    }
    Err(format!("到 {node} 的 SSH 隧道建不起来：{last}"))
}

fn ensure_boxed<'a>(
    st: &'a Shared,
    node: &'a str,
) -> futures::future::BoxFuture<'a, Result<u16, String>> {
    Box::pin(ensure_tunnel(st, node))
}

async fn watch(st: &Shared, node: &str) {
    if !st.proxy.watched.lock().await.insert(node.to_owned()) {
        return;
    }
    let (st, node) = (st.clone(), node.to_owned());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let alive = {
                let mut t = st.proxy.tunnels.lock().await;
                t.get_mut(&node)
                    .is_some_and(|t| matches!(t.child.try_wait(), Ok(None)))
            };
            if alive || tunnel_nodes(&st, Some(&node)).await.is_empty() {
                continue;
            }
            if let Err(e) = ensure_boxed(&st, &node).await {
                tracing::warn!(target: "blazar::proxy", "重建 {node} 的隧道失败：{e}");
            }
        }
    });
}

async fn tunnel_nodes(st: &Shared, node: Option<&str>) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT s.node FROM sessions s JOIN accounts a ON a.id = s.account_id
         WHERE s.status = 'running' AND a.disabled = 0 AND s.node != 'local'
           AND (?1 IS NULL OR s.node = ?1)
           AND ((a.provider = 'claude' AND a.auth_mode IN ('endpoint', 'token')) OR a.provider = 'codex')",
    )
    .bind(node)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
}

pub async fn restore(st: Shared) {
    for node in tunnel_nodes(&st, None).await {
        if let Err(e) = ensure_tunnel(&st, &node).await {
            tracing::warn!(target: "blazar::proxy", "恢复 {node} 的隧道失败：{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn ssh_targets_are_rejected_before_proxy_tunnel_setup() {
        for node in ["-invalid", "", "Alice@-invalid", "host name"] {
            assert!(super::open_tunnel(node, 30000, 30001).await.is_err());
        }
    }

    #[test]
    fn proxied_or_loopback_sessions_need_the_bypass() {
        let mut env = std::collections::BTreeMap::new();
        assert!(!super::needs_loopback_bypass(&env, None));
        assert!(!super::needs_loopback_bypass(
            &env,
            Some("https://api.deepseek.com/anthropic")
        ));
        assert!(super::needs_loopback_bypass(
            &env,
            Some("http://127.0.0.1:7890")
        ));
        assert!(super::needs_loopback_bypass(
            &env,
            Some("http://localhost:7890")
        ));
        env.insert("https_proxy".into(), "http://10.126.126.198:7897".into());
        assert!(super::needs_loopback_bypass(&env, None));
        env.clear();
        env.insert("ALL_PROXY".into(), " ".into());
        assert!(
            !super::needs_loopback_bypass(&env, None),
            "an empty proxy setting is no proxy"
        );
        env.insert("HTTP_PROXY".into(), "http://p:1".into());
        assert!(super::needs_loopback_bypass(&env, None));
    }

    #[test]
    fn loopback_bypasses_the_proxy_and_keeps_existing_entries() {
        let mut env = std::collections::BTreeMap::new();
        super::bypass_loopback(&mut env);
        assert_eq!(env["NO_PROXY"], "127.0.0.1,localhost");
        assert_eq!(env["no_proxy"], "127.0.0.1,localhost");
        let mut env = std::collections::BTreeMap::new();
        env.insert("no_proxy".into(), "10.0.0.0/8, localhost".into());
        super::bypass_loopback(&mut env);
        assert_eq!(env["NO_PROXY"], "10.0.0.0/8,localhost,127.0.0.1");
        assert_eq!(env["no_proxy"], env["NO_PROXY"]);
    }

    use super::*;

    #[tokio::test]
    async fn proxy_start_retries_loudly_until_the_port_frees_up() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let task = tokio::spawn(start_on(
            st.clone(),
            port,
            Duration::from_millis(20),
            Duration::from_millis(50),
        ));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let s = status(&st);
        assert!(!s.listening, "{s:?}");
        assert!(
            s.error.as_deref().is_some_and(|e| e.contains("失败")),
            "{s:?}"
        );
        assert!(!task.is_finished());

        drop(held);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("retry should succeed once the port is free")
            .unwrap();
        let s = status(&st);
        assert!(s.listening, "{s:?}");
        assert_eq!(s.port, Some(port));
        assert!(s.error.is_none());
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok(),
            "proxy must accept connections"
        );
    }

    // Former HMAC grant for claude-default, ama-0, sk-ant-oat01-old-fixture and key [3; 32].
    const LEGACY_SUBSCRIPTION_GRANT: &str = "blz-a0fb172c69f2286b237b19fc6a90ba584a1940303b1b5ee95adb2c6b39880db8.Qa6mLGPRj4DIVZb284IebMEccYWJDgw3IpXHmqTt9EI";

    #[test]
    fn session_tag_is_stable_and_changes_with_the_grant() {
        assert_eq!(
            session_credential_tag("fixture-grant"),
            "bed9c3aa5a364514397f20a0c811e8c748583cd7d0b8123118ed4affedf85de9"
        );
        assert_ne!(
            session_credential_tag("fixture-grant"),
            session_credential_tag("replacement-fixture-grant")
        );
    }

    #[tokio::test]
    async fn native_binding_revokes_proxy_and_authorizes_only_matching_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        let db = st.db.pool();
        let acc = "claude-default";
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-0',status='unknown',
                     config_dir=?,native_config_dir='/fixture/.claude',native_login_email='fixture@example.test' WHERE id=?")
            .bind(tmp.path().to_str().unwrap()).bind(acc).execute(db).await.unwrap();
        let account = crate::accounts::get(&st, acc).await.unwrap();
        let tag = account.native_binding_tag().unwrap();
        assert_eq!(tag.len(), 64);
        assert!(
            tag.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert!(secret(&st, acc).await.is_ok());
        let proxy = Proxy {
            port: 0,
            key: vec![3; 32],
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            claude_client: claude_upstream_client().unwrap(),
            ca_pem: None,
        };
        for rejected in [LEGACY_SUBSCRIPTION_GRANT, &tag] {
            assert!(upstream_for(&st, &proxy, rejected).await.unwrap().is_none());
        }
        let ws = blazar_core_types::WorkspaceId::new();
        let sid = blazar_core_types::SessionId::new();
        sqlx::query(
            "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
        )
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES (?,'n','work','.','0')").bind(ws.to_string()).execute(db).await.unwrap();
        sqlx::query("INSERT INTO sessions (id,workspace_id,runtime_kind,created_at,account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
                SELECT ?,id,'claude_cli','0',?,?,'ama-0',claude_location_grant FROM workspaces WHERE id=?")
            .bind(sid.to_string()).bind(acc).bind(&tag).bind(ws.to_string()).execute(db).await.unwrap();
        assert!(crate::run::session_target_matches(&st, sid, None, Some(acc)).await);
        let input = json!({"type":"user_message","text":"修复编译测试"});
        sqlx::query("INSERT INTO events (session_id,seq,ts,payload) VALUES (?,1,'0',?)")
            .bind(sid.to_string())
            .bind(input.to_string())
            .execute(db)
            .await
            .unwrap();
        crate::titles::maybe_title(st.clone(), sid, ws).await;
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT title FROM sessions WHERE id=?")
                .bind(sid.to_string())
                .fetch_one(db)
                .await
                .unwrap(),
            "修复编译测试"
        );
        let status = async || crate::accounts::get(&st, acc).await.unwrap().status;
        // Rate limits, including a rate-limited login refresh on the AMA, are
        // never read as a dead credential.
        for limited in [
            r#"API Error: 429 {"type":"error","error":{"type":"rate_limit_error","message":"Number of requests has exceeded your rate limit"}}"#,
            r#"API Error: 429 {"error":"login refresh is rate limited (429); try again later"}"#,
        ] {
            crate::accounts::note_failure(&st, sid, limited).await;
            assert_ne!(status().await, "logged_out", "{limited}");
        }
        crate::accounts::note_failure(&st, sid, "401 unauthorized").await;
        assert_eq!(status().await, "logged_out");
        sqlx::query("UPDATE accounts SET status='unknown',workspace_grant_revision=workspace_grant_revision+1 WHERE id=?").bind(acc).execute(db).await.unwrap();
        assert!(!crate::run::session_target_matches(&st, sid, None, Some(acc)).await);
        crate::accounts::note_failure(&st, sid, "401 unauthorized").await;
        assert_eq!(status().await, "unknown");
        assert!(st.proxy.proxy.get().is_none());
    }

    #[tokio::test]
    async fn proxy_rejects_all_subscription_grants_and_forwards_only_the_selected_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        let db = st.db.pool();
        let acc = "claude-default";
        let key = [3; 32];
        std::fs::write(tmp.path().join("proxy.key"), key).unwrap();
        std::fs::write(
            tmp.path().join(crate::accounts::TOKEN_FILE),
            "sk-ant-oat01-old-fixture",
        )
        .unwrap();
        sqlx::query("UPDATE accounts SET config_dir=?,auth_mode='token',egress_node='ama-0',status='unknown' WHERE id=?")
            .bind(tmp.path().to_str().unwrap()).bind(acc).execute(db).await.unwrap();
        assert!(secret(&st, acc).await.is_err());
        assert!(st.proxy.proxy.get().is_none());
        let port = ensure_tunnel(&st, "local").await.unwrap();
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let proxy_url = format!("http://127.0.0.1:{port}/v1/messages?beta=1");
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}/compat", listener.local_addr().unwrap());
        let endpoint = json!({"base_url":base,"models":["external"],"default_model":"external"});
        let dir = tmp.path().join("endpoint");
        std::fs::create_dir(&dir).unwrap();
        let api_key = dir.join(crate::accounts::KEY_FILE);
        std::fs::write(&api_key, "fixture-endpoint-key").unwrap();
        sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,config_dir,endpoint,created_at)
            VALUES('third-party','claude','fixture','endpoint',?,?,'0')")
            .bind(dir.to_str().unwrap()).bind(endpoint.to_string()).execute(db).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
        )
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES ('w','n','fixture','.','0')").execute(db).await.unwrap();
        for (id, node, account, runtime) in [
            ("s0", "unregistered", "claude-default", "claude"),
            ("s1", "remote", "third-party", "claude"),
            ("s2", "coding", "codex-default", "codex"),
            ("s3", "local", "third-party", "claude"),
        ] {
            sqlx::query("INSERT INTO sessions (id,workspace_id,node,runtime_kind,status,created_at,account_id) VALUES (?,'w',?,?,'running','0',?)")
                .bind(id).bind(node).bind(runtime).bind(account).execute(db).await.unwrap();
        }
        let mut restored = tunnel_nodes(&st, None).await;
        restored.sort();
        assert_eq!(
            restored,
            ["coding", "remote", "unregistered"],
            "订阅账号的会话也需要隧道，才能让替身密钥回到本机"
        );
        assert_eq!(
            tunnel_nodes(&st, Some("unregistered")).await,
            ["unregistered"]
        );
        let endpoint_grant = secret(&st, "third-party").await.unwrap();
        let codex_grant = secret(&st, "codex-default").await.unwrap();
        assert_eq!(codex_grant, secret_for(&key, "codex-default"));
        let send = async |grant: &str| {
            http.post(&proxy_url)
                .bearer_auth(grant)
                .header("cookie", "local")
                .header("x-api-key", "local")
                .body("fixture request")
                .send()
                .await
                .unwrap()
        };
        for invalid in [
            LEGACY_SUBSCRIPTION_GRANT,
            LEGACY_SUBSCRIPTION_GRANT.split_once('.').unwrap().0,
            &secret_for(&key, acc),
            &codex_grant,
        ] {
            assert_eq!(send(invalid).await.status(), StatusCode::UNAUTHORIZED);
        }
        let app = Router::new().fallback(|req: Request| async {
            assert_eq!(
                req.uri().path_and_query().unwrap().as_str(),
                "/compat/v1/messages?beta=1"
            );
            assert_eq!(
                req.headers()["authorization"],
                "Bearer fixture-endpoint-key"
            );
            assert!(!req.headers().contains_key("cookie"));
            assert!(!req.headers().contains_key("x-api-key"));
            assert_eq!(
                axum::body::to_bytes(req.into_body(), 1024)
                    .await
                    .unwrap()
                    .as_ref(),
                b"fixture request"
            );
            "fixture reply"
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            send(&endpoint_grant).await.text().await.unwrap(),
            "fixture reply"
        );
        std::fs::write(api_key, "sk-ant-oat01-subscription-in-wrong-file").unwrap();
        assert_eq!(
            send(&endpoint_grant).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        sqlx::query("UPDATE accounts SET disabled=1 WHERE id='third-party'")
            .execute(db)
            .await
            .unwrap();
        assert_eq!(
            send(&endpoint_grant).await.status(),
            StatusCode::UNAUTHORIZED
        );
        server.abort();
    }

    #[test]
    fn secrets_are_per_account_and_stable() {
        let k = [7u8; 32];
        let a = secret_for(&k, "acc-a");
        assert_eq!(a, secret_for(&k, "acc-a"));
        assert_ne!(a, secret_for(&k, "acc-b"));
        assert_ne!(a, secret_for(&[8u8; 32], "acc-a"), "换了密钥旧暗号就作废");
        assert!(a.starts_with("blz-") && a.len() == 4 + 64);
    }

    #[test]
    fn only_proxy_variables_are_taken_from_the_remote_shell() {
        let dump = "PATH=/usr/bin\nhttps_proxy=http://10.99.0.20:7897\nHTTPS_PROXY=http://10.99.0.20:7897\n\
                    no_proxy=localhost,127.0.0.1,10.0.0.0/8\nALL_PROXY=\nSECRET=x\nnot a var\n";
        let env = parse_net_env(dump);
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["HTTPS_PROXY", "https_proxy", "no_proxy"]);
    }

    #[cfg(unix)]
    #[test]
    fn proxy_discovery_filters_at_source_before_the_transport_receives_output() {
        use std::process::{Command, Stdio};
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join(".bashrc");
        std::fs::write(
            &rc,
            r#"printf 'startup-output-with-private-data\n'
printf 'startup-error-with-private-data\n' >&2
export CLAUDE_CODE_OAUTH_TOKEN=fixture-only
export HTTPS_PROXY='https://proxy.invalid/a?key=one&other=two'
export nO_prOxY='localhost,127.0.0.1'
export ALL_PROXY=$'invalid\nHTTP_PROXY=forged'
http_proxy=not-exported
"#,
        )
        .unwrap();
        let hook = home.path().join("non-interactive-hook");
        std::fs::write(
            &hook,
            "printf 'unexpected hook output\\n'; printf 'unexpected hook error\\n' >&2\n",
        )
        .unwrap();
        let run = |spec: &ExecSpec| {
            Command::new(&spec.program)
                .args(&spec.args)
                .env_clear()
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .env("BASH_ENV", &hook)
                .env("blazar_unrelated", "synthetic-parent-credential")
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };
        let spec = net_env_probe(false);
        let output = run(&spec);
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        // Assert what crossed the transport boundary, before parsing or caching.
        assert_eq!(output.stdout, b"blazar-net-env/1\0HTTPS_PROXY=https://proxy.invalid/a?key=one&other=two\nnO_prOxY=localhost,127.0.0.1\n\0end");
        assert_eq!(
            parse_net_env_frame(std::str::from_utf8(&output.stdout).unwrap())
                .unwrap()
                .len(),
            2
        );
        // Exercise the remote bootstrap and the real inner interactive Bash.
        // Replace only the system login-file lookup to avoid reading /etc/profile
        // or the tester's account. All login output is already redirected.
        std::fs::write(home.path().join(".bash_profile"),
            "echo login-noise; echo login-error >&2; export NO_PROXY=from-login; export PRIVATE_LOGIN=synthetic\n").unwrap();
        let mut remote = net_env_probe(true);
        let login = remote.args.iter().position(|arg| arg == "-lc").unwrap();
        remote.args[login] = "-c".into();
        remote.args[login + 1] = format!(". \"$HOME/.bash_profile\"\n{}", remote.args[login + 1]);
        let result = run(&remote);
        assert!(result.status.success() && result.stderr.is_empty());
        assert_eq!(result.stdout,b"blazar-net-env/1\0HTTPS_PROXY=https://proxy.invalid/a?key=one&other=two\nNO_PROXY=from-login\nnO_prOxY=localhost,127.0.0.1\n\0end");

        std::fs::write(rc, "echo partial >&2; exit 0\n").unwrap();
        let stopped = run(&spec);
        assert!(stopped.stdout.is_empty() && stopped.stderr.is_empty());
        assert!(parse_net_env_frame("").is_none());
    }

    #[test]
    fn proxy_discovery_rejects_incomplete_or_polluted_frames() {
        for output in [
            "noise\nblazar-net-env/1\0\0end",
            "blazar-net-env/1\0HTTPS_PROXY=incomplete",
            "blazar-net-env/1\0HTTP_PROXY=missing terminator\0end",
            "blazar-net-env/1\0OTHER=fixture\n\0end",
            "blazar-net-env/1\0HTTP_PROXY=value\rtext\n\0end",
        ] {
            assert!(parse_net_env_frame(output).is_none());
        }
        assert_eq!(
            parse_net_env_frame("blazar-net-env/1\0\0end"),
            Some(Vec::new())
        );
    }

    #[test]
    fn proxy_health_probe_recognizes_a_dead_tunnel() {
        assert!(probe_says_up("401"));
        assert!(probe_says_up("200"));
        assert!(probe_says_up("204\n"));
        assert!(probe_says_up("nocurl"), "探不了就别当它死了");
        assert!(!probe_says_up("000"), "连不上说明隧道断了");
        assert!(!probe_says_up(""));
        assert!(!probe_says_up("404"));
        assert!(!probe_says_up("502"));
        assert!(probe_script(5090).contains("command -v curl"));
    }

    #[test]
    fn endpoint_accounts_get_the_stand_in_as_an_auth_token() {
        let start = || {
            std::collections::BTreeMap::from([
                ("ANTHROPIC_AUTH_TOKEN".to_owned(), "x".to_owned()),
                ("CLAUDE_CODE_OAUTH_TOKEN".to_owned(), "y".to_owned()),
                ("ANTHROPIC_API_KEY".to_owned(), "z".to_owned()),
            ])
        };
        let mut env = start();
        point_at_proxy(&mut env, 4000, "blz-1".into());
        assert_eq!(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:4000");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "blz-1");
        assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        // Claude 出口审计：订阅会话除了 base URL 不向 Anthropic 发任何请求。
        for k in crate::accounts::endpoint::QUIET_ENV {
            assert_eq!(env.get(k).map(String::as_str), Some("1"), "{k}");
        }
    }

    /// Claude 出口审计：Claude 会话的环境变量白名单。代理（含 socks、PAC 式的
    /// DIRECT）、密钥、OAuth 令牌一律去掉并在 cmd.sh 里 unset；base URL 只能是
    /// 本机隧道；去不掉的（env file）就拒绝启动。
    #[test]
    fn a_claude_session_env_has_no_second_way_out() {
        use std::collections::{BTreeMap, BTreeSet};
        let mut env = BTreeMap::from([
            (
                "ANTHROPIC_BASE_URL".to_owned(),
                "http://127.0.0.1:4000".to_owned(),
            ),
            ("ANTHROPIC_AUTH_TOKEN".to_owned(), "blz-1".to_owned()),
            (
                "https_proxy".to_owned(),
                "http://192.0.2.10:8080".to_owned(),
            ),
            ("HTTP_PROXY".to_owned(), "DIRECT".to_owned()),
            (
                "ALL_PROXY".to_owned(),
                "socks5h://127.0.0.1:1080".to_owned(),
            ),
            ("all_proxy".to_owned(), "socks5://127.0.0.1:1080".to_owned()),
            ("ANTHROPIC_API_KEY".to_owned(), "sk-ant-api".to_owned()),
            (
                "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
                "sk-ant-oat".to_owned(),
            ),
            ("NO_PROXY".to_owned(), "127.0.0.1,localhost".to_owned()),
        ]);
        let mut unset = BTreeSet::new();
        guard_claude_env(&mut env, &BTreeMap::new(), &mut unset).unwrap();
        assert_eq!(
            env.keys().map(String::as_str).collect::<Vec<_>>(),
            ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "NO_PROXY"]
        );
        for k in [
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            assert!(unset.contains(k), "{k}");
        }
        // A forbidden variable that arrives as a file cannot be stripped: refuse.
        let files = BTreeMap::from([(
            "ANTHROPIC_API_KEY".to_owned(),
            std::path::PathBuf::from("/k"),
        )]);
        assert!(
            guard_claude_env(&mut env, &files, &mut unset)
                .unwrap_err()
                .contains("ANTHROPIC_API_KEY")
        );
        // Anything but the loopback tunnel as base URL is refused, never "fixed".
        for url in [
            "https://api.anthropic.com",
            "http://192.0.2.10:8080",
            "http://127.0.0.1.evil.com",
            "DIRECT",
            "",
        ] {
            let mut e = BTreeMap::from([("ANTHROPIC_BASE_URL".to_owned(), url.to_owned())]);
            assert!(
                guard_claude_env(&mut e, &BTreeMap::new(), &mut unset).is_err(),
                "{url}"
            );
        }
        let mut none = BTreeMap::new();
        assert!(guard_claude_env(&mut none, &BTreeMap::new(), &mut unset).is_err());
        for ok in [
            "http://127.0.0.1:7890",
            "http://localhost:4000/",
            "http://[::1]:1",
        ] {
            let mut e = BTreeMap::from([("ANTHROPIC_BASE_URL".to_owned(), ok.to_owned())]);
            assert!(
                guard_claude_env(&mut e, &BTreeMap::new(), &mut unset).is_ok(),
                "{ok}"
            );
        }
    }

    #[tokio::test]
    async fn an_endpoint_account_is_forwarded_to_its_own_address_with_the_real_key() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let log = seen.clone();
        let upstream = Router::new().fallback(move |req: Request| {
            let log = log.clone();
            async move {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let path = req
                    .uri()
                    .path_and_query()
                    .map(|p| p.as_str().to_owned())
                    .unwrap_or_default();
                log.lock().unwrap().push((path, auth));
                axum::Json(json!({ "type": "message", "ok": true }))
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, upstream).await });

        let root = tempfile::tempdir().unwrap();
        let st = crate::state::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, root.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        let dir = root.path().join("account");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::accounts::KEY_FILE),
            "sk-real-endpoint-key\n",
        )
        .unwrap();
        let endpoint = json!({
            "base_url": format!("http://127.0.0.1:{port}/anthropic"),
            "models": ["m"],
            "default_model": "m",
        });
        sqlx::query(
            "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, endpoint)
             VALUES ('ep', 'claude', 'gateway', 'endpoint', 'ok', ?1, '0', ?2)",
        )
        .bind(dir.display().to_string())
        .bind(endpoint.to_string())
        .execute(st.db.pool())
        .await
        .unwrap();
        let stand_in = secret(&st, "ep").await.unwrap();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages?beta=true")
            .header("authorization", format!("Bearer {stand_in}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"m"}"#))
            .unwrap();
        let res = forward(State(st.clone()), req).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("\"ok\":true"));
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![(
                "/anthropic/v1/messages?beta=true".to_owned(),
                "Bearer sk-real-endpoint-key".to_owned()
            )],
            "远端只拿到替身，真密钥在本机换上"
        );
        let stranger = axum::http::Request::builder()
            .uri("/v1/messages")
            .header("authorization", "Bearer blz-not-a-real-stand-in")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            forward(State(st), stranger).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn tunnel_ports_stay_in_the_unprivileged_range() {
        for _ in 0..200 {
            let p = pick_port();
            assert!((20000..60000).contains(&p));
        }
    }
}
