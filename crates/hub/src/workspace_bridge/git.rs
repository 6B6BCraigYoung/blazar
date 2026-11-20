use super::*;
use std::process::Stdio;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

async fn source(
    pool: &sqlx::SqlitePool,
    id: &str,
    grant: &str,
    host: &str,
    path: &str,
) -> Result<protected::Protected> {
    let mut tx = pool.begin().await?;
    let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspaces w JOIN nodes n ON n.id=w.node_id
        WHERE w.id=? AND w.path=? AND n.name=? AND w.claude_location_grant=? AND w.archived_at IS NULL
        AND ((n.name='local' AND n.transport='local') OR (n.name!='local' AND n.transport='ssh')))")
        .bind(id).bind(path).bind(host).bind(grant).fetch_one(&mut *tx).await?;
    ensure!(
        valid && Path::new(path).is_absolute(),
        "invalid Git workspace location"
    );
    let protected = protected::for_source(&mut tx, host).await?;
    tx.commit().await?;
    Ok(protected)
}

pub(crate) struct SourceGrant {
    pool: sqlx::SqlitePool,
    id: String,
    location: String,
    host: String,
    path: String,
    policy: protected::Protected,
}

impl SourceGrant {
    async fn check(&self) -> Result<()> {
        ensure!(
            source(&self.pool, &self.id, &self.location, &self.host, &self.path).await?
                == self.policy,
            "Git source authorization changed"
        );
        Ok(())
    }

    /// Discard the pending generation if the source grant changes after collection.
    pub(crate) async fn during<T>(
        &self,
        operation: impl std::future::Future<Output = T>,
    ) -> Result<T> {
        self.check().await?;
        let revoked = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if self.check().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _ = revoked => bail!("Git source authorization changed"),
            result=operation => {self.check().await?; Ok(result)}
        }
    }
}

pub(crate) async fn git_context(
    pool: &sqlx::SqlitePool,
    id: &str,
    grant: &str,
    host: &str,
    path: &str,
    pr: bool,
    target: Option<&str>,
) -> Result<(String, SourceGrant)> {
    let policy = source(pool, id, grant, host, path).await?;
    let source = SourceGrant {
        pool: pool.clone(),
        id: id.to_owned(),
        host: host.to_owned(),
        path: path.to_owned(),
        location: grant.to_owned(),
        policy,
    };
    let mut args: Vec<&OsStr> = vec![
        OsStr::new(blazar_mcp::workspace::git::SUBCOMMAND),
        OsStr::new("--root"),
        OsStr::new(path),
    ];
    if pr {
        args.push(OsStr::new("--pr"));
    }
    if let Some(target) = target {
        args.extend([OsStr::new("--target"), OsStr::new(target)]);
    }
    for private in &source.policy.paths {
        args.extend([OsStr::new("--protect-path"), private.as_os_str()]);
    }
    let collect = async {
        if host == "local" {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.kill_on_drop(true)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .current_dir("/");
            if let Some(home) = std::env::var_os("HOME") {
                cmd.env("HOME", home);
            }
            let mut child = cmd
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let input = child.stdin.take().context("Git helper input unavailable")?;
            exchange(&mut child, input, &source).await
        } else {
            remote_collect(OsStr::new("/usr/bin/ssh"), host, &args, &source).await
        }
    };
    let material = tokio::time::timeout(Duration::from_secs(60), source.during(collect))
        .await
        .context("Git source helper timed out")???;
    Ok((material, source))
}

async fn remote_collect(
    ssh: &OsStr,
    host: &str,
    args: &[&OsStr],
    source: &SourceGrant,
) -> Result<String> {
    let command = workspace::source_command(args)?;
    let mut master = Master::start(ssh, host, &command)?;
    let input = master.take_input()?;
    let result = exchange(&mut master.child, input, source).await;
    master.close().await;
    result
}

