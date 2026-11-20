use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use blazar_vfs::WorkspaceDir;
use clap::Parser;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

pub const SUBCOMMAND: &str = "__mcp-workspace";
// The SSH bootstrap verifies these same paths before starting any source helper.
pub const SOURCE_BIN_DIRS: &[&str] = &[
    "~/.blazar/bin",
    "~/.local/bin",
    "~/bin",
    "~/.cargo/bin",
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
];
pub const SOURCE_FORMULA_DIRS: &[&str] = &[
    "/opt/homebrew/Cellar/blazar",
    "/opt/homebrew/Cellar/blazar-mcp",
    "/opt/homebrew/Cellar/blazar-hub",
    "/usr/local/Cellar/blazar",
    "/usr/local/Cellar/blazar-mcp",
    "/usr/local/Cellar/blazar-hub",
];
pub mod git;
pub mod notebook_vm;
pub mod registered_test;
mod search;
mod test_runner;
pub mod test_task;
pub mod vm_source;
const MAX_MESSAGE: u64 = 12 * blazar_vfs::MAX_READ_BYTES + 65_536;
const MAX_TEXT: usize = 30_000;

#[derive(Parser)]
struct Options {
    #[arg(long)]
    root: PathBuf,
    #[arg(long)]
    socket: bool,
    #[arg(long)]
    writable: bool,
    #[arg(long, conflicts_with_all = ["socket", "writable", "denied"])]
    registered_test: bool,
    #[arg(long, conflicts_with_all = ["socket", "writable", "denied", "registered_test"])]
    vm_source: bool,
    #[arg(long = "deny-tool", value_parser = ["Read", "List", "Glob", "Grep", "Write", "Edit"])]
    denied: Vec<String>,
    #[arg(long = "protect-path")]
    protected: Vec<PathBuf>,
}

struct WorkspaceTools {
    dir: WorkspaceDir,
    writable: bool,
    denied: Vec<String>,
}

pub fn scoped_dir(root: &std::path::Path, extra: &[PathBuf]) -> Result<WorkspaceDir> {
    let home = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .context("Cannot identify the workspace host home")?;
    let mut blocked = extra.to_vec();
    for name in [
        ".ssh",
        ".claude",
        ".claude.json",
        ".codex",
        ".blazar",
        ".aws",
        ".gnupg",
        ".kube",
        ".factory",
        ".netrc",
        ".git-credentials",
        ".npmrc",
        ".pypirc",
        ".bash_history",
        ".zsh_history",
        ".profile",
        ".bash_profile",
        ".bash_login",
        ".bashrc",
        ".zshenv",
        ".zprofile",
        ".zshrc",
        ".zlogin",
        ".gitconfig",
        ".config/git",
        ".config/containers",
        ".local/share/containers",
        ".config/fish",
        ".config/systemd/user",
        ".config/autostart",
        ".config/environment.d",
        ".docker/config.json",
        ".config/gh",
        ".config/gcloud",
        ".local/share/devin",
        ".local/share/blazar",
        "Library/Application Support/ai.blazar.Blazar",
        "Library/Application Support/Claude",
        "Library/Application Support/Google/Chrome",
        "Library/Keychains",
        "Library/LaunchAgents",
        ".config/google-chrome",
    ] {
        blocked.push(home.join(name));
    }
    for &dir in SOURCE_BIN_DIRS.iter().chain(SOURCE_FORMULA_DIRS) {
        blocked.push(match dir.strip_prefix("~/") {
            Some(rel) => home.join(rel),
            None => PathBuf::from(dir),
        });
    }
    blocked.extend(configured_private_paths());
    for path in [
        "/proc",
        "/sys",
        "/dev",
        "/run/user",
        "/var/run/user",
        "/etc/ssh",
        "/etc/shadow",
        "/etc/gshadow",
    ] {
        blocked.push(path.into());
    }
    Ok(WorkspaceDir::open_scoped(root, &blocked)?)
}

