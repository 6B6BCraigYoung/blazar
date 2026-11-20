use super::*;
use blazar_core_types::SessionId;
use blazar_mcp::workspace::{registered_test as wire, test_task::TestTask};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

#[derive(PartialEq, Eq)]
struct Scope {
    workspace: String,
    target: Binding,
    task: TestTask,
}

async fn registered_scope(
    pool: &sqlx::SqlitePool,
    sid: SessionId,
    expected: &str,
) -> Result<Scope> {
    let row: Option<(String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT s.workspace_id, s.account_id, s.claude_credential_tag, s.claude_location_grant,
                s.claude_execution_node, p.profile FROM workspace_test_sessions s
         JOIN workspace_test_tasks p ON p.workspace_id=s.workspace_id
         WHERE s.id=? AND s.runtime_kind IN ('claude','claude_cli')
           AND s.account_id IS NOT NULL AND s.claude_credential_tag IS NOT NULL
           AND p.task_grant=? AND length(CAST(p.profile AS BLOB))<=65536",
    )
    .bind(sid.to_string())
    .bind(expected)
    .fetch_optional(pool)
    .await?;
    let (ws, account, tag, location, execution_node, raw) =
        row.context("当前会话或已确认的测试任务已变化")?;
    let target = checked_binding(pool, &account, &ws, &tag, &location).await?;
    ensure!(target.node == execution_node, "会话账号的原 AMA 已变化");
    let task: TestTask = serde_json::from_str(&raw).context("登记的测试任务格式错误")?;
    task.validate()?;
    Ok(Scope {
        workspace: ws,
        target,
        task,
    })
}

async fn scope(st: &crate::api::Shared, sid: SessionId, expected: &str) -> Result<Scope> {
    let scope = registered_scope(st.db.pool(), sid, expected).await?;
    let live = st.running.read().await.get(&sid).is_some_and(|s| {
        s.workspace_id.to_string() == scope.workspace
            && !s.task.is_finished()
            && s.live
                .as_ref()
                .is_some_and(|live| live.interactive && live.run.accepts_input())
    });
    ensure!(live, "原生会话的笔记本连接已关闭");
    Ok(scope)
}

