#![cfg(unix)]
#[path = "fixtures/bridge_driver.rs"]
mod bridge_driver;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};

struct Fixture {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    db: blazar_db::Db,
    file: PathBuf,
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

impl Fixture {
    async fn new() -> Self {
        Self::with_enrollment(true).await
    }
    async fn with_enrollment(enrolled: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        script(
            &bin.join("ssh"),
            include_str!("fixtures/workspace_bridge_ssh.py"),
        );
        symlink(env!("CARGO_BIN_EXE_blazar-hub"), bin.join("fixture-hub")).unwrap();
        std::fs::create_dir(bin.join("remote-root")).unwrap();
        std::fs::write(bin.join("remote-root/note"), "on workspace host").unwrap();
        script(
            &bin.join("blazar-mcp"),
            r#"#!/usr/bin/python3
import json, os, sys
from pathlib import Path
root = Path(__file__).parent
args = sys.argv[1:]
assert args[:4] == ["__mcp-workspace", "--root", "/only on fixture's host; exit 42", "--socket"]
expected = root / "expected-protection"
protected = json.loads(expected.read_text()) if expected.exists() else []
flags = [item for path in protected for item in ("--protect-path", path)]
assert args[4:] in (flags, ["--writable", *flags])
args[2] = str(root / "remote-root")
os.execv(root / "fixture-hub", ["fixture-hub", *args])
"#,
        );
        let file = dir.path().join("fixture.sqlite");
        let db = blazar_db::Db::open(&file).await.unwrap();
        sqlx::query("INSERT INTO nodes (id,name,transport,created_at) VALUES ('src','src-fixture','ssh','0'), ('other','other-fixture','ssh','0')")
            .execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES ('w','src','fixture',?,'0')")
            .bind("/only on fixture's host; exit 42").execute(db.pool()).await.unwrap();
        std::fs::write(
            bin.join("fixture-native-location.json"),
            json!({"config_dir":"/fixture/profile","executable":"/fixture/bin/claude"}).to_string(),
        )
        .unwrap();
        sqlx::query(
            "UPDATE accounts SET auth_mode='token', status='unknown', egress_node='ama-1',
             native_config_dir=?,native_login_email=? WHERE id='claude-default'",
        )
        .bind(enrolled.then_some("/fixture/profile"))
        .bind(enrolled.then_some("fixture@example.test"))
        .execute(db.pool())
        .await
        .unwrap();
        Self {
            _dir: dir,
            bin,
            db,
            file,
        }
    }

    fn spawn(&self, writable: bool) -> (Child, ChildStdin) {
        let mut child = bridge_driver::command(&self.bin)
            .args([
                "__claude-workspace-bridge",
                "--account",
                "claude-default",
                "--workspace",
                "w",
                "--db",
            ])
            .arg(&self.file)
            .args(writable.then_some("--writable"))
            .env_clear()
            .env(
                "BLAZAR_AMA_NODES",
                std::env::var("BLAZAR_AMA_NODES").unwrap_or_default(),
            )
            .env("PATH", &self.bin)
            .env("HOME", &self.bin)
            .env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-never-forwarded")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lease = child.stdin.take().unwrap();
        (child, lease)
    }

    async fn ready(&self, writable: bool) -> (Child, ChildStdin, PathBuf) {
        let (mut child, lease) = self.spawn(writable);
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        if line.is_empty() {
            let failed = child.wait_with_output().await.unwrap();
            panic!(
                "two private SSH forwards must be confirmed: {} {}",
                String::from_utf8_lossy(&failed.stderr),
                std::fs::read_to_string(self.bin.join("mock-source.log")).unwrap_or_default()
            );
        }
        let ready: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ready["execution_node"], "ama-1");
        let args = ready["mcp_config"]["mcpServers"]["blazar"]["args"]
            .as_array()
            .unwrap();
        let path = PathBuf::from(args.last().unwrap().as_str().unwrap());
        (child, lease, path)
    }
}

