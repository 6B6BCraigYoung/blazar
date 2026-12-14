#![cfg(unix)]
#[path = "fixtures/bridge_driver.rs"]
mod bridge_driver;

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use uuid::Uuid;

const ACCOUNT: &str = "claude-default";
const EMAIL: &str = "notebook@example.test";

fn script(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn native_account_edits_only_the_writable_notebook_workspace() {
    let tmp = tempfile::Builder::new()
        .prefix("blz-nb-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let project = root.join("project");
    let config = root.join("config");
    let home = root.join("home");
    let bin = root.join("bin");
    for path in [&project, &config, &home, &bin] {
        fs::create_dir(path).unwrap();
    }
    script(
        &bin.join("ssh"),
        include_str!("fixtures/workspace_bridge_ssh.py"),
    );
    let cli = bin.join("fixture-claude");
    script(&cli, include_str!("fixtures/native_cli.py"));
    fs::write(
        bin.join("fixture-native-location.json"),
        json!({
            "config_dir": config, "executable": cli
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        config.join("status.json"),
        json!({
            "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
            "configDirectory": config, "email": EMAIL
        })
        .to_string(),
    )
    .unwrap();

    let db_path = root.join("fixture.sqlite");
    let db = blazar_db::Db::open(&db_path).await.unwrap();
    sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES('n','local','local','0')")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES('w','n','notebook',?,'0')",
    )
    .bind(project.to_str().unwrap())
    .execute(db.pool())
    .await
    .unwrap();
    let grant: String =
        sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id='w'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let config_path = config.to_str().unwrap();
    let updated = sqlx::query(
        "UPDATE accounts SET auth_mode='token', egress_node='ama-1', status='unknown',
                native_config_dir=?, native_login_email=? WHERE id=?",
    )
    .bind(config_path)
    .bind(EMAIL)
    .bind(ACCOUNT)
    .execute(db.pool())
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let tag = blazar_hub::accounts::native_binding_tag(ACCOUNT, "ama-1", config_path, EMAIL, 0);
    let lease = root.join("lease");
    let owner = UnixListener::bind(&lease).unwrap();

    let original = Uuid::now_v7().to_string();
    let outside_text = format!("{}\n", Uuid::now_v7());
    let notes = project.join("notes.txt");
    let outside = root.join("outside.txt");
    fs::write(&notes, format!("{original}\n")).unwrap();
    fs::write(&outside, &outside_text).unwrap();

    for writable in [false, true] {
        let exercise = async {
            let mut command = bridge_driver::command(&bin);
            command
                .arg("__claude-native-session")
                .args(["--account", ACCOUNT])
                .args(["--workspace", "w"])
                .args(["--binding-tag", &tag])
                .args(["--workspace-grant", &grant])
                .arg("--session-id")
                .arg(Uuid::now_v7().to_string())
                .arg("--db")
                .arg(&db_path)
                .arg("--lease")
                .arg(&lease);
            if writable {
                command.arg("--writable");
            }
            let mut child = command
                .env_clear()
                .env(
                    "BLAZAR_AMA_NODES",
                    std::env::var("BLAZAR_AMA_NODES").unwrap_or_default(),
                )
                .env("HOME", &home)
                .env("PATH", &bin)
                .env("ANTHROPIC_BASE_URL", "http://notebook.invalid")
                .env("HTTPS_PROXY", "http://notebook.invalid")
                .env("ALL_PROXY", "http://notebook.invalid")
                .current_dir(&home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let (mut lease_stream, _) = owner.accept().await.unwrap();
            lease_stream.write_all(b"{}\n").await.unwrap();

            // The fake CLI can learn the current contents only from the MCP Read reply.
            let replacement = Uuid::now_v7().to_string();
            let request = json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": format!("edit-notebook-fixture:{replacement}")
                }
            });
            input
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).await.unwrap(), 0);
            let observed: Value = serde_json::from_str(&line).unwrap();
            let expected = if writable { &replacement } else { &original };
            let expected_report = json!({"fixture_edit": {
                "before": original,
                "after": expected,
                "edit_denied": !writable,
                "outside_denied": true
            }});
            assert_eq!(observed, expected_report);
            assert_eq!(fs::read_to_string(&notes).unwrap(), format!("{expected}\n"));
            assert_eq!(fs::read_to_string(&outside).unwrap(), outside_text);
            assert!(bin.join("ama-1.forward").exists());
            assert!(!bin.join("ama-0.master").exists());
            assert!(!bin.join("src-fixture.master").exists());

            // Keep the input pipe open. Losing only the owner must end the bridge.
            drop(lease_stream);
            let exit = tokio::time::timeout(Duration::from_secs(6), child.wait_with_output())
                .await
                .expect("notebook bridge kept running after owner EOF")
                .unwrap();
            assert_eq!(exit.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&exit.stderr).contains("Hub 会话租约已结束"));
            assert_eq!(output.read_line(&mut String::new()).await.unwrap(), 0);
            drop(input);
        };
        tokio::time::timeout(Duration::from_secs(20), exercise)
            .await
            .expect("synthetic notebook workspace operation timed out");
    }
}
