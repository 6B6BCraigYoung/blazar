//! Private workspace-source protocol for notebook VMs. This helper never executes
//! the project or accepts a pathname after authorizing the exact manifest.
mod stdio;

use std::fs::Metadata;
use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use blazar_vfs::{ReviewedWrite, WorkspaceDir};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::test_task::{MAX_FILE_BYTES, MAX_FRAME_BYTES, collect_versions, validate_manifest};

pub const HELLO: &str = "blazar-vm-source/1";
pub const MAX_REQUEST_BYTES: usize = 200 * 1024;
pub const MAX_RESPONSE_BYTES: usize = (MAX_FILE_BYTES as usize).div_ceil(3) * 4 + 128;
const LEASE: Duration = Duration::from_secs(45);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_EDITS: usize = 8;
const MAX_EDIT_BYTES: usize = 16 * 1024;
const MAX_EDIT_TOTAL: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Request {
    Prepare {
        prepare: Vec<String>,
        writable: bool,
    },
    Snapshot {
        snapshot: bool,
    },
    Check {
        check: bool,
    },
    Stage {
        stage: usize,
        before: String,
        after: String,
    },
    Publish {
        publish: bool,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Response {
    Ready {
        ready: bool,
    },
    File {
        index: usize,
        data: String,
        executable: bool,
    },
    Complete {
        complete: bool,
    },
    Current {
        current: bool,
    },
    Staged {
        staged: bool,
    },
    Applied {
        applied: bool,
    },
    Conflict {
        conflict: usize,
    },
}

pub(super) async fn serve_stdio(path: PathBuf, protected: Vec<PathBuf>) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    // Keep filenames, project contents and incoming JSON out of stderr.
    let result = async {
        let root = Arc::new(super::scoped_dir(&path, &protected)?);
        let io = stdio::Stdio::open()?;
        serve_io(root, tokio::io::BufReader::new(io.input), io.output).await
    };
    tokio::select! {
        biased;
        _ = hup.recv() => bail!("工作区来源通道已关闭"),
        _ = term.recv() => bail!("工作区来源通道已终止"),
        res = result => res.map_err(|_| anyhow::anyhow!("工作区来源授权、文件版本或协议已失效")),
    }
}

async fn write_line(out: &mut (impl AsyncWrite + Unpin), line: &[u8]) -> Result<()> {
    ensure!(line.len() <= MAX_RESPONSE_BYTES, "来源响应过大");
    tokio::time::timeout(WRITE_TIMEOUT, async {
        out.write_all(line).await?;
        out.write_all(b"\n").await?;
        out.flush().await
    })
    .await
    .context("工作区响应超时")??;
    Ok(())
}

async fn reply(out: &mut (impl AsyncWrite + Unpin), message: Response) -> Result<()> {
    write_line(out, &serde_json::to_vec(&message)?).await
}

async fn receive(input: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Request>> {
    let mut line = Vec::new();
    let n = tokio::time::timeout(
        LEASE,
        (&mut *input)
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_until(b'\n', &mut line),
    )
    .await
    .context("工作区来源租约已过期")??;
    if n == 0 {
        return Ok(None);
    }
    ensure!(line.pop() == Some(b'\n'), "工作区来源请求不完整或超过上限");
    Ok(Some(
        serde_json::from_slice(&line).map_err(|_| anyhow::anyhow!("无效的工作区来源请求"))?,
    ))
}

// A complete response must precede the next command. A dropped owner also
// cancels an upload even if the SSH client keeps its read half open.
async fn owned<T>(
    input: &mut (impl AsyncBufRead + Unpin),
    task: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = input.fill_buf() => bail!("工作区来源连接已关闭或请求提前到达"),
        res = task => res,
    }
}

struct Source {
    root: Arc<WorkspaceDir>,
    files: Vec<String>,
    versions: Vec<Metadata>,
}

impl Source {
    fn prepare(root: Arc<WorkspaceDir>, files: Vec<String>) -> Result<Self> {
        validate_manifest(&files)?;
        ensure!(
            serde_json::to_vec(&files)?.len() <= MAX_FRAME_BYTES / 4 * 3,
            "文件清单过大"
        );
        let versions = collect_versions(&files, &root, &|| Ok(()))?;
        let source = Self {
            root,
            versions,
            files,
        };
        source.check_snapshot_versions()?;
        Ok(source)
    }

    fn check_snapshot_versions(&self) -> Result<()> {
        self.root.checked_root()?;
        ensure!(
            self.files
                .iter()
                .zip(&self.versions)
                .all(|(name, ver)| self.root.snapshot_version_matches(name, ver)),
            "已登记文件或工作区授权已变化"
        );
        self.root.checked_root()?;
        Ok(())
    }

    // After the snapshot, an ordinary edit (or deletion) invalidates only that
    // file's proposal. A changed root, private ancestor, link or special file
    // still invalidates the source lease as a whole. This metadata-only VFS
    // check admits missing paths only if all remaining ancestors are safe.
    fn check_paths(&self) -> Result<()> {
        self.root.checked_root()?;
        ensure!(
            self.files
                .iter()
                .all(|name| self.root.permits_git_path(name)),
            "工作区来源或清单路径不再获授权"
        );
        self.root.checked_root()?;
        Ok(())
    }

    fn changed(&self, index: usize) -> bool {
        !self
            .root
            .snapshot_version_matches(&self.files[index], &self.versions[index])
    }

    async fn snapshot(&self, out: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        self.check_snapshot_versions()?;
        for (index, (name, ver)) in self.files.iter().zip(&self.versions).enumerate() {
            let root = self.root.clone();
            let (name, ver) = (name.clone(), ver.clone());
            let file = tokio::task::spawn_blocking(move || -> Result<Response> {
                let bytes = root.read_snapshot_bytes(&name, &ver, MAX_FILE_BYTES)?;
                Ok(Response::File {
                    index,
                    data: STANDARD.encode(bytes),
                    executable: ver.mode() & 0o111 != 0,
                })
            })
            .await??;
            reply(out, file).await?;
        }
        self.check_snapshot_versions()
    }
}

pub async fn serve_io(
    root: Arc<WorkspaceDir>,
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    write_line(&mut output, HELLO.as_bytes()).await?;
    let Some(Request::Prepare { prepare, writable }) = receive(&mut input).await? else {
        bail!("需要精确的工作区文件清单");
    };
    let source = owned(&mut input, async {
        tokio::task::spawn_blocking(move || Source::prepare(root, prepare)).await?
    })
    .await?;
    reply(&mut output, Response::Ready { ready: true }).await?;
    let mut snapshotted = false;
    let mut staged: Option<(usize, ReviewedWrite)> = None;
    let mut attempted = Vec::new();
    let (mut before_total, mut after_total) = (0, 0);
    while let Some(command) = receive(&mut input).await? {
        let response = match command {
            Request::Check { check: true } => {
                if snapshotted {
                    source.check_paths()?;
                } else {
                    source.check_snapshot_versions()?;
                }
                Response::Current { current: true }
            }
            Request::Snapshot { snapshot: true } if !snapshotted => {
                owned(&mut input, source.snapshot(&mut output)).await?;
                snapshotted = true;
                Response::Complete { complete: true }
            }
            Request::Stage {
                stage,
                before,
                after,
            } if writable && snapshotted && staged.is_none() => {
                ensure!(
                    attempted.len() < MAX_EDITS
                        && !attempted.contains(&stage)
                        && before.len() <= MAX_EDIT_BYTES
                        && after.len() <= MAX_EDIT_BYTES,
                    "文件编辑超过范围"
                );
                before_total += before.len();
                after_total += after.len();
                ensure!(
                    before_total <= MAX_EDIT_TOTAL && after_total <= MAX_EDIT_TOTAL,
                    "文件改动总量过大"
                );
                let name = source.files.get(stage).context("文件未登记")?.clone();
                source.check_paths()?;
                attempted.push(stage);
                let version = source.versions[stage].clone();
                let root = source.root.clone();
                if source.changed(stage) {
                    source.check_paths()?;
                    Response::Conflict { conflict: stage }
                } else {
                    let write = owned(&mut input, async {
                        Ok(tokio::task::spawn_blocking(move || {
                            root.prepare_reviewed_text(&name, &version, &before, &after)
                        })
                        .await?)
                    })
                    .await?;
                    match write {
                        Ok(write) => {
                            staged = Some((stage, write));
                            Response::Staged { staged: true }
                        }
                        Err(error) => {
                            // Preparation never publishes. A safe file replaced
                            // while it was being staged is a definite conflict.
                            source.check_paths()?;
                            if !source.changed(stage) {
                                return Err(error.into());
                            }
                            Response::Conflict { conflict: stage }
                        }
                    }
                }
            }
            Request::Publish { publish: true } => {
                let (index, write) = staged.take().context("没有待发布改动")?;
                source.check_paths()?;
                if source.changed(index) {
                    source.check_paths()?;
                    Response::Conflict { conflict: index }
                } else {
                    match write.publish() {
                        Ok(()) => {
                            // From rename onward any missing confirmation closes
                            // the stream. It must never be reported as a conflict.
                            source
                                .root
                                .scoped_file_metadata(&source.files[index])
                                .context("文件已发布但无法核对新版本")?;
                            Response::Applied { applied: true }
                        }
                        Err(blazar_vfs::VfsError::VersionConflict) => {
                            source.check_paths()?;
                            Response::Conflict { conflict: index }
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            _ => bail!("工作区来源操作与当前授权不符"),
        };
        reply(&mut output, response).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;
    use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};

    struct Fixture {
        temp: tempfile::TempDir,
        input: BufReader<ReadHalf<DuplexStream>>,
        output: WriteHalf<DuplexStream>,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    impl Fixture {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let project = temp.path().join("project");
            fs::create_dir(&project).unwrap();
            fs::write(project.join("a"), b"old").unwrap();
            fs::write(project.join("b"), b"\0binary").unwrap();
            fs::set_permissions(project.join("b"), fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(project.join("private"), b"synthetic-private").unwrap();
            let root = project.canonicalize().unwrap();
            let dir = WorkspaceDir::open_scoped(&root, &[root.join("private")]).unwrap();
            let (client, server) = tokio::io::duplex(8192);
            let (from, to) = tokio::io::split(server);
            let task = tokio::spawn(serve_io(Arc::new(dir), BufReader::new(from), to));
            let (input, output) = tokio::io::split(client);
            let mut fixture = Self {
                temp,
                input: BufReader::new(input),
                output,
                task,
            };
            assert_eq!(fixture.line().await, HELLO);
            fixture
        }
        fn project(&self) -> PathBuf {
            self.temp.path().join("project")
        }
        async fn line(&mut self) -> String {
            let mut s = String::new();
            tokio::time::timeout(Duration::from_secs(3), self.input.read_line(&mut s))
                .await
                .unwrap()
                .unwrap();
            s.trim_end().to_owned()
        }
        async fn request(&mut self, value: Value) {
            self.output
                .write_all(&serde_json::to_vec(&value).unwrap())
                .await
                .unwrap();
            self.output.write_all(b"\n").await.unwrap();
        }
        async fn expect(&mut self, expected: Value) {
            assert_eq!(
                serde_json::from_str::<Value>(&self.line().await).unwrap(),
                expected
            )
        }
        async fn prepare(&mut self, write: bool) {
            self.request(prepare(write)).await;
            self.expect(json!({"ready":true})).await;
        }
        async fn snapshot(&mut self) {
            self.request(json!({"snapshot":true})).await;
            self.expect(json!({"index":0,"data":STANDARD.encode(b"old"),"executable":false}))
                .await;
            self.expect(json!({"index":1,"data":STANDARD.encode(b"\0binary"),"executable":true}))
                .await;
            self.expect(json!({"complete":true})).await;
        }
        async fn stage(&mut self) {
            self.request(stage()).await;
            self.expect(json!({"staged":true})).await;
        }
        async fn rejected(mut self) {
            assert!(self.line().await.is_empty());
            assert!(self.task.await.unwrap().is_err());
        }
    }
    fn prepare(write: bool) -> Value {
        json!({"prepare":["a","b"],"writable":write})
    }
    fn stage() -> Value {
        json!({"stage":0,"before":"old","after":"reviewed\r\n"})
    }
    fn contents(project: &Path) -> Vec<u8> {
        fs::read(project.join("a")).unwrap()
    }

    #[tokio::test]
    async fn metadata_only_prepare_explicit_snapshot_and_two_phase_file_write() {
        let mut f = Fixture::new().await;
        let project = f.project();
        fs::write(project.join("b"), b"first").unwrap();
        fs::set_permissions(project.join("b"), fs::Permissions::from_mode(0o700)).unwrap();
        f.prepare(true).await;
        f.request(json!({"check":true})).await;
        f.expect(json!({"current":true})).await;
        f.request(json!({"snapshot":true})).await;
        f.expect(json!({"index":0,"data":STANDARD.encode(b"old"),"executable":false}))
            .await;
        f.expect(json!({"index":1,"data":STANDARD.encode(b"first"),"executable":true}))
            .await;
        f.expect(json!({"complete":true})).await;
        f.stage().await;
        assert_eq!(contents(&project), b"old");
        f.request(json!({"check":true})).await;
        f.expect(json!({"current":true})).await;
        f.request(json!({"publish":true})).await;
        f.expect(json!({"applied":true})).await;
        assert_eq!(contents(&project), b"reviewed\r\n");
        f.request(json!({"stage":1,"before":"first","after":"second"}))
            .await;
        f.expect(json!({"staged":true})).await;
        f.request(json!({"publish":true})).await;
        f.expect(json!({"applied":true})).await;
        assert_eq!(fs::read(project.join("b")).unwrap(), b"second");
        assert_ne!(fs::metadata(project.join("b")).unwrap().mode() & 0o100, 0);
        f.request(json!({"stage":0,"before":"reviewed\r\n","after":"again"}))
            .await;
        f.rejected().await;
    }

    #[tokio::test]
    async fn revoked_readonly_or_changed_sources_leave_the_original_file_intact() {
        for reason in [
            "readonly",
            "no-snapshot",
            "eof",
            "replaced-root",
            "private",
            "link",
            "wrong-before",
            "outside",
            "extra",
            "repeated",
        ] {
            let mut f = Fixture::new().await;
            let project = f.project();
            f.prepare(reason != "readonly").await;
            if reason == "no-snapshot" {
                f.request(stage()).await;
                f.rejected().await;
                continue;
            }
            f.snapshot().await;
            match reason {
                "readonly" => f.request(stage()).await,
                "wrong-before" => {
                    f.request(json!({"stage":0,"before":"mismatch","after":"new"}))
                        .await
                }
                "outside" => {
                    f.request(json!({"stage":2,"before":"unused","after":"new"}))
                        .await
                }
                "extra" => {
                    f.request(json!({"stage":0,"before":"old","after":"new","path":"private"}))
                        .await
                }
                "repeated" => f.request(json!({"snapshot":true})).await,
                _ => {
                    f.stage().await;
                    match reason {
                        "eof" => {
                            f.output.shutdown().await.unwrap();
                            assert!(f.line().await.is_empty());
                            f.task.await.unwrap().unwrap();
                            assert_eq!(contents(&project), b"old");
                            assert_eq!(fs::read_dir(project).unwrap().count(), 3);
                            continue;
                        }
                        "replaced-root" => {
                            fs::rename(&project, f.temp.path().join("original")).unwrap();
                            fs::create_dir(&project).unwrap();
                            fs::write(project.join("a"), b"old").unwrap();
                        }
                        "link" => {
                            fs::remove_file(project.join("b")).unwrap();
                            symlink(project.join("private"), project.join("b")).unwrap();
                        }
                        "private" => {
                            fs::write(project.join(".credentials.json"), b"fixture-marker")
                                .unwrap();
                        }
                        _ => unreachable!(),
                    }
                    f.request(json!({"publish":true})).await;
                }
            }
            assert!(f.line().await.is_empty(), "{reason}");
            assert!(f.task.await.unwrap().is_err(), "{reason}");
            assert_eq!(contents(&project), b"old", "{reason}");
        }
    }

    #[tokio::test]
    async fn an_ordinary_file_conflict_leaves_other_reviews_on_the_same_source() {
        for at_publish in [false, true] {
            for change in ["modified", "replaced", "deleted"] {
                let mut f = Fixture::new().await;
                let project = f.project();
                let b = project.join("b");
                fs::write(&b, b"first").unwrap();
                f.prepare(true).await;
                f.request(json!({"snapshot":true})).await;
                f.expect(json!({"index":0,"data":STANDARD.encode(b"old"),"executable":false}))
                    .await;
                f.expect(json!({"index":1,"data":STANDARD.encode(b"first"),"executable":true}))
                    .await;
                f.expect(json!({"complete":true})).await;
                let edit = json!({"stage":1,"before":"first","after":"reviewed b"});
                if at_publish {
                    f.request(edit.clone()).await;
                    f.expect(json!({"staged":true})).await;
                }
                match change {
                    "modified" => fs::write(&b, "user edit").unwrap(),
                    "replaced" => {
                        fs::write(project.join("new"), "first").unwrap();
                        fs::rename(project.join("new"), &b).unwrap();
                    }
                    "deleted" => fs::remove_file(&b).unwrap(),
                    _ => unreachable!(),
                }
                f.request(json!({"check":true})).await;
                f.expect(json!({"current":true})).await;
                f.request(if at_publish {
                    json!({"publish":true})
                } else {
                    edit
                })
                .await;
                f.expect(json!({"conflict":1})).await;
                f.stage().await;
                f.request(json!({"publish":true})).await;
                f.expect(json!({"applied":true})).await;
                assert_eq!(contents(&project), b"reviewed\r\n");
                assert_eq!(
                    fs::read_to_string(b).ok().as_deref(),
                    match change {
                        "deleted" => None,
                        "modified" => Some("user edit"),
                        _ => Some("first"),
                    }
                );
                f.output.shutdown().await.unwrap();
                f.task.await.unwrap().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn before_snapshot_an_edit_still_revokes_check_or_transfer() {
        for op in ["check", "snapshot"] {
            let mut f = Fixture::new().await;
            f.prepare(false).await;
            fs::write(f.project().join("b"), "new version").unwrap();
            f.request(json!({(op):true})).await;
            f.rejected().await;
        }
    }

    #[tokio::test]
    async fn initial_manifest_rejects_commands_protected_names_and_malformed_frames() {
        for reason in [
            "argv",
            "image",
            "protected",
            "symlink",
            "extra",
            "mixed",
            "false",
            "long",
        ] {
            let mut f = Fixture::new().await;
            let mut frame = prepare(true);
            match reason {
                "argv" => frame["argv"] = json!(["/bin/sh", "-c", "true"]),
                "image" => frame["image"] = format!("sha256:{}", "0".repeat(64)).into(),
                "protected" => frame["prepare"] = json!(["a", "private"]),
                "symlink" => {
                    symlink(f.project().join("private"), f.project().join("alias")).unwrap();
                    frame["prepare"] = json!(["a", "alias"]);
                }
                "extra" => frame["unregistered"] = json!(true),
                "mixed" => frame["check"] = json!(true),
                "false" => frame = json!({"snapshot":false}),
                "long" => {
                    let bytes = vec![b'x'; MAX_REQUEST_BYTES + 1];
                    f.output.write_all(&bytes).await.unwrap();
                    f.rejected().await;
                    continue;
                }
                _ => unreachable!(),
            }
            f.request(frame).await;
            f.rejected().await;
        }
    }

    #[tokio::test]
    async fn a_controller_disconnect_stops_snapshot_disclosure_before_complete() {
        let mut f = Fixture::new().await;
        fs::write(f.project().join("a"), vec![7_u8; 128 * 1024]).unwrap();
        f.prepare(false).await;
        f.request(json!({"snapshot":true})).await;
        // Leave the controller's read half open and fill the small duplex pipe.
        // A closed controller must cancel the pending file send without waiting
        // for its write timeout or sending the rest of the manifest.
        f.input.read_u8().await.unwrap();
        f.output.shutdown().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), f.task)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        let mut tail = Vec::new();
        f.input.read_to_end(&mut tail).await.unwrap();
        assert!(tail.len() < 128 * 1024);
        assert!(!String::from_utf8(tail).unwrap().contains("complete"));
    }

    #[test]
    fn vm_source_flag_cannot_combine_with_other_workspace_modes() {
        use clap::Parser;
        for opt in ["--socket", "--registered-test", "--writable", "--deny-tool"] {
            let mut args = vec!["ws", "--root", "/example", "--vm-source", opt];
            if opt == "--deny-tool" {
                args.push("Read");
            }
            assert!(super::super::Options::try_parse_from(args).is_err());
        }
        assert!(
            super::super::Options::try_parse_from([
                "ws",
                "--root",
                "/example",
                "--vm-source",
                "--protect-path",
                "/private/fixture"
            ])
            .unwrap()
            .vm_source
        );
    }
}
