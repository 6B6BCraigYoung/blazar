//! An explicitly registered notebook test task. Only the listed current files enter its snapshot.
use std::collections::HashSet;
use std::fmt;
use std::fs::{File, Metadata, Permissions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use blazar_vfs::WorkspaceDir;
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use serde::{Deserialize, Serialize};

pub const MAX_FRAME_BYTES: usize = 65_536;
pub const MAX_FILES: usize = 256;
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TestTask {
    pub image: String,
    pub argv: Vec<String>,
    pub files: Vec<String>,
}

// Keep caller-supplied argument values and private filenames out of incidental debug logs.
impl fmt::Debug for TestTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestTask")
            .field("argv_count", &self.argv.len())
            .field("file_count", &self.files.len())
            .finish_non_exhaustive()
    }
}

fn control(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{00ad}'|'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
}

fn sensitive(part: &str) -> bool {
    let name = part.to_ascii_lowercase();
    name.starts_with(".env")
        || name.starts_with("ssh_host_") && name.contains("_key")
        || name.starts_with("credentials.")
        || name.starts_with("secrets.")
        || name.starts_with(".credentials.")
        || name.starts_with(".secrets.")
        || name.starts_with(".blazar-")
        || name.starts_with("client_secret")
        || name.starts_with("service-account")
        || name.starts_with("service_account")
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "id_xmss"]
            .iter()
            .any(|p| name.starts_with(p))
        || [
            ".key",
            ".pem",
            ".p12",
            ".pfx",
            ".jks",
            ".keystore",
            ".keychain",
            ".keychain-db",
            ".kdbx",
            ".ppk",
            ".p8",
            ".pk8",
            ".pkcs8",
        ]
        .iter()
        .any(|s| name.ends_with(s))
        || matches!(
            name.as_str(),
            ".git"
                | ".ssh"
                | ".aws"
                | ".claude"
                | ".claude.json"
                | ".codex"
                | ".blazar"
                | ".factory"
                | ".gnupg"
                | ".kube"
                | ".docker"
                | ".config"
                | ".local"
                | ".azure"
                | ".terraform"
                | ".bash_history"
                | ".zsh_history"
                | ".python_history"
                | "cookies"
                | "cookies-journal"
                | "login data"
                | "local state"
                | "key4.db"
                | "token.json"
                | "tokens.json"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".git-credentials"
                | ".gitconfig"
                | ".authinfo"
                | ".authinfo.gpg"
                | ".credentials"
                | ".credentials.json"
                | ".secrets"
                | "credentials"
                | "credentials.json"
                | "secrets.json"
                | "auth.json"
                | "authorized_keys"
                | "known_hosts"
                | "hub.session"
                | "hub.token"
                | "proxy.key"
                | "proxy-ca.key"
        )
}

fn exact_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        // Manifest entries are opened by name. Square brackets are literal
        // characters in common source paths such as app/[slug]/page.tsx.
        && !path.contains(['\\', ':', '*', '?'])
        && !path.chars().any(control)
        && path.split('/').count() <= 32
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && part.len() <= 255)
}

pub(super) fn validate_manifest(files: &[String]) -> Result<()> {
    ensure!(
        !files.is_empty() && files.len() <= MAX_FILES,
        "测试任务须列出 1–256 个具体文件"
    );
    let mut normalized = HashSet::new();
    for path in files {
        ensure!(
            exact_relative(path) && !path.split('/').any(sensitive),
            "文件清单包含非规范路径或受保护名称"
        );
        ensure!(
            normalized.insert(path.to_ascii_lowercase()),
            "文件清单含重复路径"
        );
    }
    for path in &normalized {
        for (separator, _) in path.match_indices('/') {
            ensure!(
                !normalized.contains(&path[..separator]),
                "文件清单中有路径同时作为文件和目录"
            );
        }
    }
    Ok(())
}

