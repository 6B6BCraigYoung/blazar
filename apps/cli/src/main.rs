use std::path::PathBuf;

use anyhow::{Context, Result};
use blazar_core_types::{ActivityState, EntryKind, Outcome, SessionId};
use blazar_db::Db;
use clap::{Parser, Subcommand};

mod hub;
mod join;
mod probe;
mod run;
mod transfer;

#[derive(Parser)]
#[command(name = "blazar", version, about = "分布式 AI Agent 工作区编排")]
struct Cli {
    #[arg(long, env = "BLAZAR_DB", help = "读取指定的旧会话数据库（replay）")]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 管理笔记本当前 Blazar 档案的离线 Linux 测试环境
    #[cfg(unix)]
    TestEnv {
        #[command(subcommand)]
        action: TestEnvironment,
    },
    Run {
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,
        #[arg(long, help = "笔记本 Hub 中登记的 Claude 账号 ID")]
        account: Option<String>,
        #[arg(long, default_value = "local", help = "工作区所在的已登记机器")]
        host: String,

        #[arg(long, default_value = ".")]
        cwd: PathBuf,

        prompt: String,

        #[arg(long = "tool")]
        tools: Vec<String>,

        #[arg(long = "no-tool")]
        deny_tools: Vec<String>,

        #[arg(long = "env")]
        envs: Vec<String>,
    },

    Replay {
        #[arg(long, env = "BLAZAR_HUB")]
        hub: Option<String>,
        session_id: String,
        #[arg(long, default_value_t = 0)]
        after_seq: u64,
    },

    Mesh {
        #[arg(long, default_value = "local")]
        via: String,

        #[arg(long)]
        container: Option<String>,
    },

    Join {
        file: PathBuf,

        #[arg(long, env = "BLAZAR_ENGINE_DIR")]
        engine: Option<PathBuf>,

        #[arg(long, short)]
        yes: bool,
    },

    Leave,

    MeshStatus,

    Health {
        host: String,
    },

    Tree {
        host: String,
        root: String,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },

    Agents {
        host: String,
    },

    Worktree {
        host: String,
        repo: String,
        #[arg(default_value = "create")]
        action: String,
        #[arg(default_value = "demo")]
        name: String,
    },

    Search {
        host: String,
        root: String,
        query: String,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },

    Prompt {
        workspace: String,
        text: String,
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,

        #[arg(long)]
        agent: Option<String>,
        #[arg(long, help = "笔记本 Hub 中登记的账号 ID")]
        account: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        permission_mode: Option<String>,

        #[arg(long)]
        new: bool,

        #[arg(long)]
        wait: bool,

        #[arg(long, default_value = "idle")]
        until: String,

        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },

    Wait {
        workspace: String,
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,
        #[arg(long, default_value = "idle")]
        until: String,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },

    Task {
        action: String,
        arg: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,
    },

    Autopilot {
        action: String,
        arg: Option<String>,
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,
    },

    Export {
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        force: bool,
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,
    },

    Import {
        file: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        local_node: Option<String>,
        #[arg(long)]
        self_node: Option<String>,
        #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
        hub: String,
    },
}

