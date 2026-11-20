use std::path::{Path, PathBuf};

/// The helper must retain its connection to the Hub which admitted the run.
/// Closing or restarting that Hub disconnects even a detached helper.
pub(crate) struct OwnerLease {
    path: PathBuf,
    settings: Vec<u8>,
    #[cfg(unix)]
    directory: tempfile::TempDir,
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
}

impl OwnerLease {
    #[cfg(unix)]
    pub fn bind(settings: Vec<u8>) -> anyhow::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::Builder::new()
            .prefix("blazar-owner-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let path = directory.path().join("owner");
        let listener = tokio::net::UnixListener::bind(&path)?;
        Ok(Self {
            path,
            settings,
            directory,
            listener,
        })
    }

    #[cfg(not(unix))]
    pub fn bind(_settings: Vec<u8>) -> anyhow::Result<Self> {
        anyhow::bail!("原生 Claude 会话需要支持 Unix socket 的笔记本")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn serve(self) {
        #[cfg(unix)]
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let connected =
                tokio::time::timeout(std::time::Duration::from_secs(60), self.listener.accept())
                    .await;
            drop(self.listener);
            drop(self.directory);
            if let Ok(Ok((mut peer, _))) = connected
                && matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        peer.write_all(&self.settings)
                    )
                    .await,
                    Ok(Ok(()))
                )
            {
                // Once the settings are delivered, the socket carries liveness only.
                let _ = peer.read(&mut [0u8; 1]).await;
            }
        }
    }
}
