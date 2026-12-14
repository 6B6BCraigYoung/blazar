mod ama_ssh;
pub use ama_ssh::{
    AMA_SSH_PROGRAM, ama_nodes, ama_route_error, ama_ssh_options, is_ama_node,
    set_ama_ssh_environment,
};

pub mod detached;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

pub const PATH_PRELUDE: &str = r#"
for d in /Applications/Factory.app/Contents/Resources/bin \
         "$HOME/Applications/Factory.app/Contents/Resources/bin" \
         "$HOME/.local/bin" "$HOME/.npm-global/bin" "$HOME/bin" \
         "$HOME/.bun/bin" "$HOME/.deno/bin" "$HOME/.cargo/bin" \
         /opt/homebrew/bin /usr/local/bin; do
  [ -d "$d" ] && case ":$PATH:" in *":$d:"*) ;; *) PATH="$d:$PATH";; esac
done
nvm="$HOME/.nvm/versions/node"
if [ -d "$nvm" ]; then
  want=$(cat "$HOME/.nvm/alias/default" 2>/dev/null)
  want="v${want#v}"
  pick=$(ls -1 "$nvm" 2>/dev/null | awk -v w="$want" 'index($0, w) == 1 && (length($0) == length(w) || substr($0, length(w) + 1, 1) == ".")' | sort -V | tail -1)
  [ -n "$pick" ] || pick=$(ls -1 "$nvm" 2>/dev/null | sort -V | tail -1)
  [ -n "$pick" ] && [ -d "$nvm/$pick/bin" ] && PATH="$nvm/$pick/bin:$PATH"
fi
fnm="$HOME/.local/share/fnm"
if [ -d "$fnm/aliases/default/installation/bin" ]; then
  PATH="$fnm/aliases/default/installation/bin:$PATH"
elif [ -d "$fnm/node-versions" ]; then
  pick=$(ls -1 "$fnm/node-versions" 2>/dev/null | sort -V | tail -1)
  [ -n "$pick" ] && [ -d "$fnm/node-versions/$pick/installation/bin" ] && PATH="$fnm/node-versions/$pick/installation/bin:$PATH"
fi
[ -d "$HOME/.blazar/bin" ] && PATH="$HOME/.blazar/bin:$PATH"
export PATH
"#;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("执行失败: {0}")]
    Io(#[from] std::io::Error),

    #[error("命令以退出码 {code} 结束: {stderr}")]
    Command { code: i32, stderr: String },

    #[error("输出不是合法 UTF-8")]
    Encoding,
}

pub type Result<T> = std::result::Result<T, TransportError>;

pub fn validate_ssh_target(target: &str) -> Result<()> {
    let error = || TransportError::Command {
        code: -1,
        stderr: "SSH 地址无效".into(),
    };
    let simple_name = |value: &str| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    };
    let host = if let Some((user, host)) = target.split_once('@') {
        if !simple_name(user) {
            return Err(error());
        }
        host
    } else {
        target
    };
    if host.contains(':') {
        let literal = match (host.strip_prefix('['), host.strip_suffix(']')) {
            (Some(left), Some(_)) => &left[..left.len() - 1],
            (None, None) => host,
            _ => return Err(error()),
        };
        let address = if let Some((address, scope)) = literal.split_once('%') {
            if !simple_name(scope) {
                return Err(error());
            }
            address
        } else {
            literal
        };
        if address.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(error());
        }
    } else if !simple_name(host) {
        return Err(error());
    }
    Ok(())
}