/// Collect descriptor-backed metadata only. Callers first validate the full task
/// or the standalone manifest, so no command or image is needed at an SSH source.
pub(super) fn collect_versions(
    files: &[String],
    scope: &WorkspaceDir,
    check: &impl Fn() -> Result<()>,
) -> Result<Vec<Metadata>> {
    scope.checked_root()?;
    let mut total = 0;
    let mut versions = Vec::with_capacity(files.len());
    // Complete the manifest authorization before opening any file for its contents.
    for path in files {
        check()?;
        let version = scope
            .scoped_file_metadata(path)
            .context("清单含缺失、受保护或无法核验的文件")?;
        ensure!(version.len() <= MAX_FILE_BYTES, "单个测试文件超过 2 MiB");
        total += version.len();
        ensure!(total <= MAX_TOTAL_BYTES, "测试快照超过 16 MiB");
        versions.push(version);
    }
    Ok(versions)
}

impl TestTask {
    pub fn is_notebook_vm(&self) -> bool {
        self.image.starts_with("vm-sha256:")
    }

    /// Derive a single guest command, preserving the registered image and file manifest.
    pub fn with_shell_command(&self, command: &str) -> Result<Self> {
        ensure!(!command.trim().is_empty(), "请输入本次 Shell 命令");
        let task = Self {
            image: self.image.clone(),
            files: self.files.clone(),
            argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
        };
        task.validate()?;
        Ok(task)
    }

    pub fn validate(&self) -> Result<()> {
        let digest = self
            .image
            .strip_prefix("sha256:")
            .or_else(|| self.image.strip_prefix("vm-sha256:"))
            .context("测试镜像须使用本地完整 sha256 ID")?;
        ensure!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "测试镜像须使用本地完整 sha256 ID"
        );
        ensure!(
            !self.argv.is_empty() && self.argv.len() <= 64,
            "测试命令须提供 1–64 个参数"
        );
        let shell_script =
            matches!(self.argv.as_slice(), [sh, flag, _] if sh == "/bin/sh" && flag == "-c");
        ensure!(
            self.argv.iter().enumerate().all(|(i, arg)| {
                arg.len() <= 4096
                    && !arg.chars().any(|c| {
                        control(c) && !(shell_script && i == 2 && matches!(c, '\n' | '\t'))
                    })
            }) && self.argv.iter().map(String::len).sum::<usize>() <= 16_384,
            "测试参数含控制字符或超出长度限制"
        );
        ensure!(
            self.argv[0].strip_prefix('/').is_some_and(exact_relative)
                && !self.argv[0].contains(['[', ']']),
            "测试程序须使用容器内规范的绝对路径"
        );
        validate_manifest(&self.files)?;
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_FRAME_BYTES / 4 * 3,
            "测试任务超过传输上限"
        );
        Ok(())
    }

    /// Canonical URL-safe base64 of the UTF-8 JSON task; no whitespace or padding.
    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?))
    }

    pub fn decode(frame: &str) -> Result<Self> {
        ensure!(
            !frame.is_empty() && frame.len() <= MAX_FRAME_BYTES,
            "测试任务帧长度无效"
        );
        let body = URL_SAFE_NO_PAD
            .decode(frame)
            .context("测试任务帧编码无效")?;
        let task: Self = serde_json::from_slice(&body).context("测试任务 JSON 无效")?;
        task.validate()?;
        Ok(task)
    }

    pub fn snapshot(&self, scope: &WorkspaceDir) -> Result<tempfile::TempDir> {
        self.snapshot_while(scope, || true)
    }

    pub fn snapshot_while(
        &self,
        scope: &WorkspaceDir,
        active: impl Fn() -> bool,
    ) -> Result<tempfile::TempDir> {
        let check = || -> Result<()> {
            ensure!(active(), "测试任务已取消");
            Ok(())
        };
        let versions = self.snapshot_versions(scope, &check)?;
        self.copy_verified(scope, &versions, &check)
    }

    fn snapshot_versions(
        &self,
        scope: &WorkspaceDir,
        check: &impl Fn() -> Result<()>,
    ) -> Result<Vec<Metadata>> {
        check()?;
        self.validate()?;
        collect_versions(&self.files, scope, check)
    }

    pub(super) fn visit_snapshot(
        &self,
        scope: &WorkspaceDir,
        check: &impl Fn() -> Result<()>,
        visit: impl FnMut(&str, &[u8], bool) -> Result<()>,
    ) -> Result<()> {
        let versions = self.snapshot_versions(scope, check)?;
        self.visit_versions(scope, &versions, check, visit)
    }

    fn visit_versions(
        &self,
        scope: &WorkspaceDir,
        versions: &[Metadata],
        check: &impl Fn() -> Result<()>,
        mut visit: impl FnMut(&str, &[u8], bool) -> Result<()>,
    ) -> Result<()> {
        for (path, version) in self.files.iter().zip(versions) {
            check()?;
            let bytes = scope.read_snapshot_bytes(path, version, MAX_FILE_BYTES)?;
            check()?;
            visit(path, &bytes, version.mode() & 0o111 != 0)?;
        }
        scope.checked_root()?;
        for (path, version) in self.files.iter().zip(versions) {
            check()?;
            ensure!(
                scope.snapshot_version_matches(path, version),
                "工作区文件在创建快照时已变更"
            );
        }
        Ok(())
    }

    fn copy_verified(
        &self,
        scope: &WorkspaceDir,
        versions: &[Metadata],
        check: &impl Fn() -> Result<()>,
    ) -> Result<tempfile::TempDir> {
        check()?;
        let snapshot = tempfile::Builder::new()
            .prefix("blazar-test-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let root = File::from(open(
            snapshot.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?);
        self.visit_versions(scope, versions, check, |name, bytes, executable| {
            write_copy(&root, name, bytes, executable)
        })?;
        let saved = root.metadata()?;
        let named = std::fs::symlink_metadata(snapshot.path())?;
        ensure!(
            named.is_dir() && (named.dev(), named.ino()) == (saved.dev(), saved.ino()),
            "快照目录已变更"
        );
        check()?;
        Ok(snapshot)
    }
}

