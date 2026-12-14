use crate::LocalTransport;
use futures::StreamExt;

use super::test_support::{TestRun, launch, local, rid, wait_exit, without_login};
use super::*;

#[tokio::test]
async fn explicit_run_root_is_used_without_changing_home() {
    let root = tempfile::tempdir().unwrap();
    let home = std::env::var_os("HOME");
    let run = DetachedRun::launch_in(
        local(),
        root.path(),
        &rid("root"),
        &ExecSpec::new("/usr/bin/printf").arg("isolated"),
        None,
        RunMode::Null,
    )
    .await
    .unwrap();
    assert!(std::path::Path::new(&run.dir).starts_with(root.path()));
    assert_eq!(std::env::var_os("HOME"), home);
    assert!(matches!(
        wait_exit(&run).await,
        RunState::Exited { code: 0, .. }
    ));
    assert!(run.drain(0).await.unwrap().contains("isolated"));
    run.remove().await.unwrap();
}

#[cfg(unix)]
fn input_fixture(transport: Arc<dyn NodeTransport>, initial: &[u8]) -> TestRun {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("in.jsonl");
    std::fs::write(&input, initial).unwrap();
    std::fs::write(
        root.path().join("in.inode"),
        std::fs::metadata(input).unwrap().ino().to_string(),
    )
    .unwrap();
    let run = DetachedRun::attach(transport, root.path().display().to_string(), rid("input"));
    TestRun { run, _root: root }
}

#[cfg(unix)]
struct TruncatedInput;

#[cfg(unix)]
#[async_trait::async_trait]
impl NodeTransport for TruncatedInput {
    fn kind(&self) -> crate::TransportKind {
        crate::TransportKind::Local
    }
    fn target(&self) -> &str {
        "local"
    }
    async fn exec(&self, mut spec: ExecSpec) -> Result<crate::ExecOutput> {
        let input = spec.stdin.as_mut().unwrap();
        input.truncate(input.len() - 3);
        LocalTransport.exec(without_login(spec)).await
    }
    async fn spawn_lines(&self, _spec: ExecSpec) -> Result<LineStream> {
        unreachable!()
    }
}