pub fn validate_env_key(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
        || !bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
    {
        return Err(TransportError::Command {
            code: -1,
            stderr: format!("环境变量名无效: {name:?}"),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Local,
    Ssh,
}

#[derive(Debug, Clone)]
pub struct ExecSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,

    pub env_files: BTreeMap<String, PathBuf>,

    pub env_unset: BTreeSet<String>,

    pub stdin: Option<Vec<u8>>,
}

impl ExecSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            env_files: BTreeMap::new(),
            env_unset: BTreeSet::new(),
            stdin: None,
        }
    }

    #[must_use]
    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    #[must_use]
    pub fn arg(mut self, a: impl Into<String>) -> Self {
        self.args.push(a.into());
        self
    }

    #[must_use]
    pub fn args<I, S>(mut self, items: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(items.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn cwd(mut self, p: impl Into<PathBuf>) -> Self {
        self.cwd = Some(p.into());
        self
    }

    #[must_use]
    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }

    #[must_use]
    pub fn env_file(mut self, k: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        self.env_files.insert(k.into(), path.into());
        self
    }

    #[must_use]
    pub fn env_unset(mut self, k: impl Into<String>) -> Self {
        self.env_unset.insert(k.into());
        self
    }

    pub fn validate(&self) -> Result<()> {
        for key in self
            .env
            .keys()
            .chain(self.env_files.keys())
            .chain(self.env_unset.iter())
        {
            validate_env_key(key)?;
        }
        Ok(())
    }

    pub(crate) fn to_shell(&self) -> Result<String> {
        self.validate()?;
        let mut parts = Vec::new();
        if !self.env_unset.is_empty() {
            parts.push(format!(
                "unset {};",
                self.env_unset.iter().cloned().collect::<Vec<_>>().join(" ")
            ));
        }
        if let Some(cwd) = &self.cwd {
            parts.push(format!("cd {} &&", shell_quote(&cwd.display().to_string())));
        }
        for (k, v) in &self.env {
            parts.push(format!("{k}={}", shell_quote(v)));
        }
        for (k, p) in &self.env_files {
            parts.push(format!(
                "{k}=\"$(cat -- {})\"",
                shell_quote(&p.display().to_string())
            ));
        }
        parts.push(shell_quote(&self.program));
        parts.extend(self.args.iter().map(|a| shell_quote(a)));
        Ok(parts.join(" "))
    }
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOutput {
    pub fn ok(self) -> Result<String> {
        if self.code == 0 {
            Ok(self.stdout)
        } else {
            Err(TransportError::Command {
                code: self.code,
                stderr: self.stderr.trim().to_owned(),
            })
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeHealth {
    pub os: String,
    pub arch: String,
    pub cpus: u32,
    pub mem_gb: u32,
    pub disk_free_gb: u32,
    pub load1: f64,

    pub gpus: Vec<GpuInfo>,

    pub egress: BTreeMap<String, u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    pub vram_mb: u64,
}

#[derive(Clone)]
pub struct ProcessKiller(std::sync::Arc<tokio::sync::Notify>);

impl ProcessKiller {
    pub fn kill(&self) {
        self.0.notify_one();
    }
}

impl std::fmt::Debug for ProcessKiller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProcessKiller")
    }
}

pub struct LineStream {
    pub stdout: futures::stream::BoxStream<'static, String>,

    pub stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<String>>>,

    pub killer: ProcessKiller,

    _guard: tokio::task::JoinHandle<()>,
}

impl Drop for LineStream {
    /// 和 ByteStream 一样不 abort 守护任务：abort 会把正在跑的 kill_tree 掐断，
    /// 只剩 kill_on_drop 杀掉最外层进程，自成进程组的孙进程就会一直活着。
    fn drop(&mut self) {
        self.killer.kill();
    }
}

impl LineStream {
    #[must_use]
    pub fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|t| t.join(" | "))
            .unwrap_or_default()
    }
}

pub struct ByteStream {
    pub stdout: futures::stream::BoxStream<'static, Vec<u8>>,

    pub stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<String>>>,

    pub killer: ProcessKiller,

    exit: Option<tokio::sync::oneshot::Receiver<i32>>,
}

impl Drop for ByteStream {
    /// 不 abort 守护任务：让它收到信号后用 kill_tree 把整棵进程树杀干净再退出。
    /// 直接 abort 只会经 kill_on_drop 杀掉最外层进程，管道里的 tar 之类
    /// 要等下次写 stdout 碰到 SIGPIPE 才退出，卡在别处的就会一直留着。
    fn drop(&mut self) {
        self.killer.kill();
    }
}

impl ByteStream {
    #[must_use]
    pub fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|t| t.join(" | "))
            .unwrap_or_default()
    }

    /// stdout 读完后等进程退出，拿到退出码；被杀或回收失败时为 None。
    pub async fn exit_code(&mut self) -> Option<i32> {
        self.exit.take()?.await.ok()
    }
}

const STDERR_TAIL_LINES: usize = 20;

#[async_trait]
pub trait NodeTransport: Send + Sync {
    fn kind(&self) -> TransportKind;

    fn target(&self) -> &str;

    async fn exec(&self, spec: ExecSpec) -> Result<ExecOutput>;

    /// Execute a command that sets up its own shell initialization and output
    /// descriptors. SSH still uses this node's configured route and host checks.
    async fn exec_without_login_shell(&self, spec: ExecSpec) -> Result<ExecOutput> {
        self.exec(spec).await
    }

    async fn spawn_lines(&self, spec: ExecSpec) -> Result<LineStream>;

    async fn spawn_bytes(&self, spec: ExecSpec) -> Result<ByteStream> {
        let _ = spec;
        Err(TransportError::Command {
            code: -1,
            stderr: "这个传输不支持字节流".into(),
        })
    }

    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        let out = self
            .exec(ExecSpec::new("cat").arg(path.display().to_string()))
            .await?;
        if out.code != 0 {
            return Err(TransportError::Command {
                code: out.code,
                stderr: out.stderr,
            });
        }
        Ok(out.stdout.into_bytes())
    }

    async fn health(&self) -> Result<NodeHealth> {
        self.health_with(&BTreeMap::new()).await
    }

    async fn health_with(&self, env: &BTreeMap<String, String>) -> Result<NodeHealth> {
        self.health_probes(env, true).await
    }

    async fn health_without_claude(&self, env: &BTreeMap<String, String>) -> Result<NodeHealth> {
        self.health_probes(env, false).await
    }

    async fn health_probes(
        &self,
        env: &BTreeMap<String, String>,
        include_anthropic: bool,
    ) -> Result<NodeHealth> {
        let targets = if include_anthropic && is_ama_node(self.target()) {
            "openai:api.openai.com/v1/models anthropic:api.anthropic.com/v1/models github:github.com"
        } else {
            "openai:api.openai.com/v1/models github:github.com"
        };
        let mut spec = ExecSpec::new("bash")
            .arg("-lc")
            .arg(HEALTH_SCRIPT.replace("__TARGETS__", targets));
        for (k, v) in env {
            spec = spec.env(k, v);
        }
        let out = self.exec(spec).await?;

        if out.code != 0 {
            return Err(TransportError::Command {
                code: out.code,
                stderr: out.stderr.trim().to_owned(),
            });
        }
        Ok(parse_health(&out.stdout))
    }
}

