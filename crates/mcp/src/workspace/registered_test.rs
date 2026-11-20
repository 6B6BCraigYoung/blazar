//! Private, leased protocol for a single notebook-approved test. It is not an MCP tool.
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use blazar_vfs::WorkspaceDir;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::test_task::{MAX_FRAME_BYTES, TestTask};

pub const READY: &str =
    r#"{"workspace_test_version":1,"runner":"linux-rootless-podman-systemd-v1"}"#;
pub const UNSUPPORTED: &str = "unsupported-source";
pub const PREPARED: &str = "snapshot-ready";
pub const SNAPSHOT_REFUSED: &str = "snapshot-refused";
pub const RUNNER_FAILED: &str = "runner-failed";
pub const START: u8 = b'!';
pub const HEARTBEAT: u8 = b'.';
pub const MAX_RESULT_BYTES: usize = 320 * 1024;
pub const TIME_LIMIT: Duration = Duration::from_secs(150);
const LEASE: Duration = Duration::from_secs(8);

struct CopyLease(Arc<AtomicBool>);

impl Drop for CopyLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(super) async fn serve_stdio(root: PathBuf, protected: Vec<PathBuf>) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangup = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let execution = serve_io(
        root,
        protected,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    );
    tokio::select! {
        biased;
        _ = hangup.recv() => bail!("工作区 SSH 通道已关闭"),
        _ = terminate.recv() => bail!("工作区测试已终止"),
        result = execution => result,
    }
}

pub async fn serve_io(
    root: PathBuf,
    protected: Vec<PathBuf>,
    input: impl AsyncBufRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    serve_with_source(
        move || super::scoped_dir(&root, &protected).map(Arc::new),
        input,
        output,
    )
    .await
}

/// Use the same directory handle the notebook authorized at command review.
pub async fn serve_scoped_io(
    dir: Arc<WorkspaceDir>,
    input: impl AsyncBufRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<()> {
    serve_with_source(move || Ok(dir), input, output).await
}

async fn serve_with_source(
    source: impl FnOnce() -> Result<Arc<WorkspaceDir>> + Send + 'static,
    input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    if !cfg!(target_os = "linux") {
        line(&mut output, UNSUPPORTED.as_bytes()).await?;
        bail!("测试源需要支持 rootless Podman 的 Linux 主机");
    }
    let prepare = move |profile: TestTask| async move {
        ensure!(
            !profile.is_notebook_vm(),
            "笔记本虚拟机不能使用工作区来源执行器"
        );
        let lease = CopyLease(Arc::new(AtomicBool::new(true)));
        let active = lease.0.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let dir = source()?;
            let snapshot = profile.snapshot_while(&dir, || active.load(Ordering::Acquire))?;
            Ok((dir, profile, snapshot))
        })
        .await?;
        drop(lease);
        prepared
    };
    let run = |(dir, profile, snapshot): (Arc<WorkspaceDir>, TestTask, tempfile::TempDir)| async move {
        dir.checked_root()?;
        ensure!(
            profile
                .files
                .iter()
                .all(|name| dir.scoped_file_metadata(name).is_some()),
            "测试授权的工作区文件发生变化"
        );
        super::test_runner::run(&profile, snapshot.path()).await
    };
    tokio::time::timeout(TIME_LIMIT, protocol(input, output, prepare, run))
        .await
        .context("测试源超过硬时限")?
}

async fn line(out: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).await?;
    out.write_all(b"\n").await?;
    out.flush().await?;
    Ok(())
}

async fn lease(input: &mut (impl AsyncBufRead + Unpin), wait_for_start: bool) -> Result<()> {
    loop {
        let byte = tokio::time::timeout(LEASE, input.read_u8())
            .await
            .context("笔记本测试租约已过期")??;
        match byte {
            HEARTBEAT => {}
            START if wait_for_start => return Ok(()),
            _ => bail!("测试控制帧无效"),
        }
    }
}

