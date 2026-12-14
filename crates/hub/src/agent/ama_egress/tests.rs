use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child as Proc, Command, Stdio};

fn python() -> Command {
    let mut cmd = Command::new("python3");
    cmd.args(["-I", "-S", "-c", AGENT]);
    cmd
}

fn home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn store_token(home: &std::path::Path, account: &str, token: &str) {
    let mut child = python()
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let op = format!("{{\"op\":\"store\",\"account\":\"{account}\"}}\n");
    let frame = format!("{{\"kind\":\"token\",\"body\":{}}}\n", token.len());
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(op.as_bytes())
        .and_then(|()| stdin.write_all(frame.as_bytes()))
        .and_then(|()| stdin.write_all(token.as_bytes()))
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let head: Value =
        serde_json::from_slice(out.stdout.split(|&b| b == b'\n').next().unwrap_or_default())
            .unwrap();
    assert_eq!(
        head["status"],
        200,
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[derive(Debug)]
struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn upstream(status: &str, body: &'static [u8]) -> (u16, std::sync::mpsc::Receiver<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    let status = status.to_owned();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut headers = Vec::new();
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.trim_end().is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
            headers.push((name.to_owned(), value.trim().to_owned()));
        }
        let mut body_bytes = vec![0u8; length];
        reader.read_exact(&mut body_bytes).unwrap();
        tx.send(Captured {
            request_line,
            headers,
            body: body_bytes,
        })
        .unwrap();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nx-upstream: yes\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        socket.write_all(body).unwrap();
        socket.flush().unwrap();
    });
    (port, rx)
}

