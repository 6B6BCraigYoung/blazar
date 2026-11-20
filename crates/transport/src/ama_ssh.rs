use std::sync::LazyLock;

/// System OpenSSH for Blazar connections to an account's original AMA on Unix.
pub const AMA_SSH_PROGRAM: &str = "/usr/bin/ssh";

/// An SSH configuration can use `SendEnv *`. Retain only what OpenSSH needs
/// locally for this route before starting either the destination or its proxy.
pub fn set_ama_ssh_environment(cmd: &mut std::process::Command) {
    cmd.env_clear().env("PATH", "/usr/bin:/bin");
    for name in ["HOME", "USER", "LOGNAME", "SSH_AUTH_SOCK", "LANG"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
}

// Both SSH clients authenticate against the user's existing trust configuration.
// The outer client's options do not otherwise reach the implicit ssh -J child.
const BOTH_HOPS: &[&str] = &[
    "BatchMode=yes",
    "NumberOfPasswordPrompts=0",
    "StrictHostKeyChecking=yes",
    "CheckHostIP=no",
    "UpdateHostKeys=no",
    "VerifyHostKeyDNS=no",
    "NoHostAuthenticationForLocalhost=no",
    #[cfg(target_vendor = "apple")]
    "NoHostAuthenticationForProxyCommand=no",
    "PermitLocalCommand=no",
    "ForwardAgent=no",
    "ForwardX11=no",
];

// The default jump is the always-on `ali` hub, which is also where the Hub
// itself is expected to run. `BLAZAR_AMA_VIA=direct` (or empty) drops the hop
// when the Hub can already reach the AMA network directly.
static JUMP: LazyLock<Option<String>> = LazyLock::new(|| {
    let via = std::env::var("BLAZAR_AMA_VIA").unwrap_or_else(|_| "ali".to_owned());
    if via.is_empty() || via == "direct" {
        return None;
    }
    assert!(
        crate::validate_ssh_target(&via).is_ok(),
        "BLAZAR_AMA_VIA 不是有效的 SSH 跳机地址"
    );
    let mut cmd = format!("ProxyCommand={AMA_SSH_PROGRAM} -T -S none");
    for option in BOTH_HOPS.iter().chain(
        [
            "ControlMaster=no",
            "ControlPersist=no",
            "ForkAfterAuthentication=no",
            "StdinNull=no",
            "ClearAllForwardings=yes",
            "RemoteCommand=none",
            "ProxyCommand=none",
        ]
        .iter(),
    ) {
        cmd.push_str(" -o ");
        cmd.push_str(option);
    }
    // OpenSSH's own ProxyJump spelling keeps IPv6 addresses and ports together.
    // Every word other than OpenSSH's built-in forwarding tokens is a constant.
    cmd.push_str(&format!(" -W '[%h]:%p' -- {via}"));
    Some(cmd)
});

/// Options for the two exact notebook account aliases on Unix. Other targets
/// retain their existing transport. The caller supplies a private master socket
/// or `-S none` and can request its own port forwards.
pub fn ama_ssh_options(host: &str) -> Option<&'static [&'static str]> {
    static ROUTE: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        BOTH_HOPS
            .iter()
            .flat_map(|&option| ["-o", option])
            .chain(["-o", "ProxyUseFdpass=no"])
            .chain(JUMP.as_deref().into_iter().flat_map(|jump| ["-o", jump]))
            .collect()
    });
    (cfg!(unix) && matches!(host, "ama-0" | "ama-1")).then(|| ROUTE.as_slice())
}

