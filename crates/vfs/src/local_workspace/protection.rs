use super::*;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
#[cfg(test)]
mod tests;

fn denied() -> VfsError {
    VfsError::Folder("该路径不可用于工作区文件授权".to_owned())
}

// The kernel resolves the opened descriptor, not a name supplied in an MCP request.
fn descriptor_path(file: &File) -> Result<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|_| denied())
    }
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::ffi::OsStringExt;
        rustix::fs::getpath(file)
            .map(|p| std::ffi::OsString::from_vec(p.into_bytes()).into())
            .map_err(|_| denied())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = file;
        Err(denied())
    }
}

fn same_part(a: &OsStr, b: &OsStr) -> bool {
    // Also deny case variants on case-insensitive Unix mounts.
    a.as_encoded_bytes()
        .eq_ignore_ascii_case(b.as_encoded_bytes())
}

fn inside(path: &Path, root: &Path) -> bool {
    let mut parts = path.iter();
    root.iter()
        .all(|part| parts.next().is_some_and(|s| same_part(s, part)))
}

fn fixed_name(name: &OsStr) -> bool {
    let n = name.as_encoded_bytes();
    n.get(..15)
        .is_some_and(|s| s.eq_ignore_ascii_case(b".blazar-secret-"))
        || n.get(..14)
            .is_some_and(|s| s.eq_ignore_ascii_case(b".blazar-write-"))
        || [
            b".git".as_slice(),
            b".blazar-oauth-token",
            b".blazar-endpoint-key",
            b"hub.session",
            b"hub.token",
            b"proxy.key",
            b"proxy-ca.key",
        ]
        .iter()
        .any(|s| n.eq_ignore_ascii_case(s))
}

fn private_socket_directory(path: &Path) -> bool {
    let child = ["/tmp", "/private/tmp"]
        .into_iter()
        .find_map(|base| path.strip_prefix(base).ok())
        .and_then(|rest| rest.iter().next())
        .and_then(OsStr::to_str);
    let Some(child) = child else {
        return false;
    };
    [
        ("blazar-control-", 6),
        ("blazar-workspace-", 6),
        ("blazar-owner-", 6),
        ("blazar-describe-", 6),
        ("blazar-test-", 6),
        ("blazar-vm-", 6),
        ("blazar-ws.", 10),
    ]
    .iter()
    .any(|(prefix, size)| {
        child
            .strip_prefix(prefix)
            .is_some_and(|id| id.len() == *size && id.bytes().all(|b| b.is_ascii_alphanumeric()))
    })
}

// Retain a canonical existing ancestor even when enrollment precedes creation
// of a credential directory or its file (for example on a fresh workstation).
fn resolved(path: &Path) -> Result<PathBuf> {
    if let Ok(p) = path.canonicalize() {
        return Ok(p);
    }
    let name = path.file_name().ok_or_else(denied)?;
    Ok(resolved(path.parent().ok_or_else(denied)?)?.join(name))
}

pub(super) struct Protection {
    registered: PathBuf,
    root: PathBuf,
    paths: Vec<PathBuf>,
    identities: HashSet<(u64, u64)>,
    watched: Vec<PathBuf>,
    // Keep refusing a previously observed hard link after a credential rotation
    // removes its original pathname. Bound the memory for a long-lived grant.
    hardlinks: std::sync::Mutex<HashSet<(u64, u64)>>,
}

impl Protection {
    pub(super) fn new(registered: &Path, fd: &File, protected: &[PathBuf]) -> Result<Self> {
        if !registered.is_absolute() {
            return Err(denied());
        }
        let root = descriptor_path(fd)?;
        let mut paths = HashSet::new();
        let mut identities = HashSet::new();
        for path in protected {
            if !path.is_absolute() {
                return Err(denied());
            }
            let canonical = resolved(path)?;
            if let Ok(meta) = std::fs::metadata(&canonical) {
                identities.insert((meta.dev(), meta.ino()));
                let system = ["/proc", "/dev", "/sys", "/etc", "/private/etc"]
                    .iter()
                    .any(|base| canonical.starts_with(base));
                if meta.is_dir() && !system {
                    for child in [
                        ".blazar-oauth-token",
                        ".blazar-endpoint-key",
                        ".credentials.json",
                        "auth.json",
                        "hub.session",
                        "hub.token",
                        "proxy.key",
                        "proxy-ca.key",
                        "id_rsa",
                        "id_ed25519",
                        "id_ecdsa",
                        "credentials",
                        "auth.v2.loginkeychain",
                        "credentials.toml",
                    ] {
                        if let Ok(file) = canonical.join(child).metadata()
                            && file.is_file()
                        {
                            identities.insert((file.dev(), file.ino()));
                        }
                    }
                }
            }
            paths.insert(canonical);
            if let (Some(base), Some(name)) = (path.parent(), path.file_name()) {
                paths.insert(resolved(base)?.join(name));
            }
        }
        let protection = Self {
            registered: registered.to_owned(),
            root,
            paths: paths.into_iter().collect(),
            identities,
            watched: protected.to_vec(),
            hardlinks: Default::default(),
        };
        // A grant spelled through a private namespace (including /proc/fd
        // aliases) cannot turn an otherwise ordinary directory into a grant.
        let mut prefix = PathBuf::new();
        for part in registered.components() {
            prefix.push(part);
            if let (Some(base), Some(name)) = (prefix.parent(), prefix.file_name()) {
                let spelled = resolved(base)?.join(name);
                if fixed_name(name) || protection.paths.iter().any(|p| inside(&spelled, p)) {
                    return Err(denied());
                }
            }
        }
        protection.root(fd)?;
        let mut ancestor = fd.try_clone().map_err(TransportError::from)?;
        loop {
            let here = ancestor.metadata().map_err(TransportError::from)?;
            if protection.identities.contains(&(here.dev(), here.ino()))
                || profile_directory(&ancestor)?
            {
                return Err(denied());
            }
            let up: File = openat(&ancestor, "..", DIRECTORY, Mode::empty())
                .map_err(|_| denied())?
                .into();
            let parent = up.metadata().map_err(TransportError::from)?;
            if (here.dev(), here.ino()) == (parent.dev(), parent.ino()) {
                break;
            }
            ancestor = up;
        }
        Ok(protection)
    }

