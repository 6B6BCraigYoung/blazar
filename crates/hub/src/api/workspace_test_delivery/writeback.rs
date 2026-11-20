use super::*;
use blazar_mcp::workspace::test_task::TestTask;
use std::collections::BTreeMap;
use std::fs::Metadata;

pub(super) type ReviewFiles = BTreeMap<String, Metadata>;
const DENIED: &str = "当前会话未获准将隔离 Shell 的改动写回这个工作区";

/// Called only inside the ordinary registered-test admission check (which already
/// enforces default mode, normal prompts, and read / command permissions).
#[cfg(test)]
pub(crate) fn allows_file_edits(spec: &blazar_runtime::SessionSpec) -> bool {
    !spec.disallowed_tools.iter().any(|rule| {
        matches!(
            rule.strip_prefix("mcp__blazar__").unwrap_or(rule),
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
        )
    })
}

async fn permitted(db: &mut SqliteConnection, sid: SessionId) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM workspace_test_sessions WHERE id=? AND workspace_shell_writeback_allowed=1)",
    )
    .bind(sid.to_string())
    .fetch_one(db)
    .await?)
}

#[cfg(test)]
pub(crate) async fn capture_for_review(st: &Shared, sid: SessionId, grant: &str) -> Result<Target> {
    capture(st, sid, grant).await?.pin_vm_source(st, true).await
}

enum Staged<'a> {
    Local(blazar_vfs::ReviewedWrite),
    Remote(crate::workspace_bridge::RemoteStage<'a>),
}

impl Target {
    pub(crate) fn remote_vm_source(&self) -> Option<Arc<crate::workspace_bridge::VmSource>> {
        self.remote_source.clone()
    }

    /// Open SSH only for a VM action explicitly requested by the notebook user.
    pub(crate) async fn pin_vm_source(self, st: &Shared, writable: bool) -> Result<Self> {
        self.pin_source(st, writable, None).await
    }

    #[cfg(test)]
    pub(crate) async fn pin_test_vm_source(
        self,
        st: &Shared,
        writable: bool,
        program: &std::ffi::OsStr,
    ) -> Result<Self> {
        self.pin_source(st, writable, Some(program)).await
    }

    async fn pin_source(
        mut self,
        st: &Shared,
        writable: bool,
        _fixture_ssh: Option<&std::ffi::OsStr>,
    ) -> Result<Self> {
        let profile = self.profile()?;
        ensure!(
            profile.is_notebook_vm(),
            "本次操作需要已登记的笔记本 VM 环境"
        );
        ensure!(
            self.remote_source.is_none() && self.review_files.is_none(),
            "工作区来源已固定"
        );
        self.recheck(st).await?;
        if writable {
            ensure!(self.can_apply(st).await?, "{DENIED}");
        }
        if self.local_source() {
            if !writable {
                return Ok(self);
            }
            return self.pin_local_versions(profile).await;
        }
        let open = async {
            #[cfg(test)]
            if let Some(program) = _fixture_ssh {
                return crate::workspace_bridge::VmSource::open_test(
                    program,
                    &self.scope.source,
                    &self.scope.root,
                    &self.scope.protected.paths,
                    &profile,
                    writable,
                )
                .await;
            }
            ensure!(
                st.services == crate::services::Services::Interactive,
                "离线服务不能连接 SSH 工作区"
            );
            crate::workspace_bridge::VmSource::open(
                &self.scope.source,
                &self.scope.root,
                &self.scope.protected.paths,
                &profile,
                writable,
            )
            .await
        }
        .await?;
        self.recheck(st).await?;
        if writable {
            ensure!(self.can_apply(st).await?, "{DENIED}");
        }
        self.watch_vm_source(st, &open, writable);
        self.remote_source = Some(open);
        Ok(self)
    }