/// The notebook's explicit user action supplies the approved grant. Neither the model
/// nor its file-tools socket can call this operation or replace its executable and files.
pub(crate) async fn run_workspace_test(
    st: &crate::api::Shared,
    sid: SessionId,
    expected_grant: &str,
    approval: Option<&crate::api::workspace_test_delivery::Target>,
    shell: Option<&TestTask>,
    review_changes: bool,
) -> Result<Value> {
    if review_changes {
        let profile = shell.context("文件修改预览需要确认过的隔离 Shell 命令")?;
        let target = approval.context("文件修改预览缺少原会话授权")?;
        ensure!(
            profile.is_notebook_vm() && target.can_apply(st).await?,
            "文件修改预览需要已获写入授权的工作区和笔记本虚拟机"
        );
    } else if let Some(target) = approval {
        target.recheck(st).await?;
    }
    ensure!(
        st.services == crate::services::Services::Interactive,
        "隔离测试服务不能启动容器或 SSH"
    );
    ensure!(
        expected_grant.len() == 32
            && expected_grant
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "无效的测试授权"
    );
    let initial = scope(st, sid, expected_grant).await?;
    // The lease watches the *registered* task. A shell ticket may substitute only
    // its single, notebook-reviewed argv without changing the source or image.
    let effective = if let Some(approved) = shell {
        ensure!(approval.is_some(), "隔离命令缺少原会话授权");
        ensure!(
            approved.files == initial.task.files && approved.image == initial.task.image,
            "隔离命令的测试文件或运行环境已变化"
        );
        approved
    } else {
        &initial.task
    };
    let check = || async {
        ensure!(
            tokio::time::timeout(Duration::from_secs(3), async {
                if let Some(target) = approval {
                    if review_changes {
                        ensure!(target.can_apply(st).await?, "文件写回授权已变化");
                    } else {
                        target.recheck(st).await?;
                    }
                }
                scope(st, sid, expected_grant).await
            })
            .await
            .context("无法复核测试授权，任务已取消")??
                == initial,
            "测试授权已撤销"
        );
        Ok(())
    };
    let revoked = async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            check().await?;
        }
    };
    let target = &initial.target;
    let task = async {
        let local_root = || -> Result<std::sync::Arc<blazar_vfs::WorkspaceDir>> {
            if let Some(approval) = approval {
                approval
                    .local_root()
                    .context("隔离命令缺少已确认的工作区目录")
            } else {
                Ok(std::sync::Arc::new(blazar_mcp::workspace::scoped_dir(
                    &target.root,
                    &target.protected.paths,
                )?))
            }
        };
        if effective.is_notebook_vm() {
            let tools = blazar_mcp::workspace::notebook_vm::Tools::discover()
                .context("请在包含离线虚拟机助手的 Apple 芯片笔记本应用中运行")?;
            let registry = st
                .mesh_ctx
                .staging_dir
                .parent()
                .context("当前测试环境目录不可用")?
                .join("workspace-test-vms");
            let source = if target.workspace_host == "local" {
                None
            } else if let Some(approval) = approval {
                Some(
                    approval
                        .remote_vm_source()
                        .context("原 SSH 工作区快照连接已关闭，请重新确认")?,
                )
            } else {
                Some(
                    VmSource::open(
                        &target.workspace_host,
                        &target.root,
                        &target.protected.paths,
                        &initial.task,
                        false,
                    )
                    .await?,
                )
            };
            check().await?;
            let job = if let Some(remote) = &source {
                let files = remote.snapshot().await?;
                check().await?;
                tools
                    .prepare_snapshot(registry, effective.clone(), files, review_changes)
                    .await?
            } else if review_changes {
                tools
                    .prepare_scoped_review(registry, effective.clone(), local_root()?)
                    .await?
            } else {
                tools
                    .prepare_scoped(registry, effective.clone(), local_root()?)
                    .await?
            };
            if let Some(remote) = &source {
                remote.check().await?;
            }
            check().await?;
            let result = job.run().await?;
            if let Some(remote) = &source {
                remote.check().await?;
            }
            return Ok(result);
        }
        let encoded = effective.encode()?;
        if target.workspace_host == "local" {
            let source = local_root()?;
            let (client, server) = tokio::io::duplex(65_536);
            let (from_server, to_server) = tokio::io::split(client);
            let (from_client, to_client) = tokio::io::split(server);
            let (_, report) = tokio::try_join!(
                wire::serve_scoped_io(source, BufReader::new(from_client), to_client),
                exchange(BufReader::new(from_server), to_server, &encoded, check),
            )?;
            return Ok(report);
        }
        let mut args = vec![
            OsStr::new(blazar_mcp::workspace::SUBCOMMAND),
            OsStr::new("--registered-test"),
            OsStr::new("--root"),
            target.root.as_os_str(),
        ];
        for private in &target.protected.paths {
            args.extend([OsStr::new("--protect-path"), private.as_os_str()]);
        }
        let cmd = workspace::source_command(&args)?;
        let mut master = Master::start(OsStr::new("/usr/bin/ssh"), &target.workspace_host, &cmd)?;
        let to_source = master.take_input()?;
        let from_source = master.child.stdout.take().context("测试源没有可读通道")?;
        let result = exchange(BufReader::new(from_source), to_source, &encoded, check).await?;
        ensure!(master.child.wait().await?.success(), "测试源未正常结束");
        Ok(result)
    };
    tokio::time::timeout(wire::TIME_LIMIT, async {
        tokio::select! {
            biased;
            rejected = revoked => rejected,
            result = task => { let report = result?; check().await?; Ok(report) },
        }
    })
    .await
    .context("工作区测试已超过硬时限")?
}

async fn frame(input: &mut (impl AsyncBufRead + Unpin), max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take(max as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    ensure!(
        bytes.pop() == Some(b'\n') && bytes.len() <= max,
        "测试源回复中断或超过大小限制"
    );
    Ok(bytes)
}

async fn with_heartbeat<T>(
    writer: &mut (impl AsyncWrite + Unpin),
    exchange: impl Future<Output = Result<T>>,
) -> Result<T> {
    let keepalive = async {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            writer.write_u8(wire::HEARTBEAT).await?;
            writer.flush().await?;
        }
    };
    tokio::select! { biased; result = exchange => result, closed = keepalive => closed }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    exit_code: i32,
    stdout: String,
    stderr: String,
    truncated: bool,
}