    pub(super) fn root(&self, fd: &File) -> Result<()> {
        if self.registered.canonicalize().ok().as_ref() != Some(&self.root) {
            return Err(denied());
        }
        // A previously unknown directory or symlink destination can now hold
        // credentials under an ordinary-looking project path. Renew the grant
        // before serving either its prior or its newly recognized location.
        for path in &self.watched {
            let Ok(link) = std::fs::symlink_metadata(path) else {
                continue;
            };
            if (link.is_dir() || link.is_symlink())
                && let Ok(current) = std::fs::metadata(path)
                && !self.identities.contains(&(current.dev(), current.ino()))
            {
                return Err(denied());
            }
        }
        self.fd(fd, "", false)
    }

    pub(super) fn accessible(&self, relative: &str, identity: Option<(u64, u64)>) -> bool {
        let path = self.root.join(relative);
        !private_socket_directory(&path)
            && !path.iter().any(fixed_name)
            && !self.paths.iter().any(|blocked| inside(&path, blocked))
            && identity.is_none_or(|id| !self.identities.contains(&id))
    }

    pub(super) fn fd(&self, file: &File, relative: &str, regular: bool) -> Result<()> {
        let info = file.metadata().map_err(TransportError::from)?;
        let physical = descriptor_path(file)?;
        // If a directory or file was moved after openat, the original pathname
        // must still identify this descriptor. Accept ordinary case aliases
        // only when the filesystem itself resolves them to the same object.
        let expected = if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        };
        let named = std::fs::metadata(&expected).map_err(|_| denied())?;
        if (named.dev(), named.ino()) != (info.dev(), info.ino())
            || !physical.starts_with(&self.root)
            || !inside(&physical, &expected)
            || physical.components().count() != expected.components().count()
            || self.paths.iter().any(|p| inside(&physical, p))
            || !self.accessible(relative, Some((info.dev(), info.ino())))
            || (regular && !self.single_link((info.dev(), info.ino()), info.nlink()))
            || (!regular && profile_directory(file)?)
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn entry(&self, relative: &str, stat: &rustix::fs::Stat) -> bool {
        (FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || self.single_link(
                (stat.st_dev as u64, stat.st_ino as u64),
                stat.st_nlink as u64,
            ))
            && self.accessible(relative, Some((stat.st_dev as u64, stat.st_ino as u64)))
    }

    fn single_link(&self, id: (u64, u64), count: u64) -> bool {
        let Ok(mut seen) = self.hardlinks.lock() else {
            return false;
        };
        if seen.len() >= 16_384 {
            return false;
        }
        if count != 1 {
            seen.insert(id);
            return false;
        }
        !seen.contains(&id)
    }

    pub(super) fn require(&self, rel: &str) -> Result<()> {
        if !self.accessible(rel, None) {
            return Err(denied());
        }
        Ok(())
    }
}

// Recognize common credential profiles that were already renamed before a
// grant opened. Only test fixed names with lstat; never open a credential.
fn profile_directory(dir: &File) -> Result<bool> {
    let exists = |name: &str| match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(_) => Err(denied()),
    };
    if exists(".credentials.json")?
        || exists("id_ed25519")?
        || exists("id_rsa")?
        || exists("auth.v2.loginkeychain")?
    {
        return Ok(true);
    }
    Ok(
        ((exists(".blazar-oauth-token")? || exists(".blazar-endpoint-key")?)
            && (exists("projects")? || exists("settings.json")? || exists("commands")?))
            || (exists("auth.json")? && (exists("config.toml")? || exists("sessions")?))
            || (exists("authorized_keys")? && exists("known_hosts")?)
            || (exists("proxy.key")? && exists("hub.session")?),
    )
}
