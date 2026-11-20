use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

const SID: &str = "f0123456-1234-4123-8123-f01234567890";
const WS: &str = "c0123456-1234-4123-8123-c01234567890";

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_blazar"));
    cmd.env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .current_dir(dir)
        .env("BLAZAR_HUB_SESSION", dir.join("fixture.session"))
        .env("BLAZAR_HUB_TOKEN", "fixture-auth")
        .kill_on_drop(true);
    cmd
}

async fn reply(listener: &TcpListener, route: &str, status: u16, json: Value) -> Value {
    let (sock, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(sock);
    let mut header = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        header.push_str(&line);
    }
    assert_eq!(
        header.lines().next(),
        Some(format!("{route} HTTP/1.1").as_str())
    );
    assert!(
        header
            .lines()
            .any(|l| l == "Authorization: Bearer fixture-auth")
    );
    let length: usize = header
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .unwrap_or("0")
        .parse()
        .unwrap();
    let mut data = vec![0u8; length];
    reader.read_exact(&mut data).await.unwrap();
    let body = json.to_string();
    let response = format!(
        "HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    reader
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
    if data.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&data).unwrap()
    }
}

#[tokio::test]
async fn run_selects_a_registered_workspace_host_and_streams_hub_events() {
    let directory = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        reply(
            &listener,
            "GET /api/state",
            200,
            json!({"nodes":[{"name":"fixture-host"}],"workspaces":[]}),
        )
        .await;
        let created = reply(&listener, "POST /api/workspaces", 200, json!({"id":WS})).await;
        assert_eq!(
            created,
            json!({"node":"fixture-host","path":"/only-on-fixture"})
        );
        let req = reply(
            &listener,
            &format!("POST /api/workspaces/{WS}/account-prompt"),
            200,
            json!({"session_id":SID}),
        )
        .await;
        assert_eq!(
            req,
            json!({"text":"test","agent":"claude","account":"my-account","resume":false,"wait_secs":0,
            "allowed_tools":["Read"],"disallowed_tools":["Write"],"env":{"TEST_VALUE":"fixture"},"require_env":true})
        );
        reply(&listener, &format!("GET /api/sessions/{SID}/events?after=0"), 200, json!([
            {"seq":1,"ts":"2026-01-01T00:00:00Z","kind":{"type":"assistant_message","text":"from the Hub"}}])).await;
        reply(&listener, &format!("GET /api/sessions/{SID}/events?after=1"), 200, json!([
            {"seq":2,"ts":"2026-01-01T00:00:00Z","kind":{"type":"finished","status":"success","text":"finished via Hub"}}])).await;
    });
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        cli(directory.path())
            .args([
                "run",
                "--hub",
                &url,
                "--host",
                "fixture-host",
                "--cwd",
                "/only-on-fixture",
                "--account",
                "my-account",
                "--tool",
                "Read",
                "--no-tool",
                "Write",
                "--env",
                "TEST_VALUE=fixture",
                "test",
            ])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    server.await.unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("from the Hub") && text.contains("finished via Hub") && text.contains(SID)
    );
    assert!(!directory.path().join("blazar.sqlite").exists());
}

#[tokio::test]
async fn prompt_forwards_account_selection_and_refuses_hub_errors() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        reply(
            &listener,
            "GET /api/state",
            200,
            json!({"workspaces":[{"id":WS,"name":"fixture"}]}),
        )
        .await;
        let req = reply(
            &listener,
            &format!("POST /api/workspaces/{WS}/account-prompt"),
            400,
            json!({"error":"fixture account missing"}),
        )
        .await;
        assert_eq!(req["account"], "missing");
    });
    let out = cli(dir.path())
        .args([
            "prompt",
            "fixture",
            "hello",
            "--hub",
            &url,
            "--account",
            "missing",
        ])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("fixture account missing"));
    server.await.unwrap();
}