fn egress(
    home: &std::path::Path,
    account: &str,
    request: Value,
    body: &[u8],
    upstream_port: u16,
) -> (Value, Vec<u8>, Proc) {
    let mut child = python()
        .env("HOME", home)
        .env("BLAZAR_AMA_UPSTREAM", format!("127.0.0.1:{upstream_port}"))
        .env("BLAZAR_AMA_PLAIN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut request = request;
    request["body"] = json!(body.len());
    let op = format!("{{\"op\":\"egress\",\"account\":\"{account}\"}}\n");
    stdin
        .write_all(op.as_bytes())
        .and_then(|()| stdin.write_all(request.to_string().as_bytes()))
        .and_then(|()| stdin.write_all(b"\n"))
        .and_then(|()| stdin.write_all(body))
        .unwrap();
    drop(stdin);
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = Vec::new();
    stdout.read_until(b'\n', &mut line).unwrap();
    let head: Value = serde_json::from_slice(&line).unwrap();
    let mut out = Vec::new();
    stdout.read_to_end(&mut out).unwrap();
    (head, out, child)
}

#[test]
fn subscription_token_is_swapped_only_on_the_ama() {
    let home = home();
    store_token(home.path(), "claude-1", "sk-ant-oat01-fixture-secret");
    let (port, rx) = upstream("200 OK", b"{\"ok\":true}");
    let request = json!({
        "method": "POST", "path": "/v1/messages?beta=1",
        "headers": [
            ["authorization", "Bearer blz-hubsecret"],
            ["x-api-key", "sk-should-not-leak"],
            ["content-type", "application/json"],
            ["anthropic-beta", "messages-2023-12-15"],
            ["connection", "keep-alive"],
            ["proxy-authorization", "Bearer nope"],
        ],
    });
    let (head, body, mut child) = egress(home.path(), "claude-1", request, b"{}", port);
    assert_eq!(head["status"], 200);
    assert_eq!(body, b"{\"ok\":true}");
    assert!(child.wait().unwrap().success());
    let seen = rx.recv().unwrap();
    assert_eq!(
        seen.request_line.trim(),
        "POST /v1/messages?beta=1 HTTP/1.1"
    );
    let header = |name: &str| {
        seen.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(
        header("authorization"),
        Some("Bearer sk-ant-oat01-fixture-secret"),
        "真 token 由 AMA 本地注入"
    );
    assert_eq!(header("x-api-key"), None, "x-api-key 不能上行");
    assert_eq!(header("connection"), None);
    assert_eq!(header("proxy-authorization"), None);
    assert_eq!(header("content-type"), Some("application/json"));
    assert_eq!(header("anthropic-beta"), Some("messages-2023-12-15"));
    let raw = format!("{seen:?}");
    assert!(!raw.contains("blz-hubsecret"), "Hub 密钥不能上行");
    assert_eq!(seen.body, b"{}");
}

#[test]
fn missing_credential_is_an_auth_error_not_a_retry() {
    let home = home();
    let (port, _) = upstream("200 OK", b"never reached");
    let (head, body, mut child) = egress(
        home.path(),
        "no-such",
        json!({"method": "POST", "path": "/v1/messages", "headers": []}),
        b"{}",
        port,
    );
    assert_eq!(head["status"], 401);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["error"].is_string());
    assert!(child.wait().unwrap().success());
}

#[test]
fn request_shape_is_validated_before_any_network() {
    let home = home();
    store_token(home.path(), "a", "sk-ant-oat01-fixture-secret");
    for (method, path) in [
        ("POST", "https://evil.example/x"),
        ("POST", "//evil.example"),
        ("POST", "/v1/../admin"),
        ("CONNECT", "/v1/messages"),
    ] {
        let (port, rx) = upstream("200 OK", b"unreachable");
        let (head, _, mut child) = egress(
            home.path(),
            "a",
            json!({"method": method, "path": path, "headers": []}),
            b"",
            port,
        );
        assert_eq!(head["status"], 400, "{method} {path}");
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "非法请求不能触达上游：{method} {path}"
        );
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn bad_account_names_never_touch_storage() {
    let home = home();
    for account in ["../x", "a/b", "", ".hidden", "a b"] {
        let (port, _) = upstream("200 OK", b"unreachable");
        let (head, _, mut child) = egress(
            home.path(),
            account,
            json!({"method": "POST", "path": "/v1/messages", "headers": []}),
            b"{}",
            port,
        );
        assert_eq!(head["status"], 400, "{account}");
        assert!(child.wait().unwrap().success());
    }
}

#[cfg(unix)]
#[test]
fn stored_credentials_stay_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let home = home();
    store_token(home.path(), "acct", "sk-ant-oat01-fixture-secret");
    let dir = home.path().join(".blazar/egress/acct");
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(
        dir.join("token").metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    // An account directory shared with others is refused outright.
    let shared = home.path().join(".blazar/egress/open");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(shared.join("token"), "sk-ant-oat01-x").unwrap();
    let (port, _) = upstream("200 OK", b"unreachable");
    let (head, _, mut child) = egress(
        home.path(),
        "open",
        json!({"method": "POST", "path": "/v1/messages", "headers": []}),
        b"{}",
        port,
    );
    assert_eq!(head["status"], 401);
    assert!(child.wait().unwrap().success());
}

#[test]
fn credentials_json_supplies_a_fresh_oauth_access_token() {
    let home = home();
    let dir = home.path().join(".blazar/egress/acct");
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let future = (std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let cred = dir.join("credentials.json");
    std::fs::write(
        &cred,
        json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-from-file",
            "refreshToken": "unused", "expiresAt": future}})
        .to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (port, rx) = upstream("200 OK", b"ok");
    let (head, _, mut child) = egress(
        home.path(),
        "acct",
        json!({"method": "GET", "path": "/v1/models", "headers": []}),
        b"",
        port,
    );
    assert_eq!(head["status"], 200);
    assert!(child.wait().unwrap().success());
    let seen = rx.recv().unwrap();
    assert!(
        seen.headers
            .iter()
            .any(|(n, v)| n.eq_ignore_ascii_case("authorization")
                && v == "Bearer sk-ant-oat01-from-file")
    );
}

#[test]
fn target_validation_mirrors_the_agent() {
    assert!(valid_target("/v1/messages"));
    assert!(valid_target("/v1/models?limit=1&q=%20"));
    assert!(!valid_target("http://x"));
    assert!(!valid_target("//x"));
    assert!(!valid_target("/v1/../x"));
    assert!(!valid_target("/with space"));
    assert!(!valid_target(&"/".repeat(9000)));
}

/// Run the agent with the OAuth refresh endpoint answering `refresh_status`,
/// for an account whose stored login has expired. Only the refresh is faked:
/// `http.client.HTTPSConnection` is replaced before the agent starts.
fn egress_after_refresh(refresh_status: u16) -> Value {
    let home = home();
    let dir = home.path().join(".blazar/egress/acct");
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let cred = dir.join("credentials.json");
    let stored = json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-expired",
        "refreshToken": "sk-ant-ort01-fixture", "expiresAt": 1}})
    .to_string();
    std::fs::write(&cred, &stored).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let prelude = format!(
        r#"import http.client
class _Resp:
    status = {refresh_status}
    def read(self, n=-1): return b'{{"error":"fixture"}}'
class _Conn:
    def __init__(self, *a, **k): pass
    def request(self, *a, **k): pass
    def getresponse(self): return _Resp()
    def close(self): pass
http.client.HTTPSConnection = _Conn
"#
    );
    let mut child = Command::new("python3")
        .args(["-I", "-S", "-c", &format!("{prelude}{AGENT}")])
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"{\"op\":\"egress\",\"account\":\"acct\"}\n")
        .and_then(|()| {
            stdin.write_all(
                b"{\"method\":\"GET\",\"path\":\"/v1/models\",\"headers\":[],\"body\":0}\n",
            )
        })
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let mut lines = out.stdout.splitn(2, |&b| b == b'\n');
    let head: Value = serde_json::from_slice(lines.next().unwrap()).unwrap();
    assert_eq!(head["headers"], json!([]), "这是 agent 自己的回答");
    assert_eq!(
        std::fs::read_to_string(&cred).unwrap(),
        stored,
        "刷新失败时不动保存的凭据"
    );
    head
}