const HEALTH_SCRIPT: &str = r#"
. /etc/os-release 2>/dev/null
if [ "$(uname -s)" = Darwin ]; then
  echo "os=macOS $(sw_vers -productVersion 2>/dev/null)"
  echo "mem_gb=$(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1073741824 ))"
  echo "disk_free_gb=$(df -g / 2>/dev/null | awk 'NR==2{print $4}')"
  echo "load1=$(sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}')"
else
  echo "os=${PRETTY_NAME:-$(uname -s)}"
  echo "mem_gb=$(free -g 2>/dev/null | awk '/^Mem:/{print $2}' || echo 0)"
  echo "disk_free_gb=$(df -BG / 2>/dev/null | awk 'NR==2{gsub(/G/,"",$4); print $4}' || echo 0)"
  echo "load1=$(cut -d' ' -f1 /proc/loadavg 2>/dev/null || echo 0)"
fi
echo "arch=$(uname -m)"
echo "cpus=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 0)"
command -v nvidia-smi >/dev/null 2>&1 && \
  nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits 2>/dev/null | \
  while IFS=, read -r n m; do echo "gpu=${n# }|${m# }"; done
for t in __TARGETS__; do
  n=${t%%:*}; u=${t#*:}
  echo "egress_$n=$(curl -q -s -o /dev/null -w '%{http_code}' --max-time 6 "https://$u" 2>/dev/null || echo 000)"
done
"#;

fn parse_health(raw: &str) -> NodeHealth {
    let mut h = NodeHealth::default();
    for line in raw.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "os" => h.os = v.to_owned(),
            "arch" => h.arch = v.to_owned(),
            "cpus" => h.cpus = v.parse().unwrap_or(0),
            "mem_gb" => h.mem_gb = v.parse().unwrap_or(0),
            "disk_free_gb" => h.disk_free_gb = v.parse().unwrap_or(0),
            "load1" => h.load1 = v.parse().unwrap_or(0.0),
            "gpu" => {
                if let Some((name, vram)) = v.split_once('|') {
                    h.gpus.push(GpuInfo {
                        name: name.trim().to_owned(),
                        vram_mb: vram.trim().parse().unwrap_or(0),
                    });
                }
            }
            other => {
                if let Some(name) = other.strip_prefix("egress_") {
                    h.egress.insert(name.to_owned(), v.parse().unwrap_or(0));
                }
            }
        }
    }
    h
}

pub struct LocalTransport;

#[async_trait]
impl NodeTransport for LocalTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Local
    }

    fn target(&self) -> &str {
        "local"
    }

    async fn exec(&self, spec: ExecSpec) -> Result<ExecOutput> {
        let mut cmd = self.build(&spec)?;

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        run_with_stdin(cmd, spec.stdin.as_deref()).await
    }

    async fn spawn_lines(&self, spec: ExecSpec) -> Result<LineStream> {
        let child = self
            .build(&spec)?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        pipe_lines(child)
    }

    async fn spawn_bytes(&self, spec: ExecSpec) -> Result<ByteStream> {
        let child = self
            .build(&spec)?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        pipe_bytes(child)
    }
}

impl LocalTransport {
    fn build(&self, spec: &ExecSpec) -> Result<Command> {
        spec.validate()?;
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).stdin(Stdio::null());
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        for k in &spec.env_unset {
            cmd.env_remove(k);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        for (k, p) in &spec.env_files {
            if let Ok(v) = std::fs::read_to_string(p) {
                cmd.env(k, v.trim());
            }
        }
        Ok(cmd)
    }
}

async fn run_with_stdin(mut cmd: Command, stdin: Option<&[u8]>) -> Result<ExecOutput> {
    use tokio::io::AsyncWriteExt;
    let Some(data) = stdin else {
        let out = cmd.output().await?;
        return Ok(to_output(&out));
    };
    cmd.stdin(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(mut w) = child.stdin.take() {
        let fed = match w.write_all(data).await {
            Ok(()) => w.shutdown().await,
            Err(e) => Err(e),
        };
        drop(w);
        match fed {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e.into()),
            _ => {}
        }
    }
    let out = child.wait_with_output().await?;
    Ok(to_output(&out))
}