async fn exchange<C: Future<Output = Result<()>>>(
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    profile: &str,
    check: impl Fn() -> C,
) -> Result<Value> {
    let hello = tokio::time::timeout(Duration::from_secs(20), frame(&mut input, 256)).await??;
    ensure!(
        hello != wire::UNSUPPORTED.as_bytes(),
        "测试只能在支持 rootless Podman 的 Linux 工作区运行"
    );
    ensure!(
        hello != workspace::HELPER_UNAVAILABLE.as_bytes(),
        "测试来源没有可验证的 Blazar 安装文件。请检查安装目录、文件所有者和写入权限。"
    );
    ensure!(
        hello == wire::READY.as_bytes(),
        "工作区 helper 未确认所需测试协议，请更新来源节点的 Blazar"
    );
    check().await?;
    output.write_all(profile.as_bytes()).await?;
    output.write_all(b"\n").await?;
    output.flush().await?;
    let ready = with_heartbeat(&mut output, frame(&mut input, 128)).await?;
    ensure!(
        ready == wire::PREPARED.as_bytes(),
        "测试源拒绝创建受限工作区快照"
    );
    check().await?;
    output.write_u8(wire::START).await?;
    output.flush().await?;
    let bytes = with_heartbeat(&mut output, frame(&mut input, wire::MAX_RESULT_BYTES)).await?;
    ensure!(
        bytes != wire::RUNNER_FAILED.as_bytes(),
        "隔离测试没有完成。请核对来源主机的用户级 systemd、rootless Podman 与本地镜像。"
    );
    let report: Report = serde_json::from_slice(&bytes).context("测试源返回了无效结果")?;
    ensure!(
        report.stdout.len() <= 24 * 1024 && report.stderr.len() <= 24 * 1024,
        "测试输出超过单通道限制"
    );
    check().await?;
    Ok(serde_json::to_value(report)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

    type Channel = (BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>);
    fn channel() -> (Channel, Channel) {
        let (a, b) = tokio::io::duplex(4096);
        let split = |io| {
            let (r, w) = tokio::io::split(io);
            (BufReader::new(r), w)
        };
        (split(a), split(b))
    }
    async fn send(writer: &mut WriteHalf<DuplexStream>, value: &str) {
        writer.write_all(value.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
    }

    #[test]
    fn source_bootstrap_pins_only_an_installed_executable_by_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let checks = include_str!("../../tests/fixtures/test_workspace_test_helper.py");
        let output = std::process::Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-B",
                "-S",
                "-c",
                &format!("{}\n{checks}", workspace::helper_source()),
            ])
            .arg(root.path())
            .env_clear()
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn shell_source_gets_exact_reviewed_command_and_registered_files_under_original_lease() {
        let registered = TestTask {
            image: format!("sha256:{}", "c".repeat(64)),
            argv: vec!["/bin/true".into()],
            files: vec!["src.rs".into()],
        };
        let command = "printf '%s' \"$PWD\"\ncat src.rs";
        let approved = registered.with_shell_command(command).unwrap();
        let encoded = approved.encode().unwrap();
        let ((input, output), (mut from_hub, mut to_hub)) = channel();
        let checks = Cell::new(0);
        let source = async {
            send(&mut to_hub, wire::READY).await;
            let frame = frame(
                &mut from_hub,
                blazar_mcp::workspace::test_task::MAX_FRAME_BYTES,
            )
            .await
            .unwrap();
            let received = TestTask::decode(std::str::from_utf8(&frame).unwrap()).unwrap();
            assert_eq!(received, approved);
            assert_eq!(received.argv, ["/bin/sh", "-c", command]);
            assert_eq!(received.files, registered.files);
            assert_eq!(received.image, registered.image);
            assert_ne!(received.argv, registered.argv);
            assert_eq!(checks.get(), 1);
            send(&mut to_hub, wire::PREPARED).await;
            assert_eq!(from_hub.read_u8().await.unwrap(), wire::START);
            assert_eq!(checks.get(), 2);
            send(
                &mut to_hub,
                r#"{"exit_code":6,"stdout":"fixture","stderr":"","truncated":false}"#,
            )
            .await;
        };
        let validate = || {
            checks.set(checks.get() + 1);
            std::future::ready(Ok(()))
        };
        let (report, ()) = tokio::join!(exchange(input, output, &encoded, validate), source);
        assert_eq!(report.unwrap()["exit_code"], 6);
        assert_eq!(checks.get(), 3);
    }

    #[tokio::test]
    async fn an_old_source_receives_no_profile_or_start() {
        let ((r, w), (mut outbound, mut source)) = channel();
        send(&mut source, r#"{"workspace_test_version":0}"#).await;
        assert!(
            exchange(r, w, "fixture-profile", || async { Ok(()) })
                .await
                .is_err()
        );
        let mut bytes = Vec::new();
        outbound.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn changing_the_grant_after_snapshot_prevents_source_execution() {
        let ((r, w), (mut outbound, mut source)) = channel();
        let remote = async {
            send(&mut source, wire::READY).await;
            assert_eq!(frame(&mut outbound, 64).await.unwrap(), b"fixture-profile");
            send(&mut source, wire::PREPARED).await;
            let mut remaining = Vec::new();
            outbound.read_to_end(&mut remaining).await.unwrap();
            assert!(!remaining.contains(&wire::START));
        };
        let checks = Cell::new(0);
        let check = || {
            checks.set(checks.get() + 1);
            std::future::ready(if checks.get() == 1 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("revoked"))
            })
        };
        let (result, ()) = tokio::join!(exchange(r, w, "fixture-profile", check), remote);
        assert_eq!(result.unwrap_err().to_string(), "revoked");
    }

    #[tokio::test]
    async fn only_bounded_test_results_are_returned_to_the_notebook() {
        for reply in [
            json!({"exit_code":1,"stdout":"unit test failed","stderr":"","truncated":false}),
            json!({"exit_code":0,"stdout":"x".repeat(24*1024+1),"stderr":"","truncated":false}),
            json!({"exit_code":0,"stdout":"","stderr":"","truncated":false,"command":"unexpected"}),
        ] {
            let ((r, w), (mut outbound, mut source)) = channel();
            let remote = async {
                send(&mut source, wire::READY).await;
                assert_eq!(frame(&mut outbound, 64).await.unwrap(), b"fixture-profile");
                send(&mut source, wire::PREPARED).await;
                assert_eq!(outbound.read_u8().await.unwrap(), wire::START);
                send(&mut source, &reply.to_string()).await;
            };
            let (result, ()) = tokio::join!(
                exchange(r, w, "fixture-profile", || async { Ok(()) }),
                remote
            );
            if reply["exit_code"] == 1 {
                assert_eq!(result.unwrap(), reply);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn a_test_grant_is_bound_to_the_active_mode_account_location_and_profile() {
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        let pool = db.pool();
        let account = "claude-default";
        let sid = SessionId(uuid::Uuid::now_v7());
        let grant = "a".repeat(32);
        let new_grant = "b".repeat(32);
        let id = "fixture-workspace";
        let task = TestTask {
            image: format!("sha256:{}", "c".repeat(64)),
            argv: vec!["/bin/true".into()],
            files: vec!["src.rs".into()],
        };
        sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES('source','fixture-source','ssh','0')")
            .execute(pool).await.unwrap();
        sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES(?,'source','fixture','/fixture/workspace','0')")
            .bind(id).execute(pool).await.unwrap();
        sqlx::query("UPDATE accounts SET auth_mode='token', status='ok', egress_node='ama-0',native_config_dir='/fixture/profile',
            native_login_email='fixture@example.test' WHERE id=?").bind(account).execute(pool).await.unwrap();
        let tag = crate::accounts::native_binding_tag(
            account,
            "ama-0",
            "/fixture/profile",
            "fixture@example.test",
            0,
        );
        sqlx::query("INSERT INTO sessions(id,workspace_id,account_id,node,runtime_kind,status,created_at,
            claude_execution_node,claude_credential_tag,claude_location_grant,workspace_test_allowed)
            SELECT ?,id,?,'local','claude','running','0','ama-0',?,claude_location_grant,1 FROM workspaces WHERE id=?")
            .bind(sid.to_string()).bind(account).bind(tag).bind(id).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO workspace_test_tasks(workspace_id,profile,task_grant) VALUES(?,?,?)",
        )
        .bind(id)
        .bind(serde_json::to_string(&task).unwrap())
        .bind(&grant)
        .execute(pool)
        .await
        .unwrap();
        assert!(registered_scope(pool, sid, &grant).await.is_err());
        sqlx::query("UPDATE sessions SET provider_session_id='fixture-provider'")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES(?,1,'0',?)")
            .bind(sid.to_string()).bind(r#"{"type":"session_started","provider_session_id":"fixture-provider","permission_mode":"plan"}"#)
            .execute(pool).await.unwrap();
        assert!(registered_scope(pool, sid, &grant).await.is_err());
        sqlx::query("INSERT INTO events(session_id,seq,ts,payload) VALUES(?,2,'0',?)")
            .bind(sid.to_string()).bind(r#"{"type":"session_started","provider_session_id":"fixture-provider","permission_mode":"default"}"#)
            .execute(pool).await.unwrap();
        assert_eq!(
            registered_scope(pool, sid, &grant).await.unwrap().task,
            task
        );
        sqlx::query("UPDATE workspace_test_tasks SET task_grant=?")
            .bind(&new_grant)
            .execute(pool)
            .await
            .unwrap();
        assert!(registered_scope(pool, sid, &grant).await.is_err());
        assert!(registered_scope(pool, sid, &new_grant).await.is_ok());
        sqlx::query("UPDATE sessions SET workspace_test_allowed=0")
            .execute(pool)
            .await
            .unwrap();
        assert!(registered_scope(pool, sid, &new_grant).await.is_err());
        sqlx::query("UPDATE sessions SET workspace_test_allowed=1")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE accounts SET workspace_grant_revision=1 WHERE id=?")
            .bind(account)
            .execute(pool)
            .await
            .unwrap();
        assert!(registered_scope(pool, sid, &new_grant).await.is_err());
        sqlx::query("UPDATE accounts SET workspace_grant_revision=0 WHERE id=?")
            .bind(account)
            .execute(pool)
            .await
            .unwrap();
        assert!(registered_scope(pool, sid, &new_grant).await.is_ok());
        sqlx::query("UPDATE workspaces SET path='/fixture/moved' WHERE id=?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        assert!(registered_scope(pool, sid, &new_grant).await.is_err());
    }
}
