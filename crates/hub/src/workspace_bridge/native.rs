use super::*;
use sha2::{Digest, Sha256};
use std::io::BufRead;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

pub const NATIVE_SUBCOMMAND: &str = "__claude-native-session";
const SUPERVISOR: &str = include_str!("native_supervisor.py");
const MAX_FRAME: u64 = 64 * 1024 * 1024;
const PULSE_HELPER: &str = include_str!("native_heartbeat.py");

#[derive(Parser)]
struct NativeOptions {
    #[arg(long)]
    account: String,
    #[arg(long)]
    workspace: String,
    #[arg(long)]
    db: PathBuf,
    #[arg(long)]
    lease: PathBuf,
    #[arg(long)]
    binding_tag: String,
    #[arg(long)]
    workspace_grant: String,
    #[arg(long)]
    session_id: uuid::Uuid,
    #[arg(long)]
    writable: bool,
    #[arg(long)]
    resume: bool,
    #[arg(long, requires = "resume")]
    resume_at: Option<uuid::Uuid>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    effort: Option<String>,
    #[arg(long)]
    permission_mode: Option<String>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OwnerSettings {
    description_only: bool,
    instructions: Option<String>,
    fast_mode: Option<bool>,
    thinking: Option<bool>,
    output_style: Option<String>,
    allowed_tools: Vec<String>,
    disallowed_tools: Vec<String>,
}

async fn owner(path: &Path) -> Result<(BufReader<UnixStream>, OwnerSettings)> {
    ensure!(path.is_absolute(), "Hub 租约需要绝对路径");
    let dir = std::fs::symlink_metadata(path.parent().context("缺少 Hub 租约目录")?)?;
    let endpoint = std::fs::symlink_metadata(path)?;
    ensure!(
        dir.is_dir()
            && dir.mode() & 0o777 == 0o700
            && endpoint.file_type().is_socket()
            && dir.uid() == endpoint.uid(),
        "Hub 租约需要私有 UNIX 套接字"
    );
    let stream = UnixStream::connect(path)
        .await
        .context("Hub 会话租约已失效")?;
    ensure!(stream.peer_cred()?.uid() == dir.uid(), "Hub 租约所有者无效");
    let mut stream = BufReader::new(stream);
    let mut line = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        (&mut stream).take(32769).read_until(b'\n', &mut line),
    )
    .await
    .context("等待 Hub 会话设置超时")??;
    ensure!(
        line.ends_with(b"\n") && line.len() <= 32768,
        "Hub 会话设置不完整或过大"
    );
    let settings: OwnerSettings = serde_json::from_slice(&line).context("Hub 会话设置格式无效")?;
    ensure!(
        !settings.description_only
            || (settings.instructions.is_none()
                && settings.fast_mode.is_none()
                && settings.thinking.is_none()
                && settings.output_style.is_none()
                && settings.disallowed_tools.is_empty()
                && settings.allowed_tools.is_empty()),
        "Git 描述不能加载会话设置"
    );
    ensure!(
        settings
            .output_style
            .as_deref()
            .is_none_or(blazar_runtime::valid_style)
            && settings
                .instructions
                .as_deref()
                .is_none_or(|s| !s.contains('\0'))
            && settings
                .allowed_tools
                .iter()
                .chain(&settings.disallowed_tools)
                .all(|t| matches!(
                    t.as_str(),
                    "Read" | "List" | "Glob" | "Grep" | "Write" | "Edit"
                )),
        "Hub 会话设置不受支持"
    );
    Ok((stream, settings))
}