// The destination is a fresh owner-only directory. Create exclusively going down
// its descriptor at every component, including case/Unicode aliases on macOS.
fn write_copy(root: &File, path: &str, contents: &[u8], executable: bool) -> Result<()> {
    let mut parent = root.try_clone()?;
    let mut parts = path.split('/').peekable();
    while let Some(name) = parts.next() {
        if parts.peek().is_none() {
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut file = File::from(openat(
                &parent,
                name,
                flags,
                Mode::from_bits_truncate(0o600),
            )?);
            file.write_all(contents)?;
            file.set_permissions(Permissions::from_mode(if executable {
                0o700
            } else {
                0o600
            }))?;
            return Ok(());
        }
        match mkdirat(&parent, name, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        parent = File::from(openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
    }
    anyhow::bail!("快照路径无效")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn task(files: &[&str]) -> TestTask {
        TestTask {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: vec!["/usr/bin/test-tool".into(), "unit test".into()],
            files: files.iter().copied().map(String::from).collect(),
        }
    }

    #[test]
    fn manifest_is_exact_secret_averse_and_bounded() {
        for bad in [
            "../app",
            "/etc/hosts",
            "a//b",
            "x/./b",
            "a\\b",
            "C:/credentials",
            "**/*.rs",
            "src/page?.tsx",
            "app/[slug]/.git/config",
            ".git/index",
            "staging/.GIT/config",
            "cfg/.ENV.example",
            "test/.ssh/other",
            "src/credentials.json",
            "cfg/.local/share/containers/db",
            "src/.claude.json",
            "nested/cert.P12",
            "keys/id_rsa.old",
            "server.pem",
            "x/ssh_host_ed25519_key",
            "control\nname",
            "sneaky\u{202e}.rs",
        ] {
            assert!(task(&[bad]).validate().is_err(), "{bad:?}");
        }
        for names in [vec![], vec!["src", "src/main"], vec!["src/a", "SRC/A"]] {
            assert!(task(&names).validate().is_err());
        }
        let mut t = task(&["src/源 文件.rs", ".gitignore"]);
        t.validate().unwrap();
        for image in ["repo:latest", "repo@sha256:123", "sha256:BAD", "--option"] {
            let mut other = t.clone();
            other.image = image.to_owned();
            assert!(other.validate().is_err());
        }
        for exe in ["cargo", "/", "//x", "/bin/../x", "/bin/x\n", "/bin/[ab]"] {
            let mut other = t.clone();
            other.argv[0] = exe.to_owned();
            assert!(other.validate().is_err());
        }
        t.argv.push("very-private-argument".into());
        assert!(!format!("{t:?}").contains("very-private-argument"));
        t.files = (0..MAX_FILES + 1).map(|i| i.to_string()).collect();
        assert!(t.validate().is_err());
        let mut t = task(&["ok"]);
        t.argv = vec!["/x".into(); 65];
        assert!(t.validate().is_err());
    }

    #[test]
    fn temporary_shell_preserves_exact_guest_text_image_and_files() {
        let preset = task(&["project data"]);
        let command = "set -e\n\tcat 'project data'\n";
        let temporary = preset.with_shell_command(command).unwrap();
        assert_eq!(temporary.image, preset.image);
        assert_eq!(temporary.files, preset.files);
        assert_eq!(temporary.argv, ["/bin/sh", "-c", command]);
        assert_eq!(
            TestTask::decode(&temporary.encode().unwrap()).unwrap(),
            temporary
        );
        assert_eq!(preset.argv, ["/usr/bin/test-tool", "unit test"]);
        for invalid in [
            " \t\n",
            "echo a\rhidden",
            "x\0",
            "ls\u{202e}",
            "x\u{7f}",
            &"é".repeat(2049),
        ] {
            assert!(preset.with_shell_command(invalid).is_err());
        }
        for argv in [
            vec!["/usr/bin/test-tool", "a\nb"],
            vec!["/bin/sh", "-c", "a\nb", "extra"],
        ] {
            let mut ordinary = preset.clone();
            ordinary.argv = argv.into_iter().map(String::from).collect();
            assert!(ordinary.validate().is_err());
        }
    }

    #[test]
    fn single_frame_round_trips_and_refuses_malformed_or_over_limit_data() {
        let t = task(&["src/test file.rs"]);
        let encoded = t.encode().unwrap();
        assert_eq!(TestTask::decode(&encoded).unwrap(), t);
        for frame in [
            "",
            "=",
            "a\nb",
            "***",
            &format!("{encoded}="),
            &"A".repeat(MAX_FRAME_BYTES + 1),
        ] {
            assert!(TestTask::decode(frame).is_err());
        }
        let mut json = serde_json::to_value(&t).unwrap();
        json["cwd"] = serde_json::json!("/");
        assert!(
            TestTask::decode(&URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json).unwrap())).is_err()
        );
        assert!(TestTask::decode(&URL_SAFE_NO_PAD.encode([0xff, 0xfe])).is_err());
        let mut t = task(&["ok"]);
        t.files = (0..256)
            .map(|i| format!("{}-{i}", "q".repeat(220)))
            .collect();
        assert!(t.validate().is_err() && t.encode().is_err());
    }

    #[test]
    fn snapshot_contains_only_current_requested_files_and_owner_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("work");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/file"), "current edit\n").unwrap();
        fs::write(root.join("run"), [0xff, 0, 2]).unwrap();
        fs::set_permissions(root.join("run"), Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("unselected"), "omit this fixture").unwrap();
        fs::write(root.join(".env.test"), "also omitted").unwrap();
        let scope = WorkspaceDir::open_scoped(&root, &[]).unwrap();
        let snap = task(&["src/file", "run"]).snapshot(&scope).unwrap();
        assert_eq!(fs::read(snap.path().join("run")).unwrap(), [0xff, 0, 2]);
        assert!(
            !snap.path().join("unselected").exists() && !snap.path().join(".env.test").exists()
        );
        assert_eq!(fs::metadata(snap.path()).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(snap.path().join("src")).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(snap.path().join("src/file")).unwrap().mode() & 0o777,
            0o600
        );
        let out = fs::metadata(snap.path().join("run")).unwrap();
        assert_eq!(out.mode() & 0o777, 0o700);
        assert_eq!(out.nlink(), 1);
        assert_ne!((out.dev(), out.ino()), {
            let m = fs::metadata(root.join("run")).unwrap();
            (m.dev(), m.ino())
        });
        fs::write(root.join("src/file"), "later change").unwrap();
        assert_eq!(
            fs::read_to_string(snap.path().join("src/file")).unwrap(),
            "current edit\n"
        );
        let tmp_grant = WorkspaceDir::open_scoped(std::path::Path::new("/tmp"), &[]).unwrap();
        assert!(!tmp_grant.permits_git_file(&format!(
            "{}/run",
            snap.path().file_name().unwrap().to_str().unwrap()
        )));
        assert!(WorkspaceDir::open_scoped(snap.path(), &[]).is_err());
    }

    #[test]
    fn dynamic_protection_symlinks_hardlinks_and_rename_windows_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("work");
        fs::create_dir_all(root.join("private-profile")).unwrap();
        fs::write(root.join("private-profile/dummy"), "test").unwrap();
        fs::write(root.join("plain"), "a").unwrap();
        let scope = WorkspaceDir::open_scoped(&root, &[root.join("private-profile")]).unwrap();
        symlink(root.join("private-profile"), root.join("dirlink")).unwrap();
        symlink(root.join("plain"), root.join("filelink")).unwrap();
        fs::hard_link(root.join("private-profile/dummy"), root.join("alias")).unwrap();
        for name in [
            "private-profile/dummy",
            "dirlink/dummy",
            "filelink",
            "alias",
            "missing",
        ] {
            assert!(task(&[name]).snapshot(&scope).is_err(), "{name}");
        }
        let version = scope.scoped_file_metadata("plain").unwrap();
        fs::rename(root.join("plain"), root.join("old")).unwrap();
        fs::write(root.join("plain"), "b").unwrap();
        assert!(
            task(&["plain"])
                .copy_verified(&scope, &[version], &|| Ok(()))
                .is_err()
        );
        let version = scope.scoped_file_metadata("plain").unwrap();
        fs::rename(&root, base.join("moved")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("plain"), "c").unwrap();
        assert!(
            task(&["plain"])
                .copy_verified(&scope, &[version], &|| Ok(()))
                .is_err()
        );
        let unscoped = WorkspaceDir::open(&root).unwrap();
        assert!(task(&["plain"]).snapshot(&unscoped).is_err());
    }

    #[test]
    fn dropping_the_source_lease_stops_preflight_copy_and_release() {
        use std::cell::Cell;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("a"), "first").unwrap();
        fs::write(root.join("b"), "second").unwrap();
        let scope = WorkspaceDir::open_scoped(&root, &[]).unwrap();
        let task = task(&["a", "b"]);
        let steps = Cell::new(0);
        let _snapshot = task
            .snapshot_while(&scope, || {
                steps.set(steps.get() + 1);
                true
            })
            .unwrap();
        for stop in 1..=steps.get() {
            let calls = Cell::new(0);
            assert!(
                task.snapshot_while(&scope, || {
                    calls.set(calls.get() + 1);
                    calls.get() < stop
                })
                .is_err()
            );
            assert_eq!(calls.get(), stop);
        }
    }

    #[test]
    fn per_file_and_aggregate_size_are_checked_before_copying() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let scope = WorkspaceDir::open_scoped(&root, &[]).unwrap();
        let oversized = File::create(root.join("oversized")).unwrap();
        oversized.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert!(task(&["oversized"]).snapshot(&scope).is_err());
        let mut t = task(&["unused"]);
        t.files.clear();
        for i in 0..9 {
            let name = format!("chunk-{i}");
            File::create(root.join(&name))
                .unwrap()
                .set_len(MAX_FILE_BYTES)
                .unwrap();
            t.files.push(name);
        }
        assert!(t.snapshot(&scope).is_err());
    }
}
