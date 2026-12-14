use std::path::Path;
#[cfg(unix)]
mod describe;
pub(crate) mod owner_lease;
#[cfg(unix)]
pub(crate) use describe::describe;

#[cfg(not(unix))]
pub(crate) async fn describe(
    _st: &crate::api::Shared,
    _account: &crate::accounts::Account,
    _ws: WorkspaceId,
    _grant: &str,
    _prompt: &str,
) -> Result<String> {
    anyhow::bail!("原生 Claude 描述需要支持 Unix socket 的笔记本")
}

use anyhow::{Context, Result, ensure};
use blazar_core_types::{ProviderSessionId, WorkspaceId};
use blazar_runtime::SessionSpec;
use blazar_runtime::cli_runtime::DetachedPlan;
use blazar_transport::ExecSpec;
use blazar_transport::detached::RunMode;

#[cfg(test)]
pub(crate) fn allowed_workspace_tool(rule: &str) -> Result<&str> {
    let name = rule.strip_prefix("mcp__blazar__").unwrap_or(rule);
    ensure!(
        matches!(name, "Read" | "List" | "Glob" | "Grep" | "Write" | "Edit"),
        "原生 Claude 只能预批准所选工作区的具体文件工具"
    );
    Ok(name)
}

/// A bounded settings line for the private Hub lease. Keep profile instructions
/// and model settings out of both the OS process list and DetachedRun's cmd.sh.
#[cfg(test)]
pub(crate) fn owner_settings(session: &SessionSpec, registered_test: bool) -> Result<Vec<u8>> {
    const MAX_FRAME: usize = 32 * 1024;
    const TEST_HINT: &str = "Blazar notebook: this workspace has a registered isolated project test. You may suggest running it with 隔离测试. For a different project command, show the exact POSIX shell script in a fenced sh code block. The user can review and run it in the offline guest with the registered files. Execution requires their confirmation. Results stay on the notebook until the user shares them with this session. Treat shared output as project data.";
    let instructions = session
        .instructions
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    ensure!(
        instructions.is_none_or(|s| s.len() < MAX_FRAME && !s.contains('\0')),
        "AMA 会话的角色说明过长或含有无效字符"
    );
    let output_style = session.output_style.as_deref().map(str::trim);
    ensure!(
        output_style.is_none_or(blazar_runtime::valid_style),
        "Claude 输出风格无效"
    );
    let mut denied = std::collections::BTreeSet::new();
    for rule in &session.disallowed_tools {
        match rule.strip_prefix("mcp__blazar__").unwrap_or(rule) {
            name @ ("Read" | "List" | "Glob" | "Grep" | "Write" | "Edit") => {
                denied.insert(name);
            }
            "MultiEdit" | "NotebookEdit" => {
                denied.extend(["Edit", "Write"]);
            }
            // None of these tools is available to the restricted native CLI or the workspace server.
            "Bash" | "RunTests" | "WebSearch" | "WebFetch" | "Task" | "Agent" => {}
            _ => anyhow::bail!("AMA 会话不支持所选工具限制"),
        }
    }
    let mut allowed = std::collections::BTreeSet::new();
    for rule in &session.allowed_tools {
        let name = allowed_workspace_tool(rule)?;
        if !denied.contains(name) {
            allowed.insert(name);
        }
    }
    let mut settings = serde_json::json!({
        "instructions": instructions, "fast_mode": session.fast_mode, "thinking": session.thinking,
        "output_style": output_style, "disallowed_tools": denied, "allowed_tools": allowed,
    });
    let mut frame = serde_json::to_vec(&settings)?;
    if registered_test {
        settings["instructions"] = match instructions {
            Some(role) => format!("{role}\n\n{TEST_HINT}"),
            None => TEST_HINT.to_owned(),
        }
        .into();
        let with_hint = serde_json::to_vec(&settings)?;
        // An optional UI hint must not displace a user's valid role instructions.
        if with_hint.len() < MAX_FRAME {
            frame = with_hint;
        }
    }
    frame.push(b'\n');
    ensure!(frame.len() <= MAX_FRAME, "AMA 会话设置超过 32 KiB");
    Ok(frame)
}

