//! A single fixed SSH process owns a remote project's VM snapshot and any
//! subsequently reviewed replacements. Losing its stream revokes the grant.
use super::{Master, workspace};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use blazar_mcp::workspace::{
    notebook_vm::SnapshotFile,
    test_task::{MAX_FILE_BYTES, MAX_TOTAL_BYTES, TestTask},
    vm_source::{HELLO, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, Request, Response},
};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSED: &str = "原 SSH 工作区连接已关闭，请重新审核";
const INVALID: &str = "SSH 工作区返回的快照协议无效";
const CONFLICT: &str = "该文件在审核后已变化，本次未写入。其他文件仍可单独确认。";
const HANDSHAKE: &str =
    "SSH 工作区未完成 VM 快照握手，请核对来源连接并更新来源主机上的 Blazar 助手";

struct Wire {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    _master: Master,
    snapped: bool,
}

impl Wire {
    async fn frame(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        timeout(
            IO_TIMEOUT,
            (&mut self.output)
                .take((limit + 1) as u64)
                .read_until(b'\n', &mut bytes),
        )
        .await??;
        ensure!(
            bytes.pop() == Some(b'\n') && bytes.len() <= limit,
            "{INVALID}"
        );
        Ok(bytes)
    }

    async fn send(&mut self, req: Request) -> Result<()> {
        let mut bytes = serde_json::to_vec(&req)?;
        ensure!(bytes.len() <= MAX_REQUEST_BYTES, "{INVALID}");
        bytes.push(b'\n');
        timeout(IO_TIMEOUT, async {
            self.input.write_all(&bytes).await?;
            self.input.flush().await
        })
        .await??;
        Ok(())
    }

    async fn reply(&mut self, limit: usize) -> Result<Response> {
        serde_json::from_slice(&self.frame(limit).await?).map_err(|_| anyhow::anyhow!(INVALID))
    }
}

pub(crate) struct VmSource {
    files: Vec<String>,
    writable: bool,
    closed: AtomicBool,
    wire: Mutex<Option<Wire>>,
}

/// Keep the single stream out of circulation until the entire request and its
/// acknowledgement complete. Cancellation or any protocol error drops the child.
struct Exchange<'a> {
    wire: Option<Wire>,
    slot: MutexGuard<'a, Option<Wire>>,
    source: &'a VmSource,
}

impl Exchange<'_> {
    fn wire(&mut self) -> &mut Wire {
        self.wire.as_mut().expect("active exchange")
    }
    fn finish(mut self) {
        *self.slot = self.wire.take();
    }
}

impl Drop for Exchange<'_> {
    fn drop(&mut self) {
        if self.wire.is_some() {
            self.source.closed.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct RemoteStage<'a> {
    exchange: Exchange<'a>,
    index: usize,
}

impl RemoteStage<'_> {
    pub(crate) async fn publish(mut self) -> Result<()> {
        ensure!(self.exchange.source.active(), "{CLOSED}");
        let response = timeout(Duration::from_secs(4), async {
            self.exchange
                .wire()
                .send(Request::Publish { publish: true })
                .await?;
            self.exchange.wire().reply(256).await
        })
        .await
        .context("远程文件可能已写入，未自动重试")?
        .context("无法确认远程文件是否已写入，未自动重试")?;
        match response {
            Response::Applied { applied: true } => {
                self.exchange.finish();
                Ok(())
            }
            Response::Conflict { conflict } if conflict == self.index => {
                self.exchange.finish();
                anyhow::bail!(CONFLICT)
            }
            _ => anyhow::bail!("无法确认远程文件是否已写入，未自动重试"),
        }
    }
}

