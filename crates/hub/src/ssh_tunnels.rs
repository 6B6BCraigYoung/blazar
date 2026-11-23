//! Reverse-tunnel ssh processes started by this hub.
//!
//! `kill_on_drop` only runs when the hub shuts down cleanly. After a crash or
//! a desktop restart the old `ssh -N -R` processes are reparented to init and
//! keep holding the remote ports, forwarding to a local port nobody listens on
//! any more. Every tunnel is recorded in a small file next to the profile's
//! database, and the next start ends the ones that are still there.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};

static FILE: OnceLock<PathBuf> = OnceLock::new();
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub pid: u32,
    /// The `-R` argument, e.g. `127.0.0.1:46177:127.0.0.1:57251`.
    pub forward: String,
    pub node: String,
}

/// Where this profile keeps its record, next to the hub database.
#[must_use]
pub fn file_for(db_path: &Path) -> PathBuf {
    db_path.with_file_name("ssh-tunnels.json")
}

/// Sets the record file once per process. Tests that never call it record nothing.
pub fn install(file: PathBuf) {
    let _ = FILE.set(file);
}

fn read(file: &Path) -> Vec<Entry> {
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write(file: &Path, entries: &[Entry]) {
    let Ok(body) = serde_json::to_vec(entries) else {
        return;
    };
    let tmp = file.with_extension("json.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, file);
    }
}

pub fn record_in(file: &Path, entry: Entry) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = read(file);
    entries.retain(|e| e.pid != entry.pid);
    entries.push(entry);
    write(file, &entries);
}

pub fn forget_in(file: &Path, pid: u32) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = read(file);
    let before = entries.len();
    entries.retain(|e| e.pid != pid);
    if entries.len() != before {
        write(file, &entries);
    }
}

/// Remembers a tunnel process this hub just started.
pub fn record(child: &tokio::process::Child, forward: &str, node: &str) {
    if let (Some(file), Some(pid)) = (FILE.get(), child.id()) {
        record_in(
            file,
            Entry {
                pid,
                forward: forward.to_owned(),
                node: node.to_owned(),
            },
        );
    }
}

/// Drops a tunnel process from the record once it has been ended.
pub fn forget(pid: Option<u32>) {
    if let (Some(file), Some(pid)) = (FILE.get(), pid) {
        forget_in(file, pid);
    }
}

fn args(command: &str) -> Vec<&str> {
    command.split_whitespace().collect()
}

fn forward_after_r<'a>(argv: &[&'a str]) -> Option<&'a str> {
    argv.windows(2).find(|w| w[0] == "-R").map(|w| w[1])
}

/// The recorded process is still the tunnel we started, not a reused pid.
#[must_use]
pub fn is_recorded_tunnel(command: &str, entry: &Entry) -> bool {
    let argv = args(command);
    argv.iter().any(|a| a.rsplit('/').next() == Some("ssh"))
        && forward_after_r(&argv) == Some(entry.forward.as_str())
        && argv.last() == Some(&entry.node.as_str())
}

fn loopback_forward(spec: &str) -> Option<(u16, u16)> {
    let rest = spec.strip_prefix("127.0.0.1:")?;
    let (remote, rest) = rest.split_once(':')?;
    let local = rest.strip_prefix("127.0.0.1:")?;
    Some((remote.parse().ok()?, local.parse().ok()?))
}

/// A tunnel an older Blazar started (before this record existed) and then
/// left behind: an orphaned `ssh -N` with the exact options Blazar passes and
/// a loopback-to-loopback `-R`. Returns the local port it forwards to.
#[must_use]
pub fn blazar_orphan(command: &str) -> Option<u16> {
    let argv = args(command);
    let ssh = argv.first()?.rsplit('/').next()? == "ssh";
    let ours = argv.contains(&"-N")
        && argv.contains(&"ExitOnForwardFailure=yes")
        && argv.contains(&"ControlPath=none")
        && argv.contains(&"BatchMode=yes");
    if !(ssh && ours) {
        return None;
    }
    loopback_forward(forward_after_r(&argv)?).map(|(_, local)| local)
}

fn listening(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(300),
    )
    .is_ok()
}

#[cfg(unix)]
fn processes() -> Vec<(u32, u32, String)> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.trim_start().splitn(3, char::is_whitespace);
            let pid = parts.next()?.parse().ok()?;
            let rest = parts.next().map(str::trim_start)?;
            let (ppid, command) = match rest.split_once(char::is_whitespace) {
                Some((p, c)) => (p, c.trim_start().to_owned()),
                None => (
                    rest,
                    parts.next().unwrap_or_default().trim_start().to_owned(),
                ),
            };
            Some((pid, ppid.parse().ok()?, command))
        })
        .collect()
}

#[cfg(unix)]
fn end(pid: u32) -> bool {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    kill(Pid::from_raw(raw), Signal::SIGTERM).is_ok()
}

/// Ends the recorded tunnels that are still running, unless `parent` (this
/// hub) started them. Clears the record.
#[cfg(unix)]
fn reap_recorded(file: &Path, table: &[(u32, u32, String)], parent: u32) -> Vec<Entry> {
    let mut ended = Vec::new();
    for entry in &read(file) {
        let Some((_, ppid, command)) = table.iter().find(|(pid, _, _)| *pid == entry.pid) else {
            continue;
        };
        if *ppid != parent && is_recorded_tunnel(command, entry) && end(entry.pid) {
            ended.push(entry.clone());
        }
    }
    write(file, &[]);
    ended
}