#[cfg(unix)]
#[derive(Subcommand)]
enum TestEnvironment {
    /// 从本地文件导入 arm64 Linux 内核与未压缩 newc 根文件系统
    Import {
        #[arg(long)]
        kernel: PathBuf,
        #[arg(long)]
        initramfs: PathBuf,
        #[arg(long)]
        label: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "blazar=info".into()),
        )
        .init();

    let cli = Cli::parse();

    match &cli.command {
        Command::Join { file, engine, yes } => {
            return join::join(file, engine.as_deref(), *yes).await;
        }
        Command::Leave => return join::leave().await,

        Command::Prompt {
            workspace,
            text,
            hub,
            agent,
            account,
            model,
            permission_mode,
            new,
            wait,
            until,
            timeout,
        } => {
            let code = hub::prompt(
                hub,
                hub::PromptOpts {
                    workspace,
                    text,
                    agent: agent.as_deref(),
                    account: account.as_deref(),
                    model: model.as_deref(),
                    permission_mode: permission_mode.as_deref(),
                    new_chat: *new,
                    wait: *wait,
                    until,
                    timeout: *timeout,
                },
            )
            .await?;
            std::process::exit(code);
        }
        Command::Wait {
            workspace,
            hub,
            until,
            timeout,
        } => {
            std::process::exit(hub::wait(hub, workspace, until, *timeout).await?);
        }
        Command::Task {
            action,
            arg,
            workspace,
            hub,
        } => {
            std::process::exit(
                hub::tasks(hub, action, arg.as_deref(), workspace.as_deref()).await?,
            );
        }
        Command::Autopilot { action, arg, hub } => {
            std::process::exit(hub::autopilots(hub, action, arg.as_deref()).await?);
        }
        Command::Export { output, force, hub } => {
            std::process::exit(transfer::export(hub, output.as_deref(), *force).await?);
        }
        Command::Import {
            file,
            dry_run,
            local_node,
            self_node,
            hub,
        } => {
            std::process::exit(
                transfer::import(
                    hub,
                    file,
                    *dry_run,
                    local_node.as_deref(),
                    self_node.as_deref(),
                )
                .await?,
            );
        }
        Command::MeshStatus => return join::status().await,
        _ => {}
    }

    match cli.command {
        #[cfg(unix)]
        Command::TestEnv {
            action:
                TestEnvironment::Import {
                    kernel,
                    initramfs,
                    label,
                },
        } => {
            use blazar_core_types::connection::{data_root, profile_name};
            let profile = profile_name(std::env::var("BLAZAR_PROFILE").ok().as_deref());
            let registry = data_root()?
                .join("profiles")
                .join(profile)
                .join("workspace-test-vms");
            let environment = blazar_mcp::workspace::notebook_vm::store::import(
                &registry, &kernel, &initramfs, &label,
            )?;
            println!("{}  {}", environment.image, environment.label);
            Ok(())
        }
        Command::Run {
            host,
            cwd,
            prompt,
            tools,
            deny_tools,
            envs,
            hub,
            account,
        } => {
            anyhow::ensure!(
                cli.db.is_none(),
                "--db 仅用于 replay。run 通过 --hub 或当前笔记本 Hub 创建会话"
            );
            run::run(
                &hub,
                &host,
                &cwd,
                &prompt,
                account.as_deref(),
                tools,
                deny_tools,
                envs,
            )
            .await
        }
        Command::Replay {
            session_id,
            after_seq,
            hub,
        } => run::replay(cli.db.as_deref(), hub.as_deref(), &session_id, after_seq).await,
        Command::Mesh { via, container } => probe::mesh(&via, container.as_deref()).await,
        Command::Join { .. }
        | Command::Leave
        | Command::MeshStatus
        | Command::Prompt { .. }
        | Command::Wait { .. }
        | Command::Task { .. }
        | Command::Autopilot { .. }
        | Command::Export { .. }
        | Command::Import { .. } => unreachable!("已在上面处理"),
        Command::Health { host } => probe::health(&host).await,
        Command::Tree { host, root, limit } => probe::tree(&host, &root, limit).await,
        Command::Search {
            host,
            root,
            query,
            limit,
        } => probe::search(&host, &root, &query, limit).await,
        Command::Agents { host } => probe::agents(&host).await,
        Command::Worktree {
            host,
            repo,
            action,
            name,
        } => probe::worktree(&host, &repo, &action, &name).await,
    }
}

async fn replay(db: &Db, session_id: &str, after_seq: u64) -> Result<()> {
    let id = SessionId(session_id.parse().context("session id 不是合法 UUID")?);
    let entries = db.events_since(id, after_seq).await?;
    println!("自 seq={after_seq} 起共 {} 条事件\n", entries.len());
    for entry in &entries {
        println!("{}", render(&entry.seq, &entry.kind));
    }
    Ok(())
}