fn to_output(out: &std::process::Output) -> ExecOutput {
    ExecOutput {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

async fn kill_tree(root: u32) {
    let Ok(out) = tokio::process::Command::new("ps")
        .args(["-eo", "pid=,ppid="])
        .output()
        .await
    else {
        return;
    };
    let table: Vec<(u32, u32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace().map(str::parse::<u32>);
            Some((it.next()?.ok()?, it.next()?.ok()?))
        })
        .collect();

    let mut victims = descendants(root, &table);
    victims.push(root);
    let ids: Vec<String> = victims.iter().map(u32::to_string).collect();
    for sig in ["-TERM", "-KILL"] {
        let _ = tokio::process::Command::new("kill")
            .arg(sig)
            .args(&ids)
            .stderr(Stdio::null())
            .status()
            .await;
        if sig == "-TERM" {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
}

fn descendants(root: u32, table: &[(u32, u32)]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut frontier = vec![root];
    while !frontier.is_empty() {
        let next: Vec<u32> = table
            .iter()
            .filter(|(pid, ppid)| frontier.contains(ppid) && *pid != root && !out.contains(pid))
            .map(|(pid, _)| *pid)
            .collect();
        out.extend(&next);
        frontier = next;
    }
    out
}

fn pipe_lines(mut child: tokio::process::Child) -> Result<LineStream> {
    use futures::StreamExt;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let stdout = child.stdout.take().ok_or(TransportError::Encoding)?;
    let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    if let Some(stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                tracing::debug!(target: "blazar::transport", "stderr: {l}");
                if let Ok(mut t) = tail.lock() {
                    if t.len() == STDERR_TAIL_LINES {
                        t.remove(0);
                    }
                    t.push(l);
                }
            }
        });
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<String>(1024);
    let killer = ProcessKiller(std::sync::Arc::new(tokio::sync::Notify::new()));
    let kill_signal = killer.0.clone();

    let guard = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let killed = loop {
            tokio::select! {

                () = kill_signal.notified() => break true,
                line = lines.next_line() => match line {
                    Ok(Some(l)) => {
                        if tx.send(l).await.is_err() {
                            break true;
                        }
                    }
                    _ => break false,
                },
            }
        };
        if killed {
            if let Some(pid) = child.id() {
                kill_tree(pid).await;
            }
            let _ = child.kill().await;
            return;
        }

        tokio::select! {
            () = kill_signal.notified() => {
                if let Some(pid) = child.id() {
                    kill_tree(pid).await;
                }
                let _ = child.kill().await;
            }
            r = child.wait() => {
                if let Err(err) = r {
                    tracing::warn!(target: "blazar::transport", "回收子进程失败: {err}");
                }
            }
        }
    });

    Ok(LineStream {
        stdout: tokio_stream::wrappers::ReceiverStream::new(rx).boxed(),
        stderr_tail,
        killer,
        _guard: guard,
    })
}

fn watch_stderr(
    stderr: Option<tokio::process::ChildStderr>,
) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    if let Some(stderr) = stderr {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                tracing::debug!(target: "blazar::transport", "stderr: {l}");
                if let Ok(mut t) = tail.lock() {
                    if t.len() == STDERR_TAIL_LINES {
                        t.remove(0);
                    }
                    t.push(l);
                }
            }
        });
    }
    stderr_tail
}

fn pipe_bytes(mut child: tokio::process::Child) -> Result<ByteStream> {
    use futures::StreamExt;
    use tokio::io::AsyncReadExt;

    let mut stdout = child.stdout.take().ok_or(TransportError::Encoding)?;
    let stderr_tail = watch_stderr(child.stderr.take());
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<i32>();
    let killer = ProcessKiller(std::sync::Arc::new(tokio::sync::Notify::new()));
    let kill_signal = killer.0.clone();

    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        let killed = loop {
            tokio::select! {
                () = kill_signal.notified() => break true,
                n = stdout.read(&mut buf) => match n {
                    Ok(n) if n > 0 => {
                        if tx.send(buf[..n].to_vec()).await.is_err() {
                            break true;
                        }
                    }
                    _ => break false,
                },
            }
        };
        if killed {
            if let Some(pid) = child.id() {
                kill_tree(pid).await;
            }
            let _ = child.kill().await;
            return;
        }
        tokio::select! {
            () = kill_signal.notified() => {
                if let Some(pid) = child.id() {
                    kill_tree(pid).await;
                }
                let _ = child.kill().await;
            }
            r = child.wait() => match r {
                Ok(status) => {
                    let _ = exit_tx.send(status.code().unwrap_or(-1));
                }
                Err(err) => {
                    tracing::warn!(target: "blazar::transport", "回收子进程失败: {err}");
                }
            }
        }
        drop(tx);
    });

    Ok(ByteStream {
        stdout: tokio_stream::wrappers::ReceiverStream::new(rx).boxed(),
        stderr_tail,
        killer,
        exit: Some(exit_rx),
    })
}

pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 1800;

pub struct SshTransport {
    host: String,
    connect_timeout_secs: u32,

    multiplex: Option<PathBuf>,

    exec_timeout_secs: u64,
}

