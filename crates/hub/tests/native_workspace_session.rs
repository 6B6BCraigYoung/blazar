#![cfg(unix)]
#[path = "fixtures/bridge_driver.rs"]
mod bridge_driver;

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::{Child, ChildStdin, Command};

const SID: &str = "f86ab307-498e-4c27-86e1-79f3a37d85f1";
const EMAIL: &str = "registered@example.test";

// A released binary always invokes system SSH. Exercise its public dispatch only
// with an incomplete invocation, before an account, database or lease can be opened.
#[tokio::test]
async fn distributed_native_helper_requires_an_account_and_owner() {
    let binary = std::env::var_os("BLAZAR_TEST_NATIVE_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_blazar-hub").into());
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(binary)
        .arg("__claude-native-session")
        .env_clear()
        .env(
            "BLAZAR_AMA_NODES",
            std::env::var("BLAZAR_AMA_NODES").unwrap_or_default(),
        )
        .env("HOME", home.path())
        .env("PATH", home.path())
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(
        error.contains("--account") && error.contains("--lease"),
        "{error}"
    );
    assert_eq!(home.path().read_dir().unwrap().count(), 0);
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: blazar_db::Db,
    db_path: PathBuf,
    config: PathBuf,
    bin: PathBuf,
    lease: PathBuf,
    owner: UnixListener,
    tag: String,
    workspace_grant: String,
}

fn script(path: &Path, code: &str) {
    std::fs::write(path, code).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("blazar-native-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join("bin");
        let project = root.join("project");
        let config = root.join("config");
        for p in [&bin, &project, &config] {
            std::fs::create_dir(p).unwrap();
        }
        script(
            &bin.join("ssh"),
            include_str!("fixtures/workspace_bridge_ssh.py"),
        );
        script(
            &bin.join("fixture-claude"),
            include_str!("fixtures/native_cli.py"),
        );
        std::fs::write(
            bin.join("fixture-native-location.json"),
            json!({"config_dir":config, "executable":bin.join("fixture-claude")}).to_string(),
        )
        .unwrap();
        let db_path = root.join("fixture.sqlite");
        let db = blazar_db::Db::open(&db_path).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES ('w','n','workspace',?,'0')")
            .bind(project.to_str().unwrap()).execute(db.pool()).await.unwrap();
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-1',status='unknown',native_config_dir=?,native_login_email=? WHERE id='claude-default'")
            .bind(config.to_str().unwrap()).bind(EMAIL).execute(db.pool()).await.unwrap();
        let tag = blazar_hub::accounts::native_binding_tag(
            "claude-default",
            "ama-1",
            config.to_str().unwrap(),
            EMAIL,
            0,
        );
        let lease = root.join("lease");
        let owner = UnixListener::bind(&lease).unwrap();
        let workspace_grant =
            sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id='w'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        let f = Self {
            _dir: dir,
            db,
            db_path,
            config,
            bin,
            lease,
            owner,
            tag,
            workspace_grant,
        };
        f.status(EMAIL);
        f
    }

    fn status(&self, email: &str) {
        std::fs::write(
            self.config.join("status.json"),
            json!({"loggedIn":true, "authMethod":"claude.ai",
            "apiProvider":"firstParty", "configDirectory":self.config,"email":email,
            "fixture_sensitive":"DO-NOT-EXPOSE-STATUS-CONTENT"})
            .to_string(),
        )
        .unwrap();
    }

    fn spawn(&self, tag: &str) -> (Child, ChildStdin) {
        let mut child = bridge_driver::command(&self.bin)
            .args([
                "__claude-native-session",
                "--account",
                "claude-default",
                "--workspace",
                "w",
                "--session-id",
                SID,
                "--binding-tag",
                tag,
                "--workspace-grant",
                &self.workspace_grant,
                "--lease",
            ])
            .arg(&self.lease)
            .arg("--db")
            .arg(&self.db_path)
            .env_clear()
            .env(
                "BLAZAR_AMA_NODES",
                std::env::var("BLAZAR_AMA_NODES").unwrap_or_default(),
            )
            .env("PATH", &self.bin)
            .env("HOME", &self.bin)
            .env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-local-credential")
            .env("HTTP_PROXY", "fixture-ignored")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        (child, input)
    }

    async fn accept(&self, settings: Value) -> tokio::net::UnixStream {
        let mut stream = self.owner.accept().await.unwrap().0;
        stream
            .write_all(format!("{settings}\n").as_bytes())
            .await
            .unwrap();
        stream
    }
}