async fn call(path: &Path, name: &str, args: Value) -> Value {
    let stream = tokio::net::UnixStream::connect(path).await.unwrap();
    let (input, mut writer) = stream.into_split();
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
    writer
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    BufReader::new(input)
        .read_line(&mut response)
        .await
        .unwrap();
    serde_json::from_str::<Value>(&response).unwrap()["result"].clone()
}

#[tokio::test]
async fn source_ama_protects_all_its_profiles_and_closes_on_new_enrollment() {
    tokio::time::timeout(Duration::from_secs(18), async {
        let f = Fixture::new().await;
        let root=f.bin.join("remote-root");
        let private=root.join("ordinary looking seat");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("opaque"),"private fixture").unwrap();
        let p=private.to_str().unwrap();
        std::fs::write(f.bin.join("expected-protection"), json!([p]).to_string()).unwrap();
        let db=f.db.pool();
        sqlx::query("UPDATE nodes SET name='ama-0' WHERE id='src'").execute(db).await.unwrap();
        sqlx::query("UPDATE accounts SET config_dir='/notebook-only' WHERE id='claude-default'").execute(db).await.unwrap();
        sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,created_at,egress_node,native_config_dir,disabled)
            VALUES('other','claude','fixture','token','logged_out','0','ama-0',?,1),('away','claude','fixture','token','unknown','0','ama-1','/account-host-only',0)")
            .bind(p).execute(db).await.unwrap();
        let (mut child,_lease,socket)=f.ready(false).await;
        assert_ne!(call(&socket,"Read",json!({"file_path":"note"})).await["isError"],true);
        assert_eq!(call(&socket,"Read",json!({"file_path":"ordinary looking seat/opaque"})).await["isError"],true);
        sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,created_at,egress_node,native_config_dir)
            VALUES('new','claude','fixture','token','unknown','0','ama-0','/another-private-location')").execute(db).await.unwrap();
        assert!(!child.wait().await.unwrap().success());
        assert!(tokio::net::UnixStream::connect(socket).await.is_err());
    }).await.expect("profile enrollment must end the old remote grant");
}

#[tokio::test]
async fn remote_files_follow_workspace_and_account_lifetimes() {
    tokio::time::timeout(Duration::from_secs(45), exercise_lifetimes())
        .await
        .expect("bridge revocation timed out");
}

