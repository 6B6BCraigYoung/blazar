//! Local profile registry for immutable, offline ARM64 test environments.
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{AtFlags, Dir, Mode, OFlags, mkdirat, openat, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub image: String,
    pub label: String,
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const PRIVATE_DIR: Mode = Mode::RWXU;
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const PREFIX: &str = "vm-sha256:";
const NAMES: [&str; 2] = ["kernel", "initramfs"];
const LIMITS: [u64; 2] = [160 << 20, 512 << 20];
const MINIMUMS: [u64; 2] = [64, 110];

fn valid_id(id: &str) -> bool {
    id.strip_prefix(PREFIX).is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn validate_label(label: &str) -> Result<()> {
    let unsafe_text = |c: char| {
        c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    ensure!(
        !label.is_empty()
            && label == label.trim()
            && label.len() <= 256
            && label.chars().count() <= 80
            && !label.chars().any(unsafe_text),
        "环境名称需要 1–80 个可见字符，首尾不能留空格"
    );
    Ok(())
}

// Resolve each component from its parent FD. /tmp and /var are system aliases
// on macOS, so start directly at their known target instead of following links.
fn directory(path: &Path, create: bool) -> io::Result<File> {
    #[cfg(target_os = "macos")]
    let expanded = [("/tmp", "/private/tmp"), ("/var", "/private/var")]
        .into_iter()
        .find_map(|(alias, target)| {
            path.strip_prefix(alias)
                .ok()
                .map(|p| Path::new(target).join(p))
        });
    #[cfg(target_os = "macos")]
    let path = expanded.as_deref().unwrap_or(path);
    let mut dir = File::from(rustix::fs::open(
        if path.is_absolute() { "/" } else { "." },
        DIRECTORY,
        Mode::empty(),
    )?);
    for part in path.components() {
        let name = match part {
            Component::Normal(name) => name,
            Component::ParentDir => std::ffi::OsStr::new(".."),
            Component::CurDir | Component::RootDir => continue,
            _ => return Err(io::Error::other("目录路径无效")),
        };
        let open = || openat(&dir, name, DIRECTORY, Mode::empty());
        let fd = match open() {
            Err(rustix::io::Errno::NOENT) if create => {
                match mkdirat(&dir, name, PRIVATE_DIR) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(err) => return Err(err.into()),
                }
                open()?
            }
            other => other?,
        };
        dir = File::from(fd);
    }
    Ok(dir)
}

fn private_dir(dir: &File) -> Result<()> {
    let stat = dir.metadata()?;
    ensure!(
        stat.is_dir()
            && stat.uid() == rustix::process::geteuid().as_raw()
            && stat.mode() & 0o777 == 0o700,
        "VM 环境目录必须属于当前用户且权限为 0700"
    );
    Ok(())
}

fn regular_at(dir: &File, name: &std::ffi::OsStr, stored: bool) -> Result<File> {
    let before = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        rustix::fs::FileType::from_raw_mode(before.st_mode) == rustix::fs::FileType::RegularFile,
        "VM 环境只接受普通文件"
    );
    let file = File::from(openat(dir, name, READ, Mode::empty())?);
    let stat = file.metadata()?;
    ensure!(
        stat.dev() == before.st_dev as u64 && stat.ino() == before.st_ino as u64,
        "打开时 VM 环境文件已被替换"
    );
    ensure!(
        stat.is_file() && stat.nlink() == 1,
        "VM 环境只接受无硬链接的普通文件"
    );
    if stored {
        ensure!(
            stat.uid() == rustix::process::geteuid().as_raw() && stat.mode() & 0o777 == 0o600,
            "VM 环境文件需要当前用户的 0600 权限"
        );
    }
    Ok(file)
}

fn input(path: &Path) -> Result<File> {
    let parent = directory(path.parent().context("缺少文件父目录")?, false)?;
    regular_at(&parent, path.file_name().context("缺少文件名")?, false)
}

fn copy_artifact(
    mut source: File,
    mut out: Option<File>,
    index: usize,
    active: &impl Fn() -> bool,
) -> Result<[u8; 32]> {
    let stat = source.metadata()?;
    let size = stat.len();
    let header_len = if index == 0 { 64 } else { 6 };
    ensure!(
        (MINIMUMS[index]..=LIMITS[index]).contains(&size),
        "{} 大小超出范围",
        NAMES[index]
    );
    let mut buffer = [0; 65536];
    let mut hash = Sha256::new();
    let mut copied = 0;
    while copied < size {
        ensure!(active(), "测试已取消");
        let len = (size - copied).min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..len])?;
        if copied == 0 {
            let header = &buffer[..header_len];
            ensure!(
                if index == 0 {
                    &header[56..60] == b"ARM\x64"
                } else {
                    header == b"070701"
                },
                "{} 格式不符，需要未压缩的 arm64 Linux Image 和原始 newc initramfs",
                NAMES[index]
            );
        }
        hash.update(&buffer[..len]);
        if let Some(file) = &mut out {
            file.write_all(&buffer[..len])?;
        }
        copied += len as u64;
    }
    let after = source.metadata()?;
    ensure!(
        source.read(&mut buffer[..1])? == 0
            && after.nlink() == 1
            && after.len() == size
            && (after.ctime(), after.ctime_nsec()) == (stat.ctime(), stat.ctime_nsec()),
        "读取时 VM 环境文件已更改"
    );
    ensure!(active(), "测试已取消");
    if let Some(file) = out {
        file.sync_all()?;
    }
    Ok(hash.finalize().into())
}