async fn send(input: &mut ChildStdin, text: &str) {
    let request = json!({"type":"user","message":{"role":"user","content":text}});
    input
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_session_verifies_identity_forwards_only_registered_tools_and_releases_owner() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let f = Fixture::new().await;
        f.status("REGISTERED@EXAMPLE.TEST");
        std::fs::write(f.config.join("hold-auth"), "").unwrap();
        let (mut child, mut input) = f.spawn(&f.tag);
        let lease = f.accept(json!({"instructions":"fixture private profile\nline two","disallowed_tools":["Grep"],"allowed_tools":["Read","Grep"],
            "fast_mode":true, "thinking":false, "output_style":"fixture"})).await;
        send(&mut input, "list-fixture-tools").await;
        while !f.config.join("auth-started").exists() {
            if let Some(status) = child.try_wait().unwrap() { panic!("native handshake exited {status}: {}",String::from_utf8_lossy(&child.wait_with_output().await.unwrap().stderr)); }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!f.config.join("model-started").exists());
        std::fs::remove_file(f.config.join("hold-auth")).unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).await.unwrap();
        assert!(!line.is_empty(), "verified model should answer the pipelined prompt");
        let names = serde_json::from_str::<Value>(&line).unwrap()["fixture_tools"].as_array().unwrap().clone();
        assert!(names.contains(&json!("Read")) && !names.contains(&json!("Grep")) && !names.contains(&json!("Write")));
        let model: Value = serde_json::from_str(&std::fs::read_to_string(f.config.join("model-started")).unwrap()).unwrap();
        let args = model["args"].as_array().unwrap();
        let allowed = args.iter().position(|v| v == "--allowedTools").unwrap();
        assert_eq!(args[allowed+1], "mcp__blazar__Read");
        assert_ne!(args[allowed+2], "mcp__blazar__Grep");
        assert!(!model["args"].to_string().contains("fixture private profile"));
        assert_eq!(std::fs::read_to_string(f.config.join("received-instructions")).unwrap(), "fixture private profile\nline two");
        drop(lease);
        assert!(!child.wait().await.unwrap().success());
        assert_eq!(output.read_line(&mut String::new()).await.unwrap(), 0);
    }).await.expect("fixture native lifecycle timed out");
}

#[tokio::test]
async fn description_uses_only_the_account_master_and_has_no_tools_or_persistent_session() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut f = Fixture::new().await;
        sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES('source','src-fixture','ssh','0')")
            .execute(f.db.pool()).await.unwrap();
        sqlx::query("UPDATE workspaces SET node_id='source', path='/does-not-exist-on-the-notebook' WHERE id='w'")
            .execute(f.db.pool()).await.unwrap();
        f.workspace_grant = sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id='w'")
            .fetch_one(f.db.pool()).await.unwrap();
        let (mut child, mut input) = f.spawn(&f.tag);
        let lease = f.accept(json!({"description_only":true})).await;
        send(&mut input, "Describe fixture diff").await;
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["result"], "fixture description");
        assert!(!f.bin.join("src-fixture.master").exists());
        assert!(!f.bin.join("ama-1.forward").exists());
        assert!(!f.config.join("blazar-workspaces").exists());
        assert!(!f.config.join("blazar-session-locks").exists());
        drop(lease);
        assert!(!child.wait().await.unwrap().success());
    }).await.expect("fixture native one-shot timed out");
}

#[tokio::test]
async fn mismatched_identity_stale_binding_or_missing_owner_cannot_deliver_a_prompt() {
    tokio::time::timeout(Duration::from_secs(16), async {
        let mut f = Fixture::new().await;
        std::fs::write(f.config.join("status.json"), r#"{"loggedIn":false}"#).unwrap();
        let workspace_grant = f.workspace_grant.clone();
        for cause in ["stale tag", "moved workspace", "signed out", "missing owner"] {
            if cause == "missing owner" { f.lease.set_file_name("no-owner"); }
            f.workspace_grant = if cause == "moved workspace" { "0".repeat(32) } else { workspace_grant.clone() };
            let (child, mut input) = f.spawn(if cause == "stale tag" { "stale" } else { &f.tag });
            let _lease = if cause != "missing owner" { Some(f.accept(json!({})).await) } else { None };
            let _ = input.write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"private prompt\"}}\n").await;
            let result = child.wait_with_output().await.unwrap();
            assert!(!result.status.success() && result.stdout.is_empty(), "{cause}");
            let err = String::from_utf8_lossy(&result.stderr);
            for sensitive in ["DO-NOT-EXPOSE", "different@example.test", "fixture-local-credential", "private prompt"] {
                assert!(!err.contains(sensitive), "{cause}");
            }
            assert!(!f.config.join("model-started").exists(), "{cause}");
            if matches!(cause, "stale tag" | "moved workspace") { assert!(!f.bin.join("ama-1.master").exists()); }
            if cause == "signed out" { assert!(f.config.join("auth-started").exists()); }
        }
    }).await.expect("negative native handshake tests timed out");
}

