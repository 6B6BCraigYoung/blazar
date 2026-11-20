use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::process::Command;

use crate::{
    ExecOutput, ExecSpec, LineStream, NodeTransport, Result, TransportError, TransportKind,
};

/// Run the local DetachedRun wrapper without consulting shell startup files, task
/// environments or the Hub's inherited interpreter, loader and provider settings.
pub fn isolated_local() -> Arc<dyn NodeTransport> {
    Arc::new(IsolatedLocal)
}

struct IsolatedLocal;

fn shell(spec: &ExecSpec) -> Result<Command> {
    let [mode, script] = spec.args.as_slice() else {
        return Err(unexpected_command());
    };
    if spec.program != "bash"
        || mode != "-lc"
        || spec.cwd.is_some()
        || !spec.env.is_empty()
        || !spec.env_unset.is_empty()
        || !spec.env_files.is_empty()
    {
        return Err(unexpected_command());
    }
    let mut cmd = Command::new("/bin/bash");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LC_ALL", "C")
        .current_dir("/")
        .args(["--noprofile", "--norc", "-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in ["HOME", "SSH_AUTH_SOCK"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    Ok(cmd)
}

fn unexpected_command() -> TransportError {
    TransportError::Command {
        code: -1,
        stderr: "本地会话通道只接受 Blazar 的运行目录操作".into(),
    }
}

#[async_trait]
impl NodeTransport for IsolatedLocal {
    fn kind(&self) -> TransportKind {
        TransportKind::Local
    }

    fn target(&self) -> &str {
        "local"
    }

    async fn exec(&self, spec: ExecSpec) -> Result<ExecOutput> {
        crate::run_with_stdin(shell(&spec)?, spec.stdin.as_deref()).await
    }

    async fn spawn_lines(&self, spec: ExecSpec) -> Result<LineStream> {
        crate::pipe_lines(shell(&spec)?.spawn()?)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wrapper_starts_before_shell_profiles_and_inherited_environment() {
        const CHILD: &str = "BLAZAR_FIXTURE_ISOLATED_WRAPPER";
        if std::env::var_os(CHILD).is_some() {
            let out = isolated_local().exec(ExecSpec::new("bash").arg("-lc").arg(
                r#"test "$PWD" = / && test -z "${BASH_ENV+x}${PYTHONPATH+x}${ANTHROPIC_API_KEY+x}${CLAUDE_CODE_OAUTH_TOKEN+x}" && test "$PATH" = "/usr/bin:/bin:/usr/sbin:/sbin""#,
            )).await.unwrap();
            assert_eq!(out.code, 0);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".bash_profile"),
            "touch \"$HOME/profile-loaded\"",
        )
        .unwrap();
        let startup = dir.path().join("startup");
        std::fs::write(&startup, "touch \"$HOME/env-loaded\"").unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "detached::isolated_local::tests::wrapper_starts_before_shell_profiles_and_inherited_environment"])
            .env_clear().env(CHILD, "1").env("HOME", dir.path()).env("BASH_ENV", &startup)
            .env("PATH", dir.path()).env("PYTHONPATH", dir.path())
            .env("ANTHROPIC_API_KEY", "fixture").env("CLAUDE_CODE_OAUTH_TOKEN", "fixture")
            .output().unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        assert!(
            !dir.path().join("profile-loaded").exists() && !dir.path().join("env-loaded").exists()
        );
    }
}