impl SshTransport {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            connect_timeout_secs: 10,
            multiplex: None,
            exec_timeout_secs: DEFAULT_EXEC_TIMEOUT_SECS,
        }
    }

    #[must_use]
    pub fn exec_timeout(mut self, secs: u64) -> Self {
        self.exec_timeout_secs = secs.max(1);
        self
    }

    #[must_use]
    pub fn multiplexed(mut self, control_dir: impl Into<PathBuf>) -> Self {
        let dir = control_dir.into();
        if ama_ssh_options(&self.host).is_some() {
            // Check the private directory at each use, without chmod'ing any
            // existing directory or following a link supplied in its place.
            self.multiplex = Some(dir);
            return self;
        }
        if std::fs::create_dir_all(&dir).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            self.multiplex = Some(dir);
        }
        self
    }

    #[must_use]
    pub fn connect_timeout(mut self, secs: u32) -> Self {
        self.connect_timeout_secs = secs;
        self
    }
}

#[async_trait]
impl NodeTransport for SshTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Ssh
    }

    fn target(&self) -> &str {
        &self.host
    }

    async fn exec(&self, spec: ExecSpec) -> Result<ExecOutput> {
        self.exec_command(self.build(&spec)?, spec.stdin.as_deref())
            .await
    }

    async fn exec_without_login_shell(&self, spec: ExecSpec) -> Result<ExecOutput> {
        self.exec_command(
            self.build_without_login_shell(&spec)?,
            spec.stdin.as_deref(),
        )
        .await
    }

    async fn spawn_lines(&self, spec: ExecSpec) -> Result<LineStream> {
        let child = self
            .build_streaming(&spec)?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        pipe_lines(child)
    }

    async fn spawn_bytes(&self, spec: ExecSpec) -> Result<ByteStream> {
        let child = self
            .build_streaming(&spec)?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        pipe_bytes(child)
    }
}

const COLLECT_TREE: &str = r#"T=$C; F=$C; while [ -n "$F" ]; do N=$(ps -eo pid=,ppid= | awk -v f=" $F " 'index(f, " "$2" ")>0 {print $1}' | tr '\n' ' '); T="$T $N"; F=$(echo $N); done;"#;

fn wrap_with_watchdog(inner: &str) -> String {
    format!(
        "set -m; {{ {inner}; }} </dev/null & C=$!; \
         {{ cat >/dev/null; {tree} kill -TERM -$C $T 2>/dev/null; sleep 2; kill -KILL -$C $T 2>/dev/null; }} & W=$!; \
         wait $C; E=$?; exec 2>/dev/null; kill $W; exit $E",
        tree = COLLECT_TREE,
    )
}

impl SshTransport {
    async fn exec_command(&self, mut cmd: Command, input: Option<&[u8]>) -> Result<ExecOutput> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let limit = std::time::Duration::from_secs(self.exec_timeout_secs);
        tokio::time::timeout(limit, run_with_stdin(cmd, input))
            .await
            .map_err(|_| TransportError::Command {
                code: -1,
                stderr: format!(
                    "{} 上的命令 {} 秒内没有结束，已断开",
                    self.host, self.exec_timeout_secs
                ),
            })?
    }

    fn ssh_base(&self, remote: &str) -> Result<Command> {
        validate_ssh_target(&self.host)?;
        let route = ama_ssh_options(&self.host);
        let mut cmd = Command::new(if route.is_some() {
            AMA_SSH_PROGRAM
        } else {
            "ssh"
        });
        cmd.arg("-o")
            .arg(format!("ConnectTimeout={}", self.connect_timeout_secs));
        if let Some(options) = route {
            set_ama_ssh_environment(cmd.as_std_mut());
            cmd.args(options);
        } else {
            cmd.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "NumberOfPasswordPrompts=0",
                "-o",
                "StrictHostKeyChecking=accept-new",
            ]);
        }
        cmd.arg("-o")
            .arg("ServerAliveInterval=30")
            .arg("-o")
            .arg("ServerAliveCountMax=3");
        let dir = self.multiplex.as_deref();
        #[cfg(unix)]
        let checked;
        #[cfg(unix)]
        let dir = if route.is_some() {
            checked = dir.and_then(ama_ssh::private_control_dir);
            checked.as_deref()
        } else {
            dir
        };
        if let Some(dir) = dir {
            cmd.arg("-o").arg("ControlMaster=auto");
            if route.is_some() {
                // The legacy %C alone trusted accept-new connections. Keep the
                // aliases apart even if their effective host, user and port match.
                cmd.arg("-S").arg(dir.join(format!("b1-{}-%C", self.host)));
            } else {
                cmd.arg("-o")
                    .arg(format!("ControlPath={}/%C", dir.display()));
            }
            cmd.arg("-o")
                .arg("ControlPersist=600")
                .arg("-o")
                .arg("ClearAllForwardings=yes");
        } else if route.is_some() {
            cmd.args([
                "-S",
                "none",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPersist=no",
                "-o",
                "ClearAllForwardings=yes",
            ]);
        }
        cmd.arg("--").arg(&self.host).arg(remote);
        Ok(cmd)
    }

    fn build(&self, spec: &ExecSpec) -> Result<Command> {
        let mut cmd = self.ssh_base(&format!("bash -lc {}", shell_quote(&spec.to_shell()?)))?;
        cmd.stdin(Stdio::null());
        Ok(cmd)
    }

    fn build_without_login_shell(&self, spec: &ExecSpec) -> Result<Command> {
        self.ssh_base(&spec.to_shell()?)
    }

    fn build_streaming(&self, spec: &ExecSpec) -> Result<Command> {
        let mut cmd = self.ssh_base(&format!(
            "bash -lc {}",
            shell_quote(&wrap_with_watchdog(&spec.to_shell()?))
        ))?;

        cmd.stdin(Stdio::piped());
        Ok(cmd)
    }
}