impl VmSource {
    pub(crate) async fn open(
        host: &str,
        root: &Path,
        protected: &[PathBuf],
        profile: &TestTask,
        writable: bool,
    ) -> Result<Arc<Self>> {
        Self::open_with(
            OsStr::new("/usr/bin/ssh"),
            host,
            root,
            protected,
            profile,
            writable,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn open_test(
        program: &OsStr,
        host: &str,
        root: &Path,
        protected: &[PathBuf],
        profile: &TestTask,
        writable: bool,
    ) -> Result<Arc<Self>> {
        Self::open_with(program, host, root, protected, profile, writable).await
    }

    async fn open_with(
        program: &OsStr,
        host: &str,
        root: &Path,
        protected: &[PathBuf],
        profile: &TestTask,
        writable: bool,
    ) -> Result<Arc<Self>> {
        ensure!(
            host != "local" && root.is_absolute(),
            "需要明确的 SSH 工作区"
        );
        profile.validate()?;
        ensure!(profile.is_notebook_vm(), "需要笔记本已登记的 VM 环境");
        let mut args = vec![
            OsStr::new(blazar_mcp::workspace::SUBCOMMAND),
            OsStr::new("--vm-source"),
            OsStr::new("--root"),
            root.as_os_str(),
        ];
        for path in protected {
            ensure!(path.is_absolute(), "SSH 工作区私有路径无效");
            args.extend([OsStr::new("--protect-path"), path.as_os_str()]);
        }
        let cmd = workspace::source_command(&args)?;
        let mut master = Master::start(program, host, &cmd)?;
        let mut wire = Wire {
            input: master.take_input()?,
            output: BufReader::new(master.child.stdout.take().context(CLOSED)?),
            _master: master,
            snapped: false,
        };
        let hello = wire.frame(160).await.context(HANDSHAKE)?;
        let text = std::str::from_utf8(&hello).context(HANDSHAKE)?;
        workspace::require_helper(text)?;
        ensure!(text == HELLO, "{HANDSHAKE}");
        // Source receives only the registered file manifest.
        let prepare = profile.files.clone();
        wire.send(Request::Prepare { prepare, writable }).await?;
        ensure!(
            matches!(wire.reply(256).await?, Response::Ready { ready: true }),
            "{INVALID}"
        );
        let source = Arc::new(Self {
            files: profile.files.clone(),
            writable,
            closed: AtomicBool::new(false),
            wire: Mutex::new(Some(wire)),
        });
        let owner = Arc::downgrade(&source);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let Some(source) = owner.upgrade() else { break };
                if source.check().await.is_err() {
                    break;
                }
            }
        });
        Ok(source)
    }

    pub(crate) fn active(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
    pub(crate) async fn revoke(&self) {
        self.closed.store(true, Ordering::Release);
        self.wire.lock().await.take();
    }

    async fn exchange(&self) -> Result<Exchange<'_>> {
        ensure!(self.active(), "{CLOSED}");
        let mut slot = self.wire.lock().await;
        ensure!(self.active(), "{CLOSED}");
        let wire = Some(slot.take().context(CLOSED)?);
        Ok(Exchange {
            wire,
            slot,
            source: self,
        })
    }

    pub(crate) async fn check(&self) -> Result<()> {
        let mut ex = self.exchange().await?;
        ex.wire().send(Request::Check { check: true }).await?;
        ensure!(
            matches!(
                ex.wire().reply(256).await?,
                Response::Current { current: true }
            ),
            "{INVALID}"
        );
        ex.finish();
        Ok(())
    }

    pub(crate) async fn snapshot(&self) -> Result<Vec<SnapshotFile>> {
        timeout(Duration::from_secs(100), self.receive_snapshot())
            .await
            .context("读取 SSH 工作区快照超时")?
    }

    async fn receive_snapshot(&self) -> Result<Vec<SnapshotFile>> {
        let mut ex = self.exchange().await?;
        ensure!(!ex.wire().snapped, "SSH 工作区快照已读");
        ex.wire().send(Request::Snapshot { snapshot: true }).await?;
        let mut files = Vec::with_capacity(self.files.len());
        let mut total = 0;
        for (index, path) in self.files.iter().enumerate() {
            ensure!(self.active(), "{CLOSED}");
            let Response::File {
                index: received,
                data,
                executable,
            } = ex.wire().reply(MAX_RESPONSE_BYTES).await?
            else {
                anyhow::bail!(INVALID)
            };
            let remaining = MAX_FILE_BYTES.min(MAX_TOTAL_BYTES - total) as usize;
            ensure!(
                index == received && data.len() <= remaining.div_ceil(3) * 4,
                "{INVALID}"
            );
            let bytes = STANDARD
                .decode(&data)
                .map_err(|_| anyhow::anyhow!(INVALID))?;
            ensure!(bytes.len() <= remaining, "{INVALID}");
            total += bytes.len() as u64;
            files.push(SnapshotFile {
                path: path.clone(),
                bytes,
                executable,
            });
        }
        ensure!(
            matches!(
                ex.wire().reply(256).await?,
                Response::Complete { complete: true }
            ) && self.active(),
            "{INVALID}"
        );
        ex.wire().snapped = true;
        ex.finish();
        Ok(files)
    }

    pub(crate) async fn stage(
        &self,
        path: &str,
        before: &str,
        after: &str,
    ) -> Result<RemoteStage<'_>> {
        ensure!(
            self.writable
                && before != after
                && [before, after]
                    .iter()
                    .all(|s| s.len() <= 16 * 1024 && !s.contains('\0')),
            "SSH 工作区不允许本次修改"
        );
        let stage = self
            .files
            .iter()
            .position(|p| p == path)
            .context("文件不在原审核清单")?;
        let mut ex = self.exchange().await?;
        ensure!(ex.wire().snapped, "SSH 工作区快照尚未完成");
        ex.wire()
            .send(Request::Stage {
                stage,
                before: before.into(),
                after: after.into(),
            })
            .await?;
        match ex.wire().reply(256).await? {
            Response::Staged { staged: true } => Ok(RemoteStage {
                exchange: ex,
                index: stage,
            }),
            Response::Conflict { conflict } if conflict == stage => {
                ex.finish();
                anyhow::bail!(CONFLICT)
            }
            _ => anyhow::bail!(INVALID),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
