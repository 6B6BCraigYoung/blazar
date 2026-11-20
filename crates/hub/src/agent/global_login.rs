use super::accounts::Account;
use std::path::{Path, PathBuf};
#[derive(Debug, Clone)]
pub struct Places {
    pub home: PathBuf,
}
impl Places {
    pub fn from_env() -> Self {
        let home = std::env::var_os("BLAZAR_GLOBAL_HOME")
            .or_else(|| std::env::var_os("HOME"))
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        Self { home }
    }
    fn codex_auth(&self) -> PathBuf {
        self.home.join(".codex").join("auth.json")
    }
}
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建不了 {}：{e}", dir.display()))?;
    }
    #[cfg(windows)]
    let staging = path.with_file_name(format!(".blazar-private-{}", uuid::Uuid::now_v7()));
    #[cfg(windows)]
    blazar_core_types::private_storage::protect_directory(&staging)
        .map_err(|error| error.to_string())?;
    #[cfg(windows)]
    let tmp = staging.join("credential.tmp");
    #[cfg(not(windows))]
    let tmp = path.with_extension(format!("blazar-{}.tmp", std::process::id()));
    let result = (|| {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = blazar_core_types::private_storage::open(&tmp, &opts)
            .map_err(|e| format!("写不了 {}：{e}", tmp.display()))?;
        f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, path).map_err(|e| format!("换不了 {}：{e}", path.display()))
    })();
    #[cfg(windows)]
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn backup_file(dir: &Path, provider: &str) -> PathBuf {
    dir.join(format!("{provider}-default.json"))
}

pub fn switch_codex(
    p: &Places,
    backups: &Path,
    prev: Option<&Account>,
    target: Option<&Account>,
) -> Result<(), String> {
    if prev.is_none() && target.is_none() {
        return Ok(());
    }
    let live_path = p.codex_auth();
    let live = std::fs::read_to_string(&live_path).ok();
    match (prev, &live) {
        (None, Some(l)) => write_private(&backup_file(backups, "codex"), l)?,
        (Some(a), Some(l)) => {
            if let Some(dir) = a.config_dir.as_deref() {
                write_private(&Path::new(dir).join("auth.json"), l)?;
            }
        }
        _ => {}
    }
    let next = match target {
        None => std::fs::read_to_string(backup_file(backups, "codex"))
            .map_err(|_| "没有原来的 Codex 登录的备份，没法切回去".to_owned())?,
        Some(a) => {
            let dir = a.config_dir.as_deref().ok_or("这个账号没有目录")?;
            std::fs::read_to_string(Path::new(dir).join("auth.json"))
                .map_err(|_| format!("「{}」还没有登录", a.label))?
        }
    };
    write_private(&live_path, &next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(home: &Path) -> Places {
        Places {
            home: home.to_owned(),
        }
    }
    fn account(id: &str, kind: &str, dir: &Path) -> Account {
        Account {
            native_config_dir: None,
            native_login_email: None,
            workspace_grant_revision: 0,
            egress_node: None,
            id: id.into(),
            provider: "claude".into(),
            label: id.into(),
            config_dir: Some(dir.display().to_string()),
            email: Some(format!("{id}@example.com")),
            plan: None,
            status: "ok".into(),
            disabled: false,
            checked_at: None,
            created_at: String::new(),
            builtin: false,
            kind: kind.into(),
            linked: None,
            endpoint: None,
        }
    }

    #[test]
    fn refreshed_default_codex_login_replaces_its_previous_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let backups = tmp.path().join("backups");
        let p = places(&home);
        let live_path = home.join(".codex/auth.json");
        std::fs::create_dir_all(live_path.parent().unwrap()).unwrap();
        std::fs::write(&live_path, "default-old").unwrap();
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("auth.json"), "fixture-other-login").unwrap();
        let mut other = account("other", "login", &other);
        other.provider = "codex".into();
        switch_codex(&p, &backups, None, Some(&other)).unwrap();
        switch_codex(&p, &backups, Some(&other), None).unwrap();
        std::fs::write(&live_path, "default-refreshed").unwrap();
        switch_codex(&p, &backups, None, Some(&other)).unwrap();
        switch_codex(&p, &backups, Some(&other), None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&live_path).unwrap(),
            "default-refreshed"
        );
    }

    #[test]
    fn codex_auth_is_swapped_and_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let backups = tmp.path().join("backups");
        let p = places(&home);
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), "orig").unwrap();
        let dir = tmp.path().join("cx");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), "second").unwrap();
        let mut a = account("cx", "login", &dir);
        a.provider = "codex".into();
        switch_codex(&p, &backups, None, Some(&a)).unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join(".codex/auth.json")).unwrap(),
            "second"
        );
        std::fs::write(home.join(".codex/auth.json"), "second-refreshed").unwrap();
        switch_codex(&p, &backups, Some(&a), None).unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join(".codex/auth.json")).unwrap(),
            "orig"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("auth.json")).unwrap(),
            "second-refreshed"
        );
    }
}