#[tokio::test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn an_account_prompt_never_discovers_a_different_hub_when_the_desktop_is_offline() {
    use blazar_core_types::connection::{self, Endpoint};
    let home = tempfile::tempdir().unwrap();
    let xdg = home.path().join("data");
    #[cfg(target_os = "linux")]
    let data = xdg.join("blazar");
    #[cfg(target_os = "macos")]
    let data = home
        .path()
        .join("Library/Application Support/ai.blazar.Blazar");
    let legacy = data.join("hub");
    std::fs::create_dir_all(&legacy).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = Endpoint {
        url: format!("http://{}", listener.local_addr().unwrap()),
        token: "a".repeat(64),
    };
    connection::write(&legacy.join("hub.session"), &endpoint).unwrap();
    let mut command = cli(home.path());
    command
        .env_remove("BLAZAR_HUB_SESSION")
        .env_remove("BLAZAR_HUB_TOKEN")
        .env("XDG_DATA_HOME", &xdg)
        .args([
            "prompt",
            "project",
            "fixture message",
            "--account",
            "claude-default",
        ]);
    for profile in ["", "default", "fixture-work"] {
        command.env("BLAZAR_PROFILE", profile);
        let output = tokio::select! {
            biased;
            _ = listener.accept() => panic!("profile {profile:?} connected to the standalone Hub"),
            out = tokio::time::timeout(Duration::from_secs(5), command.output()) => out.unwrap().unwrap(),
        };
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("找不到运行中的 Blazar"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture message"));
    }

    // A generic command without a selected profile must still be able to use
    // this exact standalone session file.
    let mut generic = cli(home.path());
    generic
        .env_remove("BLAZAR_HUB_SESSION")
        .env("XDG_DATA_HOME", &xdg)
        .args(["prompt", "project", "fixture message", "--agent", "codex"]);
    let (output, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            generic.output(),
            reply(
                &listener,
                "GET /api/state",
                409,
                json!({"error":"standalone fixture"})
            )
        )
    })
    .await
    .unwrap();
    assert!(String::from_utf8_lossy(&output.unwrap().stderr).contains("standalone fixture"));
}

#[tokio::test]
async fn run_without_an_authenticated_notebook_hub_never_opens_a_database() {
    let dir = tempfile::tempdir().unwrap();
    for target in ["auto", "http://192.0.2.10:12345", "http://127.0.0.1:12345"] {
        let out = cli(dir.path())
            .env_remove("BLAZAR_HUB_TOKEN")
            .args(["run", "--hub", target, "test"])
            .output()
            .await
            .unwrap();
        assert!(!out.status.success(), "{target}");
    }
    let db = dir.path().join("missing.sqlite");
    let out = cli(dir.path())
        .arg("--db")
        .arg(&db)
        .args(["replay", SID])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success() && !db.exists());
    assert!(!dir.path().join("blazar.sqlite").exists());
}

#[tokio::test]
async fn run_against_an_older_hub_never_retries_the_generic_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        reply(
            &listener,
            "GET /api/state",
            200,
            json!({
                "nodes":[{"name":"fixture-host"}],
                "workspaces":[{"id":WS,"node":"fixture-host","path":"/fixture"}]
            }),
        )
        .await;
        reply(
            &listener,
            &format!("POST /api/workspaces/{WS}/account-prompt"),
            404,
            json!({"error":"older fixture Hub"}),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(500), listener.accept())
                .await
                .is_err()
        );
    });
    let out = cli(dir.path())
        .args([
            "run",
            "--hub",
            &url,
            "--host",
            "fixture-host",
            "--cwd",
            "/fixture",
            "hello",
        ])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("older fixture Hub"));
    server.await.unwrap();
}

#[tokio::test]
async fn replay_can_read_a_legacy_database_without_migrating_or_contacting_a_hub() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blazar.sqlite");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    // A minimal standalone database predating the parent_tool_id migration.
    sqlx::raw_sql(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY);
        CREATE TABLE events(session_id TEXT, seq INTEGER, ts TEXT, payload TEXT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO sessions(id) VALUES (?)")
        .bind(SID)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO events VALUES (?, 1, '2026-01-01T00:00:00Z', ?)")
        .bind(SID)
        .bind(json!({"type":"assistant_message","text":"legacy fixture answer"}).to_string())
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    for explicit in [false, true] {
        let mut command = cli(dir.path());
        command.env_remove("BLAZAR_HUB_TOKEN");
        if explicit {
            command.arg("--db").arg(&path);
        }
        let out = command.args(["replay", SID]).output().await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("legacy fixture answer"));
    }
    let db = blazar_db::Db::open_read_only(&path).await.unwrap();
    let migrated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='_sqlx_migrations')",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(!migrated);
}

#[tokio::test]
async fn claude_run_rejects_inline_credentials_before_contacting_any_hub() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    for env in [
        "CLAUDE_CODE_OAUTH_TOKEN=fake-auth",
        "ANTHROPIC_API_KEY=fixture-secret",
        "ANTHROPIC_AUTH_TOKEN=fixture-secret",
        "PROJECT=Bearer sk-ant-oat01-fake-auth",
    ] {
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            cli(dir.path())
                .args(["run", "--hub", &url, "--env", env, "test"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--env"));
        assert!(!error.contains("fake-auth") && !error.contains("fixture-secret"));
    }
    let dummy = "sk-ant-oat01-mistyped-account";
    for args in [
        vec!["run", "test", "--account", dummy, "--hub", &url],
        vec![
            "prompt",
            "fixture",
            "test",
            "--account",
            dummy,
            "--hub",
            &url,
        ],
    ] {
        let output =
            tokio::time::timeout(Duration::from_secs(5), cli(dir.path()).args(args).output())
                .await
                .unwrap()
                .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && error.contains("--account"));
        assert!(!error.contains(dummy));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );
}
