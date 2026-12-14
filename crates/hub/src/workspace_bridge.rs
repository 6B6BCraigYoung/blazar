//! Bind a registered workspace to one account's original SSH host.
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use blazar_mcp::workspace::WorkspaceSocket;
use clap::Parser;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::io::AsyncBufReadExt;

mod git;
pub(crate) use git::git_context;
mod native;
mod registered_test;
pub(crate) use registered_test::run_workspace_test;
mod protected;
pub(crate) use protected::{
    Protected, for_source as protected_source, hub_data_paths, record_hub_paths,
};
pub(crate) mod ssh;
mod vm_source;
#[cfg(test)]
pub(crate) use vm_source::tests::{commands as test_vm_commands, test_peer as test_vm_source};
pub(crate) use vm_source::{RemoteStage, VmSource};
mod workspace;
use ssh::Master;
use workspace::Workspace;

pub const SUBCOMMAND: &str = "__claude-workspace-bridge";
pub use native::{NATIVE_SUBCOMMAND, serve_native, serve_native_with_ssh};

#[derive(Parser)]
struct Options {
    #[arg(long)]
    account: String,
    #[arg(long)]
    workspace: String,
    #[arg(long)]
    db: Option<PathBuf>,
    #[arg(long)]
    writable: bool,
    // Accepted by older callers; every bridge now requires an enrolled native identity.
    #[arg(long = "require-native", hide = true)]
    _require_native: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Binding {
    protected: protected::Protected,
    node: String,
    workspace_node_id: String,
    workspace_host: String,
    root: PathBuf,
    native_config_dir: Option<String>,
    native_login_email: Option<String>,
    workspace_grant_revision: i64,
    workspace_location_grant: String,
}

async fn binding(pool: &sqlx::SqlitePool, account: &str, workspace: &str) -> Result<Binding> {
    let mut tx = pool.begin().await?;
    let row: Option<(String, String, String, String, Option<String>, Option<String>, i64, String)> = sqlx::query_as(
        "SELECT a.egress_node, n.id, n.name, w.path, a.native_config_dir, a.native_login_email, a.workspace_grant_revision, w.claude_location_grant FROM accounts a CROSS JOIN workspaces w
         JOIN nodes n ON n.id = w.node_id WHERE a.id = ? AND w.id = ?
         AND a.provider = 'claude' AND a.auth_mode = 'token' AND a.disabled = 0
         AND a.status != 'logged_out' AND a.egress_node IN (SELECT value FROM json_each(?))
         AND ((n.name = 'local' AND n.transport = 'local') OR (n.name != 'local' AND n.transport = 'ssh'))
         AND w.archived_at IS NULL AND length(w.claude_location_grant) = 32 AND w.claude_location_grant NOT GLOB '*[^a-f0-9]*'",
    )
    .bind(account)
    .bind(workspace)
    .bind(crate::link::ama_roster_json())
    .fetch_optional(&mut *tx)
    .await?;
    let (
        node,
        workspace_node_id,
        workspace_host,
        path,
        native_config_dir,
        native_login_email,
        workspace_grant_revision,
        workspace_location_grant,
    ) = row.context("需要已绑定 AMA 且可用的 Claude 账号，以及有效的本地或 SSH 工作区")?;
    if workspace_host != "local" {
        blazar_transport::validate_ssh_target(&workspace_host)?;
    }
    let root = PathBuf::from(path);
    ensure!(
        root.is_absolute() && !root.as_os_str().as_encoded_bytes().contains(&0),
        "工作区需要绝对路径"
    );
    let protected = protected::for_source(&mut tx, &workspace_host).await?;
    tx.commit().await?;
    Ok(Binding {
        protected,
        node,
        workspace_node_id,
        workspace_host,
        root,
        native_config_dir,
        native_login_email,
        workspace_grant_revision,
        workspace_location_grant,
    })
}

impl Binding {
    fn native_identity(&self) -> Result<(&str, &str)> {
        let dir = self
            .native_config_dir
            .as_deref()
            .context("未登记原 AMA 的 Claude 配置目录")?;
        let email = self.native_login_email.as_deref().unwrap_or_default();
        ensure!(
            crate::accounts::valid_native_identity(dir, email),
            "原 AMA 的账号登记信息无效"
        );
        Ok((dir, email))
    }
}

async fn checked_binding(
    pool: &sqlx::SqlitePool,
    account: &str,
    workspace: &str,
    tag: &str,
    grant: &str,
) -> Result<Binding> {
    let target = binding(pool, account, workspace).await?;
    ensure!(
        target.workspace_location_grant == grant,
        "工作区位置已变化，请重新开始会话"
    );
    let (config, email) = target.native_identity()?;
    ensure!(
        crate::accounts::native_binding_tag(
            account,
            &target.node,
            config,
            email,
            target.workspace_grant_revision
        ) == tag,
        "Claude 会话账号的绑定已变化"
    );
    Ok(target)
}

pub(crate) async fn check_native_grant(
    pool: &sqlx::SqlitePool,
    account: &str,
    workspace: &str,
    tag: &str,
    grant: &str,
) -> Result<()> {
    checked_binding(pool, account, workspace, tag, grant)
        .await
        .map(|_| ())
}

async fn watch_binding(
    pool: &sqlx::SqlitePool,
    account: &str,
    workspace: &str,
    target: &Binding,
) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        ensure!(
            binding(pool, account, workspace).await? == *target,
            "账号或工作区已变化，通道已关闭"
        );
    }
}

