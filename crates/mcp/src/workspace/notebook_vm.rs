//! One notebook-approved test in an ephemeral, offline Apple Virtualization guest.
mod archive;
mod changes;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod live_tests;
pub mod store;

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use blazar_vfs::WorkspaceDir;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::test_task::TestTask;

/// One verified SSH source file in the registered manifest. The notebook keeps these
/// bytes in memory until it writes the protected, per-run guest archive.
pub struct SnapshotFile {
    pub path: String,
    pub bytes: Vec<u8>,
    pub executable: bool,
}

enum Input {
    Local(Arc<WorkspaceDir>),
    Snapshot(Vec<SnapshotFile>),
}

impl Input {
    fn visit(
        &self,
        task: &TestTask,
        check: &impl Fn() -> Result<()>,
        mut visit: impl FnMut(&str, &[u8], bool) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Local(dir) => task.visit_snapshot(dir, check, visit),
            Self::Snapshot(files) => {
                use super::test_task::{MAX_FILE_BYTES, MAX_TOTAL_BYTES};
                task.validate()?;
                ensure!(files.len() == task.files.len(), "来源快照与登记清单不一致");
                let mut total = 0;
                for (file, path) in files.iter().zip(&task.files) {
                    check()?;
                    let size = file.bytes.len() as u64;
                    total += size;
                    ensure!(
                        file.path == *path && size <= MAX_FILE_BYTES && total <= MAX_TOTAL_BYTES,
                        "来源快照超限或与登记清单不一致"
                    );
                }
                for file in files {
                    check()?;
                    visit(&file.path, &file.bytes, file.executable)?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
pub struct Tools {
    helper: PathBuf,
    init: PathBuf,
    bundle: Option<PathBuf>,
}

pub(super) fn running_bundle() -> Option<PathBuf> {
    bundle_containing(&std::env::current_exe().ok()?)
}

fn bundle_containing(exe: &Path) -> Option<PathBuf> {
    if !exe.ends_with("Contents/MacOS/blazar-desktop") {
        return None;
    }
    let bundle = exe.ancestors().nth(3)?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

impl Tools {
    /// Only the helper and guest init embedded in the running notebook app may execute.
    pub fn discover() -> Option<Self> {
        Self::for_executable(&std::env::current_exe().ok()?)
    }

    fn for_executable(exe: &Path) -> Option<Self> {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return None;
        }
        let bundle = bundle_containing(exe)?;
        let engine = bundle.join("Contents/Resources/engine");
        let user = rustix::process::geteuid().as_raw();
        let trusted = |meta: &fs::Metadata| {
            (meta.uid() == 0 || meta.uid() == user) && meta.mode() & 0o022 == 0
        };
        for directory in engine.ancestors() {
            let meta = fs::symlink_metadata(directory).ok()?;
            if !meta.is_dir() || !trusted(&meta) {
                return None;
            }
            if directory == bundle {
                break;
            }
        }
        let tools = Self {
            helper: engine.join("blazar-test-vm"),
            init: engine.join("blazar-test-init"),
            bundle: Some(bundle),
        };
        for (path, executable) in [(&tools.helper, true), (&tools.init, false)] {
            let meta = fs::symlink_metadata(path).ok()?;
            if !meta.is_file()
                || !trusted(&meta)
                || meta.mode() & 0o6000 != 0
                || executable && meta.mode() & 0o111 == 0
                || fs::canonicalize(path).ok()? != *path
            {
                return None;
            }
        }
        Some(tools)
    }

    pub async fn prepare(
        self,
        registry: PathBuf,
        profile: TestTask,
        root: PathBuf,
        protected: Vec<PathBuf>,
    ) -> Result<Prepared> {
        let dir = Arc::new(super::scoped_dir(&root, &protected)?);
        self.prepare_scoped(registry, profile, dir).await
    }

    /// The notebook retains this exact directory from review through snapshot and boot.
    pub async fn prepare_scoped(
        self,
        registry: PathBuf,
        profile: TestTask,
        dir: Arc<WorkspaceDir>,
    ) -> Result<Prepared> {
        self.prepare_mode(registry, profile, Input::Local(dir), false)
            .await
    }

    /// Capture changes to registered text files for one explicitly reviewed shell command.
    pub async fn prepare_scoped_review(
        self,
        registry: PathBuf,
        profile: TestTask,
        dir: Arc<WorkspaceDir>,
    ) -> Result<Prepared> {
        self.prepare_mode(registry, profile, Input::Local(dir), true)
            .await
    }

    pub async fn prepare_snapshot(
        self,
        registry: PathBuf,
        profile: TestTask,
        files: Vec<SnapshotFile>,
        review: bool,
    ) -> Result<Prepared> {
        self.prepare_mode(registry, profile, Input::Snapshot(files), review)
            .await
    }

    async fn prepare_mode(
        self,
        registry: PathBuf,
        profile: TestTask,
        input: Input,
        review: bool,
    ) -> Result<Prepared> {
        ensure!(profile.is_notebook_vm(), "需要已登记的笔记本虚拟机环境");
        ensure!(
            !review
                || matches!(profile.argv.as_slice(), [sh, flag, _] if sh == "/bin/sh" && flag == "-c"),
            "仅本次 Shell 命令可请求改动预览"
        );
        if let Some(bundle) = &self.bundle {
            let verified = tokio::process::Command::new("/usr/bin/codesign")
                .args(["--verify", "--deep", "--strict"])
                .arg(bundle)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await?;
            ensure!(verified.success(), "Blazar 应用签名或内嵌测试资源校验失败");
        }
        struct Active(Arc<AtomicBool>);
        impl Drop for Active {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let guard = Active(Arc::new(AtomicBool::new(true)));
        let running = guard.0.clone();
        tokio::task::spawn_blocking(move || {
            let active = || running.load(Ordering::Acquire);
            profile.validate()?;
            let stage = tempfile::Builder::new()
                .prefix("blazar-vm-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")?;
            let canonical = fs::canonicalize(stage.path())?;
            store::stage(&registry, &profile.image, &canonical, active)?;
            let mut random = [0u8; 16];
            File::open("/dev/urandom")?.read_exact(&mut random)?;
            let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let mut originals = review.then(changes::Originals::default);
            archive::append(
                &canonical.join("initramfs"),
                &self.init,
                &input,
                &profile,
                &nonce,
                originals.as_mut(),
                active,
            )?;
            ensure!(active(), "测试任务已取消");
            Ok(Prepared {
                dir: match input {
                    Input::Local(dir) => Some(dir),
                    Input::Snapshot(_) => None,
                },
                profile,
                stage,
                canonical,
                nonce,
                originals,
                helper: self.helper,
            })
        })
        .await?
    }
}

pub struct Prepared {
    dir: Option<Arc<WorkspaceDir>>,
    profile: TestTask,
    stage: tempfile::TempDir,
    canonical: PathBuf,
    nonce: String,
    originals: Option<changes::Originals>,
    helper: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    exit_code: i32,
    stdout: String,
    stderr: String,
    truncated: bool,
}

fn report(bytes: &[u8], nonce: &str) -> Result<Value> {
    const PREFIX: &[u8] = b"BLAZAR-TEST-RESULT ";
    let mut reports = bytes
        .split(|b| *b == b'\n')
        .filter_map(|s| s.strip_prefix(PREFIX));
    let record = reports.next().context("虚拟机没有返回测试结果")?;
    ensure!(reports.next().is_none(), "虚拟机返回了多份测试结果");
    let record = record.strip_suffix(b"\r").unwrap_or(record);
    let body = record
        .strip_prefix(nonce.as_bytes())
        .and_then(|s| s.strip_prefix(b" "))
        .context("虚拟机返回的测试标识不符")?;
    let decoded = STANDARD.decode(body).context("虚拟机测试结果编码无效")?;
    ensure!(
        decoded.len() < super::registered_test::MAX_RESULT_BYTES,
        "虚拟机测试报告过大"
    );
    let result: Report = serde_json::from_slice(&decoded).context("虚拟机测试报告格式无效")?;
    ensure!(
        (0..=255).contains(&result.exit_code)
            && result.stdout.len() <= 24576
            && result.stderr.len() <= 24576,
        "虚拟机测试结果超出范围"
    );
    Ok(serde_json::to_value(result)?)
}

impl Prepared {
    pub async fn run(self) -> Result<Value> {
        if let Some(dir) = &self.dir {
            dir.checked_root()?;
            ensure!(
                self.profile
                    .files
                    .iter()
                    .all(|path| dir.scoped_file_metadata(path).is_some()),
                "测试文件授权已变化"
            );
        }
        let mut child = tokio::process::Command::new(&self.helper)
            .args([
                "--kernel".as_ref(),
                self.canonical.join("kernel").as_os_str(),
                "--initramfs".as_ref(),
                self.canonical.join("initramfs").as_os_str(),
            ])
            .env_clear()
            .current_dir(&self.stage)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("无法启动本机虚拟机助手")?;
        // Keep the control pipe open until the VM exits. Dropping the owner closes it;
        // the helper also watches parent death and has its own wall-clock deadline.
        let _lease = child.stdin.take().context("虚拟机控制通道不可用")?;
        let output = child.stdout.take().context("虚拟机结果通道不可用")?;
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(120), async {
            output.take(512 * 1024 + 1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() <= 512 * 1024, "虚拟机串口输出过大");
            ensure!(
                child.wait().await?.success(),
                "笔记本虚拟机未正常完成，请核对已登记的内核和工具环境"
            );
            let mut result = report(&bytes, &self.nonce)?;
            changes::add_to_report(&bytes, &self.nonce, self.originals.as_ref(), &mut result)?;
            Ok(result)
        })
        .await
        .context("笔记本虚拟机测试超时")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_snapshot_must_match_the_complete_ordered_manifest_before_packing() {
        let task = TestTask {
            image: format!("vm-sha256:{}", "1".repeat(64)),
            argv: vec!["/bin/true".into()],
            files: vec!["input".into(), "bin/test".into()],
        };
        let file = |name: &str, size: usize| SnapshotFile {
            path: name.into(),
            bytes: vec![42; size],
            executable: name == "bin/test",
        };
        for invalid in [
            vec![file("input", 0)],
            vec![file("input", 1), file("other", 2)],
            vec![file("bin/test", 2), file("input", 1)],
            vec![
                file("input", 1),
                file(
                    "bin/test",
                    super::super::test_task::MAX_FILE_BYTES as usize + 1,
                ),
            ],
        ] {
            let mut count = 0;
            assert!(
                Input::Snapshot(invalid)
                    .visit(&task, &|| Ok(()), |_, _, _| {
                        count += 1;
                        Ok(())
                    })
                    .is_err()
            );
            assert_eq!(count, 0);
        }
        let mut seen = Vec::new();
        Input::Snapshot(vec![file("input", 0), file("bin/test", 2)])
            .visit(&task, &|| Ok(()), |p, b, x| {
                seen.push((p.to_owned(), b.len(), x));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            seen,
            vec![("input".into(), 0, false), ("bin/test".into(), 2, true)]
        );
    }

    #[test]
    fn serial_result_requires_the_current_job_and_bounded_output() {
        let result =
            serde_json::json!({"exit_code":7,"stdout":"ok","stderr":"", "truncated":false});
        let frame = |nonce: &str, json: &Value| {
            format!(
                "BLAZAR-TEST-RESULT {nonce} {}\r\n",
                STANDARD.encode(serde_json::to_vec(json).unwrap())
            )
        };
        let good = frame("job", &result);
        assert_eq!(
            report(format!("boot log\n{good}").as_bytes(), "job").unwrap(),
            result
        );
        assert!(report(good.as_bytes(), "stale").is_err());
        assert!(report(format!("{good}{good}").as_bytes(), "job").is_err());
        let mut excessive = result;
        excessive["stdout"] = "x".repeat(24577).into();
        assert!(report(frame("job", &excessive).as_bytes(), "job").is_err());
    }

    /// Real hypervisor acceptance with explicitly supplied, synthetic test assets. The
    /// normal suite needs no VM entitlement, network, user profile or external image.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    #[ignore = "requires dedicated test kernel, base cpio and signed Apple Virtualization helper"]
    async fn registered_offline_vm_runs_the_current_local_project() -> Result<()> {
        let fixture = |key| -> Result<PathBuf> {
            Ok(PathBuf::from(
                std::env::var_os(key).with_context(|| format!("missing {key}"))?,
            ))
        };
        let tools = match std::env::var_os("BLAZAR_TEST_VM_APP") {
            Some(exe) => Tools::for_executable(&fs::canonicalize(exe)?)
                .context("packaged notebook VM resources are missing or untrusted")?,
            None => Tools {
                helper: fixture("BLAZAR_TEST_VM_HELPER")?,
                init: fixture("BLAZAR_TEST_VM_INIT")?,
                bundle: None,
            },
        };
        let base = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let root = base.path().canonicalize()?;
        let registry = root.join("registry");
        let environment = store::import(
            &registry,
            &fixture("BLAZAR_TEST_VM_KERNEL")?,
            &fixture("BLAZAR_TEST_VM_BASE")?,
            "temporary offline test tools",
        )?;
        let project = root.join("project");
        fs::create_dir(&project)?;
        fs::write(project.join("current.txt"), "uncommitted")?;
        fs::write(project.join("unlisted.txt"), "not in snapshot")?;
        fs::write(project.join(".env"), "unlisted synthetic value")?;
        fs::write(
            project.join("test.sh"),
            concat!(
                "#!/bin/sh\nset -eu\n",
                "test \"$1\" = 'two words'\ntest -z \"$2\"\ntest \"$#\" = 2\n",
                "test \"$(id -u)\" = 65534\ntest \"$(cat current.txt)\" = uncommitted\n",
                "test ! -e unlisted.txt\ntest ! -e .env\ntest ! -r /blazar-input/task.json\n",
                "test -z \"${CLAUDE_CODE_OAUTH_TOKEN:-}\"\ntest -z \"${SSH_AUTH_SOCK:-}\"\n",
                "printf 'private result' > run.txt\ncat run.txt\nprintf 'expected failure' >&2\nexit 7\n"
            ),
        )?;
        fs::set_permissions(project.join("test.sh"), fs::Permissions::from_mode(0o700))?;
        let task = TestTask {
            image: environment.image,
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "exec ./test.sh \"$@\"".into(),
                "test".into(),
                "two words".into(),
                String::new(),
            ],
            files: vec!["current.txt".into(), "test.sh".into()],
        };
        let job = tools
            .prepare(registry, task, project.clone(), vec![])
            .await?;
        let result = job.run().await?;
        assert_eq!(
            result,
            serde_json::json!({"exit_code":7,"stdout":"private result","stderr":"expected failure","truncated":false})
        );
        assert!(!project.join("run.txt").exists());
        Ok(())
    }
}