#[cfg(unix)]
pub(super) fn private_control_dir(requested: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::{Component, PathBuf};

    let absolute = std::path::absolute(requested).ok()?;
    let name = absolute.to_str()?;
    if absolute.file_name().is_none()
        || name.contains(['%', '$'])
        || name.chars().any(char::is_control)
        || absolute.components().any(|c| c == Component::ParentDir)
    {
        return None;
    }
    // These are system aliases on macOS. All subsequent components are
    // inspected by their actual path; no user-controlled symlink is followed.
    #[cfg(target_os = "macos")]
    let absolute = [("/tmp", "/private/tmp"), ("/var", "/private/var")]
        .into_iter()
        .find_map(|(alias, target)| {
            absolute
                .strip_prefix(alias)
                .ok()
                .map(|p| std::path::Path::new(target).join(p))
        })
        .unwrap_or(absolute);
    let uid = nix::unistd::geteuid().as_raw();
    // A multiplex master first binds at the control path plus a temporary
    // 17-byte suffix. Skip reuse if either the final or temporary socket would
    // exceed sun_path; the actual project command can still use the strict route.
    let capacity = std::mem::size_of::<nix::libc::sockaddr_un>()
        - std::mem::offset_of!(nix::libc::sockaddr_un, sun_path);
    let required = absolute.as_os_str().len() + "/b1-ama-0-".len() + 40 + 17 + 1;
    if required > capacity {
        return None;
    }
    let mut path = PathBuf::from("/");
    for component in absolute.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        path.push(name);
        let stat = match fs::symlink_metadata(&path) {
            Ok(stat) => stat,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(_) => return None,
                }
                fs::symlink_metadata(&path).ok()?
            }
            Err(_) => return None,
        };
        if !stat.is_dir() || (stat.uid() != uid && stat.uid() != 0) {
            return None;
        }
        let sticky_system_parent = stat.uid() == 0 && stat.mode() & 0o1000 != 0;
        if stat.mode() & 0o022 != 0 && !sticky_system_parent {
            return None;
        }
        if path == absolute && (stat.uid() != uid || stat.mode() & 0o777 != 0o700) {
            return None;
        }
    }
    Some(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{ExecSpec, SshTransport};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn command(transport: &SshTransport, streaming: bool) -> (String, Vec<String>) {
        let request = ExecSpec::new("true");
        let cmd = if streaming {
            transport.build_streaming(&request)
        } else {
            transport.build(&request)
        }
        .unwrap();
        let cmd = cmd.as_std();
        (
            cmd.get_program().to_str().unwrap().into(),
            cmd.get_args().map(|a| a.to_str().unwrap().into()).collect(),
        )
    }

    fn socket(args: &[String]) -> &str {
        args.windows(2).find(|p| p[0] == "-S").unwrap()[1].as_str()
    }

    #[test]
    fn generic_execution_and_streaming_harden_only_the_exact_account_aliases() {
        for alias in ["ama-0", "ama-1"] {
            for streaming in [true, false] {
                let (program, args) = command(&SshTransport::new(alias), streaming);
                assert_eq!(program, AMA_SSH_PROGRAM);
                assert_eq!(socket(&args), "none");
                assert!(args.iter().any(|o| o == "StrictHostKeyChecking=yes"));
                assert!(
                    args.iter()
                        .any(|o| o.starts_with("ProxyCommand=/usr/bin/ssh ")
                            && o.ends_with(" -W '[%h]:%p' -- ali"))
                );
                assert!(args.iter().all(|o| !o.contains("accept-new")));
            }
        }
        for other in ["ali", "ama-0.example", "ama-2", "user@ama-0", "AMA-0"] {
            assert!(ama_ssh_options(other).is_none());
            let (program, args) = command(&SshTransport::new(other), false);
            assert_eq!(program, "ssh");
            assert!(args.iter().any(|a| a == "StrictHostKeyChecking=accept-new"));
            assert!(
                !args
                    .iter()
                    .any(|a| a.starts_with("ProxyCommand=") || a == "-S")
            );
        }
    }

    #[test]
    fn wildcard_sendenv_cannot_export_inherited_notebook_credentials() {
        let mut fixture = std::process::Command::new("/usr/bin/ssh");
        fixture
            .env("CLAUDE_CODE_OAUTH_TOKEN", "synthetic-secret")
            .env("BLAZAR_HUB_TOKEN", "another-fixture")
            .env("PATH", "/tmp/fixture-path");
        set_ama_ssh_environment(&mut fixture);
        let check = |cmd: &std::process::Command| {
            let allowed = ["HOME", "USER", "LOGNAME", "SSH_AUTH_SOCK", "LANG", "PATH"];
            assert!(
                cmd.get_envs()
                    .all(|(key, _)| allowed.contains(&key.to_str().unwrap()))
            );
            assert!(cmd.get_envs().any(|(key, value)| key == "PATH"
                && value == Some(std::ffi::OsStr::new("/usr/bin:/bin"))));
        };
        check(&fixture);
        let request = ExecSpec::new("true").env("BLAZAR_EXPLICIT_FIXTURE", "remote-value");
        let cmd = SshTransport::new("ama-0").build(&request).unwrap();
        check(cmd.as_std());
        assert!(
            cmd.as_std()
                .get_args()
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("remote-value")
        );
        assert_eq!(
            SshTransport::new("other")
                .build(&request)
                .unwrap()
                .as_std()
                .get_envs()
                .count(),
            0
        );
    }

    #[test]
    fn private_masters_are_versioned_and_separate_even_for_the_same_resolved_host() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().join("controls");
        for host in ["ama-0", "ama-1"] {
            let (_, args) = command(&SshTransport::new(host).multiplexed(&dir), false);
            let expected = format!("b1-{host}-%C");
            assert_eq!(
                Path::new(socket(&args)).file_name().unwrap(),
                expected.as_str()
            );
            assert!(args.iter().any(|a| a == "ControlMaster=auto"));
            assert!(args.iter().all(|a| !a.starts_with("ControlPath=")));
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let (_, legacy) = command(&SshTransport::new("other").multiplexed(&dir), false);
        assert!(
            legacy
                .iter()
                .any(|a| a == &format!("ControlPath={}/%C", dir.display()))
        );
    }

    #[test]
    fn unsafe_or_changed_socket_directories_disable_reuse_without_changing_permissions() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().join("control");
        let victim = temp.path().join("elsewhere");
        fs::create_dir(&victim).unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o755)).unwrap();
        let transport = SshTransport::new("ama-0").multiplexed(&dir);
        assert_ne!(socket(&command(&transport, false).1), "none");
        fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&victim, &dir).unwrap();
        assert_eq!(socket(&command(&transport, false).1), "none");
        assert_eq!(
            fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o755
        );
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(socket(&command(&transport, true).1), "none");
        assert!(private_control_dir(&dir.join("nested")).is_none());
        assert!(!dir.join("nested").exists());
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o777
        );
        assert!(private_control_dir(&temp.path().join("ambiguous-%C")).is_none());
        assert!(private_control_dir(&temp.path().join("x".repeat(104))).is_none());
    }
}