/// Ends orphaned tunnels an older Blazar left before tunnels were recorded,
/// as long as nothing listens on the local port they forward to any more.
#[cfg(unix)]
fn reap_orphans(table: &[(u32, u32, String)], skip: &[Entry]) -> Vec<Entry> {
    let mut ended = Vec::new();
    for (pid, ppid, command) in table {
        if *ppid != 1 || skip.iter().any(|e| e.pid == *pid) {
            continue;
        }
        if let Some(local) = blazar_orphan(command)
            && !listening(local)
            && end(*pid)
        {
            let argv = args(command);
            ended.push(Entry {
                pid: *pid,
                forward: forward_after_r(&argv).unwrap_or_default().to_owned(),
                node: argv.last().copied().unwrap_or_default().to_owned(),
            });
        }
    }
    ended
}

/// Ends the tunnels a previous run of this profile left behind. Called once at
/// start, before any tunnel is opened, so none of them can be our own.
#[cfg(unix)]
pub fn reap(file: &Path) -> Vec<Entry> {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let table = processes();
    let mut ended = reap_recorded(file, &table, std::process::id());
    ended.extend(reap_orphans(&table, &ended));
    ended
}

#[cfg(not(unix))]
pub fn reap(file: &Path) -> Vec<Entry> {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    write(file, &[]);
    Vec::new()
}

/// Installs the record for this profile and ends what an earlier run left.
pub fn start(db_path: &Path) {
    let file = file_for(db_path);
    for e in reap(&file) {
        tracing::info!(
            target: "blazar::fleet",
            "结束了上次留下的 SSH 隧道 pid {} ({} -R {})",
            e.pid, e.node, e.forward
        );
    }
    install(file);
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "ssh -o ConnectTimeout=10 -o ControlPath=none -o BatchMode=yes -o NumberOfPasswordPrompts=0 \
        -o StrictHostKeyChecking=accept-new -o ServerAliveInterval=15 -o ServerAliveCountMax=3 \
        -o ExitOnForwardFailure=yes -N -R 127.0.0.1:46177:127.0.0.1:57251 -- sim-pro6000x8-1";

    #[test]
    fn recognises_tunnels_older_blazars_left_behind() {
        assert_eq!(blazar_orphan(OLD), Some(57251));
        let proxy = "/usr/bin/ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes -o ConnectTimeout=15 \
            -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ControlPath=none \
            -R 127.0.0.1:21017:127.0.0.1:57257 -- sim-pro6000x8-1";
        assert_eq!(blazar_orphan(proxy), Some(57257));
        // A user's own tunnels are left alone.
        assert_eq!(blazar_orphan("ssh -N -R 8080:localhost:80 box"), None);
        assert_eq!(
            blazar_orphan("ssh -N -o ControlPath=none -L 127.0.0.1:1:127.0.0.1:2 box"),
            None
        );
        assert_eq!(blazar_orphan("vim ssh -N -R 127.0.0.1:1:127.0.0.1:2"), None);
    }

    #[test]
    fn a_reused_pid_is_not_mistaken_for_a_recorded_tunnel() {
        let entry = Entry {
            pid: 71955,
            forward: "127.0.0.1:46177:127.0.0.1:57251".into(),
            node: "sim-pro6000x8-1".into(),
        };
        assert!(is_recorded_tunnel(OLD, &entry));
        assert!(!is_recorded_tunnel("/usr/bin/python3 server.py", &entry));
        assert!(!is_recorded_tunnel(&OLD.replace("46177", "46178"), &entry));
    }

    #[test]
    fn records_and_forgets_pids() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ssh-tunnels.json");
        let e = |pid| Entry {
            pid,
            forward: "f".into(),
            node: "n".into(),
        };
        record_in(&file, e(1));
        record_in(&file, e(2));
        record_in(&file, e(2));
        assert_eq!(read(&file), vec![e(1), e(2)]);
        forget_in(&file, 1);
        assert_eq!(read(&file), vec![e(2)]);
    }

    /// The restart scenario: a tunnel process from the previous run is still
    /// alive and recorded. The next start ends it and clears the record, and
    /// leaves a process whose pid was recorded but now runs something else.
    #[cfg(unix)]
    #[tokio::test]
    async fn restart_ends_the_previous_runs_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        let forward = "127.0.0.1:46177:127.0.0.1:57251";
        // `exec -a` gives the waiting process the tunnel's argv, as ps shows it.
        let spawn = |argv: &str| {
            std::process::Command::new("/bin/bash")
                .arg("-c")
                .arg(format!("exec -a '{argv}' cat"))
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut stale = spawn(&format!(
            "/usr/bin/ssh -o ControlPath=none -N -R {forward} -- sim-pro6000x8-1"
        ));
        let mut bystander = spawn("sleep-bystander");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let file = dir.path().join("ssh-tunnels.json");
        let entry = |pid| Entry {
            pid,
            forward: forward.into(),
            node: "sim-pro6000x8-1".into(),
        };
        record_in(&file, entry(stale.id()));
        record_in(&file, entry(bystander.id()));

        // Both are this test's children; a parent of 0 stands for "started by
        // the previous hub".
        let ended = reap_recorded(&file, &processes(), 0);
        assert_eq!(
            ended.iter().map(|e| e.pid).collect::<Vec<_>>(),
            [stale.id()]
        );
        assert!(stale.wait().unwrap().code().is_none(), "ended by a signal");
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "unrelated pid untouched"
        );
        assert!(read(&file).is_empty());

        // A tunnel the running hub itself started is never ended.
        let mut own = spawn(&format!(
            "/usr/bin/ssh -o ControlPath=none -N -R {forward} -- sim-pro6000x8-1"
        ));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        record_in(&file, entry(own.id()));
        assert!(reap_recorded(&file, &processes(), std::process::id()).is_empty());
        assert!(own.try_wait().unwrap().is_none());
        for mut c in [own, bystander] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
