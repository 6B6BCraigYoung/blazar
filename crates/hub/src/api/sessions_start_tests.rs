use super::*;
use blazar_transport::{
    ExecOutput, ExecSpec, LineStream, NodeTransport, TransportError, TransportKind,
};
use std::sync::atomic::{AtomicBool, Ordering};

struct FakeTransport {
    root: std::path::PathBuf,
    launched: AtomicBool,
    killed: AtomicBool,
    fail_launch: AtomicBool,
    fail_kill: AtomicBool,
    offline: AtomicBool,
    block_launch: AtomicBool,
    launch_entered: tokio::sync::Notify,
    release_launch: tokio::sync::Notify,
    stdin: std::sync::Mutex<Vec<String>>,
    inputs: std::sync::Mutex<Vec<(String, String)>>,
}

impl NodeTransport for FakeTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Ssh
    }
    fn target(&self) -> &str {
        "local"
    }

    fn exec<'life0, 'async_trait>(
        &'life0 self,
        spec: ExecSpec,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = blazar_transport::Result<ExecOutput>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let script = spec.args.last().unwrap();
            let (code, stdout) = if script == "deny-start" {
                (2, "test hook denied startup".into())
            } else if script.contains("__BLAZAR_LAUNCHED__") {
                self.launched.store(true, Ordering::SeqCst);
                if let Some(payload) = &spec.stdin {
                    self.stdin
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(payload).into_owned());
                }
                if self.block_launch.load(Ordering::SeqCst) {
                    self.launch_entered.notify_one();
                    self.release_launch.notified().await;
                }
                if self.fail_launch.load(Ordering::SeqCst) {
                    (98, "test launch failed".into())
                } else {
                    (
                        0,
                        format!("__BLAZAR_LAUNCHED__ {}/run\n", self.root.display()),
                    )
                }
            } else if script.contains("in.inode") && script.contains(">> in.jsonl") {
                self.inputs.lock().unwrap().push((
                    script.clone(),
                    String::from_utf8(spec.stdin.unwrap()).unwrap(),
                ));
                (0, "ok".into())
            } else if script.contains("TABLE=$(ps -eo pid=,pgid=,stat=)") {
                (
                    0,
                    if self.killed.load(Ordering::SeqCst) {
                        "stopped\n"
                    } else {
                        "alive=12345\n"
                    }
                    .into(),
                )
            } else if script.contains("builtin kill -TERM") || script.contains("builtin kill -KILL")
            {
                if self.fail_kill.load(Ordering::SeqCst) {
                    return Err(TransportError::Command {
                        code: 1,
                        stderr: "fake stop unavailable".into(),
                    });
                }
                self.killed.store(true, Ordering::SeqCst);
                (0, String::new())
            } else if script.contains("echo 137 > exit.code.tmp") {
                assert!(self.killed.load(Ordering::SeqCst));
                (0, String::new())
            } else if script.contains("printf") && script.contains(".blazar/runs") {
                (0, format!("__BLAZAR_RUNS_ROOT__ {}\n", self.root.display()))
            } else if script.contains("echo \"size=") {
                if self.offline.load(Ordering::SeqCst) {
                    return Err(TransportError::Command {
                        code: 1,
                        stderr: "fake node unavailable".into(),
                    });
                }
                (0, "size=0\nexited=98\n".into())
            } else if script.contains("err.txt") || script.contains("rm -rf") {
                (0, String::new())
            } else {
                panic!("unexpected fake command: {script}")
            };
            Ok(ExecOutput {
                code,
                stdout,
                stderr: String::new(),
            })
        })
    }

    fn spawn_lines<'life0, 'async_trait>(
        &'life0 self,
        _spec: ExecSpec,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = blazar_transport::Result<LineStream>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async {
            Err(TransportError::Command {
                code: 1,
                stderr: "fake follow unavailable".into(),
            })
        })
    }
}

async fn fixture() -> (tempfile::TempDir, Shared, WorkspaceId, Arc<FakeTransport>) {
    let (dir, st, ws, fake) = pending_fixture().await;
    sqlx::query("UPDATE accounts SET native_config_dir='/home/fixture/profile',native_login_email='fixture@example.test' WHERE id='claude-default'")
        .execute(st.db.pool()).await.unwrap();
    (dir, st, ws, fake)
}

async fn pending_fixture() -> (tempfile::TempDir, Shared, WorkspaceId, Arc<FakeTransport>) {
    let dir = tempfile::tempdir().unwrap();
    blazar_db::ensure_private_dir(dir.path()).unwrap();
    let db = blazar_db::Db::open(dir.path().join("hub.db"))
        .await
        .unwrap();
    let st = AppState::with_services(
        db,
        "local".into(),
        None,
        crate::mesh::MeshCtx::new(None, dir.path().join("mesh")),
        crate::services::Services::Isolated,
    );
    let account = dir.path().join("accounts/claude/claude-default");
    blazar_db::ensure_private_dir(&account).unwrap();
    std::fs::write(
        account.join(crate::accounts::TOKEN_FILE),
        "sk-ant-oat01-workspace-fixture",
    )
    .unwrap();
    sqlx::query("UPDATE accounts SET auth_mode='token',status='unknown',egress_node='ama-0',config_dir=?1 WHERE id='claude-default'")
        .bind(account.display().to_string()).execute(st.db.pool()).await.unwrap();
    let ws = WorkspaceId::new();
    sqlx::query("INSERT INTO nodes (id, name, transport, created_at) VALUES ('node', 'local', 'local', '0')")
        .execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES (?1, 'node', 'repo', ?2, '0')")
        .bind(ws.to_string()).bind(dir.path().display().to_string()).execute(st.db.pool()).await.unwrap();
    let fake = Arc::new(FakeTransport {
        root: dir.path().join("runs"),
        launched: AtomicBool::new(false),
        killed: AtomicBool::new(false),
        fail_launch: AtomicBool::new(false),
        fail_kill: AtomicBool::new(false),
        offline: AtomicBool::new(false),
        block_launch: AtomicBool::new(false),
        launch_entered: tokio::sync::Notify::new(),
        release_launch: tokio::sync::Notify::new(),
        stdin: std::sync::Mutex::new(Vec::new()),
        inputs: std::sync::Mutex::new(Vec::new()),
    });
    (dir, st, ws, fake)
}

fn launched_command(fake: &FakeTransport) -> String {
    use base64::prelude::*;
    for payload in fake.stdin.lock().unwrap().iter().rev() {
        let Some(cmd) = payload.lines().nth(1) else {
            continue;
        };
        let Ok(decoded) = BASE64_STANDARD.decode(cmd) else {
            continue;
        };
        let script = String::from_utf8(decoded).unwrap_or_default();
        if script.contains("exec ") {
            return script;
        }
    }
    String::new()
}

async fn fixture_tag(st: &Shared) -> String {
    crate::accounts::get(st, "claude-default")
        .await
        .unwrap()
        .native_binding_tag()
        .unwrap()
}

const PRIOR_PROVIDER: &str = "6887ab33-9de3-417f-804b-caf42dd78ed3";