/// Capture in the owning process before clearing its environment for an SSH helper.
pub fn configured_private_paths() -> Vec<PathBuf> {
    let mut blocked = Vec::new();
    // The running installation supplies executable helpers. It can itself be inside a workspace.
    blocked.extend(notebook_vm::running_bundle());
    for key in [
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GNUPGHOME",
        "BLAZAR_HUB_TOKEN_FILE",
        "BLAZAR_HUB_SESSION",
        "AWS_SHARED_CREDENTIALS_FILE",
        "SSH_AUTH_SOCK",
        "REGISTRY_AUTH_FILE",
        "CONTAINERS_STORAGE_CONF",
        "CONTAINERS_CONF",
        "XDG_RUNTIME_DIR",
    ] {
        if let Some(value) = std::env::var_os(key).filter(|s| !s.is_empty()) {
            blocked.push(PathBuf::from(value));
        }
    }
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        let dir = PathBuf::from(data);
        blocked.extend([dir.join("blazar"), dir.join("containers")]);
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        blocked.push(PathBuf::from(config).join("containers"));
    }
    // Resolve against the process which actually interprets these variables,
    // before its working directory is replaced by the empty helper directory.
    blocked
        .into_iter()
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                std::path::absolute(&path).unwrap_or(path)
            }
        })
        .collect()
}

pub async fn serve(args: &[String]) -> Result<()> {
    let opts = Options::try_parse_from(
        std::iter::once(SUBCOMMAND).chain(args.iter().map(String::as_str)),
    )?;
    ensure!(
        opts.root.is_absolute(),
        "Expected an absolute workspace path"
    );
    if opts.vm_source {
        vm_source::serve_stdio(opts.root, opts.protected).await
    } else if opts.registered_test {
        registered_test::serve_stdio(opts.root, opts.protected).await
    } else if opts.socket {
        let socket = WorkspaceSocket::open_protected(
            &opts.root,
            opts.writable,
            &opts.denied,
            &opts.protected,
        )?;
        serve_socket(socket).await
    } else {
        let root = Arc::new(WorkspaceTools {
            dir: scoped_dir(&opts.root, &opts.protected).context("Opening workspace")?,
            writable: opts.writable,
            denied: opts.denied,
        });
        serve_stream(
            &root,
            BufReader::new(tokio::io::stdin()),
            tokio::io::stdout(),
        )
        .await
    }
}

/// A private session endpoint. Dropping its serving future disconnects its client.
pub struct WorkspaceSocket {
    directory: tempfile::TempDir,
    listener: tokio::net::UnixListener,
    tools: Arc<WorkspaceTools>,
}
impl WorkspaceSocket {
    pub fn open(root: &std::path::Path, writable: bool) -> Result<Self> {
        Self::open_with_denied(root, writable, &[])
    }

    pub fn open_with_denied(
        root: &std::path::Path,
        writable: bool,
        denied: &[String],
    ) -> Result<Self> {
        Self::open_protected(root, writable, denied, &[])
    }

    pub fn open_protected(
        root: &std::path::Path,
        writable: bool,
        denied: &[String],
        protected: &[PathBuf],
    ) -> Result<Self> {
        ensure!(root.is_absolute(), "Expected an absolute workspace path");
        ensure!(
            denied.iter().all(|s| matches!(
                s.as_str(),
                "Read" | "List" | "Glob" | "Grep" | "Write" | "Edit"
            )),
            "Unknown workspace tool restriction"
        );
        let tools = Arc::new(WorkspaceTools {
            dir: scoped_dir(root, protected)?,
            writable,
            denied: denied.to_vec(),
        });
        let directory = tempfile::Builder::new()
            .prefix("blazar-workspace-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let listener = tokio::net::UnixListener::bind(directory.path().join("mcp"))?;
        Ok(Self {
            directory,
            listener,
            tools,
        })
    }

    pub fn path(&self) -> PathBuf {
        self.directory.path().join("mcp")
    }

    pub async fn serve(&self) -> Result<()> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            let (input, output) = stream.into_split();
            let _ = serve_stream(&self.tools, BufReader::new(input), output).await;
        }
    }
}

