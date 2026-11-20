use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{FileContent, MAX_READ_BYTES, Result, VfsError, safe_relative_path};
use blazar_transport::TransportError;
mod protection;
use protection::Protection;

mod reviewed_write;
pub use reviewed_write::ReviewedWrite;

/// Pins the workspace directory for the lifetime of the grant.
pub struct WorkspaceDir {
    root: File,
    protected: Option<Protection>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceListing {
    pub entries: Vec<WorkspaceEntry>,
    pub truncated: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceEntry {
    pub name: String,
    pub kind: WorkspaceEntryKind,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

pub struct WorkspaceFile {
    pub path: String,
    pub size: u64,
}

pub struct WorkspaceScan {
    /// Normalized base for directory-relative matches. None when the input was a regular file.
    pub directory: Option<String>,
    pub files: Vec<WorkspaceFile>,
    pub incomplete: bool,
}

const MAX_LIST_ENTRIES: usize = 256;
const MAX_SCAN_PATH_BYTES: usize = 4096;

fn reserved_entry(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git") || name.to_ascii_lowercase().starts_with(".blazar-write-")
}

fn search_root(rel: &str) -> Result<String> {
    let rel = match rel {
        "" | "." | "./" => String::new(),
        other => safe_relative_path(other)?,
    };
    if rel.split('/').any(reserved_entry) {
        return Err(VfsError::PathEscape(rel));
    }
    Ok(rel)
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

const READ_FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);

fn same_version(actual: &std::fs::Metadata, expected: &std::fs::Metadata) -> bool {
    actual.is_file()
        && actual.nlink() == 1
        && expected.nlink() == 1
        && actual.dev() == expected.dev()
        && actual.ino() == expected.ino()
        && actual.len() == expected.len()
        && actual.mode() == expected.mode()
        && actual.mtime() == expected.mtime()
        && actual.mtime_nsec() == expected.mtime_nsec()
        && actual.ctime() == expected.ctime()
        && actual.ctime_nsec() == expected.ctime_nsec()
}

fn fs_error(error: rustix::io::Errno, path: &str) -> VfsError {
    match error {
        rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => {
            VfsError::PathEscape(path.to_owned())
        }
        _ => TransportError::from(io::Error::from(error)).into(),
    }
}

impl WorkspaceDir {
    pub fn open(root: &Path) -> Result<Self> {
        // The configured root may intentionally be a symlink. Resolve it once at grant time.
        let fd = open(root, DIRECTORY, Mode::empty())
            .map_err(io::Error::from)
            .map_err(TransportError::from)?;
        Ok(Self {
            root: fd.into(),
            protected: None,
        })
    }

    /// A capability for agent file tools. Editor callers keep their normal
    /// workspace semantics through `open`.
    pub fn open_scoped(root: &Path, protected: &[PathBuf]) -> Result<Self> {
        let mut dir = Self::open(root)?;
        dir.protected = Some(Protection::new(root, &dir.root, protected)?);
        Ok(dir)
    }

    fn check_fd(&self, fd: &File, rel: &str, regular: bool) -> Result<()> {
        if let Some(scope) = &self.protected {
            scope.root(&self.root)?;
            scope.fd(fd, rel, regular)?;
        }
        Ok(())
    }

    fn visible(&self, dir: &File, rel: &str, name: &str, stat: &rustix::fs::Stat) -> bool {
        let Some(scope) = &self.protected else {
            return true;
        };
        let child = if rel.is_empty() {
            name.to_owned()
        } else {
            format!("{rel}/{name}")
        };
        if !scope.entry(&child, stat) {
            return false;
        }
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let Ok(fd) = openat(dir, name, DIRECTORY | OFlags::NOFOLLOW, Mode::empty()) else {
                return false;
            };
            return scope.fd(&File::from(fd), &child, false).is_ok();
        }
        true
    }

    /// Walk normalized directory components relative to the original grant.
    fn directory(&self, rel: &str, create: bool) -> Result<File> {
        if let Some(scope) = &self.protected {
            scope.root(&self.root)?;
            scope.require(rel)?;
        }
        let mut parent = self.root.try_clone().map_err(TransportError::from)?;
        let mut prefix = String::new();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            let open_dir = || openat(&parent, part, DIRECTORY | OFlags::NOFOLLOW, Mode::empty());
            let dir = match open_dir() {
                Err(rustix::io::Errno::NOENT) if create => {
                    match rustix::fs::mkdirat(&parent, part, Mode::RWXU) {
                        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                        Err(error) => return Err(fs_error(error, rel)),
                    }
                    open_dir()
                }
                result => result,
            };
            parent = File::from(dir.map_err(|e| fs_error(e, rel))?);
            if let Some(scope) = &self.protected {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                scope.fd(&parent, &prefix, false)?;
            }
        }
        Ok(parent)
    }

    /// The caller has already normalized the path with safe_relative_path.
    fn parent(&self, rel: &str, create: bool) -> Result<(File, String)> {
        if let Some(scope) = &self.protected {
            scope.require(rel)?;
        }
        let (dirs, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        Ok((self.directory(dirs, create)?, name.to_owned()))
    }

    /// List immediate children in name order. An empty path or "." refers to the grant root.
    pub fn list(&self, rel: &str) -> Result<WorkspaceListing> {
        let rel = search_root(rel)?;
        let parent = self.directory(&rel, false)?;
        let dir = Dir::read_from(&parent).map_err(|e| fs_error(e, &rel))?;
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in dir {
            let entry = entry.map_err(|e| fs_error(e, &rel))?;
            let Ok(name) = entry.file_name().to_str() else {
                truncated = true;
                continue;
            };
            if matches!(name, "." | "..") || reserved_entry(name) {
                continue;
            }
            let stat = match statat(&parent, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => continue,
                Err(e) => return Err(fs_error(e, &rel)),
            };
            if !self.visible(&parent, &rel, name, &stat) {
                continue;
            }
            if entries.len() == MAX_LIST_ENTRIES {
                truncated = true;
                break;
            }
            let kind = match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => WorkspaceEntryKind::File,
                FileType::Directory => WorkspaceEntryKind::Directory,
                FileType::Symlink => WorkspaceEntryKind::Symlink,
                _ => WorkspaceEntryKind::Other,
            };
            entries.push(WorkspaceEntry {
                name: name.to_owned(),
                kind,
            });
        }
        self.check_fd(&parent, &rel, false)?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(WorkspaceListing { entries, truncated })
    }

    /// Collect regular files in one bounded traversal. Count every encountered name,
    /// including pruned directories and entries the text-based API cannot address.
    pub fn scan_files(&self, rel: &str, limit: usize, skip_dirs: &[&str]) -> Result<WorkspaceScan> {
        let root = search_root(rel)?;
        let mut scan = WorkspaceScan {
            directory: Some(root.clone()),
            files: Vec::new(),
            incomplete: false,
        };
        if !root.is_empty() {
            let (parent, name) = self.parent(&root, false)?;
            let stat = statat(&parent, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| fs_error(e, &root))?;
            if self
                .protected
                .as_ref()
                .is_some_and(|s| !s.entry(&root, &stat))
            {
                return Err(VfsError::PathEscape(root));
            }
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => {
                    scan.directory = None;
                    if limit == 0 {
                        scan.incomplete = true;
                    } else {
                        scan.files.push(WorkspaceFile {
                            path: root,
                            size: stat.st_size as u64,
                        });
                    }
                    return Ok(scan);
                }
                FileType::Directory => {}
                FileType::Symlink => return Err(VfsError::PathEscape(root)),
                _ => return Err(VfsError::Folder("只支持搜索目录或普通文件".into())),
            }
        }
        let mut pending = vec![root.clone()];
        let mut inspected = 0;
        'walk: while let Some(path) = pending.pop() {
            let opened = self.directory(&path, false).and_then(|parent| {
                let dir = Dir::read_from(&parent).map_err(|e| fs_error(e, &path))?;
                Ok((parent, dir))
            });
            let (parent, dir) = match opened {
                Ok(pair) => pair,
                Err(error) if path == root => return Err(error),
                Err(_) => {
                    scan.incomplete = true;
                    continue;
                }
            };
            for entry in dir {
                let Ok(entry) = entry else {
                    scan.incomplete = true;
                    break;
                };
                let raw = entry.file_name();
                if matches!(raw.to_bytes(), b"." | b"..") {
                    continue;
                }
                if inspected >= limit {
                    self.check_fd(&parent, &path, false)?;
                    scan.incomplete = true;
                    break 'walk;
                }
                inspected += 1;
                // Backslashes are path separators in safe_relative_path; never re-open
                // a literal filename that would normalize to another path.
                let Ok(name) = raw.to_str() else {
                    scan.incomplete = true;
                    continue;
                };
                if reserved_entry(name) {
                    continue;
                }
                if super::entry_name(name).is_err()
                    || path.len() + 1 + name.len() > MAX_SCAN_PATH_BYTES
                {
                    scan.incomplete = true;
                    continue;
                }
                let Ok(stat) = statat(&parent, raw, AtFlags::SYMLINK_NOFOLLOW) else {
                    scan.incomplete = true;
                    continue;
                };
                if !self.visible(&parent, &path, name, &stat) {
                    continue;
                }
                let child = if path.is_empty() {
                    name.to_owned()
                } else {
                    format!("{path}/{name}")
                };
                match FileType::from_raw_mode(stat.st_mode) {
                    FileType::Directory if !skip_dirs.contains(&name) => pending.push(child),
                    FileType::RegularFile => scan.files.push(WorkspaceFile {
                        path: child,
                        size: stat.st_size as u64,
                    }),
                    _ => {}
                }
            }
            self.check_fd(&parent, &path, false)?;
        }
        if let Some(scope) = &self.protected {
            scope.root(&self.root)?;
        }
        scan.files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(scan)
    }

    fn open_regular(&self, rel: &str) -> Result<(File, std::fs::Metadata)> {
        let (parent, name) = self.parent(rel, false)?;
        if let Some(scope) = &self.protected {
            let st = statat(&parent, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| fs_error(e, rel))?;
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
                || !scope.entry(rel, &st)
            {
                return Err(VfsError::PathEscape(rel.to_owned()));
            }
        }
        let file = File::from(
            openat(&parent, name.as_str(), READ_FILE, Mode::empty())
                .map_err(|e| fs_error(e, rel))?,
        );
        let metadata = file.metadata().map_err(TransportError::from)?;
        self.check_fd(&file, rel, true)?;
        if !metadata.is_file() {
            return Err(VfsError::Folder(format!("{rel} 不是一个普通文件")));
        }
        Ok((file, metadata))
    }

    /// An explicit Git description may disclose a path only while it is a
    /// currently verifiable regular file. A deleted or unspecified old path
    /// has no live descriptor with which to validate the original grant.
    pub fn permits_git_file(&self, rel: &str) -> bool {
        self.git_file_metadata(rel).is_some()
    }

    pub fn git_file_metadata(&self, rel: &str) -> Option<std::fs::Metadata> {
        self.scoped_file_metadata(rel)
    }

    /// Metadata from the same checked regular file descriptor used for workspace reads.
    pub fn scoped_file_metadata(&self, rel: &str) -> Option<std::fs::Metadata> {
        if self.protected.is_none()
            || rel.chars().any(char::is_control)
            || !safe_relative_path(rel).is_ok_and(|normalized| normalized == rel)
        {
            return None;
        }
        self.open_regular(rel).ok().map(|(_, metadata)| metadata)
    }

    /// Whether Git may mention a path in a summary. Unlike permits_git_file
    /// this also permits names that have disappeared. It never grants access
    /// to their historical contents, which have no current file descriptor.
    pub fn permits_git_path(&self, rel: &str) -> bool {
        let Some(scope) = &self.protected else {
            return false;
        };
        if rel.chars().any(char::is_control)
            || !safe_relative_path(rel).is_ok_and(|p| p == rel)
            || scope.require(rel).is_err()
            || scope.root(&self.root).is_err()
        {
            return false;
        }
        let Ok(mut parent) = self.root.try_clone() else {
            return false;
        };
        let mut prefix = String::new();
        let mut parts = rel.split('/').peekable();
        while let Some(name) = parts.next() {
            let stat = match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => {
                    return self.check_fd(&parent, &prefix, false).is_ok();
                }
                Err(_) => return false,
            };
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(name);
            if !scope.entry(&prefix, &stat) {
                return false;
            }
            if parts.peek().is_none() {
                return self.permits_git_file(rel);
            }
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
                return false;
            }
            let Ok(fd) = openat(&parent, name, DIRECTORY | OFlags::NOFOLLOW, Mode::empty()) else {
                return false;
            };
            parent = File::from(fd);
            if scope.fd(&parent, &prefix, false).is_err() {
                return false;
            }
        }
        false
    }

    /// Pin the verified working directory for a standalone, authorized Git
    /// material reader without reopening its mutable pathname in a subprocess.
    pub fn checked_root(&self) -> Result<File> {
        let scope = self
            .protected
            .as_ref()
            .ok_or_else(|| VfsError::Folder("需要已核验的工作区授权".into()))?;
        scope.root(&self.root)?;
        self.root
            .try_clone()
            .map_err(TransportError::from)
            .map_err(Into::into)
    }

    /// Read a regular file through the same pinned directory used for text reads.
    /// Check the actual byte count as the file can grow after the metadata lookup.
    pub fn read_bytes(&self, rel: &str, max_bytes: u64) -> Result<Vec<u8>> {
        let path = safe_relative_path(rel)?;
        let (file, metadata) = self.open_regular(&path)?;
        self.read_open_bytes(&path, &file, &metadata, max_bytes)
    }

    pub fn snapshot_version_matches(&self, rel: &str, expected: &std::fs::Metadata) -> bool {
        self.scoped_file_metadata(rel)
            .is_some_and(|current| same_version(&current, expected))
    }

    /// The authorized path and the object being read must still be the preflight version.
    pub fn read_snapshot_bytes(
        &self,
        rel: &str,
        expected: &std::fs::Metadata,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        self.checked_root()?;
        if rel.chars().any(char::is_control) || safe_relative_path(rel)? != rel {
            return Err(VfsError::PathEscape(rel.to_owned()));
        }
        let (file, before) = self.open_regular(rel)?;
        let changed = || VfsError::Folder("工作区文件在创建快照时已变更".to_owned());
        if !same_version(&before, expected) {
            return Err(changed());
        }
        let bytes = self.read_open_bytes(rel, &file, &before, max_bytes)?;
        let after = file.metadata().map_err(TransportError::from)?;
        if bytes.len() as u64 != expected.len() || !same_version(&after, expected) {
            return Err(changed());
        }
        Ok(bytes)
    }

    fn read_open_bytes(
        &self,
        rel: &str,
        mut file: &File,
        metadata: &std::fs::Metadata,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        let too_large = || VfsError::Folder(format!("{rel} exceeds the {max_bytes} byte limit"));
        if metadata.len() > max_bytes {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(TransportError::from)?;
        if bytes.len() as u64 > max_bytes {
            return Err(too_large());
        }
        self.check_fd(file, rel, true)?;
        Ok(bytes)
    }

    pub fn read(&self, rel: &str) -> Result<FileContent> {
        let rel = safe_relative_path(rel)?;
        let (file, metadata) = self.open_regular(&rel)?;
        let mut body = FileContent {
            path: rel,
            content: String::new(),
            size: metadata.len(),
            too_large: metadata.len() > MAX_READ_BYTES,
            binary: false,
            mtime: metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs()),
            version: None,
        };
        if body.too_large {
            return Ok(body);
        }
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_READ_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(TransportError::from)?;
        body.size = bytes.len() as u64;
        body.binary = bytes[..bytes.len().min(8192)].contains(&0);
        body.too_large = body.size > MAX_READ_BYTES;
        if !body.too_large && !body.binary {
            body.version = Some(format!("{:x}", Sha256::digest(&bytes)));
            body.content = String::from_utf8_lossy(&bytes).into_owned();
        }
        self.check_fd(&file, &body.path, true)?;
        Ok(body)
    }

    /// Atomically replace a text file. With an expected digest, concurrent edits fail closed.
    pub fn write_text(&self, rel: &str, content: &str, expected: Option<&str>) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let rel = safe_relative_path(rel)?;
        if rel.split('/').any(reserved_entry) {
            return Err(VfsError::PathEscape(rel));
        }
        if content.len() as u64 > MAX_READ_BYTES {
            return Err(VfsError::Folder("文件超过保存上限".into()));
        }
        let (parent, name) = self.parent(&rel, expected.is_none())?;
        let lock = SaveLock::acquire(&parent, &name)?;
        let target = || match openat(&parent, name.as_str(), READ_FILE, Mode::empty()) {
            Ok(fd) => {
                let file = File::from(fd);
                self.check_fd(&file, &rel, true)?;
                if !file.metadata().map_err(TransportError::from)?.is_file() {
                    return Err(VfsError::Folder(format!("{rel} 不是一个普通文件")));
                }
                Ok(Some(file))
            }
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(fs_error(e, &rel)),
        };
        let original = target()?;
        let mode = match &original {
            Some(file) => {
                file.metadata()
                    .map_err(TransportError::from)?
                    .permissions()
                    .mode()
                    & 0o777
            }
            None => 0o600,
        };
        lock.stage(content, mode, &rel)?;

        if let Some(version) = expected {
            let changed = || VfsError::Folder("文件已变化，请重新读取后编辑".into());
            let current = target()?.ok_or_else(changed)?;
            let mut hasher = Sha256::new();
            let size = io::copy(&mut current.take(MAX_READ_BYTES + 1), &mut hasher)
                .map_err(TransportError::from)?;
            if size > MAX_READ_BYTES || format!("{:x}", hasher.finalize()) != version {
                return Err(changed());
            }
        }
        if self.protected.is_some() {
            self.check_fd(&parent, rel.rsplit_once('/').map_or("", |(p, _)| p), false)?;
            if let Some(file) = &original {
                self.check_fd(file, &rel, true)?;
            }
        }
        if original.is_some() {
            rustix::fs::renameat(&lock.dir, "pending", &parent, name.as_str())
                .map_err(|e| fs_error(e, &rel))?;
        } else {
            // A no-replace rename avoids exposing our newly created file as a
            // transient two-link inode to concurrent scoped readers.
            #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
            match rustix::fs::renameat_with(
                &lock.dir,
                "pending",
                &parent,
                name.as_str(),
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => return Ok(()),
                Err(
                    rustix::io::Errno::NOTSUP | rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL,
                ) if self.protected.is_none() => {}
                Err(error) => return Err(fs_error(error, &rel)),
            }
            // Publish only if the destination still does not exist.
            rustix::fs::linkat(
                &lock.dir,
                "pending",
                &parent,
                name.as_str(),
                rustix::fs::AtFlags::empty(),
            )
            .map_err(|e| fs_error(e, &rel))?;
        }
        Ok(())
    }
}

