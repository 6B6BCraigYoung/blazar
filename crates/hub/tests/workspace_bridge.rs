#![cfg(unix)]
#[path = "fixtures/bridge_driver.rs"]
mod bridge_driver;

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use serde_json::{Value, json};

fn fake_ssh(bin: &Path) {
    std::fs::create_dir(bin).unwrap();
    // This PATH has no real ssh executable. Only fixture subprocesses can be launched.
    for (name, exe) in [
        ("python3", "/usr/bin/python3"),
        ("mktemp", "/usr/bin/mktemp"),
        ("rm", "/bin/rm"),
        ("rmdir", "/bin/rmdir"),
    ] {
        let target = if Path::new(exe).is_file() {
            PathBuf::from(exe)
        } else {
            PathBuf::from("/bin").join(name)
        };
        symlink(target, bin.join(name)).unwrap();
    }
    let ssh = bin.join("ssh");
    std::fs::write(&ssh, r#"#!/usr/bin/python3
import os, shlex, sys
from pathlib import Path
args = sys.argv[1:]
state = Path(__file__).parent

def options(argv):
    values = []
    it = iter(argv)
    for item in it:
        if item == '--':
            break
        if item == '-o':
            values.append(next(it))
        elif item.startswith('-o'):
            values.append(item[2:])
    return values

assert 'CLAUDE_CODE_OAUTH_TOKEN' not in os.environ
assert args[args.index('--') + 1] == 'ama-1'
assert '-J' not in args
if '-M' in args:
    assert all(x in args for x in ['-T','ClearAllForwardings=yes','StrictHostKeyChecking=yes','ForwardAgent=no','BatchMode=yes'])
    route, = (v.partition('=')[2] for v in options(args) if v.startswith('ProxyCommand='))
    jump = shlex.split(route)
    if jump[:1] == ['exec']:
        jump = jump[1:]
    assert jump[0] == '/usr/bin/ssh' and jump[-4:] == ['-W','[%h]:%p','--','ali']
    for opts in (options(args), options(jump)):
        assert all(x in opts for x in ['BatchMode=yes','StrictHostKeyChecking=yes','CheckHostIP=no','UpdateHostKeys=no','ForwardAgent=no','ForwardX11=no','PermitLocalCommand=no'])
    assert 'ProxyCommand=none' in options(jump) and 'ClearAllForwardings=yes' in options(jump)
    assert '-J' not in jump and jump[jump.index('-S')+1] == 'none'
    (state / 'master').write_text(args[args.index('-S') + 1])
    os.execv('/bin/sh', ['/bin/sh', '-c', args[-1]])
assert args[args.index('-O') + 1] == 'forward'
assert args[args.index('-F') + 1] == '/dev/null'
assert args[args.index('-S') + 1] == (state / 'master').read_text()
assert all(v == 'ProxyCommand=/usr/bin/false' for v in options(args) if v.startswith('ProxyCommand='))
remote, local = args[args.index('-R') + 1].split(':')
(state / 'remote').write_text(remote)
if (state / 'reject').exists():
    sys.exit(1)
os.symlink(local, remote)
"#).unwrap();
    std::fs::set_permissions(ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn selected_account_bridge_grants_only_its_workspace_and_closes_on_disable() {
    tokio::time::timeout(std::time::Duration::from_secs(30), exercise_bridge())
        .await
        .expect("bridge lifecycle timed out");
}

async fn exercise_bridge() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    fake_ssh(&bin);
    let path = tmp.path().join("hub.db");
    let db = blazar_db::Db::open(&path).await.unwrap();
    let root = tmp.path().join("project");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("notes"), "local project").unwrap();
    sqlx::query(
        "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES ('w','n','project',?,'0')",
    )
    .bind(root.to_str().unwrap())
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE accounts SET auth_mode='token', egress_node='ama-1', status='unknown' WHERE id='claude-default'")
        .execute(db.pool()).await.unwrap();
    sqlx::query("INSERT INTO accounts (id, provider, display_name, auth_mode, status, created_at, egress_node) VALUES ('spare','claude','spare','token','unknown','0','ama-0')")
        .execute(db.pool()).await.unwrap();
    let spawn = |account: &str, native: bool| {
        bridge_driver::command(&bin)
            .kill_on_drop(true)
            .args([
                "__claude-workspace-bridge",
                "--account",
                account,
                "--workspace",
                "w",
                "--db",
            ])
            .arg(&path)
            .args(native.then_some("--require-native"))
            .env_clear()
            .env(
                "BLAZAR_AMA_NODES",
                std::env::var("BLAZAR_AMA_NODES").unwrap_or_default(),
            )
            .env("HOME", &bin)
            .env("PATH", &bin)
            .env("CLAUDE_CODE_OAUTH_TOKEN", "test-sentinel")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut missing = spawn("unknown", false);
    assert!(!missing.wait().await.unwrap().success());
    assert!(!bin.join("master").exists());
    let profile = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("Account's CLI settings");
    let cli = bin.join("claude");
    std::fs::write(
        &cli,
        "#!/bin/sh\nprintf 'invoked' >\"$0.invoked\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(&profile).unwrap();
    for (dir, legacy) in [
        (None, false),
        (None, true),
        (Some(profile.to_str().unwrap()), false),
    ] {
        sqlx::query("UPDATE accounts SET native_config_dir=? WHERE id='claude-default'")
            .bind(dir)
            .execute(db.pool())
            .await
            .unwrap();
        let rejected = spawn("claude-default", legacy)
            .wait_with_output()
            .await
            .unwrap();
        assert!(!rejected.status.success() && rejected.stdout.is_empty());
        assert!(
            !bin.join("master").exists(),
            "incomplete enrollment may not start SSH"
        );
    }
    sqlx::query("UPDATE accounts SET native_config_dir=?,native_login_email='fixture@example.test' WHERE id='claude-default'")
        .bind(profile.to_str().unwrap()).execute(db.pool()).await.unwrap();
    let mut child = spawn("claude-default", false);
    let _supervisor_lease = child.stdin.take().unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .await
        .unwrap();
    assert!(!ready.contains("test-sentinel"));
    if ready.is_empty() {
        let failed = child.wait_with_output().await.unwrap();
        panic!(
            "fixture bridge exited {}: {}",
            failed.status,
            String::from_utf8_lossy(&failed.stderr)
        );
    }
    let config: Value =
        serde_json::from_str(&ready).expect("bridge must announce a confirmed forward");
    assert_eq!(config["account"], "claude-default");
    assert_eq!(config["workspace"], "w");
    assert_eq!(config["writable"], false);
    assert_eq!(config["execution_node"], "ama-1");
    let spec = &config["mcp_config"]["mcpServers"]["blazar"];
    let args: Vec<_> = spec["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let remote = PathBuf::from(args.last().unwrap());
    let mut client = Command::new(bin.join(spec["command"].as_str().unwrap()))
        .env_clear()
        .env("HOME", &bin)
        .env("PATH", &bin)
        .kill_on_drop(true)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"Read","arguments":{"file_path":"notes"}}});
    client
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut output = BufReader::new(client.stdout.take().unwrap());
    let mut response = String::new();
    output.read_line(&mut response).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap()["result"]["content"][0]["text"],
        "1\tlocal project\n"
    );
    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"List","arguments":{"path":"."}}});
    client
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{list}\n").as_bytes())
        .await
        .unwrap();
    response.clear();
    output.read_line(&mut response).await.unwrap();
    let reply: Value = serde_json::from_str(&response).unwrap();
    let listing: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        listing,
        json!({"entries":[{"name":"notes","kind":"file"}],"truncated":false})
    );

    sqlx::query("UPDATE accounts SET disabled=1 WHERE id='claude-default'")
        .execute(db.pool())
        .await
        .unwrap();
    assert!(!child.wait().await.unwrap().success());
    response.clear();
    assert_eq!(output.read_line(&mut response).await.unwrap(), 0);
    assert!(client.wait().await.unwrap().success());
    assert!(!remote.parent().unwrap().exists());
    let mut disabled = spawn("claude-default", false);
    assert!(!disabled.wait().await.unwrap().success());
    sqlx::query("UPDATE accounts SET disabled=0 WHERE id='claude-default'")
        .execute(db.pool())
        .await
        .unwrap();
    let mut rotated = spawn("claude-default", false);
    let _before_rotation = rotated.stdin.take().unwrap();
    let mut ready = String::new();
    BufReader::new(rotated.stdout.take().unwrap())
        .read_line(&mut ready)
        .await
        .unwrap();
    let descriptor: Value = serde_json::from_str(&ready).unwrap();
    let args = descriptor["mcp_config"]["mcpServers"]["blazar"]["args"]
        .as_array()
        .unwrap();
    let socket = args.last().unwrap().as_str().unwrap();
    let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let (input, mut writer) = stream.into_split();
    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    let mut stream = BufReader::new(input);
    assert!(stream.read_line(&mut String::new()).await.unwrap() > 0);
    sqlx::query("UPDATE accounts SET workspace_grant_revision = workspace_grant_revision + 1 WHERE id='claude-default'")
        .execute(db.pool()).await.unwrap();
    assert!(!rotated.wait().await.unwrap().success());
    assert_eq!(stream.read_line(&mut String::new()).await.unwrap(), 0);
    assert!(tokio::net::UnixStream::connect(socket).await.is_err());
    let mut lost = spawn("claude-default", false);
    let _keep_open = lost.stdin.take().unwrap();
    let mut second_ready = String::new();
    BufReader::new(lost.stdout.take().unwrap())
        .read_line(&mut second_ready)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&second_ready).unwrap()["execution_node"],
        "ama-1"
    );
    std::fs::rename(&profile, tmp.path().join("disconnected-profile")).unwrap();
    assert!(!lost.wait().await.unwrap().success());
    std::fs::rename(tmp.path().join("disconnected-profile"), &profile).unwrap();
    std::fs::write(bin.join("reject"), "").unwrap();
    let mut refused = spawn("claude-default", false);
    let mut response = String::new();
    assert_eq!(
        BufReader::new(refused.stdout.take().unwrap())
            .read_line(&mut response)
            .await
            .unwrap(),
        0
    );
    assert!(!refused.wait().await.unwrap().success());
    let refused_socket = std::fs::read_to_string(bin.join("remote")).unwrap();
    assert!(!Path::new(&refused_socket).parent().unwrap().exists());
    std::fs::remove_file(bin.join("reject")).unwrap();
    std::fs::remove_file(bin.join("remote")).unwrap();
    std::fs::remove_dir(&profile).unwrap();
    let other = tmp.path().join("other-account");
    std::fs::create_dir(&other).unwrap();
    symlink(&other, &profile).unwrap();
    let mut unsafe_dir = spawn("claude-default", true);
    let _hold = unsafe_dir.stdin.take().unwrap();
    let rejected = unsafe_dir.wait_with_output().await.unwrap();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(
        !bin.join("remote").exists(),
        "directory mismatch must be detected before forwarding"
    );
    std::fs::remove_file(&profile).unwrap();
    std::fs::create_dir(&profile).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o720)).unwrap();
    let mut writable_cli = spawn("claude-default", true);
    let _hold = writable_cli.stdin.take().unwrap();
    let rejected = writable_cli.wait_with_output().await.unwrap();
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    assert!(!bin.join("remote").exists());
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut checked = spawn("claude-default", true);
    let _hold = checked.stdin.take().unwrap();
    let mut descriptor = String::new();
    BufReader::new(checked.stdout.take().unwrap())
        .read_line(&mut descriptor)
        .await
        .unwrap();
    let desc: Value = serde_json::from_str(&descriptor).unwrap();
    assert_eq!(
        desc["native_location"]["config_dir"],
        profile.to_str().unwrap()
    );
    assert_eq!(
        desc["native_location"]["executable"],
        cli.canonicalize().unwrap().to_str().unwrap()
    );
    std::fs::rename(&profile, tmp.path().join("moved")).unwrap();
    std::fs::create_dir(&profile).unwrap();
    assert!(
        !checked.wait().await.unwrap().success(),
        "replacement must revoke the channel"
    );
    assert!(
        !bin.join("claude.invoked").exists(),
        "preflight must not execute Claude"
    );
}