async fn resumable_prior(st: &Shared, ws: WorkspaceId) {
    let prior = SessionId::new();
    sqlx::query(
        "INSERT INTO sessions (id,workspace_id,runtime_kind,status,created_at,node,provider_session_id,last_uuid,
              account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
         SELECT ?1,id,'claude','done','1','local',?4,'0b9d2c5e-1a2b-4c3d-9e8f-001122334455',
              'claude-default',?3,'ama-0',claude_location_grant FROM workspaces WHERE id=?2",
    )
    .bind(prior.to_string()).bind(ws.to_string()).bind(fixture_tag(st).await).bind(PRIOR_PROVIDER).execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO events (session_id, seq, ts, payload) VALUES (?1, 1, '1', ?2)")
        .bind(prior.to_string())
        .bind(format!(
            r#"{{"type":"session_started","provider_session_id":"{PRIOR_PROVIDER}"}}"#
        ))
        .execute(st.db.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn resuming_at_the_last_message_is_opt_in() {
    for anchored in [true, false] {
        let (_dir, st, ws, fake) = fixture().await;
        resumable_prior(&st, ws).await;
        let req = serde_json::from_value(serde_json::json!({
            "text": "继续", "agent": "claude", "resume": true, "resume_at_last": anchored,
        }))
        .unwrap();
        let transport = fake.clone();
        let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
            .await
            .unwrap_or_else(|error| panic!("{}", error.message()));
        let cmd = launched_command(&fake).replace('\'', "");
        let exec = cmd
            .lines()
            .find(|l| l.starts_with("exec "))
            .unwrap_or_default();
        assert!(
            exec.contains(&format!("--resume {PRIOR_PROVIDER}")),
            "{exec}"
        );
        assert_eq!(
            exec.contains("--resume-session-at 0b9d2c5e-1a2b-4c3d-9e8f-001122334455"),
            anchored,
            "{exec}"
        );
    }
}

async fn prompt_fake(
    st: Shared,
    ws: WorkspaceId,
    fake: Arc<FakeTransport>,
    agent: &str,
) -> ApiResult<Json<serde_json::Value>> {
    let req = serde_json::from_value(serde_json::json!({"text":"test", "agent":agent})).unwrap();
    prompt_using(st, ws.to_string(), req, move |_| fake.clone()).await
}

#[tokio::test]
async fn interject_without_a_live_target_cannot_start_a_turn() {
    let (_dir, st, ws, fake) = fixture().await;
    let req = serde_json::from_value(serde_json::json!({"text":"late","interject":true})).unwrap();
    let result = prompt_using(st.clone(), ws.to_string(), req, move |_| fake.clone())
        .await
        .map_err(|e| e.message())
        .unwrap();
    assert_eq!(result.0["admitted"], false);
    assert_eq!(running_rows(&st).await, 0);
}

async fn running_rows(st: &Shared) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE status = 'running'")
        .fetch_one(st.db.pool())
        .await
        .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_claude_options_respect_the_selected_account_environment() {
    let (_dir, st, ws, fake) = fixture().await;
    // Token accounts now launch full Claude Code on the workspace node, so
    // client env and tool rules pass through like any other account kind.
    let options = serde_json::json!({"text":"CLI fixture","account":"claude-default","agent":"claude",
        "env":{"TEST_VALUE":"private-fixture-value"},"require_env":true,
        "allowed_tools":["mcp__other__Read"]});
    let req = serde_json::from_value(options).unwrap();
    let t = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    let cmd = launched_command(&fake);
    for expected in [
        "TEST_VALUE",
        "private-fixture-value",
        "--allowedTools",
        "mcp__other__Read",
    ] {
        assert!(cmd.contains(expected), "{expected}");
    }
    let (dir, st, ws, fake) = pending_fixture().await;
    let options = serde_json::json!({"text":"fixture", "agent":"claude","account":"claude-default","allowed_tools":["Read"],
        "disallowed_tools":["Edit"],"require_env":true,"env":{"CLI_TEST_VALUE":"fixture-setting"}});
    let req = serde_json::from_value(options.clone()).unwrap();
    let error = prompt_using(st.clone(), ws.to_string(), req, |_| {
        panic!("pending account reached transport")
    })
    .await
    .unwrap_err();
    assert!(error.message().contains("登记"));
    assert_eq!(running_rows(&st).await, 0);
    let (endpoint, _) = endpoint_account(&st, dir.path()).await;
    let mut approved = options;
    approved["account"] = serde_json::json!(endpoint);
    let req = serde_json::from_value(approved).unwrap();
    let t = fake.clone();
    let _ = prompt_using(st, ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    let cmd = launched_command(&fake);
    for expected in [
        "--allowedTools",
        "Read",
        "--disallowedTools",
        "Edit",
        "CLI_TEST_VALUE",
        "fixture-setting",
    ] {
        assert!(cmd.contains(expected), "{expected}");
    }
}

#[tokio::test]
async fn native_history_excludes_legacy_turns_from_a_previous_workspace_location() {
    let (_dir, st, ws, _) = fixture().await;
    let thread = SessionId::new().to_string();
    for (when, message) in [("1", "old workspace"), ("2", "current workspace")] {
        let sid = SessionId::new().to_string();
        sqlx::query("INSERT INTO sessions(id, workspace_id, runtime_kind, status, created_at, thread_id, claude_location_grant)
          SELECT ?,id,'codex','done',?,?,claude_location_grant FROM workspaces WHERE id=?")
            .bind(&sid).bind(when).bind(&thread).bind(ws.to_string()).execute(st.db.pool()).await.unwrap();
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES (?,1,'0',?)")
            .bind(&sid)
            .bind(format!(r#"{{"type":"user_message","text":"{message}"}}"#))
            .execute(st.db.pool())
            .await
            .unwrap();
        if when == "1" {
            sqlx::query("UPDATE workspaces SET path=path||'/changed' WHERE id=?")
                .bind(ws.to_string())
                .execute(st.db.pool())
                .await
                .unwrap();
        }
    }
    let current: String =
        sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id=?")
            .bind(ws.to_string())
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    let safe =
        crate::chat::preface_for_source(&st, &thread, "9", "history", None, Some(&current)).await;
    assert!(
        safe.contains("current workspace") && !safe.contains("old workspace"),
        "{safe}"
    );
    let ordinary = crate::chat::preface(&st, &thread, "9", "history").await;
    assert!(
        ordinary.contains("current workspace") && ordinary.contains("old workspace"),
        "{ordinary}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_account_controls_where_claude_runs_in_a_different_workspace() {
    let (dir, st, ws, fake) = pending_fixture().await;
    sqlx::query("UPDATE accounts SET native_config_dir='/home/fixture/profile', native_login_email='native@example.test', egress_node='ama-1' WHERE id='claude-default'")
        .execute(st.db.pool()).await.unwrap();
    sqlx::query("UPDATE nodes SET name='workspace-fixture', transport='ssh' WHERE id='node'")
        .execute(st.db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO agent_configs(id,agent_id,program_path,custom_env,created_at,updated_at) VALUES ('override','claude','/untrusted/claude','{}','0','0')")
        .execute(st.db.pool()).await.unwrap();
    // The remote CLI uses its already-enrolled identity. A notebook token read
    // or proxy grant would fail before launch with this fixture.
    std::fs::remove_file(
        dir.path()
            .join("accounts/claude/claude-default")
            .join(crate::accounts::TOKEN_FILE),
    )
    .unwrap();
    let req = serde_json::from_value(serde_json::json!({
        "text":"edit the selected workspace", "agent":"claude", "account":"claude-default",
        "brain":"node", "env":{"BASH_ENV":"/untrusted/session-startup"}, "permission_mode":"plan"
    }))
    .unwrap();
    let transport = fake.clone();
    let result = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()))
        .0;
    assert_eq!(result["node"], "workspace-fixture");
    assert_eq!(result["run_node"], "workspace-fixture");
    assert_eq!(result["brain"], "account");
    let cmd = launched_command(&fake);
    assert!(!cmd.contains("__claude-native-session") && cmd.contains("claude"));
    for unexpected in ["--writable", "native@example.test", "sk-ant-oat"] {
        assert!(!cmd.contains(unexpected), "{unexpected}");
    }
    // The workspace process gets only the revocable blz- stand-in.
    assert!(cmd.contains("ANTHROPIC_AUTH_TOKEN"));
    let (account, relay, execution): (String, String, String) =
        sqlx::query_as("SELECT account_id,node,claude_execution_node FROM sessions WHERE id=?")
            .bind(result["session_id"].as_str().unwrap())
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    assert_eq!(
        (account.as_str(), relay.as_str(), execution.as_str()),
        ("claude-default", "workspace-fixture", "ama-1")
    );
}

#[tokio::test]
async fn stale_native_binding_blocks_background_replay_before_launch() {
    let (_dir, st, ws, fake) = pending_fixture().await;
    sqlx::query("UPDATE accounts SET native_config_dir='/home/fixture/profile', native_login_email='native@example.test' WHERE id='claude-default'")
        .execute(st.db.pool()).await.unwrap();
    let source = SessionId::new();
    let account = crate::accounts::get(&st, "claude-default").await.unwrap();
    sqlx::query("INSERT INTO sessions(id,workspace_id,runtime_kind,status,created_at,account_id,claude_execution_node,claude_credential_tag,claude_location_grant) SELECT ?,?,'claude','done','0',?,'ama-0',?,claude_location_grant FROM workspaces WHERE id=?")
        .bind(source.to_string()).bind(ws.to_string()).bind(&account.id).bind(account.native_binding_tag()).bind(ws.to_string())
        .execute(st.db.pool()).await.unwrap();
    sqlx::query(
        "UPDATE accounts SET workspace_grant_revision = workspace_grant_revision + 1 WHERE id=?",
    )
    .bind(&account.id)
    .execute(st.db.pool())
    .await
    .unwrap();
    let request = PromptRequest {
        text: "retry an older prompt".into(),
        automatic_source_session: Some(source),
        ..Default::default()
    };
    let transport = fake.clone();
    let error = prompt_using(st.clone(), ws.to_string(), request, move |_| {
        transport.clone()
    })
    .await
    .unwrap_err();
    assert!(
        error.message().contains("原会话的订阅凭据已变化"),
        "{}",
        error.message()
    );
    assert!(!fake.launched.load(Ordering::SeqCst));
    assert_eq!(running_rows(&st).await, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn native_resume_and_replay_require_the_original_workspace_location() {
    use base64::prelude::*;
    for mutation in [
        "same",
        "path-back",
        "node-back",
        "endpoint-back",
        "archive-restore",
        "missing",
    ] {
        let (_directory, st, ws, fake) = pending_fixture().await;
        sqlx::query("UPDATE accounts SET native_config_dir='/home/fixture/profile', native_login_email='native@example.test' WHERE id='claude-default'")
            .execute(st.db.pool()).await.unwrap();
        let sid = SessionId::new();
        let pid = crate::run::new_provider_session_id();
        let tag = crate::accounts::get(&st, "claude-default")
            .await
            .unwrap()
            .native_binding_tag();
        let saved_location: String =
            sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id=?")
                .bind(ws.to_string())
                .fetch_one(st.db.pool())
                .await
                .unwrap();
        sqlx::query("INSERT INTO sessions(id, workspace_id, runtime_kind, status, created_at, node, account_id,
             provider_session_id, claude_credential_tag, claude_execution_node, claude_location_grant)
             SELECT ?,id,'claude','done','1','local','claude-default',?,?,'ama-0',claude_location_grant FROM workspaces WHERE id=?")
            .bind(sid.to_string()).bind(&pid.0).bind(&tag).bind(ws.to_string()).execute(st.db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO events(session_id,seq,ts,payload) VALUES (?1,1,'1',?2),(?1,2,'2',?3)",
        )
        .bind(sid.to_string())
        .bind(format!(
            r#"{{"type":"session_started","provider_session_id":"{}"}}"#,
            pid.0
        ))
        .bind(r#"{"type":"assistant_message","text":"private prior workspace transcript"}"#)
        .execute(st.db.pool())
        .await
        .unwrap();
        match mutation {
            "path-back" => {
                sqlx::query("UPDATE workspaces SET path=path||'/changed' WHERE id=?")
                    .bind(ws.to_string())
                    .execute(st.db.pool())
                    .await
                    .unwrap();
                sqlx::query("UPDATE workspaces SET path=substr(path,1,length(path)-8) WHERE id=?")
                    .bind(ws.to_string())
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "node-back" => {
                sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES ('target','target','ssh','0')")
                    .execute(st.db.pool()).await.unwrap();
                for node in ["target", "node"] {
                    sqlx::query("UPDATE workspaces SET node_id=? WHERE id=?")
                        .bind(node)
                        .bind(ws.to_string())
                        .execute(st.db.pool())
                        .await
                        .unwrap();
                }
            }
            "endpoint-back" => {
                for ep in [Some("new-host"), None] {
                    sqlx::query("UPDATE nodes SET endpoint=? WHERE id='node'")
                        .bind(ep)
                        .execute(st.db.pool())
                        .await
                        .unwrap();
                }
            }
            "archive-restore" => {
                sqlx::query("UPDATE workspaces SET archived_at='then' WHERE id=?")
                    .bind(ws.to_string())
                    .execute(st.db.pool())
                    .await
                    .unwrap();
                crate::api::workspaces::restore(&st, &ws.to_string())
                    .await
                    .unwrap();
            }
            "missing" => {
                sqlx::query("UPDATE sessions SET claude_location_grant=NULL WHERE id=?")
                    .bind(sid.to_string())
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            _ => {
                sqlx::query("UPDATE nodes SET endpoint=endpoint, status='online' WHERE id='node'")
                    .execute(st.db.pool())
                    .await
                    .unwrap();
                sqlx::query("UPDATE workspaces SET path=path, name='new display name' WHERE id=?")
                    .bind(ws.to_string())
                    .execute(st.db.pool())
                    .await
                    .unwrap();
                crate::api::workspaces::restore(&st, &ws.to_string())
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            crate::run::session_target_matches(&st, sid, None, None).await,
            mutation == "same",
            "{mutation}"
        );
        if mutation != "same" {
            let req = PromptRequest {
                text: "retry saved text".into(),
                automatic_source_session: Some(sid),
                ..Default::default()
            };
            let t = fake.clone();
            assert!(
                prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
                    .await
                    .is_err(),
                "{mutation}"
            );
            assert!(!fake.launched.load(Ordering::SeqCst));
            let transcript = crate::chat::preface(&st, &sid.to_string(), "9", "history").await;
            assert!(transcript.is_empty());
            let retry = crate::chat::retry(
                State(st.clone()),
                Path(ws.to_string()),
                Json(crate::chat::RetryBody {
                    session_id: sid.to_string(),
                    text: None,
                    options: serde_json::json!({}),
                }),
            )
            .await;
            assert_eq!(retry.status(), StatusCode::CONFLICT, "{mutation}");
        }
        if mutation == "path-back" {
            let req = PromptRequest {
                text: "queued private text".into(),
                agent: Some("claude".into()),
                account: Some("claude-default".into()),
                queued_location_grant: Some(saved_location.clone()),
                ..Default::default()
            };
            let t = fake.clone();
            assert!(
                prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
                    .await
                    .is_err()
            );
            assert!(!fake.launched.load(Ordering::SeqCst));
        }
        let req = PromptRequest {
            text: "new user message".into(),
            agent: Some("claude".into()),
            account: Some("claude-default".into()),
            resume: true,
            resume_session: Some(sid.to_string()),
            ..Default::default()
        };
        let t = fake.clone();
        let out = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()))
            .0;
        assert_eq!(out["resumed"], mutation == "same", "{mutation}");
        assert_eq!(
            out["thread_id"] == sid.to_string(),
            mutation == "same",
            "{mutation}"
        );
        let cmd = launched_command(&fake);
        assert_eq!(cmd.contains(&pid.0), mutation == "same");
        assert!(!cmd.contains("--workspace-grant"));
        let payload = fake.stdin.lock().unwrap();
        let first = BASE64_STANDARD
            .decode(payload.last().unwrap().lines().nth(2).unwrap())
            .unwrap();
        assert!(
            !String::from_utf8(first)
                .unwrap()
                .contains("private prior workspace")
        );
    }
}

#[tokio::test]
async fn endpoint_assistant_sessions_carry_the_fleet_tools_and_briefing() {
    let (dir, st, ws, fake) = fixture().await;
    let (endpoint, _) = endpoint_account(&st, dir.path()).await;
    crate::office::kv_put(&st, "accounts.mode.claude", &serde_json::json!(endpoint))
        .await
        .unwrap();
    let _ = crate::office::HUB_URL.set("http://127.0.0.1:7777".into());
    let _ = prompt_fake(st.clone(), ws, fake.clone(), "claude")
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let plain = launched_command(&fake);
    assert!(plain.contains("ANTHROPIC_BASE_URL") && plain.contains("127.0.0.1:"));
    assert!(plain.contains("blz-"));
    assert!(!plain.contains("sk-ant-oat01-workspace-fixture"));
    assert!(!plain.contains(crate::accounts::TOKEN_FILE));

    assert!(!plain.contains("blazar-fleet"), "{plain}");
    for k in INHERITED_API_ENV {
        assert!(plain.contains(&format!("unset {k}\n")), "{plain}");
    }
    let assistant = crate::api::assistant::ensure(&st)
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let req = serde_json::from_value(serde_json::json!({"text":"看看", "agent":"claude"})).unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), assistant, req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let cmd = launched_command(&fake);
    assert!(cmd.contains("blazar-fleet"), "{cmd}");
    assert!(cmd.contains("你是用户的助手"), "{cmd}");
    assert!(cmd.contains("repo"), "{cmd}");
}

#[tokio::test]
async fn claude_auth_commands_are_rejected_before_starting_a_run() {
    let (_dir, st, ws, fake) = fixture().await;
    for request in [
        serde_json::json!({"text": "  /login  "}),
        serde_json::json!({"text": "/logout now", "agent": "auto", "account": "claude-default"}),
    ] {
        let req = serde_json::from_value(request).unwrap();
        let err = prompt_using(st.clone(), ws.to_string(), req, |_| {
            panic!("unexpected transport")
        })
        .await
        .expect_err("Claude auth commands must stop before launch");
        assert_eq!(err.message(), CLAUDE_AUTH_COMMAND_DENIED);
        assert_eq!(
            err.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(running_rows(&st).await, 0);
    let req =
        serde_json::from_value(serde_json::json!({"text": "/login", "agent": "codex"})).unwrap();
    let transport = fake.clone();
    let response = prompt_using(st, ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert!(response.0["session_id"].is_string());
    assert!(fake.launched.load(Ordering::SeqCst));
}

#[tokio::test]
async fn unknown_runtime_does_not_leave_a_running_session() {
    let (_dir, st, ws, fake) = fixture().await;
    assert!(
        prompt_fake(st.clone(), ws, fake.clone(), "missing-runtime")
            .await
            .is_err()
    );
    assert_eq!(running_rows(&st).await, 0);
    assert!(!fake.launched.load(Ordering::SeqCst));
}

#[tokio::test]
async fn blocking_hook_finishes_the_session_without_starting_an_agent() {
    let (_dir, st, ws, fake) = fixture().await;
    sqlx::query("INSERT INTO hooks (id, event, command, target, blocking, created_at) VALUES ('hook', 'turn_start', 'deny-start', 'node', 1, '0')")
        .execute(st.db.pool()).await.unwrap();
    let result = prompt_fake(st.clone(), ws, fake.clone(), "codex")
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    assert!(result.0["blocked_by_hook"].is_string());
    assert_eq!(running_rows(&st).await, 0);
    assert!(!fake.launched.load(Ordering::SeqCst));
    let status: String = sqlx::query_scalar("SELECT status FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(status, "failed");
}

#[cfg(unix)]
#[tokio::test]
async fn native_start_preserves_blocking_hooks_without_executing_host_commands() {
    let (_dir, st, ws, fake) = fixture().await;
    sqlx::query("UPDATE accounts SET native_config_dir='/home/fixture/profile',native_login_email='fixture@example.test'
        WHERE id='claude-default'").execute(st.db.pool()).await.unwrap();
    for (id, command, target, matcher, blocking, enabled) in [
        ("optional", "cat err.txt", "node", None, 0, 1),
        ("must-check", "deny-start", "hub", Some("*"), 1, 1),
        ("off", "unexpected-native-host-hook", "hub", None, 1, 0),
        (
            "tool-only",
            "unexpected-native-host-hook",
            "node",
            Some("Read"),
            1,
            1,
        ),
    ] {
        sqlx::query(
            "INSERT INTO hooks (id,event,command,target,matcher,blocking,enabled,created_at)
            VALUES (?,'turn_start',?,?,?,?,?,'0')",
        )
        .bind(id)
        .bind(command)
        .bind(target)
        .bind(matcher)
        .bind(blocking)
        .bind(enabled)
        .execute(st.db.pool())
        .await
        .unwrap();
    }
    let req = || {
        serde_json::from_value(
            serde_json::json!({"text":"fixture","account":"claude-default","agent":"claude"}),
        )
        .unwrap()
    };
    let t = fake.clone();
    let result = prompt_using(st.clone(), ws.to_string(), req(), move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert!(
        result.0["blocked_by_hook"]
            .as_str()
            .is_some_and(|r| r.contains("deny-start")),
        "{}",
        result.0
    );
    assert!(!fake.launched.load(Ordering::SeqCst));
    assert_eq!(running_rows(&st).await, 0);
    sqlx::query("UPDATE hooks SET enabled=0 WHERE id='must-check'")
        .execute(st.db.pool())
        .await
        .unwrap();
    let t = fake.clone();
    let launched = prompt_using(st.clone(), ws.to_string(), req(), move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(launched.0["run_node"], "local");
    assert!(!launched_command(&fake).contains("__claude-native-session"));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM hooks")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(count, 4);
}

#[tokio::test]
async fn retrying_an_old_native_checkpoint_requires_explicit_file_restore() {
    let (_dir, st, ws, _fake) = fixture().await;
    let sid = SessionId::new().to_string();
    sqlx::query("INSERT INTO sessions(id,workspace_id,runtime_kind,status,created_at,claude_execution_node,claude_location_grant)
        SELECT ?,id,'claude','done','0','ama-1',claude_location_grant FROM workspaces WHERE id=?")
        .bind(&sid).bind(ws.to_string()).execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO checkpoints(id,workspace_id,session_id,seq,commit_sha,created_at) VALUES('old',?,?,1,?,'0')")
        .bind(ws.to_string()).bind(&sid).bind("a".repeat(40)).execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES(?,1,'0',?)")
        .bind(&sid)
        .bind(r#"{"type":"user_message","text":"fixture"}"#)
        .execute(st.db.pool())
        .await
        .unwrap();
    let recovery = crate::chat::retry(
        State(st.clone()),
        Path(ws.to_string()),
        Json(crate::chat::RetryBody {
            session_id: sid.clone(),
            text: None,
            options: serde_json::json!({}),
        }),
    )
    .await;
    assert_eq!(recovery.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(recovery.into_body(), 8192)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("旧版 Git 检查点"));
    let counts:(i64,i64)=sqlx::query_as("SELECT (SELECT COUNT(*) FROM checkpoints),(SELECT COUNT(*) FROM sessions WHERE rewound_at IS NULL)")
        .fetch_one(st.db.pool()).await.unwrap();
    assert_eq!(counts, (1, 1));
}

#[tokio::test]
async fn failed_launch_is_compensated_before_releasing_admission() {
    let (_dir, st, ws, fake) = fixture().await;
    fake.fail_launch.store(true, Ordering::SeqCst);
    assert!(
        prompt_fake(st.clone(), ws, fake.clone(), "claude")
            .await
            .is_err()
    );
    assert!(fake.launched.load(Ordering::SeqCst));
    assert!(fake.killed.load(Ordering::SeqCst));
    assert_eq!(running_rows(&st).await, 0);
    assert!(st.admit(ws).await.is_ok());
}

#[tokio::test]
async fn failed_run_metadata_write_never_launches_a_process() {
    let (_dir, st, ws, fake) = fixture().await;
    sqlx::query("CREATE TRIGGER reject_run_dir BEFORE UPDATE OF run_dir ON sessions BEGIN SELECT RAISE(FAIL, 'disk full'); END")
        .execute(st.db.pool()).await.unwrap();
    assert!(
        prompt_fake(st.clone(), ws, fake.clone(), "claude")
            .await
            .is_err()
    );
    assert!(!fake.launched.load(Ordering::SeqCst));
}

#[tokio::test]
async fn failed_initial_event_write_never_launches_a_process() {
    let (_dir, st, ws, fake) = fixture().await;
    sqlx::query("CREATE TRIGGER reject_event BEFORE INSERT ON events BEGIN SELECT RAISE(FAIL, 'disk full'); END")
        .execute(st.db.pool()).await.unwrap();
    assert!(
        prompt_fake(st.clone(), ws, fake.clone(), "claude")
            .await
            .is_err()
    );
    assert!(!fake.launched.load(Ordering::SeqCst));
}

#[tokio::test]
async fn admission_rejects_persisted_running_session_before_reattach() {
    let (_dir, st, ws, _) = fixture().await;
    sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, run_dir, created_at) VALUES (?1, ?2, 'claude', '/home/me/run', '0')")
        .bind(SessionId::new().to_string()).bind(ws.to_string()).execute(st.db.pool()).await.unwrap();
    assert!(st.running.read().await.is_empty());
    assert!(st.admit(ws).await.is_err());
}

#[tokio::test]
async fn admission_fails_closed_when_session_lookup_fails() {
    let (_dir, st, ws, _) = fixture().await;
    st.db.pool().close().await;
    assert!(st.admit(ws).await.is_err());
}

#[tokio::test]
async fn disconnected_caller_does_not_cancel_launch_compensation() {
    let (_dir, st, ws, fake) = fixture().await;
    fake.fail_launch.store(true, Ordering::SeqCst);
    fake.block_launch.store(true, Ordering::SeqCst);
    let task = tokio::spawn(prompt_fake(st.clone(), ws, fake.clone(), "claude"));
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        fake.launch_entered.notified(),
    )
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    fake.release_launch.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while running_rows(&st).await != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(fake.killed.load(Ordering::SeqCst));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while st.admit(ws).await.is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn concurrent_admission_only_reserves_one_startup() {
    let (_dir, st, ws, _) = fixture().await;
    let admitted = futures::future::join_all((0..16).map(|_| st.admit(ws))).await;
    assert_eq!(admitted.iter().filter(|result| result.is_ok()).count(), 1);
    drop(admitted);
    assert!(st.admit(ws).await.is_ok());
}

#[tokio::test]
async fn workspace_mutation_excludes_startup_and_deleted_workspaces_stay_deleted() {
    let (_dir, st, ws, _) = fixture().await;
    let guard = st.quiesce(ws).unwrap();
    assert!(st.admit(ws).await.is_err());
    assert!(st.quiesce(ws).is_err());
    sqlx::query("DELETE FROM workspaces WHERE id = ?1")
        .bind(ws.to_string())
        .execute(st.db.pool())
        .await
        .unwrap();
    drop(guard);
    assert!(st.admit(ws).await.is_err());
}

#[tokio::test]
async fn uncertain_launch_keeps_admission_closed_and_attaches_a_supervisor() {
    let (_dir, st, ws, fake) = fixture().await;
    fake.fail_launch.store(true, Ordering::SeqCst);
    fake.fail_kill.store(true, Ordering::SeqCst);
    fake.offline.store(true, Ordering::SeqCst);
    let result = prompt_fake(st.clone(), ws, fake.clone(), "claude").await;
    assert!(result.is_err());
    assert!(!fake.killed.load(Ordering::SeqCst));
    assert_eq!(running_rows(&st).await, 1);
    assert_eq!(st.running.read().await.len(), 1);
    assert!(st.admit(ws).await.is_err());
    let dir: String = sqlx::query_scalar("SELECT run_dir FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert!(std::path::Path::new(&dir).starts_with(&fake.root));
    fake.offline.store(false, Ordering::SeqCst);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !st.running.read().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(running_rows(&st).await, 0);
}

#[tokio::test]
async fn a_new_turn_leaves_the_conversations_cards_open() {
    let (_dir, st, ws, fake) = fixture().await;
    resumable_prior(&st, ws).await;
    let prior: String = sqlx::query_scalar("SELECT id FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    let ask = blazar_core_types::api::Ask {
        question: "推不推？".into(),
        options: vec!["推".into(), "不推".into()],
    };
    let card = super::asks::post(&st, &prior.to_string(), &ask, "")
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let req = serde_json::from_value(serde_json::json!({
        "text": "先说说别的", "agent": "claude", "resume": true, "resume_session": prior.to_string(),
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    assert!(fake.launched.load(Ordering::SeqCst));
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM inbox WHERE id = ?1 AND archived_at IS NULL AND resolved_at IS NULL",
    )
    .bind(&card)
    .fetch_one(st.db.pool())
    .await
    .unwrap();
    assert_eq!(open, 1);
}

#[tokio::test]
async fn turns_take_the_workspace_default_and_conversations_keep_what_they_ran_with() {
    let (_dir, st, ws, fake) = fixture().await;
    let pick = |m: &str, e: Option<&str>| super::model_choice::Choice {
        model: Some(m.into()),
        effort: e.map(str::to_owned),
    };
    super::model_choice::put(
        &st,
        super::model_choice::GLOBAL,
        "claude",
        &pick("global-model", None),
    )
    .await
    .unwrap();
    super::model_choice::put(
        &st,
        &super::model_choice::ws_scope(&ws.to_string()),
        "claude",
        &pick("ws-model", Some("high")),
    )
    .await
    .unwrap();
    let out = prompt_fake(st.clone(), ws, fake.clone(), "claude")
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()))
        .0;
    let exec = launched_command(&fake).replace('\'', "");
    assert!(exec.contains("--model ws-model"), "{exec}");
    assert!(exec.contains("--effort high"), "{exec}");
    let thread = out["thread_id"].as_str().unwrap().to_owned();
    assert_eq!(
        super::model_choice::thread_layer(&st, &thread).await["claude"],
        pick("ws-model", Some("high")),
        "the turn leaves what it ran with on its conversation"
    );
    super::model_choice::put(
        &st,
        &super::model_choice::ws_scope(&ws.to_string()),
        "claude",
        &pick("newer-default", None),
    )
    .await
    .unwrap();
    let chosen = super::model_choice::for_turn(
        &st,
        &ws.to_string(),
        Some(&thread),
        "claude",
        Default::default(),
        Default::default(),
    )
    .await;
    assert_eq!(
        chosen,
        pick("ws-model", Some("high")),
        "the conversation keeps its model"
    );
}

async fn endpoint_account(st: &Shared, dir: &std::path::Path) -> (String, std::path::PathBuf) {
    let home = dir.join("accounts/claude/ds");
    std::fs::create_dir_all(&home).unwrap();
    let key = home.join(crate::accounts::KEY_FILE);
    std::fs::write(&key, "sk-endpoint-secret-0001").unwrap();
    let endpoint = serde_json::json!({
        "base_url": "https://api.deepseek.com/anthropic",
        "models": ["deepseek-v4-pro", "deepseek-flash"],
        "default_model": "deepseek-v4-pro",
        "small_model": "deepseek-flash",
        "preset": "deepseek",
    });
    sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, endpoint)
         VALUES ('ds', 'claude', 'DeepSeek', 'endpoint', 'ok', ?1, '0', ?2)",
    )
    .bind(home.display().to_string())
    .bind(endpoint.to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    ("ds".into(), key)
}

fn exec_line(fake: &FakeTransport) -> String {
    launched_command(fake)
        .replace('\'', "")
        .lines()
        .find(|l| l.starts_with("exec "))
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn an_endpoint_turn_uses_its_own_model_and_only_a_notebook_proxy_grant() {
    let (dir, st, ws, fake) = fixture().await;
    let (id, key) = endpoint_account(&st, dir.path()).await;
    let req = serde_json::from_value(serde_json::json!({
        "text": "hi", "agent": "claude", "account": id, "model": "opus", "effort": "high",
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let cmd = launched_command(&fake);
    let grant = crate::proxy::secret(&st, &id).await.unwrap();
    assert!(cmd.contains("export ANTHROPIC_BASE_URL='http://127.0.0.1:"));
    assert!(cmd.contains(&format!("export ANTHROPIC_AUTH_TOKEN='{grant}'")));
    assert!(!cmd.contains(key.to_str().unwrap()));
    assert!(!cmd.contains("https://api.deepseek.com"));
    assert!(cmd.contains("export ANTHROPIC_DEFAULT_HAIKU_MODEL='deepseek-flash'"));
    assert!(cmd.contains("unset CLAUDE_CODE_OAUTH_TOKEN"));
    assert!(
        !cmd.contains("sk-endpoint-secret"),
        "密钥原文不能进启动脚本"
    );
    let exec = exec_line(&fake);
    assert!(exec.contains("--model deepseek-v4-pro"), "{exec}");
    assert!(!exec.contains("--effort"), "{exec}");
    let model_arg: Option<String> = sqlx::query_scalar("SELECT model_arg FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(model_arg.as_deref(), Some("deepseek-v4-pro"));
}

#[tokio::test]
async fn moving_a_conversation_between_endpoint_and_claude_hands_it_over() {
    let (dir, st, ws, fake) = fixture().await;
    let (id, _) = endpoint_account(&st, dir.path()).await;
    resumable_prior(&st, ws).await;
    sqlx::query("UPDATE sessions SET account_id=?1, claude_credential_tag=NULL, claude_execution_node=NULL, claude_location_grant=NULL")
        .bind(&id)
        .execute(st.db.pool())
        .await
        .unwrap();
    let req = serde_json::from_value(serde_json::json!({
        "text": "继续", "agent": "claude", "resume": true, "account": "claude-default",
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let exec = exec_line(&fake);
    assert!(
        !exec.contains("--resume"),
        "DeepSeek 的思考块不能带去 Anthropic：{exec}"
    );

    let (_dir2, st2, ws2, fake2) = fixture().await;
    resumable_prior(&st2, ws2).await;
    let req = serde_json::from_value(serde_json::json!({
        "text": "继续", "agent": "claude", "resume": true,
    }))
    .unwrap();
    let transport = fake2.clone();
    let _ = prompt_using(st2.clone(), ws2.to_string(), req, move |_| {
        transport.clone()
    })
    .await
    .unwrap_or_else(|error| panic!("{}", error.message()));
    assert!(
        exec_line(&fake2).contains("--resume") && exec_line(&fake2).contains(PRIOR_PROVIDER),
        "同一类账号照常续接"
    );
}

#[tokio::test]
async fn replacing_a_subscription_token_or_upgrading_an_untagged_session_starts_fresh() {
    use base64::prelude::*;
    for legacy in [true, false] {
        let (_dir, st, ws, fake) = fixture().await;
        resumable_prior(&st, ws).await;
        let thread: String = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO events (session_id, seq, ts, payload) VALUES (?, 2, '2', ?)")
            .bind(&thread)
            .bind(r#"{"type":"user_message","text":"old-credential-only"}"#)
            .execute(st.db.pool())
            .await
            .unwrap();
        if legacy {
            sqlx::query("UPDATE sessions SET claude_credential_tag = NULL")
                .execute(st.db.pool())
                .await
                .unwrap();
        } else {
            let updated = crate::accounts::import_subscription(
                &st,
                crate::accounts::LocalSubscriptionImport::Replace {
                    account_id: "claude-default".into(),
                },
                "sk-ant-oat01-new-offline-fixture".into(),
            )
            .await
            .unwrap();
            assert_eq!(updated.id, "claude-default");
        }
        let replay = PromptRequest {
            text: "old-credential-only".into(),
            automatic_source_session: Some(SessionId(thread.parse().unwrap())),
            ..PromptRequest::default()
        };
        let transport = fake.clone();
        let error = prompt_using(st.clone(), ws.to_string(), replay, move |_| {
            transport.clone()
        })
        .await
        .expect_err("automatic replay must stop instead of sending the old text");
        assert!(error.message().contains("自动重试"));
        assert!(!fake.launched.load(Ordering::SeqCst));
        let req = serde_json::from_value(serde_json::json!({
            "text":"next-user-message","agent":"claude","account":"claude-default",
            "resume":true,"resume_session":thread,"resume_at_last":true
        }))
        .unwrap();
        let transport = fake.clone();
        let Json(result) =
            prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
                .await
                .unwrap_or_else(|error| panic!("{}", error.message()));
        assert_eq!(result["thread_id"], thread);
        assert_eq!(result["resumed"], false);
        let notices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE session_id=? AND payload LIKE '%从本条消息开始新会话%'")
            .bind(result["session_id"].as_str().unwrap()).fetch_one(st.db.pool()).await.unwrap();
        assert_eq!(notices, 1);
        assert!(!exec_line(&fake).contains("--resume"));
        let payload = fake.stdin.lock().unwrap().last().unwrap().clone();
        let first = String::from_utf8(
            BASE64_STANDARD
                .decode(payload.lines().nth(2).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert!(first.contains("next-user-message"));
        assert!(!first.contains("old-credential-only"));
        let tag: String =
            sqlx::query_scalar("SELECT claude_credential_tag FROM sessions WHERE id = ?")
                .bind(result["session_id"].as_str().unwrap())
                .fetch_one(st.db.pool())
                .await
                .unwrap();
        assert_eq!(tag, fixture_tag(&st).await);
    }
}

#[tokio::test]
async fn automatic_recovery_reuses_its_source_history_with_the_same_subscription() {
    let (_dir, st, ws, fake) = fixture().await;
    resumable_prior(&st, ws).await;
    let thread: String = sqlx::query_scalar("SELECT id FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    let later = SessionId::new();
    sqlx::query("INSERT INTO sessions (id,thread_id,workspace_id,runtime_kind,status,created_at,node,provider_session_id,account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
                 SELECT ?,id,workspace_id,runtime_kind,'done','2',node,'5cf3a8a1-363e-48cb-93e0-c196213ff3cf',account_id,claude_credential_tag,claude_execution_node,claude_location_grant FROM sessions WHERE id=?")
        .bind(later.to_string()).bind(&thread).execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO events (session_id,seq,ts,payload) VALUES (?,1,'2',?)")
        .bind(later.to_string())
        .bind(r#"{"type":"session_started","provider_session_id":"5cf3a8a1-363e-48cb-93e0-c196213ff3cf"}"#)
        .execute(st.db.pool())
        .await
        .unwrap();
    let req = PromptRequest {
        text: "automatic follow-up".into(),
        resume: true,
        resume_session: Some(thread.clone()),
        automatic_source_session: Some(SessionId(thread.parse().unwrap())),
        ..PromptRequest::default()
    };
    let transport = fake.clone();
    let Json(result) = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    assert_eq!(result["resumed"], true);
    assert!(exec_line(&fake).contains("--resume") && exec_line(&fake).contains(PRIOR_PROVIDER));
    assert!(!exec_line(&fake).contains("5cf3a8a1-363e-48cb-93e0-c196213ff3cf"));
}

#[tokio::test]
async fn job_notice_can_start_beside_another_interactive_assistant_thread_only() {
    for (kind, same_thread) in [
        ("assistant", false),
        ("assistant", true),
        ("project", false),
    ] {
        let (_dir, st, ws, fake) = fixture().await;
        resumable_prior(&st, ws).await;
        let (thread, location): (String, String) =
            sqlx::query_as("SELECT id,claude_location_grant FROM sessions")
                .fetch_one(st.db.pool())
                .await
                .unwrap();
        let target = SessionId(thread.parse().unwrap());
        let mut notice = PromptRequest {
            text: "synthetic job completion".into(),
            resume: true,
            resume_session: Some(thread.clone()),
            job_target_session: Some(target),
            required_location_grant: Some(location),
            ..Default::default()
        };
        crate::auto_resume::bind_replay(&st, target, &mut notice)
            .await
            .unwrap();

        sqlx::query("UPDATE workspaces SET kind=? WHERE id=?")
            .bind(kind)
            .bind(ws.to_string())
            .execute(st.db.pool())
            .await
            .unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        let Json(active) = prompt_fake(st.clone(), ws, fake.clone(), "claude")
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(active["interactive"], true);
        let sid = active["session_id"].as_str().unwrap();
        if same_thread {
            sqlx::query("UPDATE sessions SET thread_id=? WHERE id=?")
                .bind(&thread)
                .bind(sid)
                .execute(st.db.pool())
                .await
                .unwrap();
        }
        let live = st.running.read().await[&SessionId(sid.parse().unwrap())]
            .live
            .clone()
            .unwrap();
        {
            let mut state = live.state.lock().await;
            state.pending_user = 0;
            state.idle = true;
        }

        let transport = fake.clone();
        let Json(result) = prompt_using(st.clone(), ws.to_string(), notice, move |_| {
            transport.clone()
        })
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
        if kind == "assistant" && !same_thread {
            assert_eq!(result["thread_id"], thread);
            assert_eq!(result["resumed"], true);
            assert_eq!(fake.stdin.lock().unwrap().len(), 2);
            assert!(
                launched_command(&fake).contains(PRIOR_PROVIDER),
                "{}",
                launched_command(&fake)
            );
        } else {
            assert_eq!(result["admitted"], false);
            assert_eq!(fake.stdin.lock().unwrap().len(), 1);
        }
        let state = live.state.lock().await;
        assert!(state.idle && !state.eof_sent);
        assert!(!fake.killed.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn job_target_session_cold_start_requires_the_prepared_thread_head() {
    for (same_thread, change_account) in [(false, false), (true, false), (true, true)] {
        let (_dir, st, ws, fake) = fixture().await;
        resumable_prior(&st, ws).await;
        let thread = SessionId::new().to_string();
        let (source, location): (String, String) = sqlx::query_as(
            "UPDATE sessions SET thread_id=? WHERE workspace_id=? RETURNING id,claude_location_grant",
        )
        .bind(&thread)
        .bind(ws.to_string())
        .fetch_one(st.db.pool())
        .await
        .unwrap();
        let target = SessionId(source.parse().unwrap());
        let mut notice = PromptRequest {
            text: "synthetic job completion".into(),
            resume: true,
            resume_session: Some(thread.clone()),
            account: Some("claude-default".into()),
            agent: Some("claude".into()),
            job_target_session: Some(target),
            required_location_grant: Some(location),
            ..Default::default()
        };
        crate::auto_resume::bind_replay(&st, target, &mut notice)
            .await
            .unwrap();

        // Another turn finishes after the notice was prepared. A matching clock
        // timestamp still makes the later row the head of its own conversation.
        let later = SessionId::new().to_string();
        let account = if change_account {
            sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,created_at,egress_node,native_config_dir,native_login_email)
                         VALUES('job-other','claude','Other','token','ok','0','ama-1','/home/fixture/other','other@example.test')")
                .execute(st.db.pool()).await.unwrap();
            "job-other"
        } else {
            "claude-default"
        };
        let binding = crate::accounts::get(&st, account).await.unwrap();
        let later_provider = SessionId::new().to_string();
        sqlx::query("INSERT INTO sessions(id,thread_id,workspace_id,runtime_kind,status,created_at,node,provider_session_id,
                        account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
                     SELECT ?,?,workspace_id,runtime_kind,'done',created_at,node,?,?,?,?,claude_location_grant
                     FROM sessions WHERE id=?")
            .bind(&later).bind(if same_thread { &thread } else { &later })
            .bind(&later_provider).bind(account).bind(binding.native_binding_tag().unwrap())
            .bind(binding.egress_node).bind(&source).execute(st.db.pool()).await.unwrap();
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES(?,1,'1',?)")
            .bind(&later)
            .bind(format!(
                r#"{{"type":"session_started","provider_session_id":"{later_provider}"}}"#
            ))
            .execute(st.db.pool())
            .await
            .unwrap();

        let transport = fake.clone();
        let result = prompt_using(st.clone(), ws.to_string(), notice, move |_| {
            transport.clone()
        })
        .await;
        if same_thread {
            let err = result.unwrap_err();
            assert!(
                err.message().contains("后台任务的原会话"),
                "{}",
                err.message()
            );
            assert!(!fake.launched.load(Ordering::SeqCst));
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sessions WHERE workspace_id=?")
                    .bind(ws.to_string())
                    .fetch_one(st.db.pool())
                    .await
                    .unwrap(),
                2
            );
        } else {
            let Json(out) = result.unwrap_or_else(|e| panic!("{}", e.message()));
            assert_eq!(out["resumed"], true);
            assert_eq!(out["thread_id"], thread);
            let exec = exec_line(&fake);
            assert!(exec.contains("--resume") && exec.contains(PRIOR_PROVIDER));
            assert!(!exec.contains(&later_provider));
            // The launch is bound to claude-default through its stand-in grant.
            let grant = crate::proxy::secret(&st, "claude-default").await.unwrap();
            let cmd = launched_command(&fake);
            assert!(cmd.contains(&grant), "grant={grant}\n{cmd}");
        }
    }
}

#[tokio::test]
async fn switching_subscription_accounts_starts_a_new_provider_session() {
    let (_dir, st, ws, fake) = fixture().await;
    resumable_prior(&st, ws).await;
    sqlx::query("INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, egress_node,native_config_dir,native_login_email)
        SELECT 'prior-account', provider, 'prior', auth_mode, status, config_dir, created_at, egress_node,'/fixture/other-enrollment','other@example.test'
        FROM accounts WHERE id = 'claude-default'").execute(st.db.pool()).await.unwrap();
    let prior_tag = crate::accounts::get(&st, "prior-account")
        .await
        .unwrap()
        .native_binding_tag()
        .unwrap();
    sqlx::query("UPDATE sessions SET account_id='prior-account',claude_credential_tag=?")
        .bind(prior_tag)
        .execute(st.db.pool())
        .await
        .unwrap();
    let req = serde_json::from_value(serde_json::json!({
        "text": "继续", "agent": "claude", "resume": true, "account": "claude-default"
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    assert!(fake.launched.load(Ordering::SeqCst));
    assert!(!exec_line(&fake).contains("--resume"));
    let account: String =
        sqlx::query_scalar("SELECT account_id FROM sessions WHERE provider_session_id != ?")
            .bind(PRIOR_PROVIDER)
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    assert_eq!(account, "claude-default");
}

#[tokio::test]
async fn an_endpoint_model_is_not_sent_to_a_claude_account() {
    let (dir, st, ws, fake) = fixture().await;
    endpoint_account(&st, dir.path()).await;
    let req = serde_json::from_value(serde_json::json!({
        "text": "hi", "agent": "claude", "account": "claude-default", "model": "deepseek-flash",
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let exec = exec_line(&fake);
    assert!(!exec.contains("deepseek-flash"), "{exec}");
    assert!(!launched_command(&fake).contains("api.deepseek.com"));
}

#[tokio::test]
async fn an_explicit_claude_account_fixes_the_provider_for_auto_turns() {
    for resume in [false, true] {
        let (_dir, st, ws, fake) = fixture().await;
        if resume {
            resumable_prior(&st, ws).await;
            sqlx::query("UPDATE sessions SET runtime_kind = 'codex', account_id = 'codex-default'")
                .execute(st.db.pool())
                .await
                .unwrap();
        }
        crate::office::kv_put(
            &st,
            "routing",
            &serde_json::json!({ "enabled": !resume, "channels": ["codex"], "first": "codex" }),
        )
        .await
        .unwrap();
        let req = serde_json::from_value(serde_json::json!({
            "text": "hello", "agent": "auto", "account": "claude-default",
            "model": "sonnet", "resume": resume,
        }))
        .unwrap();
        let transport = fake.clone();
        let result = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        let (runtime, account, route): (String, String, Option<String>) =
            sqlx::query_as("SELECT runtime_kind, account_id, route FROM sessions WHERE id = ?1")
                .bind(result.0["session_id"].as_str().unwrap())
                .fetch_one(st.db.pool())
                .await
                .unwrap();
        assert_eq!(
            (runtime.as_str(), account.as_str()),
            ("claude", "claude-default")
        );
        assert!(route.is_none());
        let cmd = exec_line(&fake);
        assert!(cmd.contains("--model sonnet"), "{cmd}");
        assert!(!cmd.contains(PRIOR_PROVIDER), "{cmd}");
    }
}

#[tokio::test]
async fn an_invalid_explicit_account_prevents_launch() {
    let (_dir, st, ws, fake) = fixture().await;
    sqlx::query(
        "INSERT INTO agents (id, name, runtime, account, created_at, updated_at)
         VALUES ('profile', 'Test', 'devin', 'claude-default', '0', '0')",
    )
    .execute(st.db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, egress_node, disabled, created_at)
         VALUES ('disabled-account', 'claude', 'Disabled', 'token', 'unknown', 'ama-1', 1, '0')",
    )
    .execute(st.db.pool())
    .await
    .unwrap();
    for (request, reason) in [
        (
            serde_json::json!({"agent": "devin", "account": "claude-default"}),
            "不匹配",
        ),
        (
            serde_json::json!({"agent": "claude", "account": "codex-default"}),
            "不匹配",
        ),
        (
            serde_json::json!({"agent": "auto", "profile": "profile"}),
            "不匹配",
        ),
        (
            serde_json::json!({"agent": "auto", "account": "deleted-account"}),
            "找不到",
        ),
        (
            serde_json::json!({"agent": "auto", "account": "disabled-account"}),
            "不可用",
        ),
    ] {
        let mut body = request;
        body["text"] = serde_json::json!("hello");
        let req = serde_json::from_value(body).unwrap();
        let transport = fake.clone();
        let err = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
            .await
            .expect_err("invalid account must stop before launch");
        assert!(err.message().contains(reason), "{}", err.message());
        assert_eq!(
            err.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }
    assert!(!fake.launched.load(Ordering::SeqCst));
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(sessions, 0);
}

#[tokio::test]
async fn an_auto_turn_runs_where_routing_points_and_says_why_under_the_message() {
    let (_dir, st, ws, fake) = fixture().await;
    crate::office::kv_put(
        &st,
        "routing",
        &serde_json::json!({ "channels": ["codex", "claude"], "first": "codex" }),
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO rate_limit_snapshots (account_id, window_name, utilization, resets_at, observed_at)
         VALUES ('codex-default', 'five_hour', 0.9, ?1, ?2)",
    )
    .bind((Utc::now() + chrono::Duration::hours(2)).to_rfc3339())
    .bind(Utc::now().to_rfc3339())
    .execute(st.db.pool())
    .await
    .unwrap();
    let req = serde_json::from_value(serde_json::json!({ "text": "hi", "agent": "auto" })).unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    assert!(fake.launched.load(Ordering::SeqCst));
    let (runtime, route, request): (String, Option<String>, Option<String>) =
        sqlx::query_as("SELECT runtime_kind, route, request FROM sessions")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    assert_eq!(runtime, "claude");
    let route: serde_json::Value = serde_json::from_str(&route.unwrap()).unwrap();
    assert_eq!(route["channel"], "claude");
    assert_eq!(route["skipped"][0]["why"], "over_line");
    let request: serde_json::Value = serde_json::from_str(&request.unwrap()).unwrap();
    assert_eq!(request["agent"], "claude");
    let events: Vec<(i64, String)> = sqlx::query_as("SELECT seq, payload FROM events ORDER BY seq")
        .fetch_all(st.db.pool())
        .await
        .unwrap();
    assert!(events[0].1.contains("user_message"), "{events:?}");
    assert_eq!(events[1].0, 2);
    assert!(
        events[1]
            .1
            .contains("Auto → Claude Code · Codex is over its usage line"),
        "{events:?}"
    );
}

// A model-routing fixture uses an explicitly configured API account. Native
// subscription continuations have their own destination and never call the judge.
async fn auto_prior(st: &Shared, ws: WorkspaceId) -> String {
    let directory = st.mesh_ctx.staging_dir.parent().unwrap();
    endpoint_account(st, directory).await;
    sqlx::query("UPDATE accounts SET display_name='Review API', endpoint=? WHERE id='ds'")
        .bind(serde_json::json!({"base_url":"https://api.example.test/v1","models":["haiku","sonnet","opus","fable"],"default_model":"opus","small_model":"haiku"}).to_string())
        .execute(st.db.pool()).await.unwrap();

    let prior = SessionId::new().to_string();
    sqlx::query(
        "INSERT INTO sessions (id,workspace_id,runtime_kind,status,created_at,node,provider_session_id,account_id,
            route)
         SELECT ?1,id,'claude','done','1','local',?4,'ds',?3
         FROM workspaces WHERE id=?2",
    )
    .bind(&prior)
    .bind(ws.to_string())
    .bind(r#"{"channel":"acc:ds","runtime":"claude","account":"ds","model":null,"label":"Review API"}"#)
    .bind(PRIOR_PROVIDER)
    .execute(st.db.pool())
    .await
    .unwrap();
    for (seq, payload) in [
        (
            1,
            r#"{"type":"user_message","text":"what does this repo do?"}"#,
        ),
        (
            2,
            &format!(
                r#"{{"type":"session_started","provider_session_id":"{PRIOR_PROVIDER}","model":"claude-opus-5-5"}}"#
            ),
        ),
    ] {
        sqlx::query("INSERT INTO events (session_id, seq, ts, payload) VALUES (?1, ?2, '1', ?3)")
            .bind(&prior)
            .bind(seq)
            .bind(payload)
            .execute(st.db.pool())
            .await
            .unwrap();
    }
    prior
}

async fn picking_jev(wanted: &'static str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let received = hits.clone();
    let app = axum::Router::new().route(
        "/v1/systemone",
        axum::routing::post(move |body: axum::Json<serde_json::Value>| {
            received.fetch_add(1, Ordering::SeqCst);
            async move {
                let criteria = body.0["questions"]["model"]["criteria"].clone();
                let keys: Vec<String> = criteria
                    .as_object()
                    .map(|o| o.keys().cloned().collect())
                    .unwrap_or_default();
                let pick = keys
                    .iter()
                    .find(|k| {
                        criteria[k.as_str()]
                            .as_str()
                            .is_some_and(|a| a.contains(wanted))
                    })
                    .cloned()
                    .unwrap_or_default();
                let probs: serde_json::Map<String, serde_json::Value> = keys
                    .iter()
                    .map(|k| {
                        (
                            k.clone(),
                            serde_json::json!(if *k == pick { 0.8 } else { 0.01 }),
                        )
                    })
                    .collect();
                axum::Json(serde_json::json!({
                    "answers": {
                        "difficulty": { "score": 0.2, "confidence": 0.9 },
                        "kind": { "choice": "question", "confidence": 0.9 },
                        "model": { "choice": pick, "confidence": 0.8, "probabilities": probs }
                    }
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/v1/systemone"), hits)
}

async fn latest_turn(st: &Shared) -> (String, Option<String>, Vec<String>) {
    let (id, route): (String, Option<String>) =
        sqlx::query_as("SELECT id, route FROM sessions ORDER BY created_at DESC LIMIT 1")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    let events: Vec<String> =
        sqlx::query_scalar("SELECT payload FROM events WHERE session_id = ?1 ORDER BY seq")
            .bind(&id)
            .fetch_all(st.db.pool())
            .await
            .unwrap();
    (id, route, events)
}

#[tokio::test]
async fn an_auto_followup_stays_put_without_a_clear_reason_to_move() {
    let (_dir, st, ws, fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    let req = serde_json::from_value(serde_json::json!({
        "text": "and the tests?", "agent": "auto", "resume": true, "resume_session": thread,
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let (_, route, events) = latest_turn(&st).await;
    let route: serde_json::Value = serde_json::from_str(&route.unwrap()).unwrap();
    assert_eq!(route["kept"], true);
    assert!(events.iter().all(|e| !e.contains("Auto →")), "{events:?}");
    assert!(
        exec_line(&fake).contains("--model opus"),
        "{}",
        exec_line(&fake)
    );
}

#[tokio::test]
async fn an_auto_followup_moves_to_a_lighter_model_when_jev_is_sure() {
    let (_dir, st, ws, fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    crate::routing::jev::save_key(&st, "ts-key-123456").unwrap();
    let (url, hits) = picking_jev("haiku through").await;
    crate::office::kv_put(&st, "routing", &serde_json::json!({ "jev_url": url }))
        .await
        .unwrap();
    let req = serde_json::from_value(serde_json::json!({
        "text": "what is 2 + 2?", "agent": "auto", "resume": true, "resume_session": thread,
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let (_, route, events) = latest_turn(&st).await;
    let route: serde_json::Value = serde_json::from_str(&route.unwrap()).unwrap();
    assert_eq!(route["model"], "haiku");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        events
            .iter()
            .any(|e| e.contains("Auto → Review API · haiku · trivial question")),
        "{events:?}"
    );
    assert!(
        exec_line(&fake).contains("--model haiku"),
        "{}",
        exec_line(&fake)
    );
}

#[tokio::test]
async fn naming_a_model_in_an_auto_conversation_takes_it_off_auto() {
    let (_dir, st, ws, fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    let req = serde_json::from_value(serde_json::json!({
        "text": "redo it", "agent": "claude", "model": "sonnet", "resume": true, "resume_session": thread,
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
    let (_, route, _) = latest_turn(&st).await;
    assert_eq!(route, None);
    assert!(
        exec_line(&fake).contains("--model sonnet"),
        "{}",
        exec_line(&fake)
    );
}

#[tokio::test]
async fn back_on_auto_after_a_manual_switch_starts_from_the_manual_pick() {
    let (_dir, st, ws, _fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, runtime_kind, status, created_at, node, thread_id, request)
         VALUES (?1, ?2, 'codex', 'done', '2', 'local', ?3, ?4)",
    )
    .bind(SessionId::new().to_string())
    .bind(ws.to_string())
    .bind(&thread)
    .bind(r#"{"text":"redo","agent":"codex","model":"gpt-5.5-codex"}"#)
    .execute(st.db.pool())
    .await
    .unwrap();
    let on_codex = crate::routing::current(&st, &thread, "codex", None).await;
    assert_eq!(on_codex.model.as_deref(), Some("gpt-5.5-codex"));
    assert_eq!(on_codex.channel, "codex");
    let stale = crate::routing::current(&st, &thread, "claude", None).await;
    assert_eq!(stale.model, None);
    assert_eq!(stale.opening, "what does this repo do?");
}

async fn moody_jev(wanted: &'static str, unhappy: f64) -> String {
    let app = axum::Router::new().route(
        "/v1/systemone",
        axum::routing::post(move |body: axum::Json<serde_json::Value>| async move {
            let criteria = body.0["questions"]["model"]["criteria"].clone();
            let keys: Vec<String> = criteria
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            let pick = keys
                .iter()
                .find(|k| {
                    criteria[k.as_str()]
                        .as_str()
                        .is_some_and(|a| a.contains(wanted))
                })
                .cloned()
                .unwrap_or_default();
            let probs: serde_json::Map<String, serde_json::Value> = keys
                .iter()
                .map(|k| {
                    (
                        k.clone(),
                        serde_json::json!(if *k == pick { 0.8 } else { 0.01 }),
                    )
                })
                .collect();
            axum::Json(serde_json::json!({
                "answers": {
                    "difficulty": { "score": 2.0, "confidence": 0.9 },
                    "kind": { "choice": "fix", "confidence": 0.9 },
                    "model": { "choice": pick, "confidence": 0.8, "probabilities": probs },
                    "unhappy": { "type": "noul", "noul": unhappy }
                }
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1/systemone")
}

async fn auto_turn(
    st: &Shared,
    ws: WorkspaceId,
    fake: &Arc<FakeTransport>,
    thread: &str,
    text: &str,
) {
    let req = serde_json::from_value(serde_json::json!({
        "text": text, "agent": "auto", "resume": true, "resume_session": thread,
    }))
    .unwrap();
    let transport = fake.clone();
    let _ = prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
        .await
        .unwrap_or_else(|error| panic!("{}", error.message()));
}

#[tokio::test]
async fn an_unhappy_followup_climbs_one_step_even_if_jev_leans_lighter() {
    let (_dir, st, ws, fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    crate::routing::jev::save_key(&st, "ts-key-123456").unwrap();
    let url = moody_jev("haiku through", 0.9).await;
    crate::office::kv_put(&st, "routing", &serde_json::json!({ "jev_url": url }))
        .await
        .unwrap();
    auto_turn(&st, ws, &fake, &thread, "that is still wrong, redo it").await;
    let (_, route, events) = latest_turn(&st).await;
    let route: serde_json::Value = serde_json::from_str(&route.unwrap()).unwrap();
    assert_eq!(route["model"], "fable");
    assert!(
        events
            .iter()
            .any(|e| e
                .contains("Auto → Review API · fable · you seemed unhappy with the last result")),
        "{events:?}"
    );
    assert!(
        exec_line(&fake).contains("--model fable"),
        "{}",
        exec_line(&fake)
    );
}

#[tokio::test]
async fn an_unhappy_followup_at_the_top_names_another_agent_instead() {
    let (_dir, st, ws, fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    sqlx::query("UPDATE sessions SET route = ?1 WHERE id = ?2")
        .bind(r#"{"channel":"acc:ds","runtime":"claude","account":"ds","model":"fable","label":"Review API · fable"}"#)
        .bind(&thread)
        .execute(st.db.pool())
        .await
        .unwrap();
    crate::routing::jev::save_key(&st, "ts-key-123456").unwrap();
    let url = moody_jev("haiku through", 0.95).await;
    crate::office::kv_put(
        &st,
        "routing",
        &serde_json::json!({ "jev_url": url, "first":"codex","channels":["codex"] }),
    )
    .await
    .unwrap();
    auto_turn(&st, ws, &fake, &thread, "no, this is wrong again").await;
    let (_, route, events) = latest_turn(&st).await;
    let route: serde_json::Value = serde_json::from_str(&route.unwrap()).unwrap();
    assert_eq!(route["kept"], true);
    assert_eq!(route["model"], "fable");
    assert!(
        events.iter().any(
            |e| e.contains("Already on the strongest Review API setup · try /model codex high")
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn with_escalation_off_an_unhappy_message_is_routed_as_usual() {
    let (_dir, st, ws, fake) = fixture().await;
    let thread = auto_prior(&st, ws).await;
    crate::routing::jev::save_key(&st, "ts-key-123456").unwrap();
    let url = moody_jev("haiku through", 0.9).await;
    crate::office::kv_put(
        &st,
        "routing",
        &serde_json::json!({ "jev_url": url, "escalate": false }),
    )
    .await
    .unwrap();
    auto_turn(&st, ws, &fake, &thread, "that is still wrong").await;
    let (_, route, _) = latest_turn(&st).await;
    let route: serde_json::Value = serde_json::from_str(&route.unwrap()).unwrap();
    assert_eq!(route["model"], "haiku");
}

#[test]
fn remote_hands_show_pictures_only_to_models_that_take_them() {
    let blind = crate::accounts::Endpoint {
        base_url: "https://api.example.com/anthropic".into(),
        models: vec!["m".into()],
        default_model: "m".into(),
        small_model: None,
        preset: None,
        images: false,
        direct: false,
        quota: None,
    };
    let sighted = crate::accounts::Endpoint {
        images: true,
        ..blind.clone()
    };
    assert!(sees_images("claude", None));
    assert!(sees_images("claude", Some(&sighted)));
    assert!(!sees_images("claude", Some(&blind)));
    assert!(!sees_images("codex", None));
}

#[tokio::test]
async fn subscription_followups_never_send_the_prompt_or_history_to_the_model_judge() {
    let (url, hits) = picking_jev("haiku through").await;
    for change in [
        "same",
        "historical alias",
        "explicit system default",
        "explicit named Codex",
        "invalid named account",
        "excluded",
        "no provider initialization",
        "later uninitialized turn under the same binding",
        "later uninitialized turn under a different binding",
        "uninitialized switch in between",
        "all turns rewound",
        "deleted",
        "disabled",
        "converted endpoint",
        "new credential",
        "old queue",
        "stale queued credential",
        "queued to another runtime",
        "queued without named account",
        "same queued credential",
    ] {
        let (_dir, st, ws, fake) = fixture().await;
        resumable_prior(&st, ws).await;
        let thread: String = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
        let location: String =
            sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id=?")
                .bind(ws.to_string())
                .fetch_one(st.db.pool())
                .await
                .unwrap();
        sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,created_at,egress_node,native_config_dir,native_login_email)
            VALUES('subscription-a','claude','Account A','token','unknown','0','ama-1','/home/fixture/other','a@example.test')")
            .execute(st.db.pool()).await.unwrap();
        let tag = crate::accounts::get(&st, "subscription-a")
            .await
            .unwrap()
            .native_binding_tag()
            .unwrap();
        sqlx::query("UPDATE sessions SET account_id='subscription-a',claude_execution_node='ama-1',claude_credential_tag=?")
            .bind(&tag).execute(st.db.pool()).await.unwrap();
        crate::routing::jev::save_key(&st, "ts-key-123456").unwrap();
        crate::office::kv_put(
            &st,
            "routing",
            &serde_json::json!({"enabled":true,"jev_url":url}),
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES(?,2,'2',?)")
            .bind(&thread)
            .bind(r#"{"type":"user_message","text":"earlier subscription text"}"#)
            .execute(st.db.pool())
            .await
            .unwrap();
        let mut req = PromptRequest {
            text: "private subscription follow-up".into(),
            agent: Some("auto".into()),
            resume: true,
            resume_session: Some(thread.clone()),
            ..Default::default()
        };
        match change {
            "same" => req.account = Some("auto".into()),
            "explicit system default" => req.account = Some("default".into()),
            "explicit named Codex" => req.account = Some("codex-default".into()),
            "invalid named account" => req.account = Some("deleted-name".into()),
            "excluded" => req.exclude_accounts.push("subscription-a".into()),
            "historical alias" => {
                sqlx::query("UPDATE sessions SET runtime_kind='claude_cli'")
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "later uninitialized turn under the same binding"
            | "later uninitialized turn under a different binding"
            | "uninitialized switch in between" => {
                sqlx::query("INSERT INTO sessions (id,workspace_id,thread_id,runtime_kind,status,created_at,node,
                             account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
                             SELECT ?,workspace_id,id,runtime_kind,'failed','3',node,
                                account_id,claude_credential_tag,claude_execution_node,claude_location_grant FROM sessions")
                    .bind(SessionId::new().to_string()).execute(st.db.pool()).await.unwrap();
                if change == "uninitialized switch in between" {
                    sqlx::query("INSERT INTO sessions (id,workspace_id,thread_id,runtime_kind,status,created_at,node,
                                account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
                                 SELECT ?,workspace_id,id,runtime_kind,'failed','2',node,
                                   'claude-default',?,'ama-0',claude_location_grant FROM sessions WHERE id=?")
                        .bind(SessionId::new().to_string()).bind(fixture_tag(&st).await).bind(&thread)
                        .execute(st.db.pool()).await.unwrap();
                }
                if change.ends_with("a different binding") {
                    sqlx::query("UPDATE sessions SET account_id='claude-default',claude_execution_node='ama-0',
                         claude_credential_tag=? WHERE id=?").bind(fixture_tag(&st).await).bind(&thread)
                        .execute(st.db.pool()).await.unwrap();
                }
            }
            "all turns rewound" => {
                sqlx::query("UPDATE sessions SET rewound_at='1'")
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "no provider initialization" => {
                sqlx::query("DELETE FROM events WHERE seq=1")
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "deleted" => {
                sqlx::query("DELETE FROM accounts WHERE id='subscription-a'")
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "disabled" => {
                sqlx::query("UPDATE accounts SET disabled=1 WHERE id='subscription-a'")
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "converted endpoint" => {
                let (endpoint, _) = endpoint_account(&st, _dir.path()).await;
                sqlx::query("UPDATE sessions SET account_id=?")
                    .bind(endpoint)
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            "new credential" => {
                sqlx::query("UPDATE accounts SET workspace_grant_revision=workspace_grant_revision+1 WHERE id='subscription-a'")
                .execute(st.db.pool()).await.unwrap();
            }
            "old queue" => req.queued_location_grant = Some(location),
            "stale queued credential"
            | "queued to another runtime"
            | "queued without named account"
            | "same queued credential" => {
                req.queued_location_grant = Some(location);
                req.queued_credential_tag = Some(if change == "stale queued credential" {
                    "0".repeat(64)
                } else {
                    tag
                });
                req.account =
                    (change != "queued without named account").then(|| "subscription-a".into());
                if change == "queued to another runtime" {
                    req.agent = Some("codex".into());
                }
            }
            _ => unreachable!(),
        }
        let transport = fake.clone();
        let result =
            prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone()).await;
        assert_eq!(hits.load(Ordering::SeqCst), 0, "{change}");
        if change == "explicit named Codex" {
            let Json(result) = result.unwrap_or_else(|e| panic!("{}", e.message()));
            let actual: (String, String, Option<String>) =
                sqlx::query_as("SELECT runtime_kind,account_id,route FROM sessions WHERE id=?")
                    .bind(result["session_id"].as_str().unwrap())
                    .fetch_one(st.db.pool())
                    .await
                    .unwrap();
            assert_eq!(actual, ("codex".into(), "codex-default".into(), None));
            assert!(fake.launched.load(Ordering::SeqCst));
            continue;
        }
        if matches!(
            change,
            "same"
                | "historical alias"
                | "explicit system default"
                | "no provider initialization"
                | "later uninitialized turn under the same binding"
                | "later uninitialized turn under a different binding"
                | "uninitialized switch in between"
                | "all turns rewound"
                | "new credential"
                | "same queued credential"
        ) {
            let Json(result) = result.unwrap_or_else(|e| panic!("{change}: {}", e.message()));
            let (account, node, route): (String, String, Option<String>) = sqlx::query_as(
                "SELECT account_id,claude_execution_node,route FROM sessions WHERE id=?",
            )
            .bind(result["session_id"].as_str().unwrap())
            .fetch_one(st.db.pool())
            .await
            .unwrap();
            let expected = if change == "explicit system default" {
                ("claude-default", "ama-0", None)
            } else {
                ("subscription-a", "ama-1", None)
            };
            assert_eq!(
                (account.as_str(), node.as_str(), route),
                expected,
                "{change}"
            );
            assert_eq!(result["thread_id"], thread, "{change}");
            assert_eq!(
                result["resumed"],
                matches!(
                    change,
                    "same"
                        | "historical alias"
                        | "later uninitialized turn under the same binding"
                        | "same queued credential"
                ),
                "{change}"
            );
            assert!(!launched_command(&fake).contains("__claude-native-session"));
        } else {
            assert!(result.is_err(), "{change}");
            assert!(!fake.launched.load(Ordering::SeqCst), "{change}");
        }
    }
}

#[tokio::test]
async fn new_automatic_queue_requires_the_chosen_subscriptions_original_grant() {
    for captured in ["original", "changed", "not listed", "legacy"] {
        let (_dir, st, ws, fake) = fixture().await;
        crate::office::kv_put(
            &st,
            "routing",
            &serde_json::json!({"first":"claude","channels":["claude"]}),
        )
        .await
        .unwrap();
        let location: String =
            sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id=?")
                .bind(ws.to_string())
                .fetch_one(st.db.pool())
                .await
                .unwrap();
        let candidates = match captured {
            "legacy" => None,
            "not listed" => Some(std::collections::BTreeMap::new()),
            _ => Some(std::collections::BTreeMap::from([(
                "claude-default".into(),
                fixture_tag(&st).await,
            )])),
        };
        if captured == "changed" {
            sqlx::query("UPDATE accounts SET workspace_grant_revision=workspace_grant_revision+1 WHERE id='claude-default'")
                .execute(st.db.pool()).await.unwrap();
        }
        let req = PromptRequest {
            text: "new explicitly automatic request".into(),
            agent: Some("auto".into()),
            queued_location_grant: Some(location),
            queued_auto_credentials: candidates,
            ..Default::default()
        };
        let transport = fake.clone();
        let result =
            prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone()).await;
        if captured == "original" {
            let Json(result) = result.unwrap_or_else(|e| panic!("{}", e.message()));
            let target: (String, String) =
                sqlx::query_as("SELECT account_id,claude_execution_node FROM sessions WHERE id=?")
                    .bind(result["session_id"].as_str().unwrap())
                    .fetch_one(st.db.pool())
                    .await
                    .unwrap();
            assert_eq!(target, ("claude-default".into(), "ama-0".into()));
            assert!(!launched_command(&fake).contains("__claude-native-session"));
        } else {
            assert!(result.is_err(), "{captured}");
            assert!(!fake.launched.load(Ordering::SeqCst), "{captured}");
        }
    }
}

#[tokio::test]
async fn an_implicit_busy_followup_only_enters_the_latest_turn_in_the_workspace() {
    for layout in ["single", "two threads", "two turns in one thread"] {
        let (_dir, st, ws, fake) = fixture().await;
        sqlx::query("UPDATE workspaces SET kind='assistant' WHERE id=?")
            .bind(ws.to_string())
            .execute(st.db.pool())
            .await
            .unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        let Json(first) = prompt_fake(st.clone(), ws, fake.clone(), "claude")
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        let first = first["session_id"].as_str().unwrap().to_string();
        let latest = if layout == "single" {
            first.clone()
        } else {
            sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,created_at,egress_node,native_config_dir,native_login_email)
                         VALUES('other','claude','Second','token','ok','0','ama-1','/home/fixture/other','other@example.test')")
                .execute(st.db.pool()).await.unwrap();
            let req = PromptRequest {
                text: "start other account".into(),
                account: Some("other".into()),
                ..Default::default()
            };
            let transport = fake.clone();
            let Json(second) =
                prompt_using(st.clone(), ws.to_string(), req, move |_| transport.clone())
                    .await
                    .unwrap_or_else(|e| panic!("{}", e.message()));
            let second = second["session_id"].as_str().unwrap().to_string();
            if layout == "two turns in one thread" {
                sqlx::query("UPDATE sessions SET thread_id=? WHERE id=?")
                    .bind(&first)
                    .bind(&second)
                    .execute(st.db.pool())
                    .await
                    .unwrap();
            }
            assert_eq!(st.running.read().await.len(), 2);
            let older = st.running.read().await[&SessionId(first.parse().unwrap())]
                .live
                .clone()
                .unwrap();
            older.state.lock().await.idle = true;
            second
        };
        let current = st.running.read().await[&SessionId(latest.parse().unwrap())]
            .live
            .clone()
            .unwrap();
        let send = |text: &'static str, interject| {
            let transport = fake.clone();
            prompt_using(
                st.clone(),
                ws.to_string(),
                PromptRequest {
                    agent: Some("auto".into()),
                    text: text.into(),
                    resume: true,
                    interject,
                    ..Default::default()
                },
                move |_| transport.clone(),
            )
        };
        current.state.lock().await.idle = false;
        let Json(blocked) = send("wait for latest", false)
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(blocked["admitted"], false, "{layout}");
        assert!(fake.inputs.lock().unwrap().is_empty(), "{layout}");
        for (idle, interject, text) in [
            (false, true, "steer latest"),
            (true, false, "continue latest"),
        ] {
            current.state.lock().await.idle = idle;
            let Json(joined) = send(text, interject)
                .await
                .unwrap_or_else(|e| panic!("{}", e.message()));
            assert_eq!(joined["session_id"], latest, "{layout}");
            assert_eq!(joined["interjected"], true, "{layout}");
            let inputs = fake.inputs.lock().unwrap();
            let (script, payload) = inputs.last().unwrap();
            assert!(script.contains(&latest), "{layout}: wrong process");
            assert!(payload.contains(text), "{layout}: missing input");
        }
        assert_eq!(fake.inputs.lock().unwrap().len(), 2);
        if layout == "two threads" {
            let another = PromptRequest {
                text: "explicit earlier thread".into(),
                agent: Some("auto".into()),
                resume: true,
                resume_session: Some(first.clone()),
                ..Default::default()
            };
            let transport = fake.clone();
            let Json(joined) = prompt_using(st.clone(), ws.to_string(), another, move |_| {
                transport.clone()
            })
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
            assert_eq!(joined["session_id"], first);
            let inputs = fake.inputs.lock().unwrap();
            assert!(inputs.last().unwrap().0.contains(&first));
        }
        if layout != "single" {
            sqlx::query("UPDATE workspaces SET kind='project' WHERE id=?")
                .bind(ws.to_string())
                .execute(st.db.pool())
                .await
                .unwrap();
            sqlx::query("INSERT INTO sessions (id,workspace_id,runtime_kind,status,created_at,node,account_id)
                        VALUES(?,?,'claude','done','9999','local','claude-default')")
                .bind(SessionId::new().to_string()).bind(ws.to_string()).execute(st.db.pool()).await.unwrap();
            let prior_inputs = fake.inputs.lock().unwrap().len();
            let Json(stopped) = send("latest is already closed", true)
                .await
                .unwrap_or_else(|e| panic!("{}", e.message()));
            assert_eq!(stopped["admitted"], false);
            assert_eq!(fake.inputs.lock().unwrap().len(), prior_inputs);
        }
    }
}

/// The fake transport's follower ends at once and would retire the session
/// while the test is still arranging it; pin the session as running.
async fn pin_running(st: &Shared, sid: SessionId) {
    let mut running = st.running.write().await;
    let entry = running.get_mut(&sid).expect("session is running");
    entry.task.abort();
    entry.task = tokio::spawn(std::future::pending());
}

fn long_ago() -> Option<std::time::Instant> {
    std::time::Instant::now()
        .checked_sub(crate::run::SETTLE_AFTER + std::time::Duration::from_secs(1))
}

#[tokio::test]
async fn a_message_reaches_a_session_whose_turn_is_over_and_only_has_background_tasks() {
    let (_dir, st, ws, fake) = fixture().await;
    let Json(first) = prompt_fake(st.clone(), ws, fake.clone(), "claude")
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    let sid = SessionId(first["session_id"].as_str().unwrap().parse().unwrap());
    pin_running(&st, sid).await;
    let live = st.running.read().await[&sid].live.clone().unwrap();
    {
        // `idle` stayed false (stale bookkeeping) but the turn finished long ago
        // and a background task keeps the process, with stdin still open, alive.
        let mut s = live.state.lock().await;
        s.pending_user = 0;
        s.idle = false;
        s.bg.insert("until-loop".into());
        s.finished_at = long_ago();
    }
    let req = serde_json::from_value(
        serde_json::json!({"text":"are you there?","agent":"claude","resume":true}),
    )
    .unwrap();
    let t = fake.clone();
    let Json(r) = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(r["interjected"], true, "{r}");
    assert_eq!(r["session_id"], sid.to_string());
    {
        let inputs = fake.inputs.lock().unwrap();
        let (script, payload) = inputs.last().expect("message not written");
        assert!(script.contains(&sid.to_string()) && payload.contains("are you there?"));
    }
    assert!(live.state.lock().await.finished_at.is_none());
}

#[tokio::test]
async fn a_session_with_closed_input_keeps_new_messages_waiting_instead_of_a_second_process() {
    let (_dir, st, ws, fake) = fixture().await;
    let Json(first) = prompt_fake(st.clone(), ws, fake.clone(), "claude")
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    let sid = SessionId(first["session_id"].as_str().unwrap().parse().unwrap());
    pin_running(&st, sid).await;
    let live = st.running.read().await[&sid].live.clone().unwrap();
    {
        // stdin is already closed: no message can be written to this process.
        let mut s = live.state.lock().await;
        s.pending_user = 0;
        s.idle = false;
        s.eof_sent = true;
        s.finished_at = long_ago();
    }
    // Still inside the grace period, the turn counts as in progress.
    live.state.lock().await.finished_at = Some(std::time::Instant::now());
    let req = serde_json::from_value(serde_json::json!({"text":"hello","agent":"claude"})).unwrap();
    let t = fake.clone();
    let Json(r) = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(r["admitted"], false, "{r}");

    // Long after the turn ended the process still cannot read input. A second
    // --resume process beside it could interleave writes to the same Claude
    // session, so the message is not admitted; it waits for the old one to exit.
    live.state.lock().await.finished_at = long_ago();
    let req = serde_json::from_value(serde_json::json!({"text":"hello","agent":"claude"})).unwrap();
    let t = fake.clone();
    let Json(r) = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(r["admitted"], false, "{r}");
    assert!(
        !fake.killed.load(Ordering::SeqCst),
        "the old process must not be killed"
    );
    assert_eq!(
        st.running.read().await.len(),
        1,
        "no second process was started"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_claude_session_carries_no_proxy_and_only_its_loopback_base_url() {
    let (dir, st, ws, fake) = fixture().await;
    let home = dir.path().join("accounts/claude/tun");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(crate::accounts::KEY_FILE), "blz-fixture-stand-in").unwrap();
    let endpoint = serde_json::json!({
        "base_url": "http://127.0.0.1:7890",
        "models": ["claude-opus-5-5"],
        "default_model": "claude-opus-5-5",
        "direct": true,
        "quota": {"node": "ali", "account": "peer-tun"},
    });
    sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, endpoint)
         VALUES ('tun', 'claude', 'Tunnel', 'endpoint', 'ok', ?1, '0', ?2)",
    )
    .bind(home.display().to_string())
    .bind(endpoint.to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    // A workspace shell's proxy, as node_net_env would inject it.
    let req = serde_json::from_value(
        serde_json::json!({"text":"fixture","agent":"claude","account":"tun",
        "env":{"https_proxy":"http://10.126.126.198:7897","no_proxy":"10.0.0.0/8"}}),
    )
    .unwrap();
    // A direct endpoint with no peer to vouch for its AMA does not start.
    // (Asking a real peer is not done in tests; "tun" is vouched for below.)
    let mut unpeered = endpoint.clone();
    unpeered.as_object_mut().unwrap().remove("quota");
    sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, endpoint)
         VALUES ('tun-unpeered', 'claude', 'Unpeered', 'endpoint', 'ok', ?1, '0', ?2)",
    )
    .bind(home.display().to_string())
    .bind(unpeered.to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    let t = fake.clone();
    let Err(refused) = prompt_using(
        st.clone(),
        ws.to_string(),
        serde_json::from_value(
            serde_json::json!({"text":"fixture","agent":"claude","account":"tun-unpeered"}),
        )
        .unwrap(),
        move |_| t.clone(),
    )
    .await
    else {
        panic!("an unverified direct endpoint must not start");
    };
    assert!(
        refused.message().contains("无法核对"),
        "{}",
        refused.message()
    );
    assert!(!fake.launched.load(Ordering::SeqCst));
    crate::accounts::vouch_direct_egress_for_test("tun");
    let t = fake.clone();
    let _ = prompt_using(st, ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    let cmd = launched_command(&fake).replace('\'', "");
    // Claude 出口审计：Claude 会话不带任何代理，注入的、继承的都不行，
    // 唯一的出口是指向 AMA 隧道的 base URL。
    assert!(
        !cmd.contains("10.126.126.198"),
        "no proxy reaches a Claude session: {cmd}"
    );
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "ALL_PROXY",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ] {
        assert!(
            cmd.lines()
                .any(|l| l.contains("unset") && l.split_whitespace().any(|w| w == key)),
            "{key} is unset in cmd.sh: {cmd}"
        );
    }
    assert!(cmd.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:7890"));
    assert!(cmd.contains("DISABLE_TELEMETRY=1") && cmd.contains("DISABLE_AUTOUPDATER=1"));
    // Nothing goes to Anthropic outside the base URL: no bootstrap or other
    // background calls, and no WebFetch domain check.
    assert!(cmd.contains("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1"));
    assert!(cmd.contains(r#""skipWebFetchPreflight":true"#), "{cmd}");
    // The base URL is pinned over project settings, without the credential.
    assert!(
        cmd.contains(r#""ANTHROPIC_BASE_URL":"http://127.0.0.1:7890""#),
        "{cmd}"
    );
}

/// CLI stream-json for a turn that leaves `sleep 120` running in the background.
fn turn_leaving_background(task: &str, moved_later: bool) -> Vec<String> {
    let mut lines = vec![
        r#"{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"toolu_bg","name":"Bash","input":{"command":"sleep 120","run_in_background":true}}]},"parent_tool_use_id":null}"#.to_owned(),
    ];
    if moved_later {
        lines.push(format!(r#"{{"type":"system","subtype":"task_started","task_id":"{task}","is_backgrounded":false,"task_type":"local_bash","description":"sleep 120"}}"#));
        lines.push(format!(r#"{{"type":"system","subtype":"task_updated","task_id":"{task}","patch":{{"is_backgrounded":true}}}}"#));
    } else {
        lines.push(format!(r#"{{"type":"system","subtype":"task_started","task_id":"{task}","is_backgrounded":true,"task_type":"local_bash","description":"sleep 120"}}"#));
    }
    lines.push(format!(r#"{{"type":"user","message":{{"role":"user","content":[{{"tool_use_id":"toolu_bg","type":"tool_result","content":"Command running in background with ID: {task}"}}]}},"parent_tool_use_id":null}}"#));
    lines.push(r#"{"type":"assistant","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"started it"}]},"parent_tool_use_id":null}"#.to_owned());
    lines.push(
        r#"{"type":"result","subtype":"success","is_error":false,"result":"started it"}"#
            .to_owned(),
    );
    lines
}

async fn started_session(
    st: &Shared,
    ws: WorkspaceId,
    fake: &Arc<FakeTransport>,
) -> (SessionId, Arc<crate::run::Live>) {
    let Json(first) = prompt_fake(st.clone(), ws, fake.clone(), "claude")
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    let sid = SessionId(first["session_id"].as_str().unwrap().parse().unwrap());
    pin_running(st, sid).await;
    let live = st.running.read().await[&sid].live.clone().unwrap();
    // The CLI has taken the first prompt.
    live.state.lock().await.pending_user = 0;
    (sid, live)
}

fn eof_written(fake: &FakeTransport) -> bool {
    fake.inputs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, p)| p.starts_with("EOF\t"))
}

async fn send(
    st: &Shared,
    ws: WorkspaceId,
    fake: &Arc<FakeTransport>,
    body: serde_json::Value,
) -> serde_json::Value {
    let req = serde_json::from_value(body).unwrap();
    let t = fake.clone();
    let Json(r) = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone())
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
    r
}

#[tokio::test]
async fn a_turn_that_leaves_a_background_task_keeps_input_open_for_send_interject_and_queue() {
    for moved_later in [false, true] {
        let (_dir, st, ws, fake) = fixture().await;
        let (sid, live) = started_session(&st, ws, &fake).await;
        let lines = turn_leaving_background("bsleep", moved_later);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        crate::run::feed_for_test(&st, sid, fake.clone(), &lines).await;
        assert!(
            !eof_written(&fake),
            "moved_later={moved_later}: input closed with a task still running"
        );
        assert_eq!(
            live.state.lock().await.bg.len(),
            1,
            "moved_later={moved_later}"
        );
        assert_eq!(crate::run::gate(&st, sid).await, crate::run::Gate::Open);

        let t0 = std::time::Instant::now();
        let sent = send(
            &st,
            ws,
            &fake,
            serde_json::json!({"text":"first: send","agent":"claude","resume":true}),
        )
        .await;
        assert_eq!(sent["interjected"], true, "{sent}");
        let joined = send(
            &st,
            ws,
            &fake,
            serde_json::json!({"text":"second: interject","agent":"claude","interject":true}),
        )
        .await;
        assert_eq!(joined["interjected"], true, "{joined}");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            t0.elapsed()
        );

        // Written into the same process, in the order they were sent.
        let payloads: Vec<String> = fake
            .inputs
            .lock()
            .unwrap()
            .iter()
            .map(|(script, p)| {
                assert!(script.contains(&sid.to_string()), "wrong process");
                p.clone()
            })
            .collect();
        let at = |needle: &str| payloads.iter().position(|p| p.contains(needle)).unwrap();
        assert!(at("first: send") < at("second: interject"));
        let shown: Vec<String> = sqlx::query_scalar(
            "SELECT payload FROM events WHERE session_id=? AND payload LIKE '{\"type\":\"user_message\"%' ORDER BY seq",
        )
        .bind(sid.to_string())
        .fetch_all(st.db.pool())
        .await
        .unwrap();
        let pos = |needle: &str| shown.iter().position(|p| p.contains(needle)).unwrap();
        assert!(pos("first: send") < pos("second: interject"), "{shown:?}");
        assert_eq!(running_rows(&st).await, 1, "no second process");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_queued_message_goes_straight_into_a_session_that_only_has_background_tasks() {
    let (dir, st, ws, fake) = fixture().await;
    // Like the AMA endpoint accounts the stuck sessions ran on.
    let home = dir.path().join("accounts/claude/ep");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(crate::accounts::KEY_FILE), "blz-fixture-stand-in").unwrap();
    let endpoint = serde_json::json!({"base_url": "http://127.0.0.1:7890", "models": ["claude-opus-5-5"],
        "default_model": "claude-opus-5-5", "direct": true, "quota": {"node": "ali", "account": "peer-ep"}});
    sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, endpoint)
         VALUES ('ep', 'claude', 'Endpoint', 'endpoint', 'ok', ?1, '0', ?2)",
    )
    .bind(home.display().to_string())
    .bind(endpoint.to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    crate::accounts::vouch_direct_egress_for_test("ep");
    let first = send(
        &st,
        ws,
        &fake,
        serde_json::json!({"text":"start","agent":"claude","account":"ep"}),
    )
    .await;
    let sid = SessionId(first["session_id"].as_str().unwrap().parse().unwrap());
    pin_running(&st, sid).await;
    st.running.read().await[&sid]
        .live
        .clone()
        .unwrap()
        .state
        .lock()
        .await
        .pending_user = 0;
    let lines = turn_leaving_background("bsleep", false);
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    crate::run::feed_for_test(&st, sid, fake.clone(), &lines).await;
    let thread = crate::run::thread_of(&st, sid).await.unwrap().0;
    let t0 = std::time::Instant::now();
    let resp = crate::chat::put(
        State(st.clone()),
        Path(ws.to_string()),
        Json(
            serde_json::from_value(serde_json::json!({
                "thread_id": thread,
                "request": {"text":"queued while background runs","agent":"claude","account":"ep","resume":true,"resume_session":thread}
            }))
            .unwrap(),
        ),
    )
    .await;
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(
        status.is_success(),
        "{status} {}",
        String::from_utf8_lossy(&body)
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if fake
                .inputs
                .lock()
                .unwrap()
                .iter()
                .any(|(_, p)| p.contains("queued while background runs"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let rows: Vec<(String, Option<String>)> = futures::executor::block_on(
            sqlx::query_as("SELECT request, held FROM queued_messages").fetch_all(st.db.pool()),
        )
        .unwrap();
        panic!(
            "queued message not delivered within 1 s ({:?}): {rows:?}",
            t0.elapsed()
        )
    });
    // The row is removed right after the input is written; give it a moment.
    let mut left: i64 = 1;
    for _ in 0..100 {
        left = sqlx::query_scalar("SELECT COUNT(*) FROM queued_messages")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
        if left == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(left, 0);

    // A message queued for a new conversation is not slipped into this one.
    let _ = crate::chat::put(
        State(st.clone()),
        Path(ws.to_string()),
        Json(
            serde_json::from_value(serde_json::json!({
                "request": {"text":"for a new conversation","agent":"claude","account":"ep"}
            }))
            .unwrap(),
        ),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !fake
            .inputs
            .lock()
            .unwrap()
            .iter()
            .any(|(_, p)| p.contains("for a new conversation")),
        "a new conversation's message went into the open one"
    );
}

#[tokio::test]
async fn closed_input_gets_the_same_reason_on_every_path_and_can_end_its_background_tasks() {
    let (_dir, st, ws, fake) = fixture().await;
    let (sid, live) = started_session(&st, ws, &fake).await;
    let lines = turn_leaving_background("bsleep", false);
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    crate::run::feed_for_test(&st, sid, fake.clone(), &lines).await;
    {
        // As the old Hub did: input closed although a task is still running.
        let mut s = live.state.lock().await;
        s.eof_sent = true;
        s.bg.insert("bsleep".into());
        s.finished_at = long_ago();
    }
    let sent = send(
        &st,
        ws,
        &fake,
        serde_json::json!({"text":"hello","agent":"claude","resume":true}),
    )
    .await;
    let joined = send(
        &st,
        ws,
        &fake,
        serde_json::json!({"text":"hello","agent":"claude","interject":true}),
    )
    .await;
    assert_eq!(sent["admitted"], false);
    assert_eq!(joined["admitted"], false);
    assert_eq!(
        sent["reason"], joined["reason"],
        "send and interject must agree"
    );
    let reason = sent["reason"].as_str().unwrap();
    assert!(
        reason.contains("1 background task") && !reason.contains("already running"),
        "{reason}"
    );
    assert_eq!(sent["input_closed"], true);
    assert_eq!(sent["background_tasks"], 1);
    assert!(fake.inputs.lock().unwrap().is_empty());

    // Ending the background tasks lets the message go out through a resumed process.
    let watcher = {
        let (st, fake) = (st.clone(), fake.clone());
        tokio::spawn(async move {
            while !fake.killed.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // The supervisor sees the exit and retires the session.
            st.running.write().await.remove(&sid);
            sqlx::query("UPDATE sessions SET status='done' WHERE id=?")
                .bind(sid.to_string())
                .execute(st.db.pool())
                .await
                .unwrap();
        })
    };
    let r = send(
        &st,
        ws,
        &fake,
        serde_json::json!({"text":"after the tasks","agent":"claude","resume":true,"end_background_tasks":true}),
    )
    .await;
    watcher.await.unwrap();
    assert!(fake.killed.load(Ordering::SeqCst));
    assert_ne!(r["admitted"], false, "{r}");
    assert_ne!(
        r["session_id"],
        sid.to_string(),
        "a fresh process resumes the conversation"
    );
}

#[tokio::test]
async fn a_session_mid_turn_is_not_ended_for_background_tasks() {
    let (_dir, st, ws, fake) = fixture().await;
    let (sid, _live) = started_session(&st, ws, &fake).await;
    let err = crate::run::end_background(&st, sid).await.unwrap_err();
    assert!(err.contains("in progress"), "{err}");
    assert!(!fake.killed.load(Ordering::SeqCst));
}

/// Real `claude` 2.1.323 output (haiku via the AMA endpoint): a turn that ends
/// with a background task, once started there and once a foreground command
/// moved to the background by its timeout (`task_updated` with only
/// `is_backgrounded`). Neither may close the session's input.
#[tokio::test]
async fn recorded_cli_turns_with_background_work_keep_input_open() {
    for (name, recorded) in [
        (
            "started in background",
            include_str!("../../tests/fixtures/claude-2.1.323-turn-leaves-background-task.jsonl"),
        ),
        (
            "moved to background",
            include_str!(
                "../../tests/fixtures/claude-2.1.323-turn-moves-command-to-background.jsonl"
            ),
        ),
    ] {
        let (_dir, st, ws, fake) = fixture().await;
        let (sid, live) = started_session(&st, ws, &fake).await;
        let lines: Vec<&str> = recorded.lines().filter(|l| !l.is_empty()).collect();
        crate::run::feed_for_test(&st, sid, fake.clone(), &lines).await;
        assert!(
            !eof_written(&fake),
            "{name}: input closed with a task still running"
        );
        assert_eq!(live.state.lock().await.bg.len(), 1, "{name}");
        assert_eq!(
            crate::run::gate(&st, sid).await,
            crate::run::Gate::Open,
            "{name}"
        );
        let t0 = std::time::Instant::now();
        let r = send(
            &st,
            ws,
            &fake,
            serde_json::json!({"text":"right after","agent":"claude","interject":true}),
        )
        .await;
        assert_eq!(r["interjected"], true, "{name}: {r}");
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
    }
}

/// A workspace whose folder is gone (worktree merged and removed) is not
/// started into an `exit 96`: the answer says so plainly and lists what can
/// be done, and no session or process is created.
#[tokio::test]
async fn a_missing_workspace_folder_is_explained_with_recovery_choices() {
    use axum::response::IntoResponse;
    let (dir, st, ws, fake) = fixture().await;
    let gone = dir.path().join("worktrees/merged-and-removed");
    sqlx::query("UPDATE workspaces SET path=?2, branch='feat/x', base_commit='abc', repo_root=?3 WHERE id=?1")
        .bind(ws.to_string())
        .bind(gone.display().to_string())
        .bind(dir.path().display().to_string())
        .execute(st.db.pool())
        .await
        .unwrap();
    let main = WorkspaceId::new();
    sqlx::query("INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES (?1, 'node', 'main', ?2, '0')")
        .bind(main.to_string()).bind(dir.path().display().to_string()).execute(st.db.pool()).await.unwrap();
    let req =
        serde_json::from_value(serde_json::json!({ "text": "hi", "agent": "claude" })).unwrap();
    let t = fake.clone();
    let Err(err) = prompt_using(st.clone(), ws.to_string(), req, move |_| t.clone()).await else {
        panic!("must not start");
    };
    assert!(!fake.launched.load(Ordering::SeqCst));
    let res = err.into_response();
    assert_eq!(res.status(), axum::http::StatusCode::CONFLICT);
    let body = axum::body::to_bytes(res.into_body(), 1 << 16)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "workspace_missing");
    assert!(body["error"].as_str().unwrap().contains("工作区目录不存在"));
    let actions: Vec<&str> = body["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "rebuild_worktree",
            "open_main_repo",
            "recreate",
            "move",
            "view_only",
            "archive"
        ]
    );
    assert_eq!(body["options"][1]["workspace_id"], main.to_string());
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(sessions, 0);

    // 「重新建空目录」 puts the folder back at the recorded path.
    let out = crate::api::relocate_workspace(
        axum::extract::State(st.clone()),
        axum::extract::Path(ws.to_string()),
        axum::Json(serde_json::from_value(serde_json::json!({"action": "recreate"})).unwrap()),
    )
    .await
    .unwrap_or_else(|e| panic!("{}", e.message()));
    assert!(gone.is_dir(), "{:?}", out.0);
    // 「改到新路径」 only accepts a folder that exists.
    let bad = crate::api::relocate_workspace(
        axum::extract::State(st.clone()),
        axum::extract::Path(ws.to_string()),
        axum::Json(
            serde_json::from_value(
                serde_json::json!({"action": "move", "path": "/definitely/not/here"}),
            )
            .unwrap(),
        ),
    )
    .await;
    assert!(bad.is_err());
}

#[test]
fn exit_96_is_explained_as_a_missing_folder() {
    let m = crate::api::workspace_missing_message("gpu-1", "/data/wt/x");
    assert!(m.contains("gpu-1") && m.contains("/data/wt/x") && m.contains("工作区目录不存在"));
    assert!(crate::api::workspace_missing_message("local", "/a").contains("这台电脑"));
}
