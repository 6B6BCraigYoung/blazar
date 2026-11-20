use super::Master;
use crate::workspace_bridge::Tunnel;
use nix::unistd::{Pid, getpgid};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, timeout};

// The production proxy uses /usr/bin/ssh. Add a test-only -F to *both*
// actual clients and record their PIDs before exec, preserving the -W route.
const LAUNCHER: &str = r#"#!/usr/bin/python3 -I
import os
from pathlib import Path
import shlex
import sys
here = Path(__file__).parent
args = sys.argv[1:]
if args[:1] == ["--jump"]:
    args = args[1:]
    assert args[-4:] == ["-W", "[127.0.0.1]:1", "--", "ali"]
    role = "jump"
else:
    prefix = "ProxyCommand=/usr/bin/ssh "
    indexes = [i for i, arg in enumerate(args) if arg.startswith(prefix)]
    assert len(indexes) == 1 and "-M" in args
    i = indexes[0]
    args[i] = "ProxyCommand=" + shlex.quote(__file__) + " --jump " + args[i][len(prefix):]
    role = "master"
(here / role).write_text(str(os.getpid()))
os.execv("/usr/bin/ssh", ["/usr/bin/ssh", "-F", str(here / "ssh.conf"), *args])
"#;

struct Handshake {
    directory: tempfile::TempDir,
    launcher: PathBuf,
    server: TcpListener,
}

impl Handshake {
    async fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("blz-jump-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = server.local_addr().unwrap().port();
        let config = format!(
            "Host ali\n HostName 127.0.0.1\n Port {port}\n\
             Host ama-1\n HostName 127.0.0.1\n Port 1\n\
             Host *\n User fixture\n IdentityAgent none\n IdentityFile none\n\
              PreferredAuthentications none\n GlobalKnownHostsFile /dev/null\n\
              UserKnownHostsFile /dev/null\n CanonicalizeHostname no\n"
        );
        fs::write(directory.path().join("ssh.conf"), config).unwrap();
        let launcher = directory.path().join("ssh-fixture");
        fs::write(&launcher, LAUNCHER).unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            directory,
            launcher,
            server,
        }
    }

    async fn pending(&self) -> TcpStream {
        let (peer, _) = self.server.accept().await.unwrap();
        let mut io = BufReader::new(peer);
        let mut banner = String::new();
        io.read_line(&mut banner).await.unwrap();
        assert!(banner.starts_with("SSH-2.0-OpenSSH_"));
        let pid = |name| {
            let path = self.directory.path().join(name);
            Pid::from_raw(fs::read_to_string(path).unwrap().parse().unwrap())
        };
        let master = pid("master");
        assert_eq!(getpgid(Some(master)).unwrap(), master);
        assert_eq!(getpgid(Some(pid("jump"))).unwrap(), master);
        // Keep the server reachable but silent. The jump cannot see its stdin
        // close until its own transport has completed this handshake.
        io.into_inner()
    }
}

async fn expect_closed(mut peer: TcpStream) {
    let read = timeout(Duration::from_secs(2), peer.read(&mut [0]))
        .await
        .expect("the first-hop SSH outlived its owner");
    match read {
        Ok(0) => {}
        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
        other => panic!("unexpected first-hop bytes or socket error: {other:?}"),
    }
}

#[tokio::test]
async fn cancelling_or_timing_out_a_master_closes_only_its_own_real_ssh_jump() {
    let exercise = async {
        let first = Handshake::new().await;
        let second = Handshake::new().await;
        let mut opening = Box::pin(Tunnel::open(
            first.launcher.as_os_str(),
            "ama-1",
            None,
            "/fixture/config",
        ));
        let first_peer = tokio::select! {
            _ = &mut opening => panic!("tunnel returned before its SSH handshake completed"),
            peer = first.pending() => peer,
        };
        let mut master = Master::start(second.launcher.as_os_str(), "ama-1", "true").unwrap();
        let mut second_peer = second.pending().await;

        drop(opening);
        expect_closed(first_peer).await;
        assert!(master.child.try_wait().unwrap().is_none());
        assert!(
            timeout(Duration::from_millis(100), second_peer.read(&mut [0]))
                .await
                .is_err()
        );

        let before_close = Instant::now();
        master.close().await;
        assert!(before_close.elapsed() >= Duration::from_secs(3));
        assert!(master.child.id().is_none());
        expect_closed(second_peer).await;
    };
    timeout(Duration::from_secs(15), exercise)
        .await
        .expect("isolated OpenSSH lifecycle test timed out");
}
