use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use super::test_task::TestTask;

/// Only the workspace host can launch the explicitly selected offline test.
pub(super) async fn run(profile: &TestTask, snapshot: &Path) -> Result<Value> {
    #[cfg(target_os = "linux")]
    {
        linux::run(profile, snapshot).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (profile, snapshot);
        anyhow::bail!(
            "此工作区主机尚无受支持的隔离测试执行器。当前需要 Linux、本机 rootless Podman、systemd 用户服务和预载测试镜像。"
        )
    }
}

#[cfg(any(target_os = "linux", test))]
mod linux {
    use super::*;
    use anyhow::{Context, ensure};
    use base64::Engine as _;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt};
    use tokio::process::Command;

    const PODMAN: &str = "/usr/bin/podman";
    const MANAGER: &str = "/usr/bin/systemd-run";
    const CONTROL: &str = "/usr/bin/systemctl";
    const CRUN: &str = "/usr/bin/crun";
    const CONMON: &str = "/usr/bin/conmon";
    const SECCOMP: &str = "/usr/share/containers/seccomp.json";
    const PYTHON: &str = "/usr/bin/python3";
    const SAFE_PATH: &str = "/usr/bin:/bin";
    const MAX_OUTPUT: usize = 24 * 1024;
    const HOST_LIMIT: Duration = Duration::from_secs(125);

    // Capture the named object under a fresh private directory on the same filesystem.
    // Re-check it after rename so a substituted directory or symlink is never erased.
    // If the name was reused during the race, restore only when the old name is free.
    const SNAPSHOT: &str = r#"import ctypes, os, shutil, stat, sys, tempfile
path, dev, ino, operation = sys.argv[1:]
if os.path.dirname(path) != "/tmp" or not os.path.basename(path).startswith("blazar-test-"):
    sys.exit(1)
def matches(st):
    return (st.st_dev, st.st_ino, st.st_uid, stat.S_IMODE(st.st_mode)) == (int(dev), int(ino), os.getuid(), 0o700) and stat.S_ISDIR(st.st_mode)
if operation == "stage":
    fd = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY)
    if not matches(os.fstat(fd)):
        sys.exit(1)
    os.fchdir(fd)
    shutil.copytree(".", os.path.join(os.environ["HOME"], "input"), symlinks=True)
elif operation == "cleanup":
    try:
        original = os.lstat(path)
    except FileNotFoundError:
        sys.exit(0)
    if not matches(original):
        sys.exit(0)
    if not shutil.rmtree.avoids_symlink_attacks:
        sys.exit(1)
    hold = tempfile.mkdtemp(prefix="blazar-test-clean-", dir="/tmp")
    captured = os.path.join(hold, "snapshot")
    try:
        try:
            os.rename(path, captured)
        except FileNotFoundError:
            sys.exit(0)
        if matches(os.lstat(captured)):
            shutil.rmtree(captured)
        else:
            rename = ctypes.CDLL(None, use_errno=True).renameat2
            if rename(-100, os.fsencode(captured), -100, os.fsencode(path), 1) != 0:
                raise OSError(ctypes.get_errno(), "snapshot name was reused")
    finally:
        if not os.path.lexists(captured):
            os.rmdir(hold)
else:
    sys.exit(1)"#;

    const DECODE_SCRIPT: &str = "import base64,sys;exec(base64.b64decode(sys.argv.pop(1)))";

    // The manager provisions and removes HOME as a per-unit RuntimeDirectory.
    // An explicit empty user mounts.conf shadows vendor mounts including subscriptions.
    // The single empty hook directory overrides host or user OCI hook discovery.
    const PREPARE: &str = r#"set -eu
umask 077
/bin/mkdir -p "$HOME/.config/containers" "$HOME/hooks" "$TMPDIR"
: > "$HOME/.config/containers/mounts.conf"
: > "$HOME/resolv.conf"
printf '[engine]\nconmon_path = ["/usr/bin/conmon"]\nevents_logfile_path = "%s/events.log"\n' "$HOME" > "$CONTAINERS_CONF"
printf '[storage]\ndriver = "overlay"\ngraphroot = "%s/containers/storage"\nrunroot = "%s/containers"\n' "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR" > "$CONTAINERS_STORAGE_CONF"
printf '{"auths":{}}\n' > "$REGISTRY_AUTH_FILE"
receipt=$1
printf '%s' "$2" > "$HOME/seccomp.json"
"$3" -I -S -c "$4" "$5" "$6" "$7" "$8" stage || exit 125
shift 8
status=0
"$@" || status=$?
printf '\n%s=%s\n' "$receipt" "$status" >&2
exit "$status""#;

    // Podman can warn and ignore unsupported resource controls. Check the actual
    // private cgroup-v2 limits in the trusted preloaded image before running project code.
    const GUEST: &str = r#"set -eu