async fn protocol<T, P, R>(
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    prepare: impl FnOnce(TestTask) -> P,
    run: impl FnOnce(T) -> R,
) -> Result<()>
where
    P: Future<Output = Result<T>>,
    R: Future<Output = Result<Value>>,
{
    line(&mut output, READY.as_bytes()).await?;
    let mut encoded = Vec::new();
    tokio::time::timeout(
        LEASE,
        (&mut input)
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_until(b'\n', &mut encoded),
    )
    .await??;
    ensure!(
        encoded.pop() == Some(b'\n') && encoded.len() <= MAX_FRAME_BYTES,
        "无效的测试任务帧"
    );
    let profile = TestTask::decode(std::str::from_utf8(&encoded)?)?;
    let prepared = tokio::select! {
        biased;
        closed = lease(&mut input, false) => return closed,
        result = prepare(profile) => result,
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(e) => {
            line(&mut output, SNAPSHOT_REFUSED.as_bytes()).await?;
            return Err(e);
        }
    };
    line(&mut output, PREPARED.as_bytes()).await?;
    lease(&mut input, true).await?;
    let report = tokio::select! {
        biased;
        closed = lease(&mut input, false) => return closed,
        result = run(prepared) => result,
    };
    let report = match report {
        Ok(report) => report,
        Err(e) => {
            line(&mut output, RUNNER_FAILED.as_bytes()).await?;
            return Err(e);
        }
    };
    let bytes = serde_json::to_vec(&report)?;
    ensure!(bytes.len() < MAX_RESULT_BYTES, "测试输出超过限制");
    line(&mut output, &bytes).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::io::BufReader;
    use tokio::sync::oneshot;

    fn profile() -> TestTask {
        TestTask {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: vec!["/bin/true".into()],
            files: vec!["src.rs".into()],
        }
    }

    async fn receive(reader: &mut (impl AsyncBufRead + Unpin)) -> String {
        let mut result = String::new();
        reader.read_line(&mut result).await.unwrap();
        result.trim_end().into()
    }

    struct MarkDrop(Arc<AtomicBool>);
    impl Drop for MarkDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn model_file_tools_neither_advertise_nor_execute_registered_tests() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::WorkspaceTools {
            dir: blazar_vfs::WorkspaceDir::open_scoped(&temp.path().canonicalize().unwrap(), &[])
                .unwrap(),
            writable: true,
            denied: Vec::new(),
        };
        let list = super::super::handle(&root, &serde_json::json!({"id":1,"method":"tools/list"}))
            .unwrap();
        assert!(
            !list["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "RunTests")
        );
        let sent = super::super::handle(&root, &serde_json::json!({
            "id":2,"method":"tools/call","params":{"name":"RunTests","arguments":{"argv":["/bin/true"]}}
        })).unwrap();
        assert_eq!(sent["result"]["isError"], true);
    }

    #[tokio::test]
    async fn source_tests_need_a_second_start_and_are_cancelled_on_disconnect() {
        let (client, server) = tokio::io::duplex(4096);
        let (from_client, to_client) = tokio::io::split(server);
        let (from_server, mut to_server) = tokio::io::split(client);
        let mut from_server = BufReader::new(from_server);
        let stopped = Arc::new(AtomicBool::new(false));
        let dropped = stopped.clone();
        let (started, mut did_start) = oneshot::channel();
        let helper = tokio::spawn(protocol(
            BufReader::new(from_client),
            to_client,
            |task| async move {
                assert_eq!(task, profile());
                Ok(())
            },
            move |_| async move {
                let _guard = MarkDrop(dropped);
                started.send(()).unwrap();
                std::future::pending::<Result<Value>>().await
            },
        ));
        assert_eq!(receive(&mut from_server).await, READY);
        line(&mut to_server, profile().encode().unwrap().as_bytes())
            .await
            .unwrap();
        assert_eq!(receive(&mut from_server).await, PREPARED);
        assert!(matches!(
            did_start.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        to_server.write_all(&[HEARTBEAT, START]).await.unwrap();
        did_start.await.unwrap();
        to_server.shutdown().await.unwrap();
        assert!(helper.await.unwrap().is_err());
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_silent_but_open_controller_loses_its_source_test_lease() {
        let (client, server) = tokio::io::duplex(16);
        let result = tokio::time::timeout(
            LEASE + Duration::from_secs(2),
            lease(&mut BufReader::new(server), false),
        )
        .await
        .unwrap();
        assert!(result.unwrap_err().to_string().contains("过期"));
        drop(client);
    }
}
