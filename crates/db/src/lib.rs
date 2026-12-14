use std::path::Path;
use std::str::FromStr;

use blazar_core_types::{
    ActivityState, ApprovalId, EntryKind, NormalizedEntry, SessionId, WorkspaceId,
};
use chrono::Utc;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

pub type Result<T> = std::result::Result<T, Error>;

mod approvals;
mod denials;
mod migration_guard;
mod privacy;
pub use approvals::ApprovalResponse;
pub use denials::DenialDecision;
pub use privacy::ensure_private_dir;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("保护数据库文件失败: {0}")]
    Io(#[from] std::io::Error),

    #[error("数据库错误: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("迁移失败: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("数据库迁移已停止：{0}。请先备份数据库并人工检查迁移记录")]
    MigrationHistory(String),

    #[error(
        "发现旧版任务数据（{tasks} 条任务、{leases} 条租约），已停止升级以保护数据。请先完整备份数据库，再进行人工任务迁移"
    )]
    LegacyTaskData { tasks: i64, leases: i64 },

    #[error("事件负载序列化失败: {0}")]
    Json(#[from] serde_json::Error),

    #[error("审批记录无效: {0}")]
    InvalidApproval(String),

    #[error("库里的标识符不是合法 UUID: {0}")]
    BadId(#[from] sqlx::types::uuid::Error),
}

#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Replay an existing database without creating or migrating the main database.
    pub async fn open_read_only(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new().filename(path).read_only(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Ok(Self { pool })
    }

    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        privacy::prepare_database(path)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(10))
            .foreign_keys(true);
        // 连上以后不能再开关这几个文件：关掉任何一个 fd 都会丢掉本进程在它上面的 POSIX 锁，
        // 外部进程随后打开库会把 -shm 当成没人用而重置，正在映射它的连接就会 SIGBUS。
        // 新建的 -wal/-shm 由 SQLite 照抄主库的 0600，已有的在上面 prepare_database 里收紧过。
        Self::connect(options).await
    }

    pub async fn open_in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .expect("内存 DSN 应始终有效")
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let db = Self { pool };
        db.migrate().await?;
        Ok(db)
    }

    async fn connect(options: SqliteConnectOptions) -> Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await?;
        let db = Self { pool };
        db.migrate().await?;
        Ok(db)
    }

    async fn migrate(&self) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let migrator = migration_guard::compatible_migrator(&mut tx).await?;
        migration_guard::protect_legacy_tasks(&mut tx).await?;
        migrator.run_direct(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn append_event(
        &self,
        session_id: SessionId,
        workspace_id: WorkspaceId,
        entry: &NormalizedEntry,
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        write_event(&mut tx, session_id, workspace_id, entry).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn begin_write(&self) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }

    pub async fn record_line(
        &self,
        session_id: SessionId,
        workspace_id: WorkspaceId,
        entries: &[NormalizedEntry],
        approvals: &[NewApproval],
        new_offset: u64,
    ) -> Result<()> {
        self.record_line_settled(
            session_id,
            workspace_id,
            entries,
            approvals,
            new_offset,
            &[],
        )
        .await
    }

    /// Like [`Self::record_line`], but entries whose `seq` is in `settled` are
    /// stored without touching the workspace's activity. The hub uses this for
    /// stragglers that arrive after a turn has already finished (a cancelled
    /// approval, the aborted tool's result) so they can't mark the workspace
    /// running again.
    pub async fn record_line_settled(
        &self,
        session_id: SessionId,
        workspace_id: WorkspaceId,
        entries: &[NormalizedEntry],
        approvals: &[NewApproval],
        new_offset: u64,
        settled: &[u64],
    ) -> Result<()> {
        let mut tx = self.begin_write().await?;
        let now = Utc::now().to_rfc3339();
        for a in approvals {
            let mut req = a.request.clone();
            approvals::strip_response(&mut req);

            if let serde_json::Value::Object(_) = req {
                let mut k = EntryKind::Approval {
                    id: a.id,
                    request: req,
                };
                blazar_core_types::sanitize::sanitize(&mut k);
                let EntryKind::Approval { request, .. } = k else {
                    unreachable!()
                };
                req = request;
            }
            let inserted = sqlx::query(
                "INSERT INTO approvals (id, session_id, workspace_id, request, provider_request_id,
                                        src_offset, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT DO NOTHING",
            )
            .bind(a.id.to_string())
            .bind(session_id.to_string())
            .bind(workspace_id.to_string())
            .bind(serde_json::to_string(&req)?)
            .bind(&a.provider_request_id)
            .bind(i64::try_from(a.src_offset).unwrap_or(i64::MAX))
            .bind(&now)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                let owner: Option<String> =
                    sqlx::query_scalar("SELECT session_id FROM approvals WHERE id = ?1")
                        .bind(a.id.to_string())
                        .fetch_optional(&mut *tx)
                        .await?;
                if owner.as_deref() != Some(session_id.to_string().as_str()) {
                    tracing::warn!(
                        target: "blazar::db",
                        "审批 {} 与会话 {owner:?} 的已有审批撞了 id，会话 {session_id} 的这条没有入库",
                        a.id
                    );
                }
            }
        }
        for e in entries {
            if let EntryKind::ApprovalResolved {
                id,
                decision: blazar_core_types::ApprovalDecision::Cancelled,
            } = &e.kind
            {
                sqlx::query(
                    "UPDATE approvals SET decision = 'cancelled', decided_at = ?1
                     WHERE id = ?2 AND session_id = ?3 AND decision IS NULL",
                )
                .bind(&now)
                .bind(id.to_string())
                .bind(session_id.to_string())
                .execute(&mut *tx)
                .await?;
            }
            write_event_with(
                &mut tx,
                session_id,
                workspace_id,
                e,
                !settled.contains(&e.seq),
            )
            .await?;
        }
        sqlx::query("UPDATE sessions SET out_offset = ?1 WHERE id = ?2")
            .bind(i64::try_from(new_offset).unwrap_or(i64::MAX))
            .bind(session_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn decide_approval(
        &self,
        id: ApprovalId,
        decision: &str,
        decided_by: Option<&str>,
    ) -> Result<Option<PendingApproval>> {
        let mut tx = self.begin_write().await?;
        let n = sqlx::query(
            "UPDATE approvals SET decision = ?1, decided_at = ?2, decided_by = ?3
             WHERE id = ?4 AND decision IS NULL",
        )
        .bind(decision)
        .bind(Utc::now().to_rfc3339())
        .bind(decided_by)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let row = if n == 1 {
            fetch_approval(&mut tx, id).await?
        } else {
            None
        };
        tx.commit().await?;
        Ok(row)
    }

    /// Whether this session already stored an approval under `id`.
    pub async fn session_has_approval(
        &self,
        session_id: SessionId,
        id: ApprovalId,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM approvals WHERE session_id = ?1 AND id = ?2)",
        )
        .bind(session_id.to_string())
        .bind(id.to_string())
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn mark_approval_delivered(&self, id: ApprovalId) -> Result<()> {
        sqlx::query("UPDATE approvals SET delivered_at = ?1 WHERE id = ?2")
            .bind(Utc::now().to_rfc3339())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn undelivered_approvals(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<PendingApproval>> {
        let mut tx = self.pool.begin().await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE session_id = ?1
               AND decision IN ('allow', 'deny') AND delivered_at IS NULL",
        )
        .bind(session_id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(a) = fetch_approval(&mut tx, ApprovalId(id.parse()?)).await? {
                out.push(a);
            }
        }
        Ok(out)
    }

    pub async fn pending_approvals(
        &self,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Vec<PendingApproval>> {
        let mut tx = self.pool.begin().await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE (decision IS NULL
                OR (decision IN ('allow', 'deny') AND delivered_at IS NULL
                    AND EXISTS (SELECT 1 FROM sessions s WHERE s.id = approvals.session_id AND s.status = 'running')))
               AND (?1 IS NULL OR workspace_id = ?1) ORDER BY created_at",
        )
        .bind(workspace_id.map(|w| w.to_string()))
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(a) = fetch_approval(&mut tx, ApprovalId(id.parse()?)).await? {
                out.push(a);
            }
        }
        Ok(out)
    }

    pub async fn abort_open_approvals(&self, session_id: SessionId) -> Result<u64> {
        Ok(sqlx::query(
            "UPDATE approvals SET decision = 'aborted', decided_at = ?1
             WHERE session_id = ?2 AND decision IS NULL",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(session_id.to_string())
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    pub async fn max_seq(&self, session_id: SessionId) -> Result<u64> {
        let n: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM events WHERE session_id = ?1")
                .bind(session_id.to_string())
                .fetch_one(&self.pool)
                .await?;
        Ok(u64::try_from(n.unwrap_or(0)).unwrap_or(0))
    }

    pub async fn events_since(
        &self,
        session_id: SessionId,
        after_seq: u64,
    ) -> Result<Vec<NormalizedEntry>> {
        let rows = sqlx::query(
            "SELECT events.* FROM events
             WHERE session_id = ?1 AND seq > ?2
             ORDER BY seq",
        )
        .bind(session_id.to_string())
        .bind(i64::try_from(after_seq).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let payload: String = row.try_get("payload")?;
                let ts: String = row.try_get("ts")?;
                let seq: i64 = row.try_get("seq")?;
                Ok(NormalizedEntry {
                    seq: u64::try_from(seq).unwrap_or(0),
                    ts: chrono::DateTime::parse_from_rfc3339(&ts)
                        .map(|t| t.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    // Read-only replays can predate the subagent migration.
                    parent_tool_use_id: match row.try_get::<Option<String>, _>("parent_tool_id") {
                        Ok(value) => value.map(blazar_core_types::ToolId),
                        Err(sqlx::Error::ColumnNotFound(_)) => None,
                        Err(error) => return Err(error.into()),
                    },
                    kind: serde_json::from_str::<EntryKind>(&payload)?,
                })
            })
            .collect()
    }

    pub async fn workspace_activity(&self, workspace_id: WorkspaceId) -> Result<ActivityState> {
        let row = sqlx::query("SELECT activity FROM workspaces WHERE id = ?1")
            .bind(workspace_id.to_string())
            .fetch_one(&self.pool)
            .await?;
        let value: String = row.try_get("activity")?;
        Ok(parse_activity(&value))
    }
}

fn activity_str(state: ActivityState) -> &'static str {
    match state {
        ActivityState::AwaitingApproval => "awaiting_approval",
        ActivityState::Errored => "errored",
        ActivityState::Completed => "completed",
        ActivityState::Running => "running",
        ActivityState::Idle => "idle",
    }
}

fn parse_activity(value: &str) -> ActivityState {
    match value {
        "awaiting_approval" => ActivityState::AwaitingApproval,
        "errored" => ActivityState::Errored,
        "completed" => ActivityState::Completed,
        "running" => ActivityState::Running,
        _ => ActivityState::Idle,
    }
}

#[derive(Debug, Clone)]
pub struct NewApproval {
    pub id: ApprovalId,
    pub provider_request_id: String,

    pub src_offset: u64,
    pub request: serde_json::Value,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PendingApproval {
    pub id: ApprovalId,
    pub session_id: SessionId,
    pub workspace_id: Option<String>,
    pub provider_request_id: Option<String>,
    pub src_offset: Option<u64>,

    pub request: serde_json::Value,
    pub decision: Option<String>,
    #[serde(skip)]
    pub response: Option<ApprovalResponse>,
    #[serde(skip)]
    pub delivered: bool,
    pub created_at: String,
}

async fn fetch_approval(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: ApprovalId,
) -> Result<Option<PendingApproval>> {
    let Some(r) = sqlx::query(
        "SELECT id, session_id, workspace_id, provider_request_id, src_offset, request,
                decision, delivered_at, created_at FROM approvals WHERE id = ?1",
    )
    .bind(id.to_string())
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    let sid: String = r.try_get("session_id")?;
    let mut request = serde_json::from_str(&r.try_get::<String, _>("request")?)?;
    let response = approvals::take_response(&mut request);
    Ok(Some(PendingApproval {
        id,
        session_id: SessionId(sid.parse()?),
        workspace_id: r.try_get("workspace_id")?,
        provider_request_id: r.try_get("provider_request_id")?,
        src_offset: r
            .try_get::<Option<i64>, _>("src_offset")?
            .and_then(|v| u64::try_from(v).ok()),
        request,
        decision: r.try_get("decision")?,
        response,
        delivered: r.try_get::<Option<String>, _>("delivered_at")?.is_some(),
        created_at: r.try_get("created_at")?,
    }))
}

/// Record an event alongside its caller's other changes in the same writer transaction.
pub async fn write_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: SessionId,
    workspace_id: WorkspaceId,
    entry: &NormalizedEntry,
) -> Result<()> {
    write_event_with(tx, session_id, workspace_id, entry, true).await
}

async fn write_event_with(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: SessionId,
    workspace_id: WorkspaceId,
    entry: &NormalizedEntry,
    touch_activity: bool,
) -> Result<()> {
    let mut kind = entry.kind.clone();
    blazar_core_types::sanitize::sanitize(&mut kind);
    let payload = serde_json::to_string(&kind)?;
    sqlx::query(
        "INSERT INTO events (session_id, seq, ts, payload, parent_tool_id) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (session_id, seq) DO NOTHING",
    )
    .bind(session_id.to_string())
    .bind(i64::try_from(entry.seq).unwrap_or(i64::MAX))
    .bind(entry.ts.to_rfc3339())
    .bind(&payload)
    .bind(entry.parent_tool_use_id.as_ref().map(|p| p.0.clone()))
    .execute(&mut **tx)
    .await?;

    let mut activity = ActivityState::from_entry(&kind).filter(|_| touch_activity);
    // Only a new prompt can restart an ended session; anything else that maps
    // to "running" (a late tool result, a voided approval) is history.
    if activity == Some(ActivityState::Running)
        && !matches!(
            kind,
            EntryKind::UserMessage { .. } | EntryKind::InputConsumed { .. }
        )
    {
        let ended: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1 AND status != 'running')",
        )
        .bind(session_id.to_string())
        .fetch_one(&mut **tx)
        .await?;
        if ended {
            activity = None;
        }
    }
    if let Some(mut activity) = activity {
        if activity == ActivityState::Running {
            let still: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM approvals WHERE workspace_id = ?1
                   AND (decision IS NULL OR (decision IN ('allow','deny') AND delivered_at IS NULL
                       AND EXISTS (SELECT 1 FROM sessions s WHERE s.id = approvals.session_id AND s.status = 'running')))",
            )
            .bind(workspace_id.to_string())
            .fetch_one(&mut **tx)
            .await?;
            if still > 0 {
                activity = ActivityState::AwaitingApproval;
            }
        }
        sqlx::query("UPDATE workspaces SET activity = ?1, last_active_at = ?2 WHERE id = ?3")
            .bind(activity_str(activity))
            .bind(Utc::now().to_rfc3339())
            .bind(workspace_id.to_string())
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use blazar_core_types::{NodeId, Outcome, ToolId};

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn private_directory_does_not_change_existing_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("shared");
        let app = parent.join("blazar");
        std::fs::create_dir_all(&app).unwrap();
        set_mode(&parent, 0o755);
        set_mode(&app, 0o755);
        ensure_private_dir(&app).unwrap();
        assert_eq!(mode(&app), 0o700);
        assert_eq!(mode(&parent), 0o755);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn database_and_sidecars_are_private_without_changing_parent_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("shared");
        std::fs::create_dir(&parent).unwrap();
        set_mode(&parent, 0o755);
        let path = parent.join("blazar.sqlite");
        let db = Db::open(&path).await.unwrap();
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(
                mode(&parent.join(format!("blazar.sqlite{suffix}"))),
                0o600,
                "{suffix}"
            );
        }
        assert_eq!(mode(&parent), 0o755);
        db.pool().close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_database_and_sidecar_permissions_are_restricted_on_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("blazar.sqlite");
        let first = Db::open(&path).await.unwrap();
        for suffix in ["", "-wal", "-shm"] {
            set_mode(&temp.path().join(format!("blazar.sqlite{suffix}")), 0o644);
        }
        let second = Db::open(&path).await.unwrap();
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(
                mode(&temp.path().join(format!("blazar.sqlite{suffix}"))),
                0o600,
                "{suffix}"
            );
        }
        second.pool().close().await;
        first.pool().close().await;
    }

    const SHM_PROBE: &str = "BLAZAR_SHM_PROBE";

    /// 只在被下面的测试作为子进程拉起时干活：试着独占 -shm 的 DMS 锁字节，拿到了就说明锁丢了。
    #[cfg(unix)]
    #[test]
    fn shm_lock_probe() {
        let Ok(shm) = std::env::var(SHM_PROBE) else {
            return;
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(shm)
            .unwrap();
        let lock = libc::flock {
            l_type: libc::F_WRLCK as _,
            l_whence: libc::SEEK_SET as _,
            l_start: 128,
            l_len: 1,
            l_pid: 0,
        };
        let got = nix::fcntl::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            nix::fcntl::FcntlArg::F_SETLK(&lock),
        )
        .is_ok();
        assert!(!got, "外部进程拿到了 -shm 的 DMS 锁，打开库的进程已经丢锁");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_keeps_sqlite_shm_lock_for_other_processes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("blazar.sqlite");
        let db = Db::open(&path).await.unwrap();
        sqlx::query("SELECT count(*) FROM sqlite_master")
            .execute(db.pool())
            .await
            .unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::shm_lock_probe", "--quiet"])
            .env(SHM_PROBE, temp.path().join("blazar.sqlite-shm"))
            .status()
            .unwrap();
        assert!(
            status.success(),
            "打开库以后外部进程不该拿到 -shm 的 DMS 锁"
        );
        db.pool().close().await;
    }

    async fn fixture(db: &Db) -> (WorkspaceId, SessionId) {
        let now = Utc::now().to_rfc3339();
        let node = NodeId::new();
        let workspace = WorkspaceId::new();
        let session = SessionId::new();

        sqlx::query(
            "INSERT INTO nodes (id, name, transport, created_at) VALUES (?1,'local','local',?2)",
        )
        .bind(node.to_string())
        .bind(&now)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO workspaces (id, node_id, name, path, created_at)
             VALUES (?1, ?2, 'w', '/tmp/w', ?3)",
        )
        .bind(workspace.to_string())
        .bind(node.to_string())
        .bind(&now)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, runtime_kind, created_at)
             VALUES (?1, ?2, 'claude_cli', ?3)",
        )
        .bind(session.to_string())
        .bind(workspace.to_string())
        .bind(&now)
        .execute(db.pool())
        .await
        .unwrap();

        (workspace, session)
    }

    fn entry(seq: u64, kind: EntryKind) -> NormalizedEntry {
        NormalizedEntry {
            seq,
            ts: Utc::now(),
            parent_tool_use_id: None,
            kind,
        }
    }

    #[tokio::test]
    async fn migrations_apply() {
        Db::open_in_memory().await.expect("迁移应成功");
    }

    /// 0072 indexes event kinds and totals token usage for events that are
    /// already stored, then keeps the totals current for new ones.
    #[tokio::test]
    async fn events_type_migration_backfills_existing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        {
            let options = SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .unwrap();
            let mut before = sqlx::migrate!("./migrations");
            before.migrations.to_mut().retain(|m| m.version < 72);
            before.run(&pool).await.unwrap();
            for sql in [
                "INSERT INTO nodes (id, name, transport, created_at) VALUES ('n', 'local', 'local', '0')",
                "INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES ('w', 'n', 'w', '/w', '0')",
                "INSERT INTO sessions (id, workspace_id, runtime_kind, created_at) VALUES ('a', 'w', 'claude', '0')",
                "INSERT INTO sessions (id, workspace_id, runtime_kind, created_at) VALUES ('b', 'w', 'codex', '0')",
                "INSERT INTO sessions (id, workspace_id, runtime_kind, created_at) VALUES ('c', 'w', 'claude', '0')",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            let finished = EntryKind::Finished(Outcome::Success {
                text: Some("token_usage".into()),
                usage: Some(blazar_core_types::TokenUsage {
                    input: 1000,
                    cost_usd: Some(5.0),
                    ..Default::default()
                }),
                denied: Vec::new(),
                denials: Vec::new(),
            });
            let events = [
                (
                    "a",
                    serde_json::to_string(&usage_of(10, Some(0.25))).unwrap(),
                ),
                (
                    "a",
                    serde_json::to_string(&usage_of(20, Some(0.5))).unwrap(),
                ),
                ("a", serde_json::to_string(&finished).unwrap()),
                ("b", serde_json::to_string(&usage_of(7, None)).unwrap()),
                (
                    "c",
                    serde_json::to_string(&EntryKind::AssistantMessage {
                        text: "token_usage".into(),
                    })
                    .unwrap(),
                ),
                ("c", "not json at all".to_owned()),
            ];
            for (seq, (sid, payload)) in events.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO events (session_id, seq, ts, payload) VALUES (?1, ?2, '0', ?3)",
                )
                .bind(sid)
                .bind(i64::try_from(seq).unwrap())
                .bind(payload)
                .execute(&pool)
                .await
                .unwrap();
            }
            pool.close().await;
        }

        let db = Db::open(&path).await.unwrap();
        let totals = || async {
            sqlx::query_as::<_, (String, i64, i64, i64, i64, f64)>(
                "SELECT session_id, calls, input, output, cache_read, cost_usd FROM session_usage ORDER BY session_id",
            )
            .fetch_all(db.pool())
            .await
            .unwrap()
        };
        assert_eq!(
            totals().await,
            vec![
                ("a".to_owned(), 2, 30, 4, 6, 0.75),
                ("b".to_owned(), 1, 7, 2, 3, 0.0),
            ]
        );
        let kinds: Vec<Option<String>> =
            sqlx::query_scalar("SELECT type FROM events ORDER BY session_id, seq")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(
            kinds,
            [
                Some("token_usage"),
                Some("token_usage"),
                Some("finished"),
                Some("token_usage"),
                Some("assistant_message"),
                None
            ]
            .map(|k| k.map(str::to_owned))
        );
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT payload FROM events WHERE session_id = 'a' AND type = 'finished'",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert!(
            plan.iter().any(|p| p.3.contains("idx_events_session_type")),
            "{plan:?}"
        );

        // New events keep the totals current; a replayed seq does not count twice.
        for seq in [100, 100, 101] {
            sqlx::query(
                "INSERT INTO events (session_id, seq, ts, payload) VALUES ('c', ?1, '0', ?2)
                         ON CONFLICT (session_id, seq) DO NOTHING",
            )
            .bind(seq)
            .bind(serde_json::to_string(&usage_of(5, Some(1.5))).unwrap())
            .execute(db.pool())
            .await
            .unwrap();
        }
        assert_eq!(
            totals().await.last().cloned(),
            Some(("c".to_owned(), 2, 10, 4, 6, 3.0))
        );
    }

    fn usage_of(input: u64, cost: Option<f64>) -> EntryKind {
        EntryKind::TokenUsage(blazar_core_types::TokenUsage {
            input,
            output: 2,
            cache_read: 3,
            cache_creation: 4,
            cost_usd: cost,
            context: None,
            window: None,
        })
    }

    #[tokio::test]
    async fn events_replay_from_seq() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, session) = fixture(&db).await;

        for i in 1..=5 {
            let e = entry(
                i,
                EntryKind::AssistantMessage {
                    text: format!("m{i}"),
                },
            );
            db.append_event(session, ws, &e).await.unwrap();
        }

        let replay = db.events_since(session, 2).await.unwrap();
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[0].seq, 3);
    }

    #[tokio::test]
    async fn events_replay_preserves_parent_tool_ids() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, session) = fixture(&db).await;
        let parent = ToolId("tool-parent".into());
        let mut nested = entry(
            1,
            EntryKind::AssistantMessage {
                text: "子任务结果".into(),
            },
        );
        nested.parent_tool_use_id = Some(parent.clone());
        db.append_event(session, ws, &nested).await.unwrap();
        db.append_event(
            session,
            ws,
            &entry(
                2,
                EntryKind::AssistantMessage {
                    text: "主任务结果".into(),
                },
            ),
        )
        .await
        .unwrap();

        let replay = db.events_since(session, 0).await.unwrap();
        assert_eq!(replay[0].parent_tool_use_id, Some(parent));
        assert_eq!(replay[1].parent_tool_use_id, None);
    }

    #[tokio::test]
    async fn seq_zero_replays_everything() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, session) = fixture(&db).await;

        for i in 1..=3 {
            db.append_event(
                session,
                ws,
                &entry(
                    i,
                    EntryKind::AssistantMessage {
                        text: format!("m{i}"),
                    },
                ),
            )
            .await
            .unwrap();
        }

        let all = db.events_since(session, 0).await.unwrap();
        assert_eq!(all.len(), 3, "after_seq=0 必须返回全部，含第一条");
        assert_eq!(all[0].seq, 1);
    }

    #[tokio::test]
    async fn append_is_idempotent_on_replay() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, session) = fixture(&db).await;
        let e = entry(
            1,
            EntryKind::AssistantMessage {
                text: "once".into(),
            },
        );

        db.append_event(session, ws, &e).await.unwrap();
        db.append_event(session, ws, &e).await.unwrap();

        assert_eq!(db.events_since(session, 0).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn approval_drives_workspace_badge() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, session) = fixture(&db).await;

        db.append_event(
            session,
            ws,
            &entry(
                1,
                EntryKind::ToolUse {
                    id: ToolId("t1".into()),
                    name: "Bash".into(),
                    input: serde_json::Value::Null,
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            db.workspace_activity(ws).await.unwrap(),
            ActivityState::Running
        );

        db.append_event(
            session,
            ws,
            &entry(
                2,
                EntryKind::Approval {
                    id: blazar_core_types::ApprovalId::new(),
                    request: serde_json::json!({ "command": "rm -rf /" }),
                },
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            db.workspace_activity(ws).await.unwrap(),
            ActivityState::AwaitingApproval
        );
    }

    #[tokio::test]
    async fn token_usage_does_not_disturb_badge() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, session) = fixture(&db).await;

        db.append_event(
            session,
            ws,
            &entry(
                1,
                EntryKind::Finished(Outcome::Success {
                    text: Some("done".into()),
                    usage: None,
                    denied: Vec::new(),
                    denials: Vec::new(),
                }),
            ),
        )
        .await
        .unwrap();
        db.append_event(
            session,
            ws,
            &entry(2, EntryKind::TokenUsage(Default::default())),
        )
        .await
        .unwrap();

        assert_eq!(
            db.workspace_activity(ws).await.unwrap(),
            ActivityState::Completed
        );
    }

    #[tokio::test]
    async fn concurrent_writers_on_a_real_wal_file_never_lose_events() {
        let root = tempfile::tempdir().unwrap();
        ensure_private_dir(root.path()).unwrap();
        let path = root.path().join("blazar.sqlite");
        let db = Db::open(&path).await.unwrap();
        let (ws, s1) = fixture(&db).await;
        let s2 = SessionId::new();
        sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, created_at) VALUES (?1, ?2, 'claude_cli', 't')")
            .bind(s2.to_string()).bind(ws.to_string()).execute(db.pool()).await.unwrap();

        let mut tasks = Vec::new();
        for sid in [s1, s2] {
            for chunk in 0..4u64 {
                let db = db.clone();
                tasks.push(tokio::spawn(async move {
                    for i in 0..50u64 {
                        let seq = chunk * 50 + i + 1;
                        db.record_line(
                            sid,
                            ws,
                            &[entry(
                                seq,
                                EntryKind::AssistantMessage {
                                    text: format!("m{seq}"),
                                },
                            )],
                            &[],
                            seq * 10,
                        )
                        .await
                        .expect("并发写不能报 database is locked");
                    }
                }));
            }
        }
        for t in tasks {
            t.await.unwrap();
        }
        for sid in [s1, s2] {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE session_id = ?1")
                .bind(sid.to_string())
                .fetch_one(db.pool())
                .await
                .unwrap();
            assert_eq!(n, 200, "一条都不能丢");
        }
        db.pool().close().await;
    }

    async fn second_session(db: &Db, ws: WorkspaceId) -> SessionId {
        let sid = SessionId::new();
        sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, created_at) VALUES (?1, ?2, 'codex', '0')")
            .bind(sid.to_string())
            .bind(ws.to_string())
            .execute(db.pool())
            .await
            .unwrap();
        sid
    }

    async fn activity(db: &Db, ws: WorkspaceId) -> String {
        sqlx::query_scalar("SELECT activity FROM workspaces WHERE id = ?1")
            .bind(ws.to_string())
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_colliding_approval_neither_overwrites_nor_cancels_another_sessions() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, old) = fixture(&db).await;
        let id = ApprovalId::from_provider("codex:0");
        let new = |rid: &str| NewApproval {
            id,
            provider_request_id: rid.into(),
            src_offset: 0,
            request: serde_json::json!({"tool_name":"Bash"}),
        };
        db.record_line(old, ws, &[], &[new("0")], 1).await.unwrap();
        db.decide_approval(id, "allow", None).await.unwrap();
        let other = second_session(&db, ws).await;
        // Logged as a warning; the stored row stays the first session's.
        db.record_line(other, ws, &[], &[new("0")], 1)
            .await
            .unwrap();
        db.record_line(old, ws, &[], &[new("0")], 1).await.unwrap();
        assert_eq!(db.approval(id).await.unwrap().unwrap().session_id, old);
        sqlx::query("UPDATE approvals SET decision = NULL WHERE id = ?1")
            .bind(id.to_string())
            .execute(db.pool())
            .await
            .unwrap();
        let cancel = entry(
            1,
            EntryKind::ApprovalResolved {
                id,
                decision: blazar_core_types::ApprovalDecision::Cancelled,
            },
        );
        db.record_line(other, ws, &[cancel], &[], 2).await.unwrap();
        assert!(
            db.approval(id).await.unwrap().unwrap().decision.is_none(),
            "另一个会话的取消不能作用到这条审批"
        );
    }

    #[tokio::test]
    async fn late_events_of_an_ended_session_do_not_revive_its_workspace() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, sid) = fixture(&db).await;
        db.append_event(
            sid,
            ws,
            &entry(1, EntryKind::Finished(Outcome::Interrupted)),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET status = 'interrupted' WHERE id = ?1")
            .bind(sid.to_string())
            .execute(db.pool())
            .await
            .unwrap();
        let late = entry(
            2,
            EntryKind::ToolResult {
                id: ToolId("call-1".into()),
                ok: false,
                content: "user cancelled MCP tool call".into(),
                structured: None,
                images: Vec::new(),
            },
        );
        db.append_event(sid, ws, &late).await.unwrap();
        assert_eq!(activity(&db, ws).await, "completed");

        let live = second_session(&db, ws).await;
        let mut settled = late.clone();
        settled.seq = 1;
        db.record_line_settled(live, ws, &[settled], &[], 1, &[1])
            .await
            .unwrap();
        assert_eq!(activity(&db, ws).await, "completed");
        let mut fresh = late;
        fresh.seq = 2;
        db.record_line_settled(live, ws, &[fresh], &[], 2, &[1])
            .await
            .unwrap();
        assert_eq!(activity(&db, ws).await, "running");
    }

    #[tokio::test]
    async fn an_approval_is_decided_exactly_once() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, sid) = fixture(&db).await;
        let id = ApprovalId::from_provider("req-1");
        db.record_line(
            sid,
            ws,
            &[entry(1, EntryKind::Approval { id, request: serde_json::json!({"tool_name":"Bash"}) })],
            &[NewApproval {
                id,
                provider_request_id: "req-1".into(),
                src_offset: 42,
                request: serde_json::json!({"tool_name":"Bash","input":{"command":"export GITHUB_TOKEN=ghp_abcdefghijklmnopqrst"}}),
            }],
            100,
        )
        .await
        .unwrap();

        let pending = db.pending_approvals(Some(ws)).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].src_offset, Some(42));
        let shown = pending[0].request.to_string();
        assert!(
            !shown.contains("ghp_abcdefghij"),
            "审批里的输入同样要脱敏再进库: {shown}"
        );

        assert!(
            db.decide_approval(id, "allow", Some("me"))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.decide_approval(id, "deny", Some("别人"))
                .await
                .unwrap()
                .is_none(),
            "第二次裁决不能覆盖第一次"
        );
        assert_eq!(
            db.undelivered_approvals(sid).await.unwrap().len(),
            1,
            "裁决了还没送达"
        );
        db.mark_approval_delivered(id).await.unwrap();
        assert!(db.undelivered_approvals(sid).await.unwrap().is_empty());
        let off: i64 = sqlx::query_scalar("SELECT out_offset FROM sessions WHERE id = ?1")
            .bind(sid.to_string())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(off, 100, "偏移要和事件一起前进");
    }

    #[tokio::test]
    async fn one_resolved_approval_does_not_hide_another_still_pending() {
        let db = Db::open_in_memory().await.unwrap();
        let (ws, sid) = fixture(&db).await;
        let (a, b) = (
            ApprovalId::from_provider("a"),
            ApprovalId::from_provider("b"),
        );
        let na = |id, rid: &str| NewApproval {
            id,
            provider_request_id: rid.into(),
            src_offset: 0,
            request: serde_json::json!({}),
        };
        db.record_line(
            sid,
            ws,
            &[
                entry(
                    1,
                    EntryKind::Approval {
                        id: a,
                        request: serde_json::json!({}),
                    },
                ),
                entry(
                    2,
                    EntryKind::Approval {
                        id: b,
                        request: serde_json::json!({}),
                    },
                ),
            ],
            &[na(a, "a"), na(b, "b")],
            10,
        )
        .await
        .unwrap();
        db.decide_approval(a, "allow", None).await.unwrap();
        db.acknowledge_approval(
            a,
            sid,
            ws,
            &entry(
                3,
                EntryKind::ApprovalResolved {
                    id: a,
                    decision: blazar_core_types::ApprovalDecision::Allow,
                },
            ),
        )
        .await
        .unwrap();
        let act: String = sqlx::query_scalar("SELECT activity FROM workspaces WHERE id = ?1")
            .bind(ws.to_string())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(act, "awaiting_approval", "还挂着一条，徽标不能熄");

        db.record_line(
            sid,
            ws,
            &[entry(
                4,
                EntryKind::ApprovalResolved {
                    id: b,
                    decision: blazar_core_types::ApprovalDecision::Cancelled,
                },
            )],
            &[],
            20,
        )
        .await
        .unwrap();
        let act: String = sqlx::query_scalar("SELECT activity FROM workspaces WHERE id = ?1")
            .bind(ws.to_string())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(act, "running");
        assert!(db.pending_approvals(Some(ws)).await.unwrap().is_empty());
    }
}