pub async fn ssh_opts_without_forwards(host: &str) -> Vec<String> {
    if validate_ssh_target(host).is_err() {
        return Vec::new();
    }
    let Ok(out) = Command::new("ssh")
        .args(["-G", "--", host])
        .stdin(Stdio::null())
        .output()
        .await
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    resolved_without_forwards(&String::from_utf8_lossy(&out.stdout))
}

fn resolved_without_forwards(resolved: &str) -> Vec<String> {
    let mut args = vec!["-F".to_owned(), "/dev/null".to_owned()];
    for line in resolved.lines() {
        let line = line.trim();
        let key = line.split_whitespace().next().unwrap_or_default();
        if key.is_empty()
            || matches!(
                key,
                "host" | "remoteforward" | "localforward" | "dynamicforward"
            )
        {
            continue;
        }
        args.push("-o".to_owned());
        args.push(line.to_owned());
    }
    if args.len() == 2 {
        return Vec::new();
    }
    args
}

#[cfg(test)]
mod tests {
    #[test]
    fn explicit_shell_bootstrap_keeps_the_same_ssh_route_without_outer_login_startup() {
        use super::{ExecSpec, SshTransport};
        for node in ["ama-0", "ordinary-fixture"] {
            let transport = SshTransport::new(node);
            let spec = ExecSpec::new("/bin/printf").arg("fixture argument");
            let ordinary = transport.build(&spec).unwrap();
            let direct = transport.build_without_login_shell(&spec).unwrap();
            let args = |cmd: &tokio::process::Command| {
                cmd.as_std()
                    .get_args()
                    .map(|s| s.to_owned())
                    .collect::<Vec<_>>()
            };
            let mut before = args(&ordinary);
            let mut after = args(&direct);
            assert_eq!(
                direct.as_std().get_program(),
                ordinary.as_std().get_program()
            );
            assert!(
                before
                    .pop()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("bash -lc ")
            );
            assert_eq!(
                after.pop().unwrap(),
                std::ffi::OsStr::new(&spec.to_shell().unwrap())
            );
            assert_eq!(after, before);
        }
    }

    #[test]
    fn resolved_config_drops_forwards() {
        let args = super::resolved_without_forwards(
            "host data\nuser root\nhostname 1.2.3.4\nport 3555\nremoteforward 9530 [127.0.0.1]:7897\nlocalforward 8080 [127.0.0.1]:80\nidentityfile ~/.ssh/a\nidentityfile ~/.ssh/b\n",
        );
        assert_eq!(
            args,
            [
                "-F",
                "/dev/null",
                "-o",
                "user root",
                "-o",
                "hostname 1.2.3.4",
                "-o",
                "port 3555",
                "-o",
                "identityfile ~/.ssh/a",
                "-o",
                "identityfile ~/.ssh/b",
            ]
        );
        assert!(super::resolved_without_forwards("").is_empty());
    }

    use super::*;

    #[tokio::test]
    async fn passive_health_keeps_other_targets_and_omits_anthropic() {
        struct Capture;
        #[async_trait]
        impl NodeTransport for Capture {
            fn kind(&self) -> TransportKind {
                TransportKind::Local
            }
            fn target(&self) -> &str {
                "fixture"
            }
            async fn exec(&self, spec: ExecSpec) -> Result<ExecOutput> {
                let script = spec.args.last().unwrap();
                assert!(
                    script.contains("api.openai.com/v1/models") && script.contains("github.com")
                );
                assert!(!script.contains("anthropic") && !script.contains("claude"));
                Ok(ExecOutput {
                    code: 0,
                    stdout: "os=fixture\n".into(),
                    stderr: String::new(),
                })
            }
            async fn spawn_lines(&self, _: ExecSpec) -> Result<LineStream> {
                unreachable!()
            }
        }
        assert_eq!(
            Capture
                .health_without_claude(&BTreeMap::new())
                .await
                .unwrap()
                .os,
            "fixture"
        );
    }

    #[tokio::test]
    async fn a_command_that_exits_without_reading_its_input_still_reports_its_code() {
        let out = LocalTransport
            .exec(
                ExecSpec::new("sh")
                    .arg("-c")
                    .arg("exit 9")
                    .stdin(vec![b'x'; 4 << 20]),
            )
            .await
            .unwrap();
        assert_eq!(out.code, 9);
    }