fn image_id(digests: [[u8; 32]; 2]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"blazar.notebook-vm.v1\0kernel\0");
    hash.update(digests[0]);
    hash.update(b"\0initramfs\0");
    hash.update(digests[1]);
    format!("{PREFIX}{:x}", hash.finalize())
}

// Remove only files we successfully created in this pinned directory.
struct Created<'a> {
    dir: &'a File,
    names: Vec<&'static str>,
}
impl Created<'_> {
    fn file(&mut self, name: &'static str) -> Result<File> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = File::from(openat(self.dir, name, flags, PRIVATE_FILE)?);
        self.names.push(name);
        rustix::fs::fchmod(&file, PRIVATE_FILE)?;
        Ok(file)
    }
}
impl Drop for Created<'_> {
    fn drop(&mut self) {
        for name in self.names.drain(..) {
            let _ = unlinkat(self.dir, name, AtFlags::empty());
        }
    }
}

struct Incoming<'a> {
    root: &'a File,
    name: String,
    dir: File,
}
impl<'a> Incoming<'a> {
    fn new(root: &'a File) -> Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        for _ in 0..1024 {
            let name = format!(
                ".import-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            );
            match mkdirat(root, name.as_str(), PRIVATE_DIR) {
                Ok(()) => {
                    let dir = File::from(openat(root, name.as_str(), DIRECTORY, Mode::empty())?);
                    private_dir(&dir)?;
                    return Ok(Self { root, name, dir });
                }
                Err(rustix::io::Errno::EXIST) => continue,
                Err(err) => return Err(err.into()),
            }
        }
        bail!("VM 入库临时目录繁忙")
    }
}
impl Drop for Incoming<'_> {
    fn drop(&mut self) {
        let _ = unlinkat(self.root, self.name.as_str(), AtFlags::REMOVEDIR);
    }
}

fn entry(root: &File, image: &str) -> Result<File> {
    ensure!(valid_id(image), "VM 环境 ID 无效");
    let dir = File::from(openat(root, image, DIRECTORY, Mode::empty())?);
    private_dir(&dir)?;
    Ok(dir)
}

fn label(dir: &File) -> Result<String> {
    let mut value = String::new();
    regular_at(dir, "label".as_ref(), true)?
        .take(257)
        .read_to_string(&mut value)?;
    validate_label(&value)?;
    Ok(value)
}

fn verify(
    dir: &File,
    image: &str,
    mut destination: Option<&mut Created<'_>>,
    active: &impl Fn() -> bool,
) -> Result<()> {
    let mut digests = [[0; 32]; 2];
    for (i, name) in NAMES.into_iter().enumerate() {
        ensure!(active(), "测试已取消");
        let source = regular_at(dir, name.as_ref(), true)?;
        let out = destination.as_mut().map(|d| d.file(name)).transpose()?;
        digests[i] = copy_artifact(source, out, i, active)?;
    }
    ensure!(image_id(digests) == image, "VM 环境内容与已登记 ID 不符");
    Ok(())
}