// A detached agent may lose its owner while the terminal pipe remains open.
// A normal Rust thread can be abandoned on exit without blocking Tokio shutdown.
fn input(description_only: bool) -> (mpsc::Receiver<Vec<u8>>, oneshot::Receiver<Result<()>>) {
    let (tx, rx) = mpsc::channel(1);
    let (done, end) = oneshot::channel();
    std::thread::spawn(move || {
        let result = (|| {
            let mut stdin = std::io::stdin().lock();
            let mut seen = false;
            loop {
                let mut line = Vec::new();
                let limit = if description_only {
                    1024 * 1024
                } else {
                    MAX_FRAME
                };
                let n = Read::take(&mut stdin, limit + 1).read_until(b'\n', &mut line)?;
                if n == 0 {
                    return Ok(());
                }
                ensure!(
                    n as u64 <= limit && line.ends_with(b"\n"),
                    "Claude 输入帧无效或过大"
                );
                check_frame(&line)?;
                if description_only {
                    let v: Value = serde_json::from_slice(&line)?;
                    ensure!(
                        !seen
                            && v["type"] == "user"
                            && v["message"]["content"]
                                .as_str()
                                .is_some_and(|s| !s.is_empty() && s.len() <= 128 * 1024),
                        "Git 描述只能接收一段文本"
                    );
                    seen = true;
                }
                if tx.blocking_send(line).is_err() {
                    return Ok(());
                }
            }
        })();
        let _ = done.send(result);
    });
    (rx, end)
}

fn check_frame(line: &[u8]) -> Result<()> {
    // The Hub supplies the Claude stream-json envelope. Never accept supervisor
    // management frames, unscoped MCP changes, or a broadened permission mode.
    let v: Value =
        serde_json::from_slice(line).map_err(|_| anyhow::anyhow!("Claude 输入帧无效"))?;
    let request = &v["request"];
    let allowed = match v["type"].as_str() {
        Some("user") if v["message"]["role"] == "user" => {
            let content = &v["message"]["content"];
            let safe = |s: &str| !crate::api::is_claude_auth_command(s);
            content.as_str().is_some_and(safe)
                || content.as_array().is_some_and(|blocks| {
                    blocks.iter().all(|b| match b["type"].as_str() {
                        Some("text") => b["text"].as_str().is_some_and(safe),
                        Some("image") => b["source"]["type"] == "base64",
                        _ => false,
                    })
                })
        }
        Some("control_response") => {
            v["response"]["subtype"] == "success"
                && matches!(
                    v["response"]["response"]["behavior"].as_str(),
                    Some("allow" | "deny")
                )
                && v["response"]["response"]
                    .get("updatedPermissions")
                    .is_none()
        }
        Some("control_request") => match request["subtype"].as_str() {
            Some("interrupt") => true,
            Some("set_permission_mode") => matches!(
                request["mode"].as_str(),
                Some("default" | "acceptEdits" | "plan")
            ),
            Some("set_model") => {
                request["model"].is_null()
                    || request["model"].as_str().is_some_and(|m| {
                        !m.is_empty()
                            && !m.starts_with('-')
                            && crate::api::model_choice::valid_model(m)
                    })
            }
            Some("mcp_toggle" | "mcp_reconnect") => request["serverName"] == "blazar",
            Some("set_max_thinking_tokens") => {
                request["max_thinking_tokens"].is_null() || request["max_thinking_tokens"].is_u64()
            }
            Some("apply_flag_settings") => request["settings"].as_object().is_some_and(|flags| {
                flags.iter().all(|(k, value)| match k.as_str() {
                    "outputStyle" => value.as_str().is_some_and(blazar_runtime::valid_style),
                    "fastMode" | "alwaysThinkingEnabled" => value.is_boolean(),
                    _ => false,
                })
            }),
            _ => false,
        },
        _ => false,
    };
    ensure!(allowed, "受限 Claude 会话拒绝了此输入或控制操作");
    Ok(())
}

pub async fn serve_native(args: &[String]) -> Result<()> {
    serve_native_with_ssh(args, OsStr::new(blazar_transport::AMA_SSH_PROGRAM)).await
}