async fn serve_socket(socket: WorkspaceSocket) -> Result<()> {
    {
        let mut stdout = io::stdout().lock();
        writeln!(
            stdout,
            "{}",
            json!({"socket":socket.path(),"protected_paths_version":1})
        )?;
        stdout.flush()?;
    }
    let mut supervisor = tokio::io::stdin();
    let mut stop = [0];
    tokio::select! {
        biased;
        result = supervisor.read(&mut stop) => { result?; Ok(()) }
        result = socket.serve() => result,
    }
}

async fn serve_stream(
    root: &Arc<WorkspaceTools>,
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take(MAX_MESSAGE + 1)
            .read_until(b'\n', &mut line)
            .await?
            == 0
        {
            return Ok(());
        }
        ensure!(
            line.len() as u64 <= MAX_MESSAGE,
            "MCP message exceeds the size limit"
        );
        let reply = match serde_json::from_slice(&line) {
            Ok(request) => {
                let root = Arc::clone(root);
                tokio::task::spawn_blocking(move || handle(&root, &request)).await?
            }
            Err(_) => Some(
                json!({"jsonrpc":"2.0", "id":null, "error":{"code":-32700, "message":"Invalid JSON"}}),
            ),
        };
        if let Some(value) = reply {
            let mut response = serde_json::to_vec(&value)?;
            response.push(b'\n');
            output.write_all(&response).await?;
            output.flush().await?;
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    file_path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    path: String,
}

fn read(root: &WorkspaceDir, args: &Value) -> Result<Vec<Value>> {
    let args: ReadArgs = serde_json::from_value(args.clone())?;
    let first = args.offset.unwrap_or(1);
    let limit = args.limit.unwrap_or(2000);
    ensure!(first > 0 && limit > 0, "offset and limit must be positive");
    if crate::picture::is_image(&args.file_path) {
        let bytes = root.read_bytes(&args.file_path, crate::picture::MAX_IMAGE_BYTES)?;
        return crate::picture::mcp_content(&args.file_path, &bytes);
    }
    let file = root.read(&args.file_path)?;
    ensure!(
        !file.too_large,
        "File exceeds the {} byte limit",
        blazar_vfs::MAX_READ_BYTES
    );
    ensure!(!file.binary, "Read requires a text file");
    let mut text = String::new();
    for (i, line) in file.content.lines().enumerate().skip(first - 1).take(limit) {
        let numbered = format!("{}\t{line}\n", i + 1);
        let remaining = MAX_TEXT - text.len();
        if numbered.len() > remaining {
            let mut boundary = remaining;
            while !numbered.is_char_boundary(boundary) {
                boundary -= 1;
            }
            text.push_str(&numbered[..boundary]);
            text.push_str("\n[Output truncated]");
            break;
        }
        text.push_str(&numbered);
    }
    Ok(vec![json!({"type":"text","text":text})])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    file_path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    file_path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

fn edit(dir: &WorkspaceDir, args: EditArgs) -> Result<()> {
    ensure!(
        !args.old_string.is_empty() && args.old_string != args.new_string,
        "Edit needs a nonempty original and a changed replacement"
    );
    let bytes = dir.read_bytes(&args.file_path, blazar_vfs::MAX_READ_BYTES)?;
    let source = std::str::from_utf8(&bytes).context("Edit requires UTF-8 text")?;
    ensure!(!source.contains('\0'), "Edit requires a text file");
    let matches = source.matches(&args.old_string).count();
    ensure!(matches > 0, "Original text was not found");
    ensure!(
        matches == 1 || args.replace_all,
        "Original text is ambiguous. Supply more context or set replace_all"
    );
    let size = (source.len() - matches * args.old_string.len())
        .saturating_add(matches.saturating_mul(args.new_string.len()));
    ensure!(
        size as u64 <= blazar_vfs::MAX_READ_BYTES,
        "Result exceeds the workspace file size limit"
    );
    let version = format!("{:x}", Sha256::digest(&bytes));
    let edited = source.replace(&args.old_string, &args.new_string);
    dir.write_text(&args.file_path, &edited, Some(&version))?;
    Ok(())
}

fn call(root: &WorkspaceTools, params: &Value) -> Result<Vec<Value>> {
    let args = &params["arguments"];
    ensure!(
        !root
            .denied
            .iter()
            .any(|s| Some(s.as_str()) == params["name"].as_str()),
        "Tool is unavailable for this workspace session"
    );
    match params["name"].as_str() {
        Some("Read") => return read(&root.dir, args),
        Some("Glob") => {
            return Ok(vec![
                json!({"type":"text","text":search::glob(&root.dir,args)?}),
            ]);
        }
        Some("Grep") => {
            return Ok(vec![
                json!({"type":"text","text":search::grep(&root.dir,args)?}),
            ]);
        }
        Some("List") => {
            let args: ListArgs = serde_json::from_value(args.clone())?;
            let entries = root.dir.list(&args.path)?;
            return Ok(vec![
                json!({"type":"text","text":serde_json::to_string(&entries)?}),
            ]);
        }
        Some("Write") if root.writable => {
            let args: WriteArgs = serde_json::from_value(args.clone())?;
            root.dir.write_text(&args.file_path, &args.content, None)?;
        }
        Some("Edit") if root.writable => edit(&root.dir, serde_json::from_value(args.clone())?)?,
        _ => anyhow::bail!("Tool is unavailable for this workspace session"),
    }
    Ok(vec![json!({"type":"text","text":"Saved"})])
}

fn handle(root: &WorkspaceTools, req: &Value) -> Option<Value> {
    let id = req.get("id")?;
    let result = match req["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion":"2025-06-18", "capabilities":{"tools":{}},
            "serverInfo":{"name":"blazar-workspace","version":env!("CARGO_PKG_VERSION")}
        }),
        Some("ping") => json!({}),
        Some("tools/list") => {
            let mut tools = vec![
                json!({
                    "name":"Read","description":"Read numbered lines of text or view a PNG, JPEG, WebP or GIF image. Paths are relative to the selected workspace.",
                    "annotations":{"readOnlyHint":true},"inputSchema":{
                        "type":"object","additionalProperties":false,"required":["file_path"],"properties":{
                            "file_path":{"type":"string"}, "offset":{"type":"integer","minimum":1},
                            "limit":{"type":"integer","minimum":1}
                        }
                    }
                }),
                json!({
                    "name":"List","description":"List immediate entries in a workspace directory. Use . for the workspace root. Returns names and entry types, with truncated=true when more entries exist.",
                    "annotations":{"readOnlyHint":true},"inputSchema":{
                        "type":"object","additionalProperties":false,"required":["path"],"properties":{"path":{"type":"string"}}
                    }
                }),
            ];
            tools.extend(crate::remote::search_manifest("当前工作区"));
            if root.writable {
                tools.push(json!({"name":"Write","description":"Create or replace a text file inside this workspace.","inputSchema":{
                    "type":"object","additionalProperties":false,"required":["file_path","content"],"properties":{
                        "file_path":{"type":"string"},"content":{"type":"string"}
                    }
                }}));
                tools.push(json!({"name":"Edit","description":"Replace exact text in a workspace file. The match must be unique unless replace_all is set.","inputSchema":{
                    "type":"object","additionalProperties":false,"required":["file_path","old_string","new_string"],"properties":{
                        "file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean"}
                    }
                }}));
            }
            tools.retain(|tool| {
                !root
                    .denied
                    .iter()
                    .any(|s| Some(s.as_str()) == tool["name"].as_str())
            });
            json!({"tools":tools})
        }
        Some("tools/call") => match call(root, &req["params"]) {
            Ok(content) => json!({"content":content,"isError":false}),
            Err(error) => {
                json!({"content":[{"type":"text","text":format!("{error:#}")}],"isError":true})
            }
        },
        _ => {
            return Some(
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unknown method"}}),
            );
        }
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}