async fn exchange(
    child: &mut Child,
    mut input: ChildStdin,
    source: &SourceGrant,
) -> Result<String> {
    let output = child
        .stdout
        .take()
        .context("Git helper output unavailable")?;
    let mut reader = BufReader::new(output);
    let mut line = String::new();
    (&mut reader).take(128).read_line(&mut line).await?;
    workspace::require_helper(line.trim_end())?;
    ensure!(
        line.strip_suffix('\n') == Some(blazar_mcp::workspace::git::READY),
        "incompatible Git source helper"
    );
    source.check().await?;
    input.write_all(b"collect\n").await?;
    line.clear();
    (&mut reader).take(128).read_line(&mut line).await?;
    ensure!(
        line.strip_suffix('\n') == Some(blazar_mcp::workspace::git::PREPARED),
        "Git source rejected this change set"
    );
    source.check().await?;
    input.write_all(b"release\n").await?;
    drop(input);
    let mut bytes = Vec::new();
    (&mut reader).take(120_001).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() <= 120_000, "oversize Git source reply");
    ensure!(
        child.wait().await?.success(),
        "Git source rejected the change set"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn remote_git_sends_quoted_arguments_to_the_verified_source_launcher() {
        let temp = tempfile::tempdir().unwrap();
        let ssh = temp.path().join("mock-ssh");
        std::fs::write(&ssh, r#"#!/usr/bin/python3
import json, shlex, sys
args = sys.argv[1:]
assert args[args.index("--")+1] == "fixture-source"
assert all(x in args for x in ["BatchMode=yes","ForwardAgent=no","StrictHostKeyChecking=yes"])
assert "-J" not in args
assert all(v.partition("=")[2] == "none" for v in args if v.startswith(("ProxyCommand=","-oProxyCommand=")))
launch = shlex.split(args[-1])
assert launch[:3] == ["exec", "/bin/sh", "-c"] and launch[4] == "sh"
assert "/usr/bin/python3 -I -B -S" in launch[3] and "command -v" not in launch[3]
assert "SOURCE_BIN_DIRS = " in launch[5] and "os.execve(fd" in launch[5]
assert launch[6:] == ["__workspace-git-context", "--root", "/fixture/it's a repo", "--pr", "--target", "main"]
print('{"git_context_version":1,"protected_paths_version":1}',flush=True)
assert input() == "collect"
print('{"material_ready":true}',flush=True)
assert input() == "release"
print(json.dumps("fixture change"))
"#).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        let pool = db.pool();
        let host = "fixture-source";
        let path = "/fixture/it's a repo";
        sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES('n',?,'ssh','0')")
            .bind(host)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES('w','n','fixture',?,'0')")
            .bind(path).execute(pool).await.unwrap();
        let location: String =
            sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id='w'")
                .fetch_one(pool)
                .await
                .unwrap();
        let policy = source(pool, "w", &location, host, path).await.unwrap();
        let saved = SourceGrant {
            pool: pool.clone(),
            id: "w".into(),
            location,
            host: host.into(),
            path: path.into(),
            policy,
        };
        let args = [
            blazar_mcp::workspace::git::SUBCOMMAND,
            "--root",
            path,
            "--pr",
            "--target",
            "main",
        ]
        .map(OsStr::new);
        assert_eq!(
            remote_collect(ssh.as_os_str(), host, &args, &saved)
                .await
                .unwrap(),
            "fixture change"
        );
    }

    #[tokio::test]
    async fn obsolete_source_receives_no_collection_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("unexpected-input");
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"echo '{"git_context_version":0}'
if read -r request; then echo "$request" > "$1"; fi"#,
                "sh",
            ])
            .arg(&marker)
            .current_dir(tmp.path())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        let unavailable = SourceGrant {
            pool: db.pool().clone(),
            id: "absent".into(),
            host: "local".into(),
            path: "/fixture".into(),
            location: String::new(),
            policy: protected::Protected::default(),
        };
        assert!(exchange(&mut child, input, &unavailable).await.is_err());
        child.wait().await.unwrap();
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn git_material_source_is_scoped_to_current_transport_location_and_account_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let path = path.to_str().unwrap();
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        let pool = db.pool();
        sqlx::query(
            "INSERT INTO nodes(id,name,transport,created_at) VALUES('n','ama-1','ssh','0')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES('w','n','fixture',?,'0')").bind(path).execute(pool).await.unwrap();
        let grant: String =
            sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id='w'")
                .fetch_one(pool)
                .await
                .unwrap();
        let previous = source(pool, "w", &grant, "ama-1", path).await.unwrap();
        assert!(source(pool, "w", &grant, "local", path).await.is_err());
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-1',native_config_dir='/synthetic/registered-profile' WHERE id='claude-default'").execute(pool).await.unwrap();
        let current = source(pool, "w", &grant, "ama-1", path).await.unwrap();
        assert_ne!(previous, current);
        assert_eq!(
            current.paths,
            [PathBuf::from("/synthetic/registered-profile")]
        );
        let saved = SourceGrant {
            pool: pool.clone(),
            id: "w".into(),
            location: grant.clone(),
            host: "ama-1".into(),
            path: path.to_owned(),
            policy: current,
        };
        let change_during_draft = async {
            sqlx::query("UPDATE workspaces SET archived_at='1' WHERE id='w'")
                .execute(pool)
                .await
                .unwrap();
            std::future::pending::<()>().await;
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(4), saved.during(change_during_draft))
                .await
                .unwrap()
                .is_err()
        );
        assert!(source(pool, "w", &grant, "ama-1", path).await.is_err());
    }
}
