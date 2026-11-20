use super::{detached_plan, owner_lease::OwnerLease};
use anyhow::{Context, Result, bail, ensure};
use blazar_core_types::WorkspaceId;
use blazar_runtime::SessionSpec;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

const LIMIT: Duration = Duration::from_secs(90);
const MAX_PROMPT: usize = 128 * 1024;
const MAX_LINE: usize = 1024 * 1024;
const MAX_STREAM: usize = 4 * MAX_LINE;

/// A short, explicitly requested generation. Never writes a detached transcript.
/// The grant must be captured before reading the Git material.
pub(crate) async fn describe(
    st: &crate::api::Shared,
    account: &crate::accounts::Account,
    workspace: WorkspaceId,
    workspace_grant: &str,
    prompt: &str,
) -> Result<String> {
    ensure!(
        st.services == crate::services::Services::Interactive,
        "隔离模式未启用 Git 描述生成"
    );
    ensure!(
        !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT,
        "Git 描述材料为空或过大"
    );
    ensure!(account.usable(), "Claude 账号不可用");
    let tag = account
        .native_binding_tag()
        .context("未绑定原 AMA 的 Claude 账号")?;
    let ws = workspace.to_string();
    let check = || {
        crate::workspace_bridge::check_native_grant(
            st.db.pool(),
            &account.id,
            &ws,
            &tag,
            workspace_grant,
        )
    };
    check().await?;
    let owner = OwnerLease::bind(b"{\"description_only\":true}\n".to_vec())?;
    let directory = tempfile::Builder::new()
        .prefix("blazar-describe-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let spec = SessionSpec::new(directory.path(), "");
    let plan = detached_plan(
        &st.db,
        &account.id,
        workspace,
        &crate::run::new_provider_session_id(),
        false,
        false,
        &spec,
        owner.path(),
        &tag,
        workspace_grant,
    )
    .await?;
    let answer = run_helper(&plan.spec, directory.path(), owner, prompt, LIMIT).await?;
    check().await?;
    Ok(answer)
}

async fn run_helper(
    spec: &blazar_transport::ExecSpec,
    cwd: &Path,
    owner: OwnerLease,
    prompt: &str,
    limit: Duration,
) -> Result<String> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    // OpenSSH may need the notebook user's config and *local* agent for the
    // existing server keys. No Claude, proxy, shell startup or workspace env.
    for key in ["HOME", "USER", "LOGNAME", "SSH_AUTH_SOCK"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("无法启动笔记本上的 Claude 会话助手")?;
    let mut stdin = child.stdin.take().context("Claude 助手缺少输入通道")?;
    let mut stdout = BufReader::new(child.stdout.take().context("Claude 助手缺少输出通道")?);
    let result = {
        let exchange = async {
            let frame = json!({"type":"user","message":{"role":"user","content":prompt}});
            stdin.write_all(format!("{frame}\n").as_bytes()).await?;
            let mut total = 0;
            loop {
                let mut line = Vec::new();
                let n = (&mut stdout)
                    .take((MAX_LINE + 1) as u64)
                    .read_until(b'\n', &mut line)
                    .await?;
                total += n;
                ensure!(n > 0, "原 AMA 会话在生成描述前结束");
                ensure!(
                    n <= MAX_LINE && total <= MAX_STREAM && line.ends_with(b"\n"),
                    "原 AMA 返回了过大的描述输出"
                );
                let event: Value = serde_json::from_slice(&line)
                    .map_err(|_| anyhow::anyhow!("原 AMA 返回了无效的描述事件"))?;
                match event["type"].as_str() {
                    Some("result") => {
                        ensure!(
                            event["subtype"] == "success" && event["is_error"] == false,
                            "原 AMA 未成功生成 Git 描述"
                        );
                        let answer = event["result"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && s.len() <= 64 * 1024)
                            .context("原 AMA 未返回有效的 Git 描述")?;
                        return Ok(answer.to_owned());
                    }
                    Some("control_request") => bail!("Git 描述不能使用工具或修改权限"),
                    Some(_) => {}
                    None => bail!("原 AMA 返回了无效的描述事件"),
                }
            }
        };
        tokio::select! {
            biased;
            result = tokio::time::timeout(limit, exchange) => result.unwrap_or_else(|_| Err(anyhow::anyhow!("原 AMA 的 Git 描述生成超时"))),
            _ = owner.serve() => Err(anyhow::anyhow!("Git 描述的 Hub 租约已结束")),
        }
    };
    // Holding the input and lease until the result lets the bridge distinguish
    // a completed response from a caller that disappeared during generation.
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    result
}

#[cfg(test)]
mod tests;