// The editor uses this same per-file lock name. Stage data inside the pinned lock directory.
struct SaveLock {
    parent: File,
    name: String,
    dir: File,
}
impl SaveLock {
    fn acquire(parent: &File, file: &str) -> Result<Self> {
        let owned_parent = parent.try_clone().map_err(TransportError::from)?;
        let name = format!(".blazar-write-{:x}.lock", Sha256::digest(file.as_bytes()));
        rustix::fs::mkdirat(parent, name.as_str(), Mode::RWXU).map_err(|e| {
            if e == rustix::io::Errno::EXIST {
                VfsError::Folder("文件正在保存或留有旧锁".into())
            } else {
                fs_error(e, file)
            }
        })?;
        let dir = match openat(
            parent,
            name.as_str(),
            DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(dir) => File::from(dir),
            Err(e) => {
                let _ = rustix::fs::unlinkat(parent, name.as_str(), rustix::fs::AtFlags::REMOVEDIR);
                return Err(fs_error(e, file));
            }
        };
        Ok(Self {
            parent: owned_parent,
            name,
            dir,
        })
    }
    fn stage(&self, content: &str, mode: u32, rel: &str) -> Result<File> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let fd = openat(
            &self.dir,
            "pending",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| fs_error(e, rel))?;
        let mut staged = File::from(fd);
        staged
            .write_all(content.as_bytes())
            .map_err(TransportError::from)?;
        staged
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(TransportError::from)?;
        staged.sync_all().map_err(TransportError::from)?;
        Ok(staged)
    }
}
impl Drop for SaveLock {
    fn drop(&mut self) {
        use rustix::fs::{AtFlags, unlinkat};
        let _ = unlinkat(&self.dir, "pending", AtFlags::empty());
        let _ = unlinkat(&self.parent, self.name.as_str(), AtFlags::REMOVEDIR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_children_from_the_pinned_root_without_following_links() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(workspace.join("sub")).unwrap();
        std::fs::create_dir_all(outside.join("private")).unwrap();
        std::fs::write(workspace.join("sub/.note"), "text").unwrap();
        std::fs::create_dir(workspace.join("sub/dir")).unwrap();
        std::fs::create_dir(workspace.join("sub/.GiT")).unwrap();
        std::fs::create_dir(workspace.join("sub/.BLAZAR-write-test.lock")).unwrap();
        symlink(&outside, workspace.join("sub/link")).unwrap();
        symlink("missing", workspace.join("sub/dangling")).unwrap();
        let root = WorkspaceDir::open(&workspace).unwrap();
        std::fs::rename(&workspace, tmp.path().join("moved")).unwrap();
        symlink(&outside, &workspace).unwrap();

        for alias in ["", ".", "./"] {
            let list = root.list(alias).unwrap();
            assert_eq!(list.entries.len(), 1);
            assert_eq!(list.entries[0].name, "sub");
        }
        let list = root.list("sub").unwrap();
        assert!(!list.truncated);
        assert_eq!(
            list.entries
                .iter()
                .map(|e| (e.name.as_str(), &e.kind))
                .collect::<Vec<_>>(),
            [
                (".note", &WorkspaceEntryKind::File),
                ("dangling", &WorkspaceEntryKind::Symlink),
                ("dir", &WorkspaceEntryKind::Directory),
                ("link", &WorkspaceEntryKind::Symlink),
            ]
        );
        for path in [
            "sub/link",
            "sub/link/private",
            "../outside",
            "/outside",
            "sub/.GiT",
            "sub/.BLAZAR-write-test.lock",
            "sub/.GiT/objects",
        ] {
            assert!(
                matches!(root.list(path), Err(VfsError::PathEscape(_))),
                "{path}"
            );
        }
    }

    #[test]
    fn search_walk_counts_skipped_entries_without_reinterpreting_names() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let dir = WorkspaceDir::open(tmp.path()).unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/file"), "abc").unwrap();
        // APFS requires UTF-8 names, while Linux permits arbitrary non-NUL bytes.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            std::fs::write(
                tmp.path().join(std::ffi::OsStr::from_bytes(b"\xff")),
                "ignored",
            )
            .unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            let listing = dir.list(".").unwrap();
            assert!(listing.truncated);
            assert_eq!(listing.entries.len(), 1);
            assert_eq!(listing.entries[0].name, "src");
        }
        std::fs::write(tmp.path().join("encoded\\name"), "ignored").unwrap();
        std::fs::create_dir_all(tmp.path().join(".GiT/objects")).unwrap();
        File::create(tmp.path().join(".GiT/secret")).unwrap();
        symlink("src", tmp.path().join("alias")).unwrap();
        let scan = dir.scan_files(".", 50, &[]).unwrap();
        assert!(scan.incomplete);
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.files[0].path, "src/file");
        assert_eq!(scan.files[0].size, 3);
        let limited = dir.scan_files("src", 0, &[]).unwrap();
        assert!(limited.incomplete && limited.files.is_empty());
        let exact = dir.scan_files("src", 1, &[]).unwrap();
        assert!(!exact.incomplete);
        assert_eq!(exact.files.len(), 1);
        for base in ["alias", "alias/file", ".GiT/secret", "../outside"] {
            assert!(dir.scan_files(base, 50, &[]).is_err(), "{base}");
        }
    }

    #[test]
    fn reports_truncation_only_when_another_visible_entry_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let protected = tmp.path().join("private-file");
        File::create(&protected).unwrap();
        let root = WorkspaceDir::open_scoped(tmp.path(), &[protected]).unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        for i in 0..MAX_LIST_ENTRIES {
            File::create(tmp.path().join(i.to_string())).unwrap();
        }
        let list = root.list(".").unwrap();
        assert_eq!(list.entries.len(), MAX_LIST_ENTRIES);
        assert!(!list.truncated);
        File::create(tmp.path().join("one-more")).unwrap();
        let list = root.list(".").unwrap();
        assert_eq!(list.entries.len(), MAX_LIST_ENTRIES);
        assert!(list.truncated);
    }

    #[test]
    fn local_editor_reads_keep_versions_binary_flags_and_size_limits() {
        let dir = tempfile::tempdir().unwrap();
        let reader = WorkspaceDir::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("a"), "abc").unwrap();
        let text = reader.read("a").unwrap();
        assert_eq!(text.content, "abc");
        assert_eq!(text.size, 3);
        assert_eq!(
            text.version.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert!(!text.too_large && !text.binary);
        std::fs::write(dir.path().join("binary"), b"x\0y").unwrap();
        let binary = reader.read("binary").unwrap();
        assert!(binary.binary && binary.version.is_none() && binary.content.is_empty());
        File::create(dir.path().join("large"))
            .unwrap()
            .set_len(MAX_READ_BYTES + 1)
            .unwrap();
        let large = reader.read("large").unwrap();
        assert!(large.too_large && large.version.is_none() && large.content.is_empty());
    }
    #[test]
    fn saves_preserve_permissions_and_detect_concurrent_edits() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = WorkspaceDir::open(tmp.path()).unwrap();
        root.write_text("src/tool", "first", None).unwrap();
        let version = root.read("src/tool").unwrap().version.unwrap();
        let file = tmp.path().join("src/tool");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        root.write_text("src/tool", "second", Some(&version))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert!(
            root.write_text("src/tool", "stale", Some(&version))
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), "second");
        assert_eq!(
            std::fs::read_dir(tmp.path().join("src")).unwrap().count(),
            1
        );
    }

    #[test]
    fn concurrent_editors_cannot_both_commit_the_same_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = WorkspaceDir::open(tmp.path()).unwrap();
        root.write_text("notes", "initial", None).unwrap();
        let version = root.read("notes").unwrap().version.unwrap();
        let start = std::sync::Barrier::new(2);
        let edit = |text: &'static str| {
            start.wait();
            root.write_text("notes", text, Some(&version)).is_ok()
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| edit("first"));
            let second = edit("second");
            (first.join().unwrap(), second)
        });
        assert_ne!(first, second);
        assert_eq!(
            root.read("notes").unwrap().content,
            if first { "first" } else { "second" }
        );
    }

    #[test]
    fn scoped_save_respects_an_existing_editor_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = WorkspaceDir::open(tmp.path()).unwrap();
        let lock = tmp
            .path()
            .join(format!(".blazar-write-{:x}.lock", Sha256::digest(b"file")));
        std::fs::create_dir(&lock).unwrap();
        assert!(root.write_text("file", "new", None).is_err());
        assert!(lock.is_dir());
        assert!(!tmp.path().join("file").exists());
    }
}