#[doc(hidden)]
pub async fn serve_native_with_ssh(args: &[String], ssh: &OsStr) -> Result<()> {
    let opts = NativeOptions::try_parse_from(
        std::iter::once(NATIVE_SUBCOMMAND).chain(args.iter().map(String::as_str)),
    )?;
    let (mut lease, settings) = owner(&opts.lease).await?;
    ensure!(
        !settings.description_only
            || (!opts.writable
                && !opts.resume
                && opts.resume_at.is_none()
                && opts.permission_mode.is_none()
                && opts.effort.is_none()
                && opts.model.is_none()),
        "Git 描述不能恢复聊天或启用其他功能"
    );
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&opts.db)
                .read_only(true),
        )
        .await?;
    let target = checked_binding(
        &pool,
        &opts.account,
        &opts.workspace,
        &opts.binding_tag,
        &opts.workspace_grant,
    )
    .await?;
    let (config, _) = target.native_identity()?;
    let (frames, end) = input(settings.description_only);
    let cancelled = async {
        let mut byte = [0u8; 1];
        tokio::select! {
            _ = lease.read(&mut byte) => bail!("Hub 会话租约已结束"),
            status = end => status.context("会话输入已关闭")?,
            result = watch_binding(&pool, &opts.account, &opts.workspace, &target) => result,
        }
    };
    tokio::pin!(cancelled);
    let mut workspace = if settings.description_only {
        None
    } else {
        Some(tokio::select! {
            biased;
            result = &mut cancelled => return result,
            result = Workspace::open_with_denied(ssh, &target, opts.writable, &settings.disallowed_tools) => result?,
        })
    };
    let path = workspace.as_ref().map(Workspace::path);
    let opened = tokio::select! {
        biased;
        result = &mut cancelled => result.map(|_| None),
        result = serve_tools(&mut workspace) => result.map(|_| None),
        result = Tunnel::open(ssh, &target.node, path.as_deref(), config) => result.map(Some),
    };
    let mut tunnel = match opened {
        Ok(Some(tunnel)) => tunnel,
        other => {
            if let Some(workspace) = workspace {
                workspace.close().await;
            }
            return other.map(|_| ());
        }
    };
    let q = blazar_transport::shell_quote;
    let command = format!(
        "exec {} -I -S -c {} {:x}",
        q(&tunnel.python),
        q(SUPERVISOR),
        Sha256::digest(CLIENT.as_bytes())
    );
    let location = &tunnel.native;
    let key = format!(
        "{:x}",
        Sha256::digest(format!(
            "{}\0{}\0{}\0{}",
            opts.account, opts.workspace, opts.binding_tag, opts.workspace_grant
        ))
    );
    let header = json!({"config_dir":config, "executable":location.executable,
        "cwd":tunnel.remote_dir, "mcp_config":tunnel.config, "workspace_key":key,
        "session_id":opts.session_id, "resume":opts.resume, "resume_at":opts.resume_at,
        "model":opts.model, "permission_mode":opts.permission_mode, "effort":opts.effort,
        "settings":settings});
    let result = async {
        ensure!(
            binding(&pool, &opts.account, &opts.workspace).await? == target,
            "账号或工作区已变化"
        );
        let pulse_command = format!(
            "exec {} -I -S -c {} {}",
            q(&tunnel.python), q(PULSE_HELPER), q(&tunnel.remote_dir),
        );
        let mut pulse = tunnel.master.exec(ssh, &pulse_command)?;
        let mut model = None;
        let run = async {
            let stopped = async {
                tokio::select! {
                    biased;
                    result = &mut cancelled => result,
                    result = serve_tools(&mut workspace) => result,
                }
            };
            tokio::pin!(stopped);
            let pulse_input = tokio::select! {
                biased;
                result = &mut stopped => return result,
                status = tunnel.master.child.wait() => bail!("原 AMA 的 SSH 连接已结束（{}）", status?),
                result = pulse_ready(&mut pulse) => result?,
            };
            let channel = model.insert(tunnel.master.exec(ssh, &command)?);
            // Poll the independent watchdog even if the model channel stops
            // reading a large image, blocks on output, or is checking identity.
            tokio::select! {
                biased;
                result = &mut stopped => result,
                status = tunnel.master.child.wait() => bail!("原 AMA 的 SSH 连接已结束（{}）", status?),
                result = with_heartbeat(&mut pulse, pulse_input,
                    relay(channel, header, frames, &pool, &opts, &target)) => result,
            }
        }
        .await;
        // Close both mux inputs before closing their sole SSH master. The
        // remote supervisor gets a bounded chance to reap the process group.
        tokio::join!(reap_exec(&mut pulse), async {
            if let Some(mut channel) = model {
                reap_exec(&mut channel).await;
            }
        });
        run
    }
    .await;
    tokio::join!(
        async {
            if let Some(workspace) = workspace {
                workspace.close().await;
            }
        },
        tunnel.master.close()
    );
    result
}