#[cfg(unix)]
#[tokio::test]
async fn append_truncated_upload_does_not_modify_input_log() {
    let run = input_fixture(Arc::new(TruncatedInput), b"");
    assert!(run.append("a-test", r#"{"answer":"A"}"#).await.is_err());
    assert_eq!(
        std::fs::read(run._root.path().join("in.jsonl")).unwrap(),
        b""
    );
    let retry = DetachedRun::attach(local(), run.dir.clone(), run.run_id.clone());
    assert_eq!(
        retry.append("a-test", r#"{"answer":"A"}"#).await.unwrap(),
        Appended::Written
    );
    assert_eq!(
        retry.append("a-test", r#"{"answer":"A"}"#).await.unwrap(),
        Appended::Duplicate
    );
    assert_eq!(
        std::fs::read(run._root.path().join("in.jsonl")).unwrap(),
        b"a-test\t{\"answer\":\"A\"}\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn append_completes_matching_partial_line_once() {
    let prior = b"u-1\t{}\n";
    let full = "a-test\t{\"answer\":\"选项甲\"}\n".as_bytes();
    for missing in [1, 3, 4] {
        let mut initial = prior.to_vec();
        initial.extend(&full[..full.len() - missing]);
        let run = input_fixture(local(), &initial);
        assert_eq!(
            run.append("a-test", r#"{"answer":"选项甲"}"#)
                .await
                .unwrap(),
            Appended::Written
        );
        assert_eq!(
            run.append("a-test", r#"{"answer":"选项甲"}"#)
                .await
                .unwrap(),
            Appended::Duplicate
        );
        let mut expected = prior.to_vec();
        expected.extend(full);
        assert_eq!(
            std::fs::read(run._root.path().join("in.jsonl")).unwrap(),
            expected
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn append_refuses_inconsistent_partial_line_without_rewriting_it() {
    let initial = b"a-test\t{\"answer\":\"A";
    let run = input_fixture(local(), initial);
    assert!(run.append("a-test", r#"{"answer":"B"}"#).await.is_err());
    assert_eq!(
        std::fs::read(run._root.path().join("in.jsonl")).unwrap(),
        initial
    );
}

#[cfg(unix)]
#[tokio::test]
async fn append_refuses_reused_id_with_a_different_complete_payload() {
    let initial = b"a-test\t{\"answer\":\"A\"}\n";
    let run = input_fixture(local(), initial);
    assert!(run.append("a-test", r#"{"answer":"B"}"#).await.is_err());
    assert_eq!(
        std::fs::read(run._root.path().join("in.jsonl")).unwrap(),
        initial
    );
}

fn echo_agent() -> ExecSpec {
    ExecSpec::new("bash").arg("-c").arg(
        r#"echo '{"type":"init"}'; while IFS= read -r l; do printf '{"echo":%s}\n' "$l"; done; echo '{"type":"done"}'"#,
    )
}

#[tokio::test]
async fn a_running_run_refuses_to_be_removed() {
    let spec = ExecSpec::new("bash").arg("-c").arg("sleep 30");
    let run = launch(local(), &rid("rm"), &spec, None, RunMode::Null)
        .await
        .unwrap();
    assert!(run.remove().await.is_err(), "还在跑的不能删");
    run.hard_kill().await.unwrap();
    run.remove().await.unwrap();
    assert!(!std::path::Path::new(&run.dir).exists());
}

#[test]
fn base64_matches_the_standard_alphabet() {
    assert_eq!(b64(b""), "");
    assert_eq!(b64(b"hi"), "aGk=");
    assert_eq!(b64(b"hi!"), "aGkh");
    assert_eq!(b64("中文".as_bytes()), "5Lit5paH");
}

#[test]
fn run_ids_that_could_escape_are_refused() {
    assert!(check_run_id("01a0b1f2-bc2a-7172").is_ok());
    for bad in ["", "../x", "a b", "a;rm -rf ~", "A", "a/b", "$HOME"] {
        assert!(check_run_id(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_shifted_boot_clock_does_not_lose_a_live_run() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        "{IDENTITY_FNS}\ncd {}\nS=$(start_of $$)\nprintf '%s wrong-boot %s\\n' $$ \"$S\" > pid\nalive && echo alive || echo lost\necho \"$S\"",
        dir.path().display()
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    let mut lines = out.lines();
    let verdict = lines.next().unwrap();
    let start = lines.next().unwrap();
    if start.contains('_') {
        assert_eq!(
            verdict, "alive",
            "带日期的启动时间足以认出进程，开机时钟漂移不能判死"
        );
    } else {
        assert_eq!(verdict, "lost", "相对开机的启动时间必须核对开机标识");
    }
}

#[test]
fn a_start_stamp_does_not_depend_on_the_caller_locale() {
    let script = format!(
        "{IDENTITY_FNS}\nA=$(LANG=zh_CN.UTF-8 LC_ALL=zh_CN.UTF-8 start_of $$)\nB=$(env -u LANG -u LC_ALL -u LC_TIME bash -c \"$(declare -f start_of); start_of $$\")\n[ \"$A\" = \"$B\" ] && echo same || echo \"differ: $A | $B\""
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "same");
}

#[test]
fn a_run_stamped_under_another_locale_is_still_recognised_but_not_a_reused_pid() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        "{IDENTITY_FNS}\ncd {}\nS=$(start_of $$)\necho \"$S\"\n\
         case $S in *_*) ;; *) echo plain; exit 0 ;; esac\n\
         set -- $(printf '%s' \"$S\" | tr '_' ' ')\n\
         printf '%s %s %s\\n' $$ \"$(boot_of)\" \"六_11月/_$3_$4_$5_\" > pid\n\
         alive && echo alive || echo lost\n\
         printf '%s %s %s\\n' $$ \"$(boot_of)\" \"六_11月/_$3_00:00:01_$5_\" > pid\n\
         alive && echo alive || echo lost",
        dir.path().display()
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = out.lines().collect();
    if lines.get(1) == Some(&"plain") {
        return;
    }
    assert_eq!(
        lines.get(1),
        Some(&"alive"),
        "换了语言环境写下的启动时间，同一个进程仍要认得出: {out}"
    );
    assert_eq!(
        lines.get(2),
        Some(&"lost"),
        "启动时刻对不上的是被复用的 pid，不能认成原来的进程: {out}"
    );
}

#[test]
fn a_live_wrapper_is_known_by_its_run_script_even_when_its_start_stamp_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("0f0e0d0c-run");
    std::fs::create_dir(&run).unwrap();
    std::fs::write(run.join("run.sh"), "sleep 30\n").unwrap();
    let mut wrapper = std::process::Command::new("bash")
        .arg(run.join("run.sh"))
        .spawn()
        .unwrap();
    let mut stranger = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let script = format!(
        "{IDENTITY_FNS}\ncd {}\n\
         printf '%s %s %s\\n' {} \"$(boot_of)\" \"Mon_Jan_1_00:00:00_2001_\" > pid\n\
         alive && echo alive || echo lost\n\
         printf '%s %s %s\\n' {} \"$(boot_of)\" \"Mon_Jan_1_00:00:00_2001_\" > pid\n\
         alive && echo alive || echo lost",
        run.display(),
        wrapper.id(),
        stranger.id()
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    let _ = wrapper.kill();
    let _ = stranger.kill();
    let _ = wrapper.wait();
    let _ = stranger.wait();
    let out = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines.first(),
        Some(&"alive"),
        "命令行里带着本 run 的 run.sh，就是这个 run 的进程: {out}"
    );
    assert_eq!(
        lines.get(1),
        Some(&"lost"),
        "别的进程复用了 pid、启动时间又对不上，不能认成这个 run: {out}"
    );
}

#[test]
fn cmd_sh_execs_the_agent_so_signals_reach_it() {
    let c = render_cmd(
        &ExecSpec::new("claude")
            .arg("-p")
            .arg("it's")
            .cwd("/w x")
            .env("K", "v 1")
            .env_unset("ANTHROPIC_BASE_URL"),
    )
    .unwrap();
    assert!(c.contains("cd '/w x' || exit 96"));
    assert!(c.contains("export K='v 1'"));
    assert!(
        c.find("unset ANTHROPIC_BASE_URL\n")
            .is_some_and(|i| c.find("export K=").is_some_and(|j| i < j)),
        "继承来的变量先清掉，再设显式的: {c}"
    );
    assert!(
        c.contains("exec 'claude' '-p' 'it'\\''s'"),
        "要 exec 替换掉 bash，否则 TERM 只杀到 bash: {c}"
    );
    assert!(
        c.find(crate::PATH_PRELUDE)
            .is_some_and(|i| c.find("export K=").is_some_and(|j| i < j)),
        "按名字找的 CLI 先补 PATH，且在显式 env 之前: {c}"
    );
    let abs = render_cmd(&ExecSpec::new("/opt/claude/bin/claude")).unwrap();
    assert!(
        !abs.contains(crate::PATH_PRELUDE),
        "给了绝对路径就不用补 PATH"
    );
}

#[tokio::test]
async fn invalid_environment_names_never_create_a_run_directory() {
    let root = tempfile::tempdir().unwrap();
    for spec in [
        ExecSpec::new("true").env("A-B", "test-value"),
        ExecSpec::new("true").env_file("A-B", root.path().join("absent")),
    ] {
        assert!(render_cmd(&spec).is_err());
        assert!(
            DetachedRun::launch_in(
                local(),
                root.path(),
                "invalid-env",
                &spec,
                None,
                RunMode::Null
            )
            .await
            .is_err()
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn relay_delivers_input_and_eof_ends_the_agent() {
    let run = launch(
        local(),
        &rid("relay"),
        &echo_agent(),
        Some("u-1\t\"first\""),
        RunMode::Relay,
    )
    .await
    .unwrap();
    assert_eq!(
        run.append("u-2", "\"second\"").await.unwrap(),
        Appended::Written
    );
    assert_eq!(
        run.append("u-2", "\"second\"").await.unwrap(),
        Appended::Duplicate,
        "同一个 msg_id 重投不能写第二遍"
    );
    run.eof().await.unwrap();
    assert!(matches!(
        wait_exit(&run).await,
        RunState::Exited { code: 0, .. }
    ));

    let out = run.drain(0).await.unwrap();
    assert_eq!(out.matches("\"first\"").count(), 1, "{out}");
    assert_eq!(
        out.matches("\"second\"").count(),
        1,
        "重投的那条只能出现一次: {out}"
    );
    assert!(out.contains("blazar_exit"), "{out}");
}

#[tokio::test]
async fn a_prompt_line_equal_to_a_heredoc_delimiter_is_just_text() {
    let marker = std::env::temp_dir().join(format!("pwned-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let evil = format!("fix bug\nBLZ_CMD_EOF\ntouch {}\nEOF\n'", marker.display());
    let spec = ExecSpec::new("printf").arg("%s").arg(&evil);
    let run = launch(local(), &rid("inject"), &spec, None, RunMode::Null)
        .await
        .unwrap();
    wait_exit(&run).await;
    assert!(!marker.exists(), "提示词里的文本被当成命令执行了");
    assert!(
        run.drain(0).await.unwrap().contains("BLZ_CMD_EOF"),
        "文本要原样到达 agent"
    );
}

#[tokio::test]
async fn secrets_from_env_files_reach_the_agent_but_not_the_run_dir() {
    let secret = format!("sk-ant-oat01-test-{}", std::process::id());
    let file = std::env::temp_dir().join(format!("blz-secret-{}", std::process::id()));
    std::fs::write(&file, format!("{secret}\n")).unwrap();
    let spec = ExecSpec::new("bash")
        .arg("-c")
        .arg(r#"printf '[%s]' "$TOKEN""#)
        .env_file("TOKEN", &file);
    let run = launch(local(), &rid("secret"), &spec, None, RunMode::Null)
        .await
        .unwrap();
    wait_exit(&run).await;
    let out = run.drain(0).await.unwrap();
    assert!(out.contains(&format!("[{secret}]")), "{out}");
    let cmd = std::fs::read_to_string(std::path::Path::new(&run.dir).join("cmd.sh")).unwrap();
    assert!(cmd.contains("$(cat "), "{cmd}");
    for f in std::fs::read_dir(&run.dir).unwrap() {
        let path = f.unwrap().path();
        if path.ends_with("out.jsonl") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            assert!(
                !text.contains(&secret),
                "{} 里出现了明文 token",
                path.display()
            );
        }
    }
    run.remove().await.unwrap();
    let _ = std::fs::remove_file(&file);
}

#[tokio::test]
async fn the_agent_outlives_whoever_launched_it() {
    let spec = ExecSpec::new("bash").arg("-c").arg("sleep 30");
    let run = launch(local(), &rid("outlive"), &spec, None, RunMode::Null)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(matches!(run.probe().await.unwrap(), RunState::Alive { .. }));
    run.hard_kill().await.unwrap();
    assert!(matches!(
        run.probe().await.unwrap(),
        RunState::Exited { .. }
    ));
}

#[cfg(unix)]
fn pid_alive(dir: &str, name: &str) -> bool {
    let pid = std::fs::read_to_string(std::path::Path::new(dir).join(name)).unwrap();
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
fn reap(dir: &str, name: &str) {
    if let Ok(pid) = std::fs::read_to_string(std::path::Path::new(dir).join(name)) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// The run's own leftovers still go when the agent exits; only a process the
/// agent explicitly marked with `BLAZAR_DETACH=1` is left alone. Reading
/// another process's environment needs /proc, so the mark only works on Linux.
#[cfg(unix)]
#[tokio::test]
async fn leftovers_are_reaped_but_a_detached_process_is_kept() {
    let agent = ExecSpec::new("bash").arg("-c").arg(
        "nohup sleep 300 >/dev/null 2>&1 & echo $! > plain.pid; \
         BLAZAR_DETACH=1 nohup sleep 300 >/dev/null 2>&1 & echo $! > kept.pid; \
         sleep 0.3",
    );
    let run = launch(local(), &rid("detach"), &agent, None, RunMode::Null)
        .await
        .unwrap();
    assert!(matches!(
        wait_exit(&run).await,
        RunState::Exited { code: 0, .. }
    ));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let plain = pid_alive(&run.dir, "plain.pid");
    let kept = pid_alive(&run.dir, "kept.pid");
    reap(&run.dir, "plain.pid");
    reap(&run.dir, "kept.pid");
    assert!(!plain, "没标记的残留进程（nohup 也一样）随这一轮结束被清掉");
    assert_eq!(
        kept,
        cfg!(target_os = "linux"),
        "标了 BLAZAR_DETACH=1 的进程在 Linux 上留下来"
    );
}

#[test]
fn a_detach_mark_inherited_from_the_launcher_does_not_reach_the_agent() {
    let unset = RUN_SH
        .find("unset BLAZAR_DETACH")
        .expect("run.sh 要清掉继承来的标记");
    let start = RUN_SH.find("bash cmd.sh").unwrap();
    assert!(unset < start, "标记要在起 agent 之前清掉，否则整轮都不清理");
}

#[tokio::test]
async fn following_resumes_exactly_from_the_byte_offset() {
    let run = launch(
        local(),
        &rid("follow"),
        &echo_agent(),
        Some("u-1\t\"a\""),
        RunMode::Relay,
    )
    .await
    .unwrap();
    run.append("u-2", "\"b\"").await.unwrap();
    run.eof().await.unwrap();
    wait_exit(&run).await;

    let mut s = run.follow(0).await.unwrap();
    let mut off = 0u64;
    let mut first = Vec::new();
    for _ in 0..2 {
        let l = s.stdout.next().await.unwrap();
        off += l.len() as u64 + 1;
        first.push(l);
    }
    drop(s);

    let rest = run.drain(off).await.unwrap();
    let all = format!("{}\n{rest}", first.join("\n"));
    assert_eq!(all, run.drain(0).await.unwrap(), "续读要逐字节一致");
}

#[tokio::test]
async fn a_replaced_input_file_is_detected_instead_of_silently_dropping_input() {
    let run = launch(local(), &rid("inode"), &echo_agent(), None, RunMode::Relay)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let p = std::path::Path::new(&run.dir).join("in.jsonl");
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, "").unwrap();
    assert!(
        matches!(
            run.probe().await.unwrap(),
            RunState::Alive {
                input_replaced: true,
                ..
            }
        ),
        "要探测得出输入文件被换过"
    );
    assert!(
        run.append("u-9", "\"x\"").await.is_err(),
        "写进新文件等于没送达，必须报错"
    );
    run.hard_kill().await.unwrap();
}

fn remote() -> Option<Arc<dyn NodeTransport>> {
    let h = std::env::var("BLAZAR_TEST_SSH_HOST").ok()?;
    Some(Arc::new(crate::SshTransport::new(h)))
}

#[tokio::test]
#[ignore = "requires an explicitly authorized remote test machine"]
async fn remote_dedup_holds_on_gnu_grep_hosts() {
    let Some(t) = remote() else { return };
    let run = DetachedRun::launch(t, &rid("rdedup"), &echo_agent(), None, RunMode::Relay)
        .await
        .unwrap();
    for _ in 0..3 {
        run.append("u-7", "\"once\"").await.unwrap();
    }
    run.eof().await.unwrap();
    wait_exit(&run).await;
    let out = run.drain(0).await.unwrap();
    assert_eq!(
        out.matches("\"once\"").count(),
        1,
        "Linux 上重投三次也只能送达一次: {out}"
    );
}

#[tokio::test]
#[ignore = "requires an explicitly authorized remote test machine"]
async fn remote_orphaned_tool_processes_are_reaped_after_an_agent_crash() {
    let Some(t) = remote() else { return };
    let tag = rid("orphan");
    let agent = ExecSpec::new("bash").arg("-c").arg(format!(
        "setsid bash -c 'sleep 300; echo {tag}' & sleep 1; kill -KILL $$"
    ));
    let run = DetachedRun::launch(t.clone(), &tag, &agent, None, RunMode::Null)
        .await
        .unwrap();
    let st = wait_exit(&run).await;
    assert!(matches!(st, RunState::Exited { code: 137, .. }), "{st:?}");
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let left = t
        .exec(ExecSpec::new("bash").arg("-c").arg(format!(
            "grep -lz '^BLAZAR_RUN={tag}$' /proc/[0-9]*/environ 2>/dev/null | wc -l"
        )))
        .await
        .unwrap();
    assert_eq!(
        left.stdout.trim(),
        "0",
        "agent 崩溃后被收养的工具进程要被清掉"
    );
}

#[tokio::test]
#[ignore = "requires an explicitly authorized remote test machine"]
async fn remote_a_detached_setsid_process_outlives_the_turn() {
    let Some(t) = remote() else { return };
    let tag = rid("keep");
    let agent = ExecSpec::new("bash").arg("-c").arg(format!(
        "BLAZAR_DETACH=1 setsid nohup bash -c 'sleep 300; echo {tag}' >/dev/null 2>&1 & \
         setsid bash -c 'sleep 300; echo {tag}' & sleep 1"
    ));
    let run = DetachedRun::launch(t.clone(), &tag, &agent, None, RunMode::Null)
        .await
        .unwrap();
    wait_exit(&run).await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let count = |extra: &'static str| {
        let t = t.clone();
        let tag = tag.clone();
        async move {
            t.exec(ExecSpec::new("bash").arg("-c").arg(format!(
                "grep -lz '^BLAZAR_RUN={tag}$' /proc/[0-9]*/environ 2>/dev/null {extra} | wc -l"
            )))
            .await
            .unwrap()
            .stdout
            .trim()
            .to_owned()
        }
    };
    let left = count("| xargs -r grep -lz '^BLAZAR_DETACH=1$'").await;
    let all = count("").await;
    let _ = t
        .exec(ExecSpec::new("bash").arg("-c").arg(format!(
            "grep -lz '^BLAZAR_RUN={tag}$' /proc/[0-9]*/environ 2>/dev/null | sed 's#/proc/\\([0-9]*\\)/environ#\\1#' | xargs -r kill -KILL"
        )))
        .await;
    assert_eq!(left, "1", "标了 BLAZAR_DETACH=1 的长任务要活过这一轮");
    assert_eq!(all, "1", "没标记的 setsid 进程照样清掉");
}

#[tokio::test]
#[ignore = "requires an explicitly authorized remote test machine"]
async fn remote_survives_launcher_and_resumes_from_offset() {
    let Some(t) = remote() else { return };
    let run = DetachedRun::launch(
        t,
        &rid("rfollow"),
        &echo_agent(),
        Some("u-1\t\"a\""),
        RunMode::Relay,
    )
    .await
    .unwrap();
    assert!(matches!(run.probe().await.unwrap(), RunState::Alive { .. }));
    run.append("u-2", "\"b\"").await.unwrap();
    run.eof().await.unwrap();
    wait_exit(&run).await;
    let mut s = run.follow(0).await.unwrap();
    let first = s.stdout.next().await.unwrap();
    drop(s);
    let rest = run.drain(first.len() as u64 + 1).await.unwrap();
    assert_eq!(format!("{first}\n{rest}"), run.drain(0).await.unwrap());
}