async fn exercise_lifetimes() {
    let f = Fixture::new().await;
    for reason in [
        "disconnect-src-fixture",
        "disconnect-ama-1",
        "migrate",
        "archive",
        "disable",
        "replace-token",
        "close-parent",
    ] {
        let writable = reason == "disconnect-ama-1";
        if reason == "archive" {
            std::fs::rename(f.bin.join("blazar-mcp"), f.bin.join("blazar-hub")).unwrap();
        }
        let (mut child, lease, socket) = f.ready(writable).await;
        assert_eq!(
            call(&socket, "Read", json!({"file_path":"note"})).await["content"][0]["text"],
            "1\ton workspace host\n"
        );
        let write = call(
            &socket,
            "Write",
            json!({"file_path":"new","content":"remote text"}),
        )
        .await;
        assert_eq!(write["isError"], !writable);
        if writable {
            assert_eq!(
                std::fs::read_to_string(f.bin.join("remote-root/new")).unwrap(),
                "remote text"
            );
        }
        assert_eq!(
            call(&socket, "Read", json!({"file_path":"../fixture-hub"})).await["isError"],
            true
        );
        let open = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let (input, mut writer) = open.into_split();
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut active = BufReader::new(input);
        assert!(active.read_line(&mut String::new()).await.unwrap() > 0);
        let mut lease = Some(lease);
        match reason {
            "migrate" => {
                sqlx::query("UPDATE workspaces SET node_id='other' WHERE id='w'")
                    .execute(f.db.pool())
                    .await
                    .unwrap();
            }
            "archive" => {
                sqlx::query("UPDATE workspaces SET archived_at='now' WHERE id='w'")
                    .execute(f.db.pool())
                    .await
                    .unwrap();
            }
            "disable" => {
                sqlx::query("UPDATE accounts SET disabled=1 WHERE id='claude-default'")
                    .execute(f.db.pool())
                    .await
                    .unwrap();
            }
            "replace-token" => {
                sqlx::query("UPDATE accounts SET workspace_grant_revision = workspace_grant_revision + 1 WHERE id='claude-default'").execute(f.db.pool()).await.unwrap();
            }
            "close-parent" => drop(lease.take()),
            flag => std::fs::write(f.bin.join(flag), "").unwrap(),
        }
        let outcome = child.wait().await.unwrap();
        assert_eq!(outcome.success(), reason == "close-parent", "{reason}");
        assert_eq!(
            active.read_line(&mut String::new()).await.unwrap(),
            0,
            "{reason}"
        );
        assert!(
            tokio::net::UnixStream::connect(&socket).await.is_err(),
            "{reason}"
        );
        let source = std::fs::read_to_string(f.bin.join("source.socket")).unwrap();
        assert!(
            tokio::net::UnixStream::connect(source).await.is_err(),
            "{reason}"
        );
        if reason.starts_with("disconnect-") {
            std::fs::remove_file(f.bin.join(reason)).unwrap();
        }
        if reason == "archive" {
            std::fs::rename(f.bin.join("blazar-hub"), f.bin.join("blazar-mcp")).unwrap();
        }
        sqlx::query("UPDATE workspaces SET node_id='src', archived_at=NULL WHERE id='w'")
            .execute(f.db.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE accounts SET disabled=0 WHERE id='claude-default'")
            .execute(f.db.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn losing_source_during_account_handshake_does_not_announce_a_bridge() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let f = Fixture::new().await;
        std::fs::write(f.bin.join("hold-account-handshake"), "").unwrap();
        let (child, _lease) = f.spawn(false);
        while !f.bin.join("ama-1.master").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::write(f.bin.join("disconnect-src-fixture"), "").unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(!output.status.success() && output.stdout.is_empty());
        let source = std::fs::read_to_string(f.bin.join("source.socket")).unwrap();
        assert!(tokio::net::UnixStream::connect(source).await.is_err());
    })
    .await
    .expect("source loss during setup must revoke without waiting for account SSH");
}

#[tokio::test]
async fn invalid_nodes_missing_tools_and_refused_forwards_produce_no_bridge() {
    tokio::time::timeout(Duration::from_secs(35), async {
        let f = Fixture::new().await;
        for cause in [
            "invalid-node",
            "missing-tool",
            "bad-socket",
            "old-helper",
            "reject-L",
            "reject-R",
        ] {
            let source = f.bin.join("blazar-mcp");
            let saved = f.bin.join("saved-mcp");
            match cause {
                "invalid-node" => {
                    sqlx::query("UPDATE nodes SET name='-bad' WHERE id='src'")
                        .execute(f.db.pool())
                        .await
                        .unwrap();
                }
                "missing-tool" => std::fs::rename(&source, &saved).unwrap(),
                flag => std::fs::write(f.bin.join(flag), "").unwrap(),
            }
            let (child, _lease) = f.spawn(false);
            let output = child.wait_with_output().await.unwrap();
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{cause}"
            );
            if cause == "invalid-node" {
                assert!(!f.bin.join("src-fixture.master").exists());
                sqlx::query("UPDATE nodes SET name='src-fixture' WHERE id='src'")
                    .execute(f.db.pool())
                    .await
                    .unwrap();
            } else if cause == "missing-tool" {
                std::fs::rename(saved, source).unwrap();
            } else {
                std::fs::remove_file(f.bin.join(cause)).unwrap();
            }
            if cause != "reject-R" {
                assert!(!f.bin.join("ama-1.master").exists(), "{cause}");
            }
        }
    })
    .await
    .expect("failed bridge setup timed out");
}

#[tokio::test]
async fn token_import_alone_cannot_start_either_ssh_host() {
    let f = Fixture::with_enrollment(false).await;
    let (child, _input) = f.spawn(true);
    let rejected = child.wait_with_output().await.unwrap();
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    assert!(!f.bin.join("src-fixture.master").exists());
    assert!(!f.bin.join("ama-1.master").exists());
}
