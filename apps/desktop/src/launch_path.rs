//! Finder does not provide a terminal's PATH. Read only path metadata at GUI startup.
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags, open};

const MARK: &str = "BLAZAR_LOGIN_PATH";
const STATIC: &str = "static-v1";

fn read_regular(path: &Path, owner: u32, limit: u64) -> Option<Vec<u8>> {
    let allowed = |m: &std::fs::Metadata| {
        m.is_file()
            && m.nlink() == 1
            && m.uid() == owner
            && m.mode() & 0o022 == 0
            && m.len() <= limit
    };
    if !allowed(&std::fs::symlink_metadata(path).ok()?) {
        return None;
    }
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .ok()?,
    );
    if !allowed(&file.metadata().ok()?) {
        return None;
    }
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= limit).then_some(data)
}

// Enable migration from the shell-derived cache without writing it or interpreting commands.
fn cached_path(path: &Path) -> Option<OsString> {
    read_regular(path, rustix::process::geteuid().as_raw(), 65_536).map(OsString::from_vec)
}

// Read macOS path_helper's configuration as plain directory names without starting it.
fn system_paths(etc: &Path, owner: u32) -> Vec<PathBuf> {
    let mut files = vec![etc.join("paths")];
    let conf = etc.join("paths.d");
    if std::fs::symlink_metadata(&conf)
        .is_ok_and(|m| m.is_dir() && m.uid() == owner && m.mode() & 0o022 == 0)
        && let Ok(entries) = std::fs::read_dir(conf)
    {
        let mut fragments: Vec<_> = entries.take(257).collect();
        if fragments.len() <= 256 {
            fragments.retain(Result::is_ok);
            let mut names: Vec<_> = fragments.into_iter().flatten().map(|e| e.path()).collect();
            names.sort();
            files.extend(names);
        }
    }
    let mut paths = Vec::new();
    let mut remaining = 65_536;
    for file in files {
        let Some(data) = read_regular(&file, owner, remaining.min(16_384)) else {
            continue;
        };
        remaining -= data.len() as u64;
        for line in data.split(|&b| b == b'\n') {
            let raw = line.strip_suffix(b"\r").unwrap_or(line);
            if !raw.is_empty() {
                paths.push(PathBuf::from(OsStr::from_bytes(raw)));
            }
        }
    }
    paths
}

fn nvm_version(name: &OsStr) -> Option<[u32; 3]> {
    let mut parts = name.to_str()?.strip_prefix('v')?.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(version)
}