    #[test]
    fn ssh_targets_cannot_be_interpreted_as_options() {
        for host in [
            "",
            "-invalid",
            "user@-invalid",
            "host name",
            "host\nname",
            "user@@host",
        ] {
            let transport = SshTransport::new(host);
            assert!(transport.build(&ExecSpec::new("true")).is_err(), "{host:?}");
            assert!(
                transport.build_streaming(&ExecSpec::new("true")).is_err(),
                "{host:?}"
            );
        }
        let command = SshTransport::new("hub-host")
            .build(&ExecSpec::new("true"))
            .unwrap();
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy())
            .collect();
        let host = args.iter().position(|arg| arg == "hub-host").unwrap();
        assert_eq!(args[host - 1], "--");
    }

    #[test]
    fn ssh_targets_accept_aliases_users_and_ip_addresses() {
        for host in [
            "hub-host",
            "gpu-1",
            "Alice@hub-host",
            "203.0.113.10",
            "Alice@10.99.0.1",
            "::1",
            "[::1]",
            "Alice@[::1]",
            "fe80::1%eth0",
        ] {
            assert!(validate_ssh_target(host).is_ok(), "{host:?}");
        }
        for host in [
            "@hub-host",
            "Alice@",
            "[::1",
            "::1]",
            "host:path",
            "host/name",
            "-host",
            "Alice@-host",
            "host\rname",
            "host\0name",
        ] {
            assert!(validate_ssh_target(host).is_err(), "{host:?}");
        }
    }

    #[tokio::test]
    async fn invalid_environment_names_are_rejected_before_local_execution() {
        let root = tempfile::tempdir().unwrap();
        for name in ["", "1KEY", "A-B", "A B", "A\nB", "A=B", "é"] {
            for spec in [
                ExecSpec::new("true").env(name, "test-value"),
                ExecSpec::new("true").env_file(name, root.path().join("absent")),
            ] {
                assert!(LocalTransport.exec(spec.clone()).await.is_err(), "{name:?}");
                assert!(LocalTransport.spawn_lines(spec).await.is_err(), "{name:?}");
            }
        }
    }

    #[test]
    fn environment_names_are_checked_before_shell_rendering() {
        let ssh = SshTransport::new("hub-host");
        for name in ["", "1KEY", "A-B", "A B", "A\nB", "A=B", "é"] {
            for spec in [
                ExecSpec::new("true").env(name, "test-value"),
                ExecSpec::new("true").env_file(name, "/absent"),
            ] {
                assert!(spec.to_shell().is_err(), "{name:?}");
                assert!(ssh.build(&spec).is_err(), "{name:?}");
                assert!(ssh.build_streaming(&spec).is_err(), "{name:?}");
            }
        }
        for name in ["A", "_", "_A_1", "lower_case"] {
            assert!(validate_env_key(name).is_ok(), "{name:?}");
        }
        let rendered = ExecSpec::new("true")
            .env_file("KEY", "-test value")
            .to_shell()
            .unwrap();
        assert!(rendered.contains("cat -- '-test value'"));
    }

    #[test]
    fn shell_quoting_survives_spaces_and_quotes() {
        let spec = ExecSpec::new("grep").arg("it's a test").cwd("/tmp/my dir");
        let rendered = spec.to_shell().unwrap();
        assert!(rendered.contains(r"'it'\''s a test'"));
        assert!(rendered.contains("cd '/tmp/my dir'"));
    }

    #[test]
    fn env_is_rendered_before_program() {
        let spec = ExecSpec::new("codex").env("CODEX_HOME", "/dev/shm/x");
        let rendered = spec.to_shell().unwrap();
        assert!(rendered.starts_with("CODEX_HOME='/dev/shm/x' 'codex'"));
        let cleared = ExecSpec::new("claude")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .env_unset("ANTHROPIC_BASE_URL")
            .env_unset("ANTHROPIC_API_KEY")
            .to_shell()
            .unwrap();
        assert!(
            cleared.starts_with("unset ANTHROPIC_API_KEY ANTHROPIC_BASE_URL; ANTHROPIC_BASE_URL=")
        );
        assert!(ExecSpec::new("true").env_unset("A-B").to_shell().is_err());
    }

    #[tokio::test]
    async fn unset_keys_do_not_reach_local_children() {
        let spec = ExecSpec::new("sh")
            .arg("-c")
            .arg("printf '%s|%s' \"${BLAZAR_TEST_DROP:-gone}\" \"${BLAZAR_TEST_KEEP:-}\"")
            .env("BLAZAR_TEST_KEEP", "kept")
            .env_unset("BLAZAR_TEST_DROP");
        let mut cmd = LocalTransport.build(&spec).unwrap();
        cmd.env("BLAZAR_TEST_DROP", "inherited");
        let out = cmd.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "inherited|kept");
        let mut cmd = LocalTransport.build(&spec).unwrap();
        cmd.env_remove("BLAZAR_TEST_DROP");
        let out = cmd.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "gone|kept");
    }

    #[test]
    fn health_parses_gpus_and_egress() {
        let raw = "os=Ubuntu 22.04\narch=x86_64\ncpus=128\nmem_gb=503\n\
                   disk_free_gb=675\nload1=1.5\n\
                   gpu=Example GPU|32607\n\
                   gpu=Example GPU|32607\n\
                   egress_openai=000\negress_anthropic=403\negress_github=200\n";
        let h = parse_health(raw);
        assert_eq!(h.cpus, 128);
        assert_eq!(h.gpus.len(), 2);
        assert_eq!(h.gpus[0].vram_mb, 32607);

        assert_eq!(h.egress.get("github"), Some(&200));
        assert_eq!(h.egress.get("openai"), Some(&0));
    }

    #[tokio::test]
    async fn local_exec_roundtrip() {
        let t = LocalTransport;
        let out = t.exec(ExecSpec::new("echo").arg("hi")).await.unwrap();
        assert_eq!(out.code, 0);
        assert_eq!(out.stdout.trim(), "hi");
    }

    #[tokio::test]
    async fn nonzero_exit_becomes_error() {
        let t = LocalTransport;
        let out = t.exec(ExecSpec::new("false")).await.unwrap();
        assert!(out.ok().is_err());
    }

    #[tokio::test]
    async fn dropping_the_stream_actually_kills_the_process() {
        let mark = std::env::temp_dir().join("blazar-kill-probe.txt");
        let _ = std::fs::remove_file(&mark);
        let script = format!(
            "for i in $(seq 1 100); do echo x >> {} ; sleep 0.2; done",
            mark.display()
        );
        let lines = LocalTransport
            .spawn_lines(ExecSpec::new("bash").arg("-c").arg(&script))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let before = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        assert!(before > 0, "子进程应当已经在写了");

        drop(lines);
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        let after = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        let _ = std::fs::remove_file(&mark);
        assert_eq!(
            before, after,
            "drop 之后进程不能再写东西（{before} → {after} 行）"
        );
    }

    #[tokio::test]
    async fn killer_stops_a_process_that_produces_no_output() {
        let mark = std::env::temp_dir().join("blazar-kill-probe2.txt");
        let _ = std::fs::remove_file(&mark);
        let script = format!(
            "exec >/dev/null; for i in $(seq 1 100); do echo x >> {} ; sleep 0.2; done",
            mark.display()
        );
        let lines = LocalTransport
            .spawn_lines(ExecSpec::new("bash").arg("-c").arg(&script))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let before = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        assert!(before > 0, "子进程应当已经在写了");

        lines.killer.kill();
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let settled = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        let after = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        let _ = std::fs::remove_file(&mark);
        assert!(
            settled <= before + 1 && after == settled,
            "killer 要能掐掉一个不产出任何输出的进程: before={before} settled={settled} after={after}"
        );

        drop(lines);
    }

    #[test]
    fn remote_sessions_carry_a_watchdog() {
        let w = wrap_with_watchdog("'claude' '-p' 'hi'");
        assert!(
            w.contains("set -m"),
            "后台作业要自成进程组才能整组收掉: {w}"
        );
        assert!(
            w.contains("cat >/dev/null"),
            "用 stdin EOF 当通道断开的信号: {w}"
        );
        assert!(
            w.contains("kill -TERM -$C"),
            "杀的是进程组不是单个进程: {w}"
        );
        assert!(w.contains("kill -KILL -$C"), "TERM 之后要有 KILL 兜底: {w}");
        assert!(
            w.contains("exit $E"),
            "退出码要透传，否则失败会被当成成功: {w}"
        );
    }

    #[test]
    fn descendants_walks_the_whole_tree_not_just_children() {
        let t = [(10, 1), (11, 1), (100, 10), (1000, 100), (20, 2)];
        let mut d = descendants(1, &t);
        d.sort_unstable();
        assert_eq!(d, vec![10, 11, 100, 1000]);
        assert!(descendants(99, &t).is_empty());
    }

    #[tokio::test]
    async fn killing_reaches_grandchildren_in_other_process_groups() {
        let mark = std::env::temp_dir().join("blazar-tree-probe.txt");
        let _ = std::fs::remove_file(&mark);
        // 循环必须有上限（约 10 秒）：测试被中断或 kill_tree 失效时，
        // 自成进程组的孙进程不会跟着测试进程一起死，无限循环就会一直留在机器上。
        let script = format!(
            "(command -v setsid >/dev/null && setsid bash -c 'for i in $(seq 1 50); do echo x >> {m}; sleep 0.2; done' \
               || bash -c 'set -m; (for i in $(seq 1 50); do echo x >> {m}; sleep 0.2; done) & wait') & \
             echo started; wait",
            m = mark.display()
        );
        let lines = LocalTransport
            .spawn_lines(ExecSpec::new("bash").arg("-c").arg(&script))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        lines.killer.kill();
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let before = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        let after = std::fs::read_to_string(&mark)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        let _ = std::fs::remove_file(&mark);
        assert!(before > 0, "孙进程应当已经在写了");
        assert_eq!(
            before, after,
            "掐断之后孙进程也不能再写（{before} → {after}）"
        );
    }
}

#[cfg(all(test, unix))]
mod shell_quoting_tests;
