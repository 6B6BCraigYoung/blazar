use super::*;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Protected {
    pub paths: Vec<PathBuf>,
    // A separately named private directory can change identity while its configured path stays the same.
    directories: Vec<(PathBuf, u64, u64)>,
}

pub(crate) async fn record_hub_paths(
    pool: &sqlx::SqlitePool,
    paths: impl IntoIterator<Item = PathBuf>,
) -> Result<()> {
    let mut paths_to_record = BTreeSet::new();
    for path in paths {
        let absolute = std::path::absolute(path)?;
        paths_to_record.insert(absolute.clone());
        // A custom token file can be a symlink. Preserve the target even when the alias is later repointed.
        if let Some(resolved) = resolved_location(&absolute)? {
            paths_to_record.insert(resolved);
        }
    }
    let mut tx = pool.begin().await?;
    // Older account records can contain a path relative to the Hub startup directory.
    sqlx::query("INSERT OR IGNORE INTO hub_private_paths(kind,path) VALUES('working_directory',?)")
        .bind(std::env::current_dir()?.as_os_str().as_bytes())
        .execute(&mut *tx)
        .await?;
    for path in paths_to_record {
        sqlx::query("INSERT OR IGNORE INTO hub_private_paths(kind,path) VALUES('protected',?)")
            .bind(path.as_os_str().as_bytes())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

fn resolved_location(path: &Path) -> Result<Option<PathBuf>> {
    // Resolve existing parents of paths which the runtime may create later.
    for ancestor in path.ancestors() {
        match std::fs::canonicalize(ancestor) {
            Ok(mut base) => {
                for part in path.strip_prefix(ancestor)?.components() {
                    match part {
                        std::path::Component::Normal(name) => base.push(name),
                        std::path::Component::ParentDir => {
                            base.pop();
                        }
                        std::path::Component::CurDir => {}
                        _ => bail!("Hub 私有路径无效"),
                    }
                }
                return Ok(Some(base));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

pub(crate) fn hub_data_paths(file: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let parent = file.parent().context("Hub 数据库所在目录无效")?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut path = file.as_os_str().to_os_string();
        path.push(suffix);
        paths.push(PathBuf::from(path));
    }
    for sibling in [
        "hub.session",
        "hub.token",
        "proxy.key",
        "proxy-ca.key",
        "accounts",
        "mesh-staging",
        "brain",
        "assistant",
        "logs",
        "images",
        "routing",
        "agent-cache",
        "workspace-test-vms",
    ] {
        paths.push(parent.join(sibling));
    }
    Ok(paths)
}

pub(crate) async fn for_source(db: &mut sqlx::SqliteConnection, host: &str) -> Result<Protected> {
    let mut paths = BTreeSet::new();
    if host != "local" {
        let profiles = sqlx::query_scalar::<_,String>(
            "SELECT DISTINCT native_config_dir FROM accounts WHERE egress_node=? AND native_config_dir IS NOT NULL ORDER BY native_config_dir",
        ).bind(host).fetch_all(&mut *db).await?;
        // Resolve identities only on the source host. Notebook filesystem metadata has no meaning there.
        for profile in profiles {
            let path = PathBuf::from(profile);
            ensure!(path.is_absolute(), "工作区来源上的账号路径无效");
            paths.insert(path);
        }
        return Ok(Protected {
            paths: paths.into_iter().collect(),
            directories: Vec::new(),
        });
    }

    let file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
            .fetch_one(&mut *db)
            .await?;
    if !file.is_empty() {
        let file = PathBuf::from(file);
        ensure!(file.is_absolute(), "Hub 数据库位置无效");
        paths.extend(hub_data_paths(&file)?);
    }
    for bytes in sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT path FROM hub_private_paths WHERE kind='protected'",
    )
    .fetch_all(&mut *db)
    .await?
    {
        let path = PathBuf::from(OsString::from_vec(bytes));
        ensure!(path.is_absolute(), "Hub 私有路径无效");
        paths.insert(path);
    }
    let config_dirs = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT config_dir FROM accounts WHERE config_dir IS NOT NULL",
    )
    .fetch_all(&mut *db)
    .await?;
    let mut relative = Vec::new();
    for dir in config_dirs {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            paths.insert(path);
        } else {
            relative.push(path);
        }
    }
    if !relative.is_empty() {
        let bases = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT path FROM hub_private_paths WHERE kind='working_directory'",
        )
        .fetch_all(&mut *db)
        .await?;
        ensure!(!bases.is_empty(), "无法确认相对账号路径使用的笔记本目录");
        for base in bases {
            let base = PathBuf::from(OsString::from_vec(base));
            ensure!(base.is_absolute(), "Hub 私有路径基准无效");
            paths.extend(relative.iter().map(|p| base.join(p)));
        }
    }

    let mut directories = Vec::new();
    for path in paths.clone() {
        let resolved = resolved_location(&path)?;
        if path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            ensure!(resolved.is_some(), "无法确认含有上级目录的 Hub 私有路径");
            paths.remove(&path);
        }
        paths.extend(resolved);
        match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => directories.push((path, m.dev(), m.ino())),
            Ok(_) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                ()
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Protected {
        paths: paths.into_iter().collect(),
        directories,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use blazar_vfs::WorkspaceDir;

    #[tokio::test]
    async fn trusted_private_paths_follow_the_actual_database_and_revoke_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("project");
        std::fs::create_dir(&repo).unwrap();
        let db_file = root.join("my-custom-store.v2");
        let db = blazar_db::Db::open(&db_file).await.unwrap();
        let pool = db.pool();
        let secret = repo.join("custom-service-file");
        std::fs::write(&secret, "fixture-credential").unwrap();
        let alias = root.join("fixture-token-alias");
        std::os::unix::fs::symlink(&secret, &alias).unwrap();
        record_hub_paths(pool, [alias.clone()]).await.unwrap();
        std::fs::remove_file(&alias).unwrap();
        let account_dir = repo.join("private-seat");
        std::fs::create_dir(&account_dir).unwrap();
        std::fs::write(account_dir.join("opaque"), "fixture-record").unwrap();
        std::fs::write(repo.join("ordinary.txt"), "allowed").unwrap();
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-0',status='unknown',config_dir=?,native_config_dir='/remote/account-a' WHERE id='claude-default'")
            .bind(account_dir.to_str().unwrap()).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes(id,name,transport,created_at) VALUES('n','local','local','0')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES('w','n','work',?,'0')",
        )
        .bind(root.to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
        let first = binding(pool, "claude-default", "w").await.unwrap();
        for name in [
            "my-custom-store.v2",
            "my-custom-store.v2-wal",
            "my-custom-store.v2-shm",
            "my-custom-store.v2-journal",
            "hub.session",
            "hub.token",
            "proxy.key",
            "proxy-ca.key",
            "accounts",
            "mesh-staging",
        ] {
            assert!(first.protected.paths.contains(&root.join(name)), "{name}");
        }
        assert!(first.protected.paths.contains(&secret));
        assert!(
            !first
                .protected
                .paths
                .contains(&PathBuf::from("/remote/account-a"))
        );
        let dir = WorkspaceDir::open_scoped(&root, &first.protected.paths).unwrap();
        for rel in [
            "my-custom-store.v2",
            "project/custom-service-file",
            "project/private-seat/opaque",
        ] {
            assert!(dir.read(rel).is_err(), "{rel}");
            assert!(dir.write_text(rel, "forbidden", None).is_err(), "{rel}");
        }
        assert_eq!(
            dir.read_bytes("project/ordinary.txt", 64).unwrap(),
            b"allowed"
        );
        let listing = dir.list("project").unwrap().entries;
        assert_eq!(
            listing.into_iter().map(|e| e.name).collect::<Vec<_>>(),
            ["ordinary.txt"]
        );

        let nested = repo.join("added-later");
        sqlx::query(
            "INSERT INTO accounts(id,provider,display_name,auth_mode,status,config_dir,created_at)
            VALUES('added','codex','fixture','cli','logged_out',?,'0')",
        )
        .bind(nested.to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            watch_binding(pool, "claude-default", "w", &first),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let second = binding(pool, "claude-default", "w").await.unwrap();
        assert!(second.protected.paths.contains(&nested));
        std::fs::rename(&account_dir, repo.join("moved")).unwrap();
        assert!(dir.read("project/moved/opaque").is_err());
        assert_ne!(binding(pool, "claude-default", "w").await.unwrap(), second);
    }

    // A fresh process preserves the real startup path resolution without mutating the test
    // runner's environment or reading another user's profile.
    #[tokio::test]
    async fn original_hub_records_its_custom_token_for_a_clean_helper_environment() {
        const CHILD: &str = "BLAZAR_FIXTURE_CAPTURE_HUB_PATHS";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let cfg = crate::HubConfig {
                db_path: root.join("configured/inner/unusual.db"),
                bind: ([127, 0, 0, 1], 0).into(),
                mesh_via: "local".into(),
                mesh_container: None,
                mesh_discovery: false,
                engine_dir: None,
            };
            let _state =
                crate::build_state_with_services(&cfg, crate::services::Services::Isolated)
                    .await
                    .unwrap();
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let configured = root.join("configured");
        let stored = root.join("stored");
        std::fs::create_dir_all(stored.join("inner")).unwrap();
        std::os::unix::fs::symlink(&stored, &configured).unwrap();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        let token = root.join("not-a-standard-name");
        std::fs::write(&token, "1".repeat(64)).unwrap();
        let test = "workspace_bridge::protected::tests::original_hub_records_its_custom_token_for_a_clean_helper_environment";
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .current_dir(&root)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env(CHILD, &root)
            .env("BLAZAR_HUB_TOKEN_FILE", "home/../not-a-standard-name")
            .output()
            .await
            .unwrap();
        assert!(
            status.status.success(),
            "isolated fixture Hub startup failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let db = blazar_db::Db::open_read_only(&stored.join("inner/unusual.db"))
            .await
            .unwrap();
        let mut conn = db.pool().acquire().await.unwrap();
        let paths = for_source(&mut conn, "local").await.unwrap();
        assert!(paths.paths.contains(&token));
        assert!(paths.paths.contains(&configured.join("inner/hub.session")));
        assert!(paths.paths.contains(&stored.join("inner/unusual.db-wal")));
        let vfs = WorkspaceDir::open_scoped(&root, &paths.paths).unwrap();
        assert!(vfs.read("not-a-standard-name").is_err());
    }

    #[tokio::test]
    async fn source_ssh_sees_only_profiles_enrolled_on_its_own_node() {
        let tmp = tempfile::tempdir().unwrap();
        let db = blazar_db::Db::open(tmp.path().join("private-db"))
            .await
            .unwrap();
        let pool = db.pool();
        record_hub_paths(pool, [tmp.path().join("notebook-token")])
            .await
            .unwrap();
        for (id, node, profile, disabled) in [
            ("a", "ama-0", "/a", 0),
            ("b", "ama-0", "/b", 1),
            ("c", "ama-1", "/c", 0),
        ] {
            sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,config_dir,created_at,egress_node,native_config_dir,disabled)
                VALUES(?,'claude','fixture','token','unknown','/notebook-config','0',?,?,?)")
                .bind(id).bind(node).bind(profile).bind(disabled).execute(pool).await.unwrap();
        }
        let mut conn = pool.acquire().await.unwrap();
        for (source, expected) in [
            ("ama-0", vec!["/a", "/b"]),
            ("ama-1", vec!["/c"]),
            ("unrelated", Vec::new()),
        ] {
            let protected = for_source(&mut conn, source).await.unwrap();
            assert_eq!(
                protected.paths,
                expected.into_iter().map(PathBuf::from).collect::<Vec<_>>()
            );
            assert!(protected.directories.is_empty());
        }
    }
}