fn common_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = home.filter(|p| p.is_absolute()) {
        for relative in [
            ".blazar/bin",
            ".local/bin",
            "bin",
            ".cargo/bin",
            ".npm-global/bin",
            ".volta/bin",
            ".bun/bin",
            ".deno/bin",
            "Library/pnpm",
            ".asdf/shims",
            ".local/share/mise/shims",
            ".nvm/current/bin",
            "Applications/Factory.app/Contents/Resources/bin",
        ] {
            paths.push(home.join(relative));
        }
        // nvm normally installs under a versioned directory and need not create a "current"
        // link. Never source nvm.sh. A cached or inherited version already has priority.
        if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut versions = Vec::new();
            for entry in entries.take(256).flatten() {
                if let Some(version) = nvm_version(&entry.file_name()) {
                    versions.push((version, entry.path().join("bin")));
                }
            }
            versions.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            paths.extend(versions.into_iter().map(|(_, p)| p));
        }
    }
    paths.extend(
        [
            "/Applications/Factory.app/Contents/Resources/bin",
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/local/sbin",
            "/opt/local/bin",
            "/opt/local/sbin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    paths.retain(|p| p.is_dir());
    paths
}

fn merged_path(
    cached: Option<&OsStr>,
    inherited: Option<&OsStr>,
    common: Vec<PathBuf>,
) -> Option<OsString> {
    let mut paths = Vec::new();
    for path in [cached, inherited]
        .into_iter()
        .flatten()
        .flat_map(std::env::split_paths)
        .chain(common)
    {
        if path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            && !path
                .as_os_str()
                .as_bytes()
                .iter()
                .any(|byte| byte.is_ascii_control() || *byte == b':')
            && !paths.contains(&path)
        {
            paths.push(path);
        }
    }
    (!paths.is_empty())
        .then(|| std::env::join_paths(paths).ok())
        .flatten()
}

pub(super) fn inherit_login_path() {
    if std::env::var_os(MARK).as_deref() == Some(OsStr::new(STATIC)) {
        return;
    }
    let cache = crate::profile::data_dir()
        .ok()
        .map(|d| d.join("login-path"));
    reexec(
        cache.as_deref(),
        std::env::home_dir().as_deref(),
        Path::new("/etc"),
        0,
    );
}

fn reexec(cache: Option<&Path>, home: Option<&Path>, etc: &Path, owner: u32) {
    if std::env::var_os(MARK).as_deref() == Some(OsStr::new(STATIC)) {
        return;
    }
    let current = std::env::var_os("PATH");
    let cached = cache.and_then(cached_path);
    let mut fallback = system_paths(etc, owner);
    fallback.extend(common_dirs(home));
    let Some(merged) = merged_path(cached.as_deref(), current.as_deref(), fallback) else {
        return;
    };
    if Some(&merged) == current.as_ref() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let err = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("PATH", merged)
        .env(MARK, STATIC)
        .exec();
    tracing::warn!("无法用合并后的程序搜索路径重启，沿用当前环境: {err}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn retains_explicit_order_and_ignores_shell_relative_or_empty_entries() {
        let got = merged_path(
            Some(OsStr::new(":/cached:/shared:.:../tool:/bad/../bin")),
            Some(OsStr::new("/inherited:/shared:relative:/bad\nentry")),
            vec!["/normal".into(), "/cached".into()],
        )
        .unwrap();
        assert_eq!(got, OsStr::new("/cached:/shared:/inherited:/normal"));
    }
    #[test]
    fn private_cache_is_bounded_and_does_not_follow_links() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("login-path");
        std::fs::write(&p, "/good").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(cached_path(&p).unwrap(), "/good");
        let link = t.path().join("alias");
        symlink(&p, &link).unwrap();
        assert!(cached_path(&link).is_none());
        std::fs::hard_link(&p, t.path().join("another")).unwrap();
        assert!(cached_path(&p).is_none());
        let big = t.path().join("big");
        File::create(&big).unwrap().set_len(65_537).unwrap();
        assert!(cached_path(&big).is_none());
    }
    #[test]
    fn admin_path_files_are_bounded_regular_and_sorted_by_fragment_name() {
        let tmp = tempfile::tempdir().unwrap();
        let etc = tmp.path();
        let conf = etc.join("paths.d");
        std::fs::create_dir(&conf).unwrap();
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o700)).unwrap();
        for (p, v) in [
            (etc.join("paths"), "/system/bin\n"),
            (conf.join("70-tools"), "/tools/bin\r\n"),
            (conf.join("10-team"), "/team space/bin\n"),
        ] {
            std::fs::write(&p, v).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(etc.join("not-config"), "/unapproved").unwrap();
        symlink(etc.join("not-config"), conf.join("20-link")).unwrap();
        File::create(conf.join("00-large"))
            .unwrap()
            .set_len(16_385)
            .unwrap();
        assert_eq!(
            system_paths(etc, rustix::process::geteuid().as_raw()),
            ["/system/bin", "/team space/bin", "/tools/bin"].map(PathBuf::from)
        );
    }

    #[test]
    fn cold_and_cached_start_merge_without_executing_the_users_shell() {
        const FIXTURE: &str = "BLAZAR_STATIC_PATH_FIXTURE";
        if let Some(base) = std::env::var_os(FIXTURE) {
            let root = PathBuf::from(base);
            let cache = root.join("login-path");
            reexec(
                Some(&cache),
                Some(&root),
                &root.join("fixture-etc"),
                rustix::process::geteuid().as_raw(),
            );
            let path = std::env::var_os("PATH").unwrap();
            let paths: Vec<_> = std::env::split_paths(&path).collect();
            assert_eq!(std::env::var(MARK).unwrap(), STATIC);
            if cache.exists() {
                assert_eq!(paths[0], root.join("custom"));
            } else {
                assert_eq!(paths[0], root.join("inherited"));
            }
            assert!(paths.contains(&root.join(".local/bin")));
            let a = paths
                .iter()
                .position(|p| p == &root.join(".nvm/versions/node/v22.0.0/bin"))
                .unwrap();
            let b = paths
                .iter()
                .position(|p| p == &root.join(".nvm/versions/node/v9.0.0/bin"))
                .unwrap();
            assert!(a < b);
            assert!(!root.join("shell-executed").exists());
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        for d in [
            ".local/bin",
            "inherited",
            ".nvm/versions/node/v9.0.0/bin",
            ".nvm/versions/node/v22.0.0/bin",
        ] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        let shell = base.join("fixture-shell");
        std::fs::write(&shell, "#!/bin/sh\n: > \"$HOME/shell-executed\"\nexit 1\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
        for cached in [false, true] {
            if cached {
                let cache = base.join("login-path");
                std::fs::write(&cache, base.join("custom").as_os_str().as_bytes()).unwrap();
                std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "launch_path::tests::cold_and_cached_start_merge_without_executing_the_users_shell",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", &base)
                .env("SHELL", &shell)
                .env("PATH", base.join("inherited"))
                .env(FIXTURE, &base)
                .current_dir(&base)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!base.join("shell-executed").exists());
        }
    }
}