    fn watch_vm_source(
        &self,
        st: &Shared,
        source: &Arc<crate::workspace_bridge::VmSource>,
        writable: bool,
    ) {
        // This snapshot predates attachment of the SSH stream. The watcher must
        // never keep the source, chat process or Hub alive on its own.
        let target = self.clone();
        let st = Arc::downgrade(st);
        let source = Arc::downgrade(source);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Some(source) = source.upgrade() else {
                    return;
                };
                let Some(st) = st.upgrade() else {
                    source.revoke().await;
                    return;
                };
                if !source.active() {
                    return;
                }
                let allowed = tokio::time::timeout(Duration::from_secs(3), async {
                    if writable {
                        target.can_apply(&st).await
                    } else {
                        target.recheck(&st).await.map(|()| true)
                    }
                })
                .await;
                if !matches!(allowed, Ok(Ok(true))) {
                    source.revoke().await;
                    return;
                }
            }
        });
    }

    async fn pin_local_versions(mut self, profile: TestTask) -> Result<Self> {
        let root = self.local_root().context(DENIED)?;

        // Pin file versions before execution as well as their contents when the VM
        // archives them. A different inode with identical bytes must not receive a patch.
        let versions = tokio::task::spawn_blocking(move || -> Result<ReviewFiles> {
            root.checked_root()?;
            let mut versions = BTreeMap::new();
            for path in profile.files {
                let meta = root
                    .scoped_file_metadata(&path)
                    .context("清单文件已变化或无法核验")?;
                versions.insert(path, meta);
            }
            root.checked_root()?;
            Ok(versions)
        })
        .await??;
        self.review_files = Some(Arc::new(versions));
        Ok(self)
    }
    fn profile(&self) -> Result<TestTask> {
        let profile: TestTask = serde_json::from_str(self.registered_profile())?;
        profile.validate()?;
        Ok(profile)
    }

    pub(crate) async fn can_apply(&self, st: &Shared) -> Result<bool> {
        if !self.profile()?.is_notebook_vm() {
            return Ok(false);
        }
        self.recheck(st).await?;
        let mut db = st.db.pool().acquire().await?;
        permitted(&mut db, self.sid).await
    }

    pub(crate) async fn apply_change(
        &self,
        st: &Shared,
        path: &str,
        before: &str,
        after: &str,
    ) -> Result<()> {
        ensure!(self.can_apply(st).await?, "{DENIED}");
        let staged = if let Some(source) = &self.remote_source {
            Staged::Remote(source.stage(path, before, after).await?)
        } else {
            let version = self
                .review_files
                .as_ref()
                .and_then(|files| files.get(path))
                .context("此文件不在本次审核的原始清单中")?
                .clone();
            let root = self.local_root().context(DENIED)?;
            let path = path.to_owned();
            let (before, after) = (before.to_owned(), after.to_owned());
            // This prepares a private temporary file under the same editor lock. No
            // published file changes when preparation fails, or when the request ends.
            Staged::Local(
                tokio::task::spawn_blocking(move || {
                    root.prepare_reviewed_text(&path, &version, &before, &after)
                })
                .await??,
            )
        };
        let live = self.checked_live(st).await?;
        let state = live.state.lock().await;
        ensure!(input_open(&state), "{CHANGED}");
        let process = tokio::time::timeout(Duration::from_secs(3), live.run.probe()).await??;
        ensure!(
            matches!(
                process,
                RunState::Alive {
                    input_replaced: false,
                    ..
                }
            ),
            "{CHANGED}"
        );
        let running = st.running.read().await;
        ensure!(
            running
                .get(&self.sid)
                .is_some_and(|r| r.workspace_id == self.scope.workspace
                    && !r.task.is_finished()
                    && r.live.as_ref().is_some_and(|now| Arc::ptr_eq(&live, now))),
            "{CHANGED}"
        );
        let mut tx = tokio::time::timeout(
            Duration::from_secs(3),
            st.db.pool().begin_with("BEGIN IMMEDIATE"),
        )
        .await??;
        self.check_scope(&mut tx).await?;
        ensure!(permitted(&mut tx, self.sid).await?, "{DENIED}");
        // Do not detach publication to a background worker: it must finish under
        // these live/DB guards. Staging and content verification already ran off-lock.
        match staged {
            Staged::Local(staged) => staged.publish()?,
            Staged::Remote(staged) => staged.publish().await?,
        }
        tx.commit()
            .await
            .context("文件已写入，但未能确认授权事务结束，请检查文件")?;
        Ok(())
    }
}
