use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub(crate) fn ssh_command(program: &OsStr) -> Command {
    let mut cmd = Command::new(program);
    cmd.kill_on_drop(true);
    blazar_transport::set_ama_ssh_environment(cmd.as_std_mut());
    if program != OsStr::new(blazar_transport::AMA_SSH_PROGRAM)
        && let Some(path) = std::env::var_os("PATH")
    {
        // Explicitly injected fixture programs simulate the remote shell locally.
        cmd.env("PATH", path);
    }
    cmd
}

pub(crate) struct Master {
    pub child: Child,
    // Taking stdin keeps Child::wait from closing the remote helper's lifetime pipe.
    lease: Option<ChildStdin>,
    directory: tempfile::TempDir,
    host: String,
}

impl Master {
    pub fn start(program: &OsStr, host: &str, remote_command: &str) -> Result<Self> {
        blazar_transport::validate_ssh_target(host)?;
        let directory = tempfile::Builder::new()
            .prefix("blazar-control-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let mut command = ssh_command(program);
        if let Some(options) = blazar_transport::ama_ssh_options(host) {
            command.args(options);
        }
        let mut child = command
            .process_group(0)
            .args(["-M", "-S"])
            .arg(directory.path().join("ssh"))
            .args([
                "-T",
                "-o",
                "ControlPersist=no",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "StdinNull=no",
                "-o",
                "SessionType=default",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "RemoteCommand=none",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=2",
                "--",
                host,
                remote_command,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let master = Self {
            lease: child.stdin.take(),
            child,
            directory,
            host: host.to_owned(),
        };
        ensure!(master.lease.is_some(), "SSH session input is unavailable");
        Ok(master)
    }

    pub(super) fn take_input(&mut self) -> Result<ChildStdin> {
        self.lease
            .take()
            .context("SSH session input is unavailable")
    }

    pub fn output(&mut self) -> Result<tokio::io::Take<BufReader<ChildStdout>>> {
        Ok(BufReader::new(
            self.child
                .stdout
                .take()
                .context("SSH output is unavailable")?,
        )
        .take(32768))
    }

    pub fn socket(&self) -> PathBuf {
        self.directory.path().join("mcp")
    }

    /// OpenSSH normally reconnects directly if a multiplex socket vanishes.
    /// The closed proxy command makes that fallback fail before any network I/O.
    pub fn exec(&self, program: &OsStr, remote_command: &str) -> Result<Child> {
        Ok(ssh_command(program)
            .args(["-F", "/dev/null", "-S"])
            .arg(self.directory.path().join("ssh"))
            .args([
                "-T",
                "-o",
                "ControlMaster=no",
                "-o",
                "ProxyCommand=/usr/bin/false",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "PermitLocalCommand=no",
                "--",
                &self.host,
                remote_command,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?)
    }

    pub async fn forward(
        &mut self,
        program: &OsStr,
        direction: &str,
        listen: &Path,
        target: &Path,
    ) -> Result<()> {
        // Only private socket paths constructed or validated by the bridge reach this control command.
        let mut request = ssh_command(program)
            .args(["-F", "/dev/null", "-S"])
            .arg(self.directory.path().join("ssh"))
            .args(["-O", "forward", "-o", "ExitOnForwardFailure=yes", direction])
            .arg(format!("{}:{}", listen.display(), target.display()))
            .args(["--", &self.host])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let status = tokio::time::timeout(Duration::from_secs(15), request.wait())
            .await
            .context("等待工作区隧道超时")??;
        ensure!(
            status.success() && self.child.try_wait()?.is_none(),
            "SSH 主机未确认工作区隧道"
        );
        Ok(())
    }

    pub async fn close(&mut self) {
        drop(self.lease.take());
        if !matches!(
            tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            self.kill_group();
            let _ = self.child.kill().await;
        }
    }

    fn kill_group(&self) {
        // An unreaped child reserves its PID, which process_group(0) also
        // made our PGID. Once wait/try_wait reaps it, id() is None: never
        // signal a remembered numeric ID which could belong to a new group.
        if let Some(id) = self.child.id() {
            let _ = killpg(Pid::from_raw(id as i32), Signal::SIGKILL);
        }
    }
}

impl Drop for Master {
    fn drop(&mut self) {
        // Cancelling setup can drop this future while ssh's ProxyCommand is
        // still handshaking, before it can notice the loss of the outer ssh.
        self.kill_group();
    }
}

#[cfg(test)]
mod tests;