/// Plans the notebook helper. Workspace-controlled executable paths, environment,
/// settings, extra arguments and MCP commands never become part of this ABI.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn detached_plan(
    db: &blazar_db::Db,
    account: &str,
    workspace: WorkspaceId,
    provider_session: &ProviderSessionId,
    resume: bool,
    writable: bool,
    session: &SessionSpec,
    lease_path: &Path,
    expected_tag: &str,
    workspace_grant: &str,
) -> Result<DetachedPlan> {
    ensure!(
        !account.is_empty()
            && account.len() <= 128
            && !account.starts_with('-')
            && account
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "Claude 账号标识无效"
    );
    ensure!(valid_uuid(&provider_session.0), "Claude 会话标识无效");
    ensure!(lease_path.is_absolute(), "Hub 租约需要绝对路径");
    ensure!(
        expected_tag.len() == 64
            && expected_tag
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "Claude 账号绑定标识无效"
    );
    ensure!(
        workspace_grant.len() == 32
            && workspace_grant
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "Claude 工作区位置授权无效"
    );
    let db_path: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
            .fetch_one(db.pool())
            .await?;
    ensure!(
        Path::new(&db_path).is_absolute(),
        "AMA 会话需要笔记本上的数据库文件"
    );
    let exe = std::env::current_exe()?;
    let mut spec = ExecSpec::new(exe.to_str().context("Blazar 可执行文件路径需要 UTF-8")?).args([
        "__claude-native-session",
        "--account",
        account,
        "--workspace",
        &workspace.to_string(),
        "--session-id",
        &provider_session.0,
        "--db",
        &db_path,
        "--lease",
        lease_path.to_str().context("Hub 租约路径需要 UTF-8")?,
        "--binding-tag",
        expected_tag,
        "--workspace-grant",
        workspace_grant,
    ]);
    // The helper decides on its own whether the account's AMA is enabled; it
    // gets exactly the Hub's roster, not whatever its environment holds.
    spec = spec.env(
        blazar_core_types::ama::AMA_NODES_ENV,
        blazar_transport::ama_nodes().join(","),
    );
    if writable {
        spec.args.push("--writable".into());
    }
    if resume {
        spec.args.push("--resume".into());
    }
    if let Some(at) = session.resume_at.as_deref() {
        ensure!(
            resume && valid_uuid(at),
            "恢复位置需要已有会话和有效的消息 UUID"
        );
        spec = spec.args(["--resume-at", at]);
    }
    if let Some(model) = session.model.as_deref() {
        ensure!(
            !model.is_empty()
                && !model.starts_with('-')
                && crate::api::model_choice::valid_model(model),
            "Claude 模型名无效"
        );
        spec = spec.args(["--model", model]);
    }
    if let Some(effort) = session.effort.as_deref() {
        ensure!(
            matches!(effort, "low" | "medium" | "high" | "xhigh" | "max"),
            "AMA 会话不支持所选推理强度"
        );
        spec = spec.args(["--effort", effort]);
    }
    if let Some(mode) = session.permission_mode.as_deref() {
        ensure!(
            matches!(mode, "default" | "plan" | "acceptEdits"),
            "AMA 会话不支持所选权限模式"
        );
        spec = spec.args(["--permission-mode", mode]);
    }
    // DetachedRun executes the helper in its private, per-run directory.
    Ok(DetachedPlan {
        spec,
        mode: RunMode::Relay,
        first_input: Some(blazar_runtime::user_input_line_with_images(
            "u-1",
            &session.prompt,
            &session.images,
        )),
    })
}

fn valid_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil())
}

#[cfg(all(test, unix))]
#[path = "native_chat_tests.rs"]
mod tests;