fn render(seq: &u64, kind: &EntryKind) -> String {
    let body = match kind {
        EntryKind::SessionStarted {
            provider_session_id,
            model,
            ..
        } => format!(
            "会话建立  provider_session={provider_session_id} model={}",
            model.as_deref().unwrap_or("-")
        ),
        EntryKind::UserMessage { text } => format!("用户  {}", truncate(text)),
        EntryKind::AssistantMessage { text } => format!("助手  {}", truncate(text)),
        EntryKind::Thinking { text } => format!("思考  {}", truncate(text)),
        EntryKind::ToolUse { name, id, .. } => format!("工具  {name} ({})", id.0),
        EntryKind::ToolResult { id, ok, .. } => {
            format!("结果  {} {}", id.0, if *ok { "ok" } else { "失败" })
        }
        EntryKind::Approval { .. } => "审批  等待人工裁决".to_owned(),
        EntryKind::ApprovalResolved { decision, .. } => format!(
            "裁决  {}",
            match decision {
                blazar_core_types::ApprovalDecision::Allow => "允许".to_owned(),
                blazar_core_types::ApprovalDecision::AutoAllowed { rule } => {
                    format!("自动批准（{rule}）")
                }
                blazar_core_types::ApprovalDecision::Deny { message } => format!("拒绝：{message}"),
                blazar_core_types::ApprovalDecision::Cancelled => "agent 撤回了询问".to_owned(),
                blazar_core_types::ApprovalDecision::Aborted => "会话结束，作废".to_owned(),
                blazar_core_types::ApprovalDecision::Interrupted => {
                    "被重启打断，作废".to_owned()
                }
            }
        ),
        EntryKind::InputConsumed { text } => format!("送达  {}", truncate(text)),
        EntryKind::TokenUsage(u) => format!(
            "用量  in={} out={} cache_read={}{}",
            u.input,
            u.output,
            u.cache_read,
            u.cost_usd
                .map(|c| format!(" cost=${c:.4}"))
                .unwrap_or_default()
        ),
        EntryKind::Progress { output_tokens, .. } => format!("进度  已输出 {output_tokens} token"),
        EntryKind::RateLimit(rl) => {
            let windows: Vec<_> = rl
                .windows
                .iter()
                .map(|w| format!("{}={:.0}%", w.name, w.utilization * 100.0))
                .collect();
            format!("额度  {}", windows.join(" "))
        }
        EntryKind::Error { message } => format!("错误  {message}"),
        EntryKind::Notice { message } => format!("提示  {message}"),
        EntryKind::DenialDecided {
            allow, by, what, ..
        } => format!(
            "放行  {by} {}被拦下的操作：{}",
            if *allow { "允许重试" } else { "跳过了" },
            truncate(what)
        ),
        EntryKind::ApiRetry {
            attempt,
            max_retries,
            status,
            error,
            ..
        } => format!(
            "重试  第 {attempt}/{max_retries} 次（{}）",
            status.map_or_else(|| error.clone(), |s| format!("HTTP {s}"))
        ),
        EntryKind::Finished(Outcome::Success { denied, .. }) if !denied.is_empty() => {
            format!(
                "被拦  {} 次操作被权限拒绝、没有执行：{}",
                denied.len(),
                denied.join("；")
            )
        }
        EntryKind::Finished(Outcome::Success { text, .. }) => {
            format!("完成  {}", truncate(text.as_deref().unwrap_or("")))
        }
        EntryKind::BackgroundTask {
            status,
            description,
            task_id,
            ..
        } => format!(
            "后台  {} {}",
            description.as_deref().unwrap_or(task_id),
            match status.as_str() {
                "killed" | "stopped" | "failed" =>
                    format!("—— 随本轮结束被终止（{status}），没有跑完"),
                s => s.to_owned(),
            }
        ),
        EntryKind::Finished(Outcome::Failed { message }) => format!("失败  {message}"),
        EntryKind::Finished(Outcome::Interrupted) => "中断".to_owned(),
    };
    format!("[{seq:>3}] {body}")
}

fn badge(state: ActivityState) -> &'static str {
    match state {
        ActivityState::AwaitingApproval => "🔴 等待审批",
        ActivityState::Errored => "🟠 出错",
        ActivityState::Completed => "🟢 已完成",
        ActivityState::Running => "🔵 运行中",
        ActivityState::Idle => "⚪ 空闲",
    }
}

fn truncate(s: &str) -> String {
    let flat = s.replace('\n', " ");
    if flat.chars().count() <= 100 {
        return flat;
    }
    flat.chars().take(100).collect::<String>() + "…"
}

#[cfg(test)]
mod connection_tests {
    use super::*;
    use clap::CommandFactory;

    #[cfg(unix)]
    #[test]
    fn test_environment_import_takes_local_paths_and_has_no_hub_or_account_flags() {
        let command = Cli::command();
        let importer = command
            .find_subcommand("test-env")
            .unwrap()
            .find_subcommand("import")
            .unwrap();
        assert!(
            importer
                .get_arguments()
                .all(|arg| !matches!(arg.get_id().as_str(), "hub" | "account" | "token"))
        );
        let cli = Cli::try_parse_from([
            "blazar",
            "test-env",
            "import",
            "--kernel",
            "user Image",
            "--initramfs",
            "base.cpio",
            "--label",
            "Test tools",
        ])
        .unwrap();
        let Command::TestEnv {
            action:
                TestEnvironment::Import {
                    kernel,
                    initramfs,
                    label,
                },
        } = cli.command
        else {
            panic!("the parsed command must be a local environment import");
        };
        assert_eq!(kernel, PathBuf::from("user Image"));
        assert_eq!(initramfs, PathBuf::from("base.cpio"));
        assert_eq!(label, "Test tools");
    }

    #[test]
    fn hub_commands_discover_the_running_profile_by_default() {
        let command = Cli::command();
        for name in ["run", "prompt", "wait", "task", "autopilot"] {
            let subcommand = command.find_subcommand(name).unwrap();
            let hub = subcommand
                .get_arguments()
                .find(|arg| arg.get_id() == "hub")
                .unwrap();
            assert_eq!(hub.get_default_values(), ["auto"], "{name}");
        }
    }
}