#[tokio::test]
async fn changing_a_native_binding_stops_an_already_verified_run() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let f = Fixture::new().await;
        let (mut child, mut input) = f.spawn(&f.tag);
        let _lease = f.accept(json!({})).await;
        send(&mut input,"verified").await;
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).await.unwrap();
        assert!(line.contains("verified"), "{line}");
        sqlx::query("UPDATE accounts SET workspace_grant_revision=workspace_grant_revision+1 WHERE id='claude-default'")
            .execute(f.db.pool()).await.unwrap();
        assert!(!child.wait().await.unwrap().success());
    }).await.expect("native account revision revocation timed out");
}

#[tokio::test]
async fn invalid_owner_frame_and_owner_loss_during_auth_do_not_start_a_model() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let f = Fixture::new().await;
        let (invalid, _input) = f.spawn(&f.tag);
        let _invalid_owner = f.accept(json!({"executable":"/unexpected"})).await;
        assert!(!invalid.wait_with_output().await.unwrap().status.success());
        assert!(!f.bin.join("ama-1.master").exists());
        std::fs::write(f.config.join("hold-auth"), "").unwrap();
        let (mut pending, mut input) = f.spawn(&f.tag);
        let owner = f.accept(json!({})).await;
        send(&mut input, "held before identity verification").await;
        while !f.config.join("auth-started").exists() {
            assert!(
                pending.try_wait().unwrap().is_none(),
                "fixture auth must start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(owner);
        let result = pending.wait_with_output().await.unwrap();
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(!f.config.join("model-started").exists());
    })
    .await
    .expect("owner revocation during verification timed out");
}

#[tokio::test]
async fn losing_the_account_master_during_identity_check_ends_chat_and_description() {
    tokio::time::timeout(Duration::from_secs(24), async {
        for description_only in [false, true] {
            let f = Fixture::new().await;
            let hold = f.config.join("hold-auth");
            std::fs::write(&hold, "").unwrap();
            let (mut child, mut input) = f.spawn(&f.tag);
            let owner = f.accept(json!({"description_only":description_only})).await;
            send(
                &mut input,
                "synthetic input waiting for account verification",
            )
            .await;
            while !f.config.join("auth-started").exists() {
                assert!(child.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let marker = f.bin.join("ama-1.master");
            let original_control = std::fs::read_to_string(&marker).unwrap();
            std::fs::write(f.bin.join("disconnect-ama-1"), "").unwrap();
            // Both notebook inputs stay open; the synthetic master alone exits.
            let output = child.wait_with_output().await.unwrap();
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("原 AMA 的 SSH 连接已结束"));
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), original_control);
            assert!(!f.bin.join("ama-0.master").exists());
            assert!(!f.config.join("model-started").exists());
            std::fs::remove_file(hold).unwrap();
            drop((input, owner));
        }
    })
    .await
    .expect("synthetic native account master disconnect timed out");
}

#[tokio::test]
async fn losing_the_account_master_after_a_verified_chat_turn_closes_its_input() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let f = Fixture::new().await;
        let (mut child, mut input) = f.spawn(&f.tag);
        let owner = f.accept(json!({})).await;
        send(&mut input, "verified fixture turn").await;
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut reply = String::new();
        reader.read_line(&mut reply).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap()["echo"]["message"]["content"],
            "verified fixture turn"
        );

        let master = f.bin.join("ama-1.master");
        let original = std::fs::read_to_string(&master).unwrap();
        let model = f.config.join("model-started");
        let process = std::fs::read(&model).unwrap();
        std::fs::write(f.bin.join("disconnect-ama-1"), "").unwrap();
        let exited = child.wait_with_output().await.unwrap();
        assert!(!exited.status.success());
        assert!(String::from_utf8_lossy(&exited.stderr).contains("原 AMA 的 SSH 连接已结束"));
        assert_eq!(reader.read_line(&mut String::new()).await.unwrap(), 0);
        assert!(
            input
                .write_all(b"additional fixture input\n")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(master).unwrap(), original);
        assert_eq!(std::fs::read(model).unwrap(), process);
        assert!(!f.bin.join("ama-0.master").exists());
        drop(owner);
    })
    .await
    .expect("verified synthetic chat survived its SSH master");
}