#[test]
fn a_rate_limited_refresh_is_not_reported_as_signed_out() {
    assert_eq!(egress_after_refresh(429)["status"], 429);
    assert_eq!(egress_after_refresh(503)["status"], 502);
    assert_eq!(
        egress_after_refresh(400)["status"],
        401,
        "真被拒绝时仍然是登录失效"
    );
}

/// An account bound to an AMA that is not an enabled roster entry (never
/// listed, disabled or removed) is refused before any connection is made;
/// nothing falls back to another AMA, another account or a direct route.
#[tokio::test]
async fn an_off_roster_ama_fails_closed_and_is_not_a_bad_key() {
    let tmp = tempfile::tempdir().unwrap();
    let st = crate::AppState::with_services(
        blazar_db::Db::open_in_memory().await.unwrap(),
        "local".into(),
        None,
        crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
        crate::services::Services::Isolated,
    );
    let db = st.db.pool();
    let key = [7u8; 32];
    // The test roster (.cargo/config.toml) is ama-0, ama-1, ama-2.
    for node in ["ama-9", "ama-3"] {
        assert!(!crate::link::is_ama(node));
        let id = format!("sub-{node}");
        sqlx::query(
            "INSERT INTO accounts(id,provider,display_name,auth_mode,status,egress_node,
                native_config_dir,native_login_email,config_dir,created_at)
             VALUES(?,'claude','fixture','token','unknown',?,?,'fixture@example.test',?,'0')",
        )
        .bind(&id)
        .bind(node)
        .bind(format!("/fixture/{node}"))
        .bind(tmp.path().to_str().unwrap())
        .execute(db)
        .await
        .unwrap();
        let presented = crate::proxy::secret_for(&key, &id);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", format!("Bearer {presented}"))
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let res = forward(&st, &key, req).await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], EGRESS_UNAVAILABLE);
        assert!(body["error"]["message"].as_str().unwrap().contains(node));
        // A checker reading this answer reports the egress, never 「密钥无效」.
        let reach = crate::agent::accounts::endpoint::judge(503, &body);
        assert_ne!(reach.status, "logged_out");
        assert!(reach.error.unwrap().contains("出口 AMA"));
    }
}