export HOME=/home/test PATH=/usr/local/bin:/usr/bin:/bin
cap= uid= nnp= filter=
while read -r field value rest; do
    case "$field" in Uid:) uid=$value;; CapEff:) cap=$value;; NoNewPrivs:) nnp=$value;; Seccomp:) filter=$value;; esac
done < /proc/self/status
[ "$uid" = 1000 ] && [ "$cap" = 0000000000000000 ] && [ "$nnp" = 1 ] && [ "$filter" = 2 ] || exit 125
for iface in /sys/class/net/*; do [ "$iface" = /sys/class/net/lo ] || exit 125; done
read -r mem < /sys/fs/cgroup/memory.max || exit 125
read -r pids < /sys/fs/cgroup/pids.max || exit 125
read -r quota period < /sys/fs/cgroup/cpu.max || exit 125
case "$mem:$pids:$quota:$period" in *[!0-9:]*) exit 125;; esac
[ "$mem" -gt 0 ] && [ "$mem" -le 1073741824 ] && [ "$pids" -gt 0 ] && [ "$pids" -le 128 ] &&
    [ "$period" -gt 0 ] && [ "$quota" -gt 0 ] && [ "$quota" -le "$((2 * period))" ] || exit 125
/bin/cp -R -- /input/. /work/ || exit 125
exec "$@""#;

    #[derive(Clone)]
    struct Unit {
        uid: u32,
        home: PathBuf,
        name: String,
        manager: PathBuf,
        control: PathBuf,
        seccomp: String,
        snapshot_id: (u64, u64),
    }

    fn ordinary_atom(value: &str) -> bool {
        !value.is_empty()
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
    }

    #[cfg_attr(test, allow(dead_code))]
    fn trusted_file(path: &str, executable: bool) -> Result<()> {
        let path = Path::new(path);
        ensure!(
            path.canonicalize()? == path,
            "测试执行器需要系统安装的固定程序路径"
        );
        for part in path.ancestors() {
            let m = fs::symlink_metadata(part)?;
            ensure!(
                m.uid() == 0 && m.mode() & 0o022 == 0,
                "测试执行器路径的所有者或权限不可信"
            );
            ensure!(
                if part == path {
                    m.is_file() && (!executable || m.mode() & 0o111 != 0)
                } else {
                    m.is_dir()
                },
                "测试执行器程序路径无效"
            );
        }
        Ok(())
    }

    // Projects only need the private Unix socket namespace and IP loopback. A
    // network namespace alone does not constrain host communication families such
    // as VSOCK. Derive from the packaged allowlist to retain every other restriction.
    fn offline_seccomp(mut policy: Value) -> Result<String> {
        ensure!(
            matches!(
                policy["defaultAction"].as_str(),
                Some(
                    "SCMP_ACT_ERRNO" | "SCMP_ACT_KILL" | "SCMP_ACT_KILL_PROCESS" | "SCMP_ACT_TRAP"
                )
            ),
            "系统 seccomp 策略需要默认拒绝未知系统调用"
        );
        let rules = policy["syscalls"]
            .as_array_mut()
            .context("系统 seccomp 策略缺少系统调用清单")?;
        let mut restricted = Vec::new();
        for rule in rules.iter_mut() {
            match rule["action"].as_str() {
                Some("SCMP_ACT_ALLOW") => {}
                Some(
                    "SCMP_ACT_ERRNO" | "SCMP_ACT_KILL" | "SCMP_ACT_KILL_PROCESS" | "SCMP_ACT_TRAP",
                ) => continue,
                _ => anyhow::bail!("系统 seccomp 策略包含不支持的动作"),
            }
            let names = rule["names"]
                .as_array_mut()
                .context("系统 seccomp 规则缺少名称")?;
            let mut sockets = Vec::new();
            names.retain(|name| match name.as_str() {
                Some("socket" | "socketpair") => {
                    sockets.push(name.clone());
                    false
                }
                Some("socketcall" | "io_uring_setup" | "io_uring_register" | "io_uring_enter") => {
                    false
                }
                _ => true,
            });
            if sockets.is_empty()
                || rule["args"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg["index"].as_u64() == Some(0)))
            {
                continue;
            }
            for family in [1, 2, 10] {
                // AF_UNIX, AF_INET, AF_INET6 from the Linux UAPI.
                let mut limited = rule.clone();
                limited["names"] = json!(sockets);
                if limited["args"].is_null() {
                    limited["args"] = json!([]);
                }
                limited["args"]
                    .as_array_mut()
                    .context("系统 seccomp 参数无效")?
                    .push(json!({"index":0,"value":family,"op":"SCMP_CMP_EQ"}));
                restricted.push(limited);
            }
        }
        rules.retain(|rule| {
            rule["names"]
                .as_array()
                .is_some_and(|names| !names.is_empty())
        });
        rules.extend(restricted);
        // Secondary architectures with multiplexed socketcall cannot filter a socket
        // domain by argument. Keep libseccomp's native architecture only.
        let object = policy.as_object_mut().context("系统 seccomp 策略无效")?;
        object.remove("archMap");
        object.remove("architectures");
        let policy = serde_json::to_string(&policy)?;
        ensure!(policy.len() <= 64 * 1024, "系统 seccomp 策略过大");
        Ok(policy)
    }

    #[cfg_attr(test, allow(dead_code))]
    fn production(snapshot: &Path) -> Result<Unit> {
        let uid = rustix::process::getuid().as_raw();
        ensure!(
            uid != 0 && uid == rustix::process::geteuid().as_raw(),
            "测试执行器必须使用无特权 Linux 用户"
        );
        for path in [MANAGER, CONTROL, PODMAN, CRUN, CONMON] {
            trusted_file(path, true).with_context(|| format!("无法确认隔离测试依赖 {path}"))?;
        }
        let python = Path::new(PYTHON)
            .canonicalize()
            .context("测试执行器需要系统 Python 3")?;
        trusted_file(python.to_str().context("系统 Python 路径无效")?, true)?;
        ensure!(
            cfg!(any(target_arch = "aarch64", target_arch = "x86_64")),
            "测试执行器需要 64 位 ARM 或 x86 Linux 主机"
        );
        trusted_file(SECCOMP, false).context("需要系统提供的固定 seccomp 策略")?;
        ensure!(
            fs::metadata(SECCOMP)?.len() <= 128 * 1024,
            "系统 seccomp 策略过大"
        );
        let seccomp = offline_seccomp(serde_json::from_slice(&fs::read(SECCOMP)?)?)?;
        let runtime = PathBuf::from(format!("/run/user/{uid}"));
        let m = fs::symlink_metadata(&runtime)?;
        ensure!(
            runtime.canonicalize()? == runtime
                && m.is_dir()
                && m.uid() == uid
                && m.mode() & 0o077 == 0,
            "测试执行器需要本机私有的 systemd 用户运行目录"
        );
        let bus = fs::symlink_metadata(runtime.join("bus"))?;
        ensure!(
            bus.file_type().is_socket() && bus.uid() == uid,
            "测试执行器缺少本机 systemd 用户总线"
        );
        // An NSS-only user or nonstandard rootless store needs explicit future support.
        // Never let the workspace choose the host home, runtime or image store.
        let passwd = fs::read_to_string("/etc/passwd")?;
        let home = passwd
            .lines()
            .find_map(|line| {
                let mut fields = line.split(':');
                (fields.nth(2)?.parse::<u32>().ok()? == uid)
                    .then(|| fields.nth(2))
                    .flatten()
            })
            .context("无法从本机用户记录确认 Podman 存储目录")?;
        ensure!(
            Path::new(home).is_absolute() && ordinary_atom(home),
            "测试执行器不支持该用户主目录"
        );
        let store = Path::new(home).join(".local/share/containers/storage");
        ensure!(
            store.canonicalize().ok().as_ref() == Some(&store),
            "需要预先建立本机默认的 rootless Podman 存储并加载已选镜像"
        );
        for component in store.ancestors() {
            let metadata = fs::symlink_metadata(component)?;
            ensure!(
                metadata.is_dir()
                    && (metadata.uid() == uid || metadata.uid() == 0)
                    && metadata.mode() & 0o022 == 0,
                "测试镜像存储的路径或权限不可信"
            );
        }
        let metadata = fs::symlink_metadata(snapshot)?;
        ensure!(
            snapshot.canonicalize()? == snapshot
                && metadata.is_dir()
                && metadata.uid() == uid
                && metadata.mode() & 0o077 == 0
                && snapshot.parent() == Some(Path::new("/tmp")),
            "测试执行器需要新建的私有源码快照"
        );
        let suffix = snapshot
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("blazar-test-"))
            .filter(|s| (6..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric()))
            .context("工作区测试快照名称无效")?;
        Ok(Unit {
            uid,
            home: home.into(),
            name: format!("blazar-workspace-test-{suffix}"),
            manager: MANAGER.into(),
            control: CONTROL.into(),
            seccomp,
            snapshot_id: (metadata.dev(), metadata.ino()),
        })
    }

    impl Unit {
        fn runtime(&self) -> String {
            format!("/run/user/{}", self.uid)
        }

        fn service_args(
            &self,
            profile: &TestTask,
            snapshot: &Path,
            receipt: &str,
        ) -> Result<Vec<String>> {
            profile.validate()?;
            let source = snapshot
                .to_str()
                .filter(|p| ordinary_atom(p))
                .context("测试快照路径无效")?;
            let runtime = self.runtime();
            let work = format!("{runtime}/{}", self.name);
            let data = self.home.join(".local/share");
            let data = data
                .to_str()
                .filter(|p| ordinary_atom(p))
                .context("测试存储路径无效")?;
            let host_env = vec![
                format!("HOME={work}"),
                format!("PATH={SAFE_PATH}"),
                format!("TMPDIR={work}/tmp"),
                format!("XDG_RUNTIME_DIR={runtime}"),
                format!("DBUS_SESSION_BUS_ADDRESS=unix:path={runtime}/bus"),
                format!("XDG_CONFIG_HOME={work}/.config"),
                format!("XDG_DATA_HOME={data}"),
                format!("CONTAINERS_CONF={work}/containers.conf"),
                format!("CONTAINERS_STORAGE_CONF={work}/storage.conf"),
                "CONTAINERS_REGISTRIES_CONF=/dev/null".into(),
                format!("REGISTRY_AUTH_FILE={work}/auth.json"),
            ];
            let engine = [
                PODMAN.to_owned(),
                "--remote=false".into(),
                format!("--runtime={CRUN}"),
                format!("--hooks-dir={work}/hooks"),
                format!("--default-mounts-file={work}/.config/containers/mounts.conf"),
                "--events-backend=file".into(),
                format!("--root={data}/containers/storage"),
            ];
            // Every dynamic value in this systemd command is a validated single atom.
            // ':' disables manager variable expansion in ExecStopPost.
            let (dev, ino) = self.snapshot_id;
            let script = base64::engine::general_purpose::STANDARD.encode(SNAPSHOT);
            let stop = format!(
                "--property=ExecStopPost=:/usr/bin/env -i {} /bin/sh -c 'rc=0; {PYTHON} -I -S -c \"{DECODE_SCRIPT}\" {script} {source} {dev} {ino} cleanup || rc=1; {} rm --ignore --force --time=0 {} >/dev/null 2>&1 || rc=1; exit \"$rc\"'",
                host_env.join(" "),
                engine.join(" "),
                self.name
            );
            let mut args: Vec<String> = [
                "--user",
                "--pipe",
                "--wait",
                "--collect",
                "--quiet",
                "--service-type=exec",
                "--description=Blazar workspace test",
                "--working-directory=/",
                "--property=RuntimeMaxSec=105s",
                "--property=TimeoutStartSec=15s",
                "--property=TimeoutStopSec=5s",
                "--property=KillMode=control-group",
                "--property=RuntimeDirectoryMode=0700",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            args.extend([
                format!("--unit={}", self.name),
                format!("--property=RuntimeDirectory={}", self.name),
                stop,
                "--".into(),
            ]);
            let command_start = args.len();
            args.extend(["/usr/bin/env".into(), "-i".into()]);
            args.extend(host_env);
            args.extend(["/bin/sh", "-c", PREPARE, "blazar-test"].map(str::to_owned));
            args.push(receipt.into());
            args.push(self.seccomp.clone());
            args.extend([
                PYTHON.into(),
                DECODE_SCRIPT.into(),
                script,
                source.into(),
                dev.to_string(),
                ino.to_string(),
            ]);
            args.extend(engine);
            args.extend(
                [
                    "run",
                    "--rm",
                    "--pull=never",
                    "--timeout=90",
                    "--stop-timeout=0",
                    "--restart=no",
                    "--network=none",
                    "--no-hosts",
                    "--hostname=workspace-test",
                    "--ipc=private",
                    "--pid=private",
                    "--uts=private",
                    "--cgroupns=private",
                    "--userns=keep-id:uid=1000,gid=1000",
                    "--user=1000:1000",
                    "--cap-drop=ALL",
                    "--security-opt=no-new-privileges",
                    "--http-proxy=false",
                    "--unsetenv-all",
                    "--read-only",
                    "--read-only-tmpfs=false",
                    "--image-volume=ignore",
                    "--no-healthcheck",
                    "--systemd=false",
                    "--log-driver=none",
                    "--memory=1g",
                    "--memory-swap=1g",
                    "--pids-limit=128",
                    "--cpus=2",
                    "--shm-size=16m",
                    "--ulimit=core=0:0",
                    "--ulimit=nofile=1024:1024",
                    "--tmpfs=/work:rw,nosuid,nodev,exec,uid=1000,gid=1000,mode=0700,size=768m",
                    "--tmpfs=/tmp:rw,nosuid,nodev,uid=1000,gid=1000,mode=1777,size=128m",
                    "--tmpfs=/home/test:rw,nosuid,nodev,uid=1000,gid=1000,mode=0700,size=64m",
                    "--workdir=/work",
                    "--entrypoint=/bin/sh",
                ]
                .map(str::to_owned),
            );
            args.extend([
                format!("--name={}", self.name),
                format!("--security-opt=seccomp={work}/seccomp.json"),
                format!("--volume={work}/input:/input:ro,nosuid,nodev,noexec,Z"),
                format!("--volume={work}/resolv.conf:/etc/resolv.conf:ro,nosuid,nodev,noexec,Z"),
                profile.image.clone(),
                "-c".into(),
                GUEST.into(),
                "blazar-test".into(),
            ]);
            args.extend(profile.argv.iter().cloned());
            // systemd-run expands dollars by default. Encode literal arguments
            // rather than requiring its --expand-environment switch (systemd 254).
            for arg in &mut args[command_start..] {
                if arg.contains('$') {
                    *arg = arg.replace('$', "$$");
                }
            }
            Ok(args)
        }

        fn manager_command(&self) -> Command {
            let mut cmd = Command::new(&self.manager);
            cmd.env_clear()
                .env("PATH", SAFE_PATH)
                .env("XDG_RUNTIME_DIR", self.runtime())
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={}/bus", self.runtime()),
                )
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            cmd
        }
    }

    struct StopOnDrop(Option<Unit>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            if let Some(unit) = self.0.take() {
                let runtime = unit.runtime();
                // Issued synchronously on drop; does not depend on a surviving Tokio runtime.
                if let Ok(mut stop) = std::process::Command::new(&unit.control)
                    .args([
                        "--user",
                        "--no-block",
                        "stop",
                        &format!("{}.service", unit.name),
                    ])
                    .current_dir("/")
                    .env_clear()
                    .env("PATH", SAFE_PATH)
                    .env("XDG_RUNTIME_DIR", &runtime)
                    .env(
                        "DBUS_SESSION_BUS_ADDRESS",
                        format!("unix:path={runtime}/bus"),
                    )
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let _ = std::thread::Builder::new()
                        .name("blazar-test-stop".into())
                        .spawn(move || {
                            let _ = stop.wait();
                        });
                }
            }
        }
    }

    #[derive(Default)]
    struct Log {
        prefix: Vec<u8>,
        tail: Vec<u8>,
        len: usize,
    }

    impl Log {
        fn display(&self, payload: usize) -> (String, bool) {
            let visible = &self.prefix[..self.prefix.len().min(payload)];
            let mut text = String::from_utf8_lossy(visible).into_owned();
            let mut truncated = payload > visible.len();
            if text.len() > MAX_OUTPUT {
                let mut end = MAX_OUTPUT;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                truncated = true;
            }
            (text, truncated)
        }
    }

    async fn read_log(mut stream: impl AsyncRead + Unpin, keep_tail: bool) -> std::io::Result<Log> {
        let mut log = Log::default();
        let mut chunk = [0u8; 8192];
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            let take = n.min(MAX_OUTPUT - log.prefix.len());
            log.prefix.extend_from_slice(&chunk[..take]);
            log.len = log.len.saturating_add(n);
            if keep_tail {
                if n >= 128 {
                    log.tail.clear();
                    log.tail.extend_from_slice(&chunk[n - 128..n]);
                } else {
                    let discard = (log.tail.len() + n).saturating_sub(128);
                    log.tail.drain(..discard);
                    log.tail.extend_from_slice(&chunk[..n]);
                }
            }
        }
        Ok(log)
    }

    async fn execute(
        unit: Unit,
        profile: &TestTask,
        snapshot: &Path,
        limit: Duration,
    ) -> Result<Value> {
        let mut command = unit.manager_command();
        // Only the trusted outer shell receives the receipt, never the guest process.
        // This distinguishes systemd setup errors from ordinary failed project tests.
        let receipt = format!(
            "blazar-test-completed-{}",
            blazar_core_types::SessionId::new()
        );
        command.args(unit.service_args(profile, snapshot, &receipt)?);
        let mut child = command
            .spawn()
            .context("无法启动本机 systemd 隔离测试服务")?;
        let mut guard = StopOnDrop(Some(unit));
        let stdout = child.stdout.take().context("测试执行器没有输出管道")?;
        let stderr = child.stderr.take().context("测试执行器没有错误管道")?;
        let (status, out, err) = tokio::time::timeout(limit, async {
            tokio::try_join!(
                child.wait(),
                read_log(stdout, false),
                read_log(stderr, true)
            )
        })
        .await
        .context("隔离测试超时，已请求终止")??;
        let code = status.code().context("隔离测试被终止")?;
        let trailer = format!("\n{receipt}={code}\n");
        ensure!(
            err.tail.ends_with(trailer.as_bytes()),
            "本机隔离测试服务未完成，请检查 systemd 用户服务、Podman 版本和运行日志（{code}）"
        );
        guard.0 = None; // --wait returns after the unit has finished its ExecStopPost.
        ensure!(
            code < 125,
            "隔离测试执行器或测试环境未正常退出，请检查预载镜像和资源限制（{code}）"
        );
        let (stdout, out_more) = out.display(out.len);
        let (stderr, err_more) = err.display(err.len - trailer.len());
        Ok(json!({"exit_code":code,"stdout":stdout,"stderr":stderr,"truncated":out_more||err_more}))
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(super) async fn run(profile: &TestTask, snapshot: &Path) -> Result<Value> {
        execute(production(snapshot)?, profile, snapshot, HOST_LIMIT).await
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn profile() -> TestTask {
            TestTask {
                image: format!("sha256:{}", "a".repeat(64)),
                argv: vec![
                    "/usr/bin/cargo".into(),
                    "test".into(),
                    "literal $HOME; --network=host".into(),
                ],
                files: vec!["Cargo.toml".into()],
            }
        }

        fn unit() -> Unit {
            Unit {
                uid: 1000,
                home: "/home/fixture".into(),
                name: "blazar-workspace-test-abc123".into(),
                manager: MANAGER.into(),
                control: CONTROL.into(),
                seccomp: r#"{"defaultAction":"SCMP_ACT_ERRNO","syscalls":[]}"#.into(),
                snapshot_id: (123, 456),
            }
        }

        fn snapshot() -> &'static Path {
            Path::new("/tmp/blazar-test-abc123")
        }

        #[test]
        fn socket_policy_preserves_system_denies_and_limits_native_socket_creation() {
            let base = json!({"defaultAction":"SCMP_ACT_ERRNO","archMap":[{"architecture":"secondary"}],"syscalls":[
                {"names":["read","socket","socketpair","socketcall","io_uring_setup","io_uring_enter","io_uring_register"],
                    "action":"SCMP_ACT_ALLOW","args":[],"excludes":{"caps":["CAP_X"]}},
                {"names":["socket"],"action":"SCMP_ACT_ALLOW","args":[{"index":0,"value":40,"op":"SCMP_CMP_EQ"}]},
                {"names":["socket"],"action":"SCMP_ACT_ERRNO","args":[{"index":2,"value":9,"op":"SCMP_CMP_EQ"}]}]});
            let filtered: Value =
                serde_json::from_str(&offline_seccomp(base.clone()).unwrap()).unwrap();
            assert!(filtered.get("archMap").is_none());
            let rules = filtered["syscalls"].as_array().unwrap();
            assert_eq!(rules.len(), 5);
            assert_eq!(rules[0]["names"], json!(["read"]));
            assert_eq!(rules[1], base["syscalls"][2]);
            for (rule, family) in rules[2..].iter().zip([1, 2, 10]) {
                assert_eq!(rule["names"], json!(["socket", "socketpair"]));
                assert_eq!(rule["excludes"], base["syscalls"][0]["excludes"]);
                assert_eq!(
                    rule["args"],
                    json!([{"index":0,"value":family,"op":"SCMP_CMP_EQ"}])
                );
            }
            assert!(
                offline_seccomp(json!({"defaultAction":"SCMP_ACT_ALLOW","syscalls":[]})).is_err()
            );
        }

        #[test]
        fn local_only_engine_freezes_container_and_systemd_boundaries() {
            let p = profile();
            let args = unit()
                .service_args(&p, snapshot(), "fixture-receipt")
                .unwrap();
            for required in [
                "/usr/bin/podman",
                "--remote=false",
                "--runtime=/usr/bin/crun",
                "--pull=never",
                "--network=none",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user=1000:1000",
                "--entrypoint=/bin/sh",
                "--image-volume=ignore",
                "--http-proxy=false",
                "--unsetenv-all",
                "--no-healthcheck",
                "--read-only",
                "--pids-limit=128",
                "--cpus=2",
                "--memory=1g",
                "--timeout=90",
                "--rm",
                "--property=RuntimeMaxSec=105s",
                "--property=KillMode=control-group",
                "--description=Blazar workspace test",
            ] {
                assert!(args.iter().any(|s| s == required), "missing {required}");
            }
            assert!(
                args.iter()
                    .any(|s| s.starts_with("--property=ExecStopPost=")
                        && s.contains(" rm --ignore --force --time=0 "))
            );
            let volumes: Vec<_> = args.iter().filter(|s| s.starts_with("--volume=")).collect();
            assert_eq!(volumes.len(), 2);
            assert_eq!(
                volumes[0],
                "--volume=/run/user/1000/blazar-workspace-test-abc123/input:/input:ro,nosuid,nodev,noexec,Z"
            );
            assert!(volumes[1].ends_with("/resolv.conf:/etc/resolv.conf:ro,nosuid,nodev,noexec,Z"));
            let engine = args.iter().position(|s| s == PODMAN).unwrap();
            assert!(
                !args[engine..].iter().any(|s| s == "fixture-receipt"
                    || s == "--privileged"
                    || s == "--network=host")
            );
            assert!(
                args.ends_with(
                    &p.argv
                        .iter()
                        .map(|s| s.replace('$', "$$"))
                        .collect::<Vec<_>>()
                )
            );
            let mut bad = p;
            bad.image = "localhost/fixture:tag".into();
            assert!(unit().service_args(&bad, snapshot(), "receipt").is_err());
        }

        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }

        fn fixture_snapshot() -> tempfile::TempDir {
            tempfile::Builder::new()
                .prefix("blazar-test-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
                .unwrap()
        }

        #[tokio::test]
        async fn cleanup_only_removes_the_original_private_snapshot() {
            let original = fixture_snapshot();
            let path = original.path();
            let metadata = fs::metadata(path).unwrap();
            let backup = tempfile::tempdir_in("/tmp").unwrap();
            let saved = backup.path().join("original");
            fs::write(path.join("safe-copy"), "fixture").unwrap();
            fs::rename(path, &saved).unwrap();
            let cleanup = || async {
                Command::new(PYTHON)
                    .env_clear()
                    .current_dir("/")
                    .args(["-I", "-S", "-c", SNAPSHOT])
                    .arg(path)
                    .arg(metadata.dev().to_string())
                    .arg(metadata.ino().to_string())
                    .arg("cleanup")
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
            };
            std::os::unix::fs::symlink(&saved, path).unwrap();
            assert!(cleanup().await && path.is_symlink() && saved.join("safe-copy").exists());
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(path.join("other"), "do not remove").unwrap();
            assert!(cleanup().await && path.join("other").exists());
            fs::rename(path, backup.path().join("replacement")).unwrap();
            fs::rename(&saved, path).unwrap();
            assert!(cleanup().await && !path.exists());
            assert!(cleanup().await && backup.path().join("replacement/other").exists());
        }

        #[tokio::test]
        async fn prepare_uses_empty_private_credentials_and_propagates_a_test_failure() {
            let tmp = tempfile::tempdir().unwrap();
            let source = fixture_snapshot();
            let metadata = fs::metadata(source.path()).unwrap();
            fs::write(source.path().join("selected"), "fixture").unwrap();
            let guest = script(
                tmp.path(),
                "mock-engine",
                r#"set -eu
[ -z "${BL_TEST_PARENT_SENTINEL:-}" ]
[ ! -s "$HOME/.config/containers/mounts.conf" ] && [ -f "$HOME/.config/containers/mounts.conf" ]
[ ! -s "$HOME/resolv.conf" ] && [ -d "$HOME/hooks" ]
[ "$(cat "$HOME/input/selected")" = fixture ]
[ "$(cat "$REGISTRY_AUTH_FILE")" = '{"auths":{}}' ]
grep -Fq 'graphroot = "/fixture-data/containers/storage"' "$CONTAINERS_STORAGE_CONF"
grep -Fq 'conmon_path = ["/usr/bin/conmon"]' "$CONTAINERS_CONF"
[ "$1" = 'literal $HOME; --network=host' ]
printf 'ordinary output\n'
exit 23"#,
            );
            let output = Command::new("/bin/sh")
                .env_clear()
                .env("PATH", SAFE_PATH)
                .env("HOME", tmp.path())
                .env("TMPDIR", tmp.path().join("tmp"))
                .env("XDG_DATA_HOME", "/fixture-data")
                .env("XDG_RUNTIME_DIR", "/fixture-run")
                .env("CONTAINERS_STORAGE_CONF", tmp.path().join("storage.conf"))
                .env("CONTAINERS_CONF", tmp.path().join("containers.conf"))
                .env("REGISTRY_AUTH_FILE", tmp.path().join("auth.json"))
                .args(["-c", PREPARE, "test", "receipt", "{}"])
                .args([PYTHON, DECODE_SCRIPT])
                .arg(base64::engine::general_purpose::STANDARD.encode(SNAPSHOT))
                .arg(source.path())
                .arg(metadata.dev().to_string())
                .arg(metadata.ino().to_string())
                .arg(guest)
                .arg("literal $HOME; --network=host")
                .output()
                .await
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(23),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, b"ordinary output\n");
            assert!(output.stderr.ends_with(b"\nreceipt=23\n"));
        }

        #[tokio::test]
        async fn bounded_lossy_output_and_actual_test_exit_are_reported() {
            let tmp = tempfile::tempdir().unwrap();
            let mut u = unit();
            u.manager = script(
                tmp.path(),
                "manager",
                r#"set -eu
for arg do case "$arg" in blazar-test-completed-*) receipt=$arg; break;; esac; done
printf '%s' 'test failed' >&2
printf '%s' 'test stdout'
printf '\n%s=7\n' "$receipt" >&2
exit 7"#,
            );
            u.control = script(tmp.path(), "stop", "exit 0");
            let out = execute(u, &profile(), snapshot(), Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(
                out,
                json!({"exit_code":7,"stdout":"test stdout","stderr":"test failed","truncated":false})
            );

            let bytes = vec![0xff; MAX_OUTPUT * 2];
            let log = read_log(bytes.as_slice(), true).await.unwrap();
            let (text, truncated) = log.display(log.len);
            assert!(truncated && text.len() <= MAX_OUTPUT && text.len() >= MAX_OUTPUT - 2);
            assert_eq!(log.tail.len(), 128);
        }

        #[tokio::test]
        async fn setup_failure_and_cancellation_request_independent_cleanup() {
            let tmp = tempfile::tempdir().unwrap();
            let mut u = unit();
            let mark = tmp.path().join("requested");
            let stop = script(
                tmp.path(),
                "stop",
                &format!("printf '%s\\n' \"$@\" > '{}'", mark.display()),
            );
            u.control = stop;
            u.manager = script(tmp.path(), "mock-failed", "exit 1");
            assert!(
                execute(u.clone(), &profile(), snapshot(), Duration::from_secs(5))
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("未完成")
            );
            let wait_stop = || async {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !fs::read_to_string(&mark)
                        .is_ok_and(|s| s.contains("stop\nblazar-workspace-test-abc123.service"))
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            };
            wait_stop().await;
            fs::remove_file(&mark).unwrap();
            u.manager = script(tmp.path(), "mock-active", "exec /bin/sleep 30");
            let result =
                execute(u.clone(), &profile(), snapshot(), Duration::from_millis(75)).await;
            assert!(result.unwrap_err().to_string().contains("超时"));
            wait_stop().await;
            fs::remove_file(&mark).unwrap();

            let p = profile();
            let mut pending = Box::pin(execute(u, &p, snapshot(), Duration::from_secs(20)));
            tokio::select! {
                _ = &mut pending => panic!("fixture should still be running"),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            drop(pending); // Revocation or EOF in the source helper drops this same future.
            wait_stop().await;
        }
    }
}