/// Import offline. An existing identical environment retains its original label.
pub fn import(
    root: &Path,
    kernel: &Path,
    initramfs: &Path,
    requested_label: &str,
) -> Result<Environment> {
    validate_label(requested_label)?;
    let inputs = [input(kernel)?, input(initramfs)?];
    let root = directory(root, true)?;
    private_dir(&root)?;
    let tmp = Incoming::new(&root)?;
    let mut created = Created {
        dir: &tmp.dir,
        names: Vec::new(),
    };
    let mut digests = [[0; 32]; 2];
    for (i, source) in inputs.into_iter().enumerate() {
        digests[i] = copy_artifact(source, Some(created.file(NAMES[i])?), i, &|| true)?;
    }
    let mut base = regular_at(&tmp.dir, "initramfs".as_ref(), true)?;
    super::archive::validate_base(&mut base, &|| true)?;
    let image = image_id(digests);
    let mut file = created.file("label")?;
    file.write_all(requested_label.as_bytes())?;
    file.sync_all()?;
    tmp.dir.sync_all()?;

    // Both contenders publish nonempty directories. POSIX rename cannot replace
    // an existing nonempty directory; a concurrent import must verify the winner.
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    let published = rustix::fs::renameat_with(
        &root,
        tmp.name.as_str(),
        &root,
        image.as_str(),
        rustix::fs::RenameFlags::NOREPLACE,
    );
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    let published = rustix::fs::renameat(&root, tmp.name.as_str(), &root, image.as_str());
    match published {
        Ok(()) => {
            created.names.clear();
            root.sync_all()?;
            Ok(Environment {
                image,
                label: requested_label.into(),
            })
        }
        Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY) => {
            let dir = entry(&root, &image)?;
            verify(&dir, &image, None, &|| true)?;
            Ok(Environment {
                image,
                label: label(&dir)?,
            })
        }
        Err(err) => Err(err.into()),
    }
}

