use super::*;
use std::os::unix::fs::FileTypeExt;

pub(super) const HELPER_UNAVAILABLE: &str = "untrusted-or-missing-helper";
const BOOTSTRAP: &str = r#"unset LD_PRELOAD LD_LIBRARY_PATH LD_AUDIT DYLD_LIBRARY_PATH DYLD_FRAMEWORK_PATH DYLD_INSERT_LIBRARIES DEVELOPER_DIR SDKROOT TOOLCHAINS BASH_ENV ENV
PATH=/usr/bin:/bin; export PATH
case "$(/usr/bin/uname -s)" in
  Linux) ;;
  Darwin)
    if [ "$3" = "--registered-test" ]; then printf 'unsupported-source\n'; exit 1; fi
    /usr/bin/xcode-select -p >/dev/null 2>&1 || { printf 'untrusted-or-missing-helper\n'; exit 1; } ;;
  *) printf 'unsupported-source\n'; exit 1 ;;
esac
[ -x /usr/bin/python3 ] || { printf 'untrusted-or-missing-helper\n'; exit 1; }
exec /usr/bin/python3 -I -B -S -c "$@""#;

pub(super) fn helper_source() -> String {
    use blazar_mcp::workspace::{SOURCE_BIN_DIRS, SOURCE_FORMULA_DIRS};
    format!(
        "SOURCE_BIN_DIRS = {}\nSOURCE_FORMULA_DIRS = {}\n{}",
        json!(SOURCE_BIN_DIRS),
        json!(SOURCE_FORMULA_DIRS),
        include_str!("test_helper.py")
    )
}

pub(super) fn source_command(args: &[&OsStr]) -> Result<String> {
    let quote = blazar_transport::shell_quote;
    let source = format!(
        "{}\ntry:\n    sys.exit(main(sys.argv[1:]))\nexcept (OSError, ValueError, KeyError):\n    print('{HELPER_UNAVAILABLE}', flush=True)\n    sys.exit(1)",
        helper_source()
    );
    let mut command = format!("exec /bin/sh -c {} sh {}", quote(BOOTSTRAP), quote(&source));
    for arg in args {
        command.push(' ');
        command.push_str(&quote(arg.to_str().context("工作区参数不是 UTF-8")?));
    }
    Ok(command)
}

pub(super) fn require_helper(reply: &str) -> Result<()> {
    ensure!(
        reply != HELPER_UNAVAILABLE,
        "来源主机缺少可验证的 Blazar 程序或系统 Python 3。请检查安装目录、所有者和写权限。macOS 还需要命令行开发工具。"
    );
    ensure!(
        reply != "unsupported-source",
        "工作区来源需要 Linux 或 macOS"
    );
    Ok(())
}

pub(super) enum Workspace {
    Local(WorkspaceSocket),
    Remote(Master),
}

impl Workspace {
    pub async fn open(ssh: &OsStr, binding: &Binding, writable: bool) -> Result<Self> {
        Self::open_with_denied(ssh, binding, writable, &[]).await
    }

    pub async fn open_with_denied(
        ssh: &OsStr,
        binding: &Binding,
        writable: bool,
        denied: &[String],
    ) -> Result<Self> {
        if binding.workspace_host == "local" {
            return Ok(Self::Local(WorkspaceSocket::open_protected(
                &binding.root,
                writable,
                denied,
                &binding.protected.paths,
            )?));
        }
        let mut args = vec![
            OsStr::new(blazar_mcp::workspace::SUBCOMMAND),
            OsStr::new("--root"),
            binding.root.as_os_str(),
            OsStr::new("--socket"),
        ];
        if writable {
            args.push(OsStr::new("--writable"));
        }
        for tool in denied {
            args.extend([OsStr::new("--deny-tool"), OsStr::new(tool)]);
        }
        for path in &binding.protected.paths {
            args.extend([OsStr::new("--protect-path"), path.as_os_str()]);
        }
        let command = source_command(&args)?;
        let mut master = Master::start(ssh, &binding.workspace_host, &command)?;
        if let Err(error) = forward_source(ssh, &mut master).await {
            master.close().await;
            return Err(error);
        }
        Ok(Self::Remote(master))
    }

    pub fn path(&self) -> PathBuf {
        match self {
            Self::Local(socket) => socket.path(),
            Self::Remote(master) => master.socket(),
        }
    }

    pub async fn serve(&mut self) -> Result<()> {
        match self {
            Self::Local(socket) => socket.serve().await,
            Self::Remote(master) => bail!("工作区节点已断开（{}）", master.child.wait().await?),
        }
    }

    pub async fn close(self) {
        if let Self::Remote(mut master) = self {
            master.close().await;
        }
    }
}

async fn forward_source(ssh: &OsStr, master: &mut Master) -> Result<()> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Endpoint {
        socket: String,
        protected_paths_version: u32,
    }

    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(25),
        master.output()?.read_line(&mut line),
    )
    .await
    .context("等待工作区节点创建文件工具超时")??;
    let descriptor = line.strip_suffix('\n').context(
        "工作区节点未返回文件工具地址，请确认已安装支持工作区的 blazar-mcp 或 blazar-hub",
    )?;
    require_helper(descriptor)?;
    let remote: Endpoint =
        serde_json::from_str(descriptor).context("工作区节点返回的文件工具地址无效")?;
    ensure!(
        remote.protected_paths_version == 1,
        "工作区节点上的文件工具版本不支持私有路径隔离"
    );
    let suffix = remote
        .socket
        .strip_prefix("/tmp/blazar-workspace-")
        .and_then(|s| s.strip_suffix("/mcp"));
    ensure!(
        suffix.is_some_and(|id| id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric())),
        "工作区节点返回了意外的套接字路径"
    );
    let local = master.socket();
    master
        .forward(ssh, "-L", &local, Path::new(&remote.socket))
        .await?;
    ensure!(
        std::fs::symlink_metadata(&local)?.file_type().is_socket(),
        "工作区本地转发未创建 UNIX 套接字"
    );
    Ok(())
}