async fn serve_tools(workspace: &mut Option<Workspace>) -> Result<()> {
    match workspace {
        Some(workspace) => workspace.serve().await,
        None => std::future::pending().await,
    }
}

async fn pulse_ready(pulse: &mut tokio::process::Child) -> Result<tokio::process::ChildStdin> {
    let mut output = pulse.stdout.take().context("SSH 心跳输出通道不可用")?;
    let mut input = pulse.stdin.take().context("SSH 心跳输入通道不可用")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut ready = [0; 6];
        output.read_exact(&mut ready).await?;
        ensure!(&ready == b"ready\n", "原 AMA 心跳通道未就绪");
        input.write_all(b".").await?;
        Ok::<_, anyhow::Error>(input)
    })
    .await
    .context("等待原 AMA 心跳通道超时")?
}

async fn with_heartbeat(
    pulse: &mut tokio::process::Child,
    mut input: tokio::process::ChildStdin,
    model: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    let send = async {
        let period = Duration::from_secs(2);
        let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            beat.tick().await;
            input
                .write_all(b".")
                .await
                .context("原 AMA 心跳通道已关闭")?;
        }
    };
    tokio::select! {
        status = pulse.wait() => bail!("原 AMA 的 SSH 心跳通道已结束（{}）", status?),
        result = send => result,
        result = model => result,
    }
}

async fn reap_exec(child: &mut tokio::process::Child) {
    drop(child.stdin.take());
    drop(child.stdout.take());
    if !matches!(
        tokio::time::timeout(Duration::from_secs(2), child.wait()).await,
        Ok(Ok(_))
    ) {
        let _ = child.kill().await;
    }
}

async fn relay(
    channel: &mut tokio::process::Child,
    header: Value,
    mut frames: mpsc::Receiver<Vec<u8>>,
    pool: &sqlx::SqlitePool,
    opts: &NativeOptions,
    target: &Binding,
) -> Result<()> {
    let mut sink = channel.stdin.take().context("SSH 输入通道不可用")?;
    let mut output = BufReader::new(channel.stdout.take().context("SSH 输出通道不可用")?);
    let confirm = async {
        ensure!(
            binding(pool, &opts.account, &opts.workspace).await? == *target,
            "账号或工作区已变化"
        );
        sink.write_all(format!("{header}\n").as_bytes()).await?;
        let mut line = Vec::new();
        (&mut output).take(128).read_until(b'\n', &mut line).await?;
        ensure!(
            line == b"{\"ready\":true}\n",
            "原 AMA 上的 Claude 身份核验或启动失败"
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(45), confirm)
        .await
        .context("等待原 AMA 的身份核验超时")??;
    ensure!(
        binding(pool, &opts.account, &opts.workspace).await? == *target,
        "账号或工作区已变化"
    );
    let send = async {
        while let Some(frame) = frames.recv().await {
            ensure!(
                binding(pool, &opts.account, &opts.workspace).await? == *target,
                "账号或工作区已变化"
            );
            sink.write_all(&frame).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let mut stdout = tokio::io::stdout();
    tokio::select! {
        result = send => result?,
        result = tokio::io::copy(&mut output, &mut stdout) => {
            result?;
            stdout.flush().await?;
            ensure!(channel.wait().await?.success(), "原 AMA 上的 Claude 会话已中断");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "native_pulse_tests.rs"]
mod pulse_tests;