/// Listing reads only bounded metadata. Each stage independently verifies all bytes.
pub fn list(root: &Path) -> Result<Vec<Environment>> {
    let root = match directory(root, false) {
        Ok(root) => root,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    private_dir(&root)?;
    let mut environments = Vec::new();
    for (count, item) in Dir::read_from(&root)?.enumerate() {
        ensure!(count < 8192, "VM 登记目录条目过多");
        let item = item?;
        let Ok(image) = item.file_name().to_str() else {
            continue;
        };
        if !valid_id(image) {
            continue;
        }
        ensure!(environments.len() < 1024, "已登记 VM 环境过多");
        let inspect = || -> Result<Environment> {
            let dir = entry(&root, image)?;
            for (i, name) in NAMES.into_iter().enumerate() {
                let file = regular_at(&dir, name.as_ref(), true)?;
                ensure!(
                    (MINIMUMS[i]..=LIMITS[i]).contains(&file.metadata()?.len()),
                    "VM 环境大小无效"
                );
            }
            Ok(Environment {
                image: image.into(),
                label: label(&dir)?,
            })
        };
        if let Ok(environment) = inspect() {
            environments.push(environment);
        }
    }
    environments.sort_by(|a, b| (&a.label, &a.image).cmp(&(&b.label, &b.image)));
    Ok(environments)
}

/// Stage fresh verified copies. Failure and cancellation remove partially created files.
pub fn stage(
    root: &Path,
    image: &str,
    destination: &Path,
    active: impl Fn() -> bool,
) -> Result<()> {
    ensure!(active(), "测试已取消");
    let root = directory(root, false)?;
    private_dir(&root)?;
    let dir = entry(&root, image)?;
    let dest = directory(destination, false)?;
    private_dir(&dest)?;
    let mut created = Created {
        dir: &dest,
        names: Vec::new(),
    };
    verify(&dir, image, Some(&mut created), &active)?;
    ensure!(active(), "测试已取消");
    created.names.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    fn newc(name: &str) -> Vec<u8> {
        let mut archive = Vec::new();
        for path in [name, "TRAILER!!!"] {
            let header = [1, 0o040755, 0, 0, 1, 0, 0, 0, 0, 0, 0, path.len() + 1, 0];
            archive.extend_from_slice(b"070701");
            for value in header {
                archive.extend(format!("{value:08x}").bytes());
            }
            archive.extend_from_slice(path.as_bytes());
            archive.push(0);
            archive.resize(archive.len().next_multiple_of(4), 0);
        }
        archive
    }

    struct Fixture {
        tmp: tempfile::TempDir,
        kernel: PathBuf,
        initrd: PathBuf,
        root: PathBuf,
        dest: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path();
            let kernel = base.join("user-kernel");
            let mut bytes = vec![17; 200_000];
            bytes[56..60].copy_from_slice(b"ARM\x64");
            fs::write(&kernel, bytes).unwrap();
            let initrd = base.join("user-initramfs");
            fs::write(&initrd, newc("bin")).unwrap();
            let root = base.join("profile/workspace-test-vms");
            let dest = base.join("stage");
            fs::create_dir(&dest).unwrap();
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                tmp,
                kernel,
                initrd,
                root,
                dest,
            }
        }
        fn import(&self, label: &str) -> Result<Environment> {
            import(&self.root, &self.kernel, &self.initrd, label)
        }
    }

    #[test]
    fn content_id_stages_exact_copies_and_duplicate_import_retains_the_original_label() {
        let f = Fixture::new();
        assert!(list(&f.root).unwrap().is_empty());
        assert!(!f.root.exists());
        let bytes = fs::read(&f.kernel).unwrap();
        let env = f.import("开发 Linux").unwrap();
        assert!(valid_id(&env.image));
        assert_eq!(f.import("Second name").unwrap(), env);
        assert_eq!(list(&f.root).unwrap(), vec![env.clone()]);
        stage(&f.root, &env.image, &f.dest, || true).unwrap();
        for (name, original) in NAMES.into_iter().zip([&f.kernel, &f.initrd]) {
            let output = f.dest.join(name);
            assert_eq!(fs::read(&output).unwrap(), fs::read(original).unwrap());
            assert_ne!(
                fs::metadata(&output).unwrap().ino(),
                fs::metadata(original).unwrap().ino()
            );
            assert_eq!(fs::metadata(&output).unwrap().mode() & 0o777, 0o600);
        }
        let mut edited = bytes;
        edited[77] ^= 1;
        fs::write(&f.kernel, &edited).unwrap();
        assert_ne!(f.import("Other image").unwrap().image, env.image);
        assert_ne!(fs::read(f.dest.join("kernel")).unwrap(), edited);
        assert_eq!(fs::read(&f.kernel).unwrap(), edited);
    }

    #[test]
    fn tampering_and_cancellation_leave_no_partially_staged_files() {
        let f = Fixture::new();
        let env = f.import("Linux").unwrap();
        let counter = std::cell::Cell::new(0);
        assert!(
            stage(&f.root, &env.image, &f.dest, || {
                counter.set(counter.get() + 1);
                counter.get() < 5
            })
            .is_err()
        );
        assert_eq!(f.dest.read_dir().unwrap().count(), 0);
        let stored = f.root.join(&env.image).join("initramfs");
        let mut changed = fs::read(&stored).unwrap();
        changed[89] ^= 1;
        fs::write(&stored, changed).unwrap();
        assert!(stage(&f.root, &env.image, &f.dest, || true).is_err());
        assert!(f.import("Do not repair or replace existing data").is_err());
        assert_eq!(f.dest.read_dir().unwrap().count(), 0);
        fs::remove_file(stored).unwrap();
        assert!(list(&f.root).unwrap().is_empty());
    }

    #[test]
    fn invalid_paths_formats_sizes_and_symlinks_never_replace_inputs_or_destinations() {
        let f = Fixture::new();
        let env = f.import("Linux").unwrap();
        let old = fs::read(&f.kernel).unwrap();
        let link = f.tmp.path().join("link");
        symlink(&f.kernel, &link).unwrap();
        assert!(import(&f.root, &link, &f.initrd, "bad").is_err());
        fs::remove_file(&link).unwrap();
        symlink(f.tmp.path(), &link).unwrap();
        assert!(import(&f.root, &link.join("user-kernel"), &f.initrd, "bad").is_err());
        assert!(stage(&f.root, "../other", &f.dest, || true).is_err());
        let victim = f.tmp.path().join("sentinel");
        fs::write(&victim, b"original").unwrap();
        symlink(&victim, f.dest.join("initramfs")).unwrap();
        assert!(stage(&f.root, &env.image, &f.dest, || true).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"original");
        assert!(!f.dest.join("kernel").exists());
        assert_eq!(fs::read(&f.kernel).unwrap(), old);
        assert!(import(&f.root, &f.initrd, &f.kernel, "wrong format").is_err());
        assert!(import(&f.root, &f.kernel, &f.kernel, "wrong archive").is_err());
        let reserved = f.tmp.path().join("has-init");
        fs::write(&reserved, newc("init")).unwrap();
        assert!(import(&f.root, &f.kernel, &reserved, "reserved path").is_err());
        assert!(f.import("unsafe\nlabel").is_err());
        let sparse = f.tmp.path().join("oversized");
        File::create(&sparse)
            .unwrap()
            .set_len(LIMITS[0] + 1)
            .unwrap();
        assert!(import(&f.root, &sparse, &f.initrd, "too large").is_err());
        #[cfg(unix)]
        {
            let fifo = f.tmp.path().join("fifo");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(import(&f.root, &fifo, &f.initrd, "pipe").is_err());
        }
        let mark = f.root.join(&env.image).join("label");
        fs::remove_file(&mark).unwrap();
        symlink(&victim, mark).unwrap();
        assert!(list(&f.root).unwrap().is_empty());
        assert_eq!(fs::read(&victim).unwrap(), b"original");
    }

    #[test]
    fn concurrent_imports_publish_one_complete_entry() {
        let f = Fixture::new();
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| f.import("A"));
            let b = s.spawn(|| f.import("B"));
            (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
        });
        assert_eq!(a, b);
        assert_eq!(list(&f.root).unwrap(), vec![a.clone()]);
        assert_eq!(f.root.read_dir().unwrap().count(), 1);
        stage(&f.root, &a.image, &f.dest, || true).unwrap();
    }
}