// This process owns its temporary directory until the SSH channel closes.
const PREPARE: &str = r#"umask 077
py=$(command -v python3) || exit 2
case "$py" in /*) ;; *) exit 2 ;; esac
py=$("$py" -I -S -c 'import sys; print(sys.executable)') || exit 2
case "$py" in /*) ;; *) exit 2 ;; esac
d=$(mktemp -d /tmp/blazar-ws.XXXXXXXXXX) || exit 3
trap 'rm -f -- "$d/mcp" "$d/heartbeat"; rmdir -- "$d"' EXIT
trap 'exit 1' HUP INT TERM
printf '%s\n%s\n' "$d" "$py"
cli=$(command -v claude) || exit 4
"$py" -I -S -c "$1" "$2" "$cli" || exit 5"#;

// Inspect filesystem metadata only. Keep the directory open and end the original
// SSH session if its configured pathname or the CLI executable changes identity.
const CHECK_NATIVE: &str = r#"import json, os, select, stat, sys
directory, cli = sys.argv[1:]
if not os.path.isabs(cli) or not os.path.isabs(directory):
    sys.exit(1)
def observed():
    if os.path.realpath(directory) != directory:
        raise ValueError('config directory is not canonical')
    d = os.stat(directory, follow_symlinks=False)
    if not stat.S_ISDIR(d.st_mode) or d.st_uid != os.geteuid() or d.st_mode & 0o022:
        raise ValueError('config directory is unavailable or writable by others')
    binary = os.path.realpath(cli)
    b = os.stat(binary)
    if not stat.S_ISREG(b.st_mode) or not os.access(binary, os.X_OK):
        raise ValueError('CLI executable is unavailable')
    if b.st_uid not in (0, os.geteuid()) or b.st_mode & 0o022:
        raise ValueError('CLI executable has an untrusted owner or permits other writers')
    return d.st_dev, d.st_ino, binary, b.st_dev, b.st_ino, b.st_size, b.st_mtime_ns
fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
initial = observed()
pinned = os.fstat(fd)
if (pinned.st_dev, pinned.st_ino) != initial[:2]:
    sys.exit(1)
print(json.dumps(dict(config_dir=directory, executable=initial[2])), flush=True)
while not select.select([0], [], [], 1)[0]:
    if observed() != initial:
        sys.exit(1)"#;

// The official CLI on the execution host can speak MCP to this socket using only stdio.
const CLIENT: &str = r#"import os, socket, sys, threading
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sys.argv[1])
def send():
    try:
        while True:
            block = os.read(0, 65536)
            if not block:
                break
            s.sendall(block)
    except OSError:
        pass
    finally:
        try:
            s.shutdown(socket.SHUT_WR)
        except OSError:
            pass
threading.Thread(target=send, daemon=True).start()
while True:
    block = s.recv(65536)
    if not block:
        break
    sys.stdout.buffer.write(block)
    sys.stdout.buffer.flush()"#;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct NativeLocation {
    config_dir: String,
    executable: PathBuf,
}

struct Tunnel {
    master: Master,
    config: Value,
    native: NativeLocation,
    remote_dir: String,
    python: String,
}

impl Tunnel {
    async fn open(program: &OsStr, node: &str, local: Option<&Path>, native: &str) -> Result<Self> {
        ensure!(crate::link::is_ama(node), "未知账号执行主机");
        let q = blazar_transport::shell_quote;
        let prepare = format!(
            "exec /bin/sh -c {} sh {} {}",
            q(PREPARE),
            q(CHECK_NATIVE),
            q(native)
        );
        let mut master = Master::start(program, node, &prepare)?;
        let (config, native, remote_dir, python) =
            match Self::forward(&mut master, program, local, native).await {
                Ok(result) => result,
                Err(error) => {
                    master.close().await;
                    return Err(error);
                }
            };
        Ok(Self {
            master,
            config,
            native,
            remote_dir,
            python,
        })
    }

    async fn forward(
        master: &mut Master,
        program: &OsStr,
        local: Option<&Path>,
        expected: &str,
    ) -> Result<(Value, NativeLocation, String, String)> {
        let mut stdout = master.output()?;
        let (mut dir, mut python, mut location) = (String::new(), String::new(), String::new());
        tokio::time::timeout(Duration::from_secs(25), async {
            stdout.read_line(&mut dir).await?;
            stdout.read_line(&mut python).await?;
            stdout.read_line(&mut location).await?;
            Ok::<_, std::io::Error>(())
        })
        .await
        .context("等待账号主机创建会话目录超时")??;
        let remote = dir
            .strip_suffix('\n')
            .context("账号主机未返回会话目录，请检查 SSH 主机密钥和远端 Python 3")?;
        let python = python
            .strip_suffix('\n')
            .filter(|p| Path::new(p).is_absolute() && !p.chars().any(char::is_control))
            .context("账号主机未返回 Python 3 的绝对路径")?;
        ensure!(
            remote
                .strip_prefix("/tmp/blazar-ws.")
                .is_some_and(|id| id.len() == 10 && id.bytes().all(|b| b.is_ascii_alphanumeric())),
            "账号主机返回了意外的会话目录"
        );
        ensure!(
            !location.is_empty(),
            "未能确认原 AMA 上的 CLI 和配置目录，请核对路径、文件所有者与写入权限"
        );
        let native: NativeLocation =
            serde_json::from_str(&location).context("远端 CLI 配置目录校验失败")?;
        ensure!(
            native.config_dir == expected && native.executable.is_absolute(),
            "远端返回了不同的 CLI 配置位置"
        );
        let config = if let Some(local) = local {
            let socket = format!("{remote}/mcp");
            master
                .forward(program, "-R", Path::new(&socket), local)
                .await?;
            json!({"mcpServers":{"blazar":{"command":python,"args":["-I","-S","-c",CLIENT,socket]}}})
        } else {
            json!({"mcpServers":{}})
        };
        Ok((config, native, remote.to_owned(), python.to_owned()))
    }
}

pub async fn serve(args: &[String]) -> Result<()> {
    serve_with_ssh(args, OsStr::new(blazar_transport::AMA_SSH_PROGRAM)).await
}

#[doc(hidden)]
pub async fn serve_with_ssh(args: &[String], ssh: &OsStr) -> Result<()> {
    let opts = Options::try_parse_from(
        std::iter::once(SUBCOMMAND).chain(args.iter().map(String::as_str)),
    )?;
    let db = match &opts.db {
        Some(path) => path.clone(),
        None => crate::default_db_path()?,
    };
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(db).read_only(true))
        .await?;
    let target = binding(&pool, &opts.account, &opts.workspace).await?;
    let (native, _) = target.native_identity()?;
    // A dedicated reader lets an SSH or DB failure end the helper even while stdin is open.
    let (tx, mut stop) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().lock().read(&mut [0u8; 1]);
        let _ = tx.send(());
    });
    let watch = watch_binding(&pool, &opts.account, &opts.workspace, &target);
    tokio::pin!(watch);
    let mut workspace = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        result = &mut watch => return result,
        opened = Workspace::open(ssh, &target, opts.writable) => opened?,
    };
    let local = workspace.path();
    let connected = tokio::select! {
        biased;
        _ = &mut stop => Ok(None),
        result = &mut watch => result.map(|_| None),
        result = workspace.serve() => result.map(|_| None),
        opened = Tunnel::open(ssh, &target.node, Some(&local), native) => opened.map(Some),
    };
    let mut tunnel = match connected {
        Ok(Some(tunnel)) => tunnel,
        ended => {
            workspace.close().await;
            return ended.map(|_| ());
        }
    };
    let active = async {
        ensure!(
            binding(&pool, &opts.account, &opts.workspace).await? == target,
            "账号或工作区已变化"
        );
        {
            if !matches!(stop.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)) { return Ok(()); }
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", json!({
                "account": opts.account, "workspace": opts.workspace, "execution_node": target.node,
                "writable": opts.writable, "mcp_config": tunnel.config, "native_location": tunnel.native
            }))?;
            out.flush()?;
        }
        tokio::select! {
            biased;
            _ = &mut stop => Ok(()),
            status = tunnel.master.child.wait() => bail!("账号工作区隧道已断开（{}）", status?),
            result = &mut watch => result,
            result = workspace.serve() => result,
        }
    }
    .await;
    tokio::join!(workspace.close(), tunnel.master.close());
    active
}
