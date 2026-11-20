use super::*;
use std::path::Path;
use std::time::Instant;

fn fixture_asset(key: &str) -> Result<PathBuf> {
    std::env::var_os(key)
        .map(PathBuf::from)
        .with_context(|| format!("missing {key}"))
}

#[tokio::test]
#[ignore = "requires local arm64 VZ fixtures; the SSH stream is replaced by a private pipe"]
async fn ssh_source_snapshot_roundtrips_through_offline_vm_and_reviewed_publish() -> Result<()> {
    use crate::workspace::vm_source::{self, Request, Response};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tools = Tools {
        helper: fixture_asset("BLAZAR_TEST_VM_HELPER")?,
        init: fixture_asset("BLAZAR_TEST_VM_INIT")?,
        bundle: None,
    };
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let registry = base.join("registry");
    let project = base.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("unit.txt"), "live changes\r\n")?;
    fs::write(project.join("tool.sh"), "#!/bin/sh\nprintf 'reviewed\\n'\n")?;
    fs::set_permissions(project.join("tool.sh"), fs::Permissions::from_mode(0o700))?;
    fs::write(project.join(".env"), "fixture-only")?;
    let image = store::import(
        &registry,
        &fixture_asset("BLAZAR_TEST_VM_KERNEL")?,
        &fixture_asset("BLAZAR_TEST_VM_BASE")?,
        "SSH fixture",
    )?
    .image;
    let task = TestTask {
        image,
        files: vec!["unit.txt".into(), "tool.sh".into()],
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "set -eu\ntest ! -e .env\ncat unit.txt\n./tool.sh > unit.txt".into(),
        ],
    };
    let root = Arc::new(crate::workspace::scoped_dir(&project, &[])?);
    let (client, server) = tokio::io::duplex(16384);
    let (read, write) = tokio::io::split(server);
    let source = tokio::spawn(vm_source::serve_io(root, BufReader::new(read), write));
    let (read, mut write) = tokio::io::split(client);
    let mut replies = BufReader::new(read).lines();
    async fn send(
        writer: &mut (impl tokio::io::AsyncWrite + Unpin),
        request: Request,
    ) -> Result<()> {
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        writer.write_all(&line).await?;
        writer.flush().await?;
        Ok(())
    }
    assert_eq!(
        replies.next_line().await?.as_deref(),
        Some(vm_source::HELLO)
    );
    send(
        &mut write,
        Request::Prepare {
            prepare: task.files.clone(),
            writable: true,
        },
    )
    .await?;
    assert_eq!(
        replies.next_line().await?.as_deref(),
        Some(r#"{"ready":true}"#)
    );
    send(&mut write, Request::Snapshot { snapshot: true }).await?;
    let mut files = Vec::new();
    for (i, path) in task.files.iter().enumerate() {
        let row = replies
            .next_line()
            .await?
            .context("expected a snapshot file")?;
        let Response::File {
            index,
            data,
            executable,
        } = serde_json::from_str(&row)?
        else {
            anyhow::bail!("unexpected source frame");
        };
        assert_eq!(index, i);
        files.push(SnapshotFile {
            path: path.clone(),
            bytes: STANDARD.decode(data)?,
            executable,
        });
    }
    assert_eq!(
        replies.next_line().await?.as_deref(),
        Some(r#"{"complete":true}"#)
    );
    let job = tools.prepare_snapshot(registry, task, files, true).await?;
    let report = job.run().await?;
    assert_eq!(report["exit_code"], 0);
    assert_eq!(report["stdout"], "live changes\r\n");
    assert_eq!(
        report["changes"],
        serde_json::json!([{"path":"unit.txt","before":"live changes\r\n","after":"reviewed\n"}])
    );
    let change = &report["changes"][0];
    send(
        &mut write,
        Request::Stage {
            stage: 0,
            before: change["before"].as_str().unwrap().into(),
            after: change["after"].as_str().unwrap().into(),
        },
    )
    .await?;
    assert_eq!(
        replies.next_line().await?.as_deref(),
        Some(r#"{"staged":true}"#)
    );
    assert_eq!(
        fs::read_to_string(project.join("unit.txt"))?,
        "live changes\r\n"
    );
    send(&mut write, Request::Publish { publish: true }).await?;
    assert_eq!(
        replies.next_line().await?.as_deref(),
        Some(r#"{"applied":true}"#)
    );
    assert_eq!(fs::read_to_string(project.join("unit.txt"))?, "reviewed\n");
    write.shutdown().await?;
    source.await??;
    Ok(())
}

async fn prepare(
    tools: &Tools,
    registry: &Path,
    image: &str,
    project: &Path,
    script: &str,
    inputs: &[&str],
) -> Result<Prepared> {
    fs::write(project.join("test.sh"), script)?;
    let profile = TestTask {
        image: image.into(),
        argv: vec!["/bin/sh".into(), "test.sh".into()],
        files: std::iter::once("test.sh")
            .chain(inputs.iter().copied())
            .map(str::to_owned)
            .collect(),
    };
    tools
        .clone()
        .prepare(registry.into(), profile, project.into(), vec![])
        .await
}

#[tokio::test]
#[ignore = "requires offline arm64 fixtures and the signed VZ helper"]
async fn one_time_shell_runs_multiline_in_the_guest_and_preserves_the_project() -> Result<()> {
    let tools = Tools {
        helper: fixture_asset("BLAZAR_TEST_VM_HELPER")?,
        init: fixture_asset("BLAZAR_TEST_VM_INIT")?,
        bundle: None,
    };
    let base = tempfile::tempdir()?;
    let root = base.path().canonicalize()?;
    let registry = root.join("registry");
    let image = store::import(
        &registry,
        &fixture_asset("BLAZAR_TEST_VM_KERNEL")?,
        &fixture_asset("BLAZAR_TEST_VM_BASE")?,
        "temporary command acceptance",
    )?
    .image;
    let project = root.join("project");
    fs::create_dir(&project)?;
    fs::write(project.join("project input"), "notebook edit\n")?;
    fs::write(project.join(".env"), "synthetic excluded value")?;
    fs::write(project.join("outside-manifest"), "excluded")?;
    let preset = TestTask {
        image,
        argv: vec!["/bin/false".into()],
        files: vec!["project input".into()],
    };
    let command = "set -eu\n\
        test \"$(id -u)\" = 65534\n\
        test ! -e .env\n\
        test ! -e outside-manifest\n\
        test -z \"${CLAUDE_CODE_OAUTH_TOKEN-}${SSH_AUTH_SOCK-}\"\n\
        cat 'project input'\n\
        printf '%s\\n' 'guest edit' > 'project input'\n\
        cat <<-'END' >&2\n\tguest shell\n\tEND\nexit 19\n";
    let pinned = Arc::new(crate::workspace::scoped_dir(&project, &[])?);
    let job = tools
        .clone()
        .prepare_scoped(
            registry.clone(),
            preset.with_shell_command(command)?,
            pinned.clone(),
        )
        .await?;
    let staging = job.canonical.clone();
    assert_eq!(
        job.run().await?,
        serde_json::json!({
            "exit_code": 19, "stdout": "notebook edit\n", "stderr": "guest shell\n", "truncated": false
        })
    );
    assert_eq!(
        fs::read_to_string(project.join("project input"))?,
        "notebook edit\n"
    );
    assert_eq!(preset.argv, ["/bin/false"]);
    assert!(!staging.exists());
    fs::rename(&project, root.join("original"))?;
    fs::create_dir(&project)?;
    fs::write(project.join("project input"), "replacement")?;
    assert!(
        tools
            .prepare_scoped(registry, preset.with_shell_command(command)?, pinned)
            .await
            .is_err()
    );
    Ok(())
}

/// Opt-in acceptance against the actual signed VZ binary and guest PID 1.
/// One private registry and three sequential single-job guests keep the test
/// independent of the user's registry, accounts and any external network.
#[tokio::test]
#[ignore = "requires offline arm64 fixtures, the signed VZ helper and a full 90-second guest deadline"]
async fn registered_offline_vm_bounds_output_times_out_and_revokes_on_owner_eof() -> Result<()> {
    let tools = Tools {
        helper: fixture_asset("BLAZAR_TEST_VM_HELPER")?,
        init: fixture_asset("BLAZAR_TEST_VM_INIT")?,
        bundle: None,
    };
    let base = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root = base.path().canonicalize()?;
    let registry = root.join("registry");
    let image = store::import(
        &registry,
        &fixture_asset("BLAZAR_TEST_VM_KERNEL")?,
        &fixture_asset("BLAZAR_TEST_VM_BASE")?,
        "isolated acceptance",
    )?
    .image;
    let project = root.join("project");
    fs::create_dir(&project)?;
    const CAP: usize = 24 * 1024;
    // Split a UTF-8 character at the output limit, and fill stderr with bytes
    // that expand sixfold when the nonce-bearing JSON frame is encoded.
    fs::write(
        project.join("text"),
        format!("x{}", "测".repeat(CAP / 3 + 8)),
    )?;
    fs::write(project.join("zeros"), vec![0_u8; CAP + 1])?;
    let job = prepare(
        &tools,
        &registry,
        &image,
        &project,
        "set -eu\ncat text\ncat zeros >&2\nexit 13\n",
        &["text", "zeros"],
    )
    .await?;
    let staging = job.canonical.clone();
    let boot_and_run = Instant::now();
    let output = job.run().await?;
    let previous_duration = boot_and_run.elapsed();
    assert_eq!(output["exit_code"], 13);
    assert_eq!(output["truncated"], true);
    assert!(output["stdout"].as_str() == Some(&format!("x{}", "测".repeat((CAP - 1) / 3))));
    assert!(output["stderr"].as_str() == Some(&"\0".repeat(CAP)));
    assert!(!staging.exists());

    let sleeper = "set -eu\nprintf guest > only-in-guest\nsleep 180\nexit 23\n";
    let job = prepare(&tools, &registry, &image, &project, sleeper, &[]).await?;
    let staging = job.canonical.clone();
    let mut child = tokio::process::Command::new(&job.helper)
        .arg("--kernel")
        .arg(staging.join("kernel"))
        .arg("--initramfs")
        .arg(staging.join("initramfs"))
        .env_clear()
        .current_dir(&job.stage)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let lease = child.stdin.take().context("no owner lease")?;
    // The production helper only forwards serial output on a completed job.
    // Give this invocation a full successful boot interval before revocation.
    let warmup = (previous_duration + Duration::from_secs(2))
        .clamp(Duration::from_secs(5), Duration::from_secs(15));
    tokio::time::sleep(warmup).await;
    assert!(child.try_wait()?.is_none());
    drop(lease);
    let cancelled = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .context("VM helper kept running after its owner disconnected")??;
    assert_eq!(cancelled.status.code(), Some(125));
    assert!(cancelled.stdout.is_empty());
    assert!(cancelled.stderr.is_empty());
    drop(job);
    assert!(!staging.exists());
    assert!(!project.join("only-in-guest").exists());

    let job = prepare(&tools, &registry, &image, &project, sleeper, &[]).await?;
    let staging = job.canonical.clone();
    let start = Instant::now();
    let output = job.run().await?;
    assert_eq!(
        output,
        serde_json::json!({
            "exit_code":124, "stdout":"", "stderr":"Test exceeded its time limit.", "truncated":false
        })
    );
    assert!(start.elapsed() >= Duration::from_secs(85));
    assert!(!staging.exists());
    assert!(!project.join("only-in-guest").exists());
    Ok(())
}

/// Synthetic local project on the real hypervisor. This command returns only a
/// preview. It cannot modify the source and no VM is attached to a network.
#[tokio::test]
#[ignore = "requires dedicated offline arm64 kernel and root filesystem plus signed VZ helper"]
async fn explicit_vm_shell_review_exports_only_bounded_registered_edits() -> Result<()> {
    let tools = Tools {
        helper: fixture_asset("BLAZAR_TEST_VM_HELPER")?,
        init: fixture_asset("BLAZAR_TEST_VM_INIT")?,
        bundle: None,
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let registry = root.join("registry");
    let image = store::import(
        &registry,
        &fixture_asset("BLAZAR_TEST_VM_KERNEL")?,
        &fixture_asset("BLAZAR_TEST_VM_BASE")?,
        "isolated review acceptance",
    )?
    .image;
    let project = root.join("project");
    fs::create_dir(&project)?;
    fs::write(project.join("edit"), "原文\r\n")?;
    fs::write(project.join("untouched"), "unchanged")?;
    fs::write(project.join("end"), "clear me")?;
    let profile = TestTask {
        image,
        argv: vec!["/bin/false".into()],
        files: vec!["edit".into(), "untouched".into(), "end".into()],
    };
    let pinned = Arc::new(crate::workspace::scoped_dir(&project, &[])?);
    let command = "set -eu\nprintf '变更\\n' > edit\n: > end\nprintf ignored > undeclared\n(sleep 60; printf late > edit) >/dev/null 2>&1 &\nprintf logged\nexit 7";
    let job = tools
        .clone()
        .prepare_scoped_review(
            registry.clone(),
            profile.with_shell_command(command)?,
            pinned.clone(),
        )
        .await?;
    let stage = job.canonical.clone();
    assert_eq!(
        job.run().await?,
        serde_json::json!({"exit_code":7,"truncated":false,"stdout":"logged","stderr":"","changes":[{"path":"edit","before":"原文\r\n","after":"变更\n"},{"path":"end","before":"clear me","after":""}]})
    );
    assert!(!stage.exists());
    assert_eq!(fs::read(project.join("edit"))?, "原文\r\n".as_bytes());
    assert_eq!(fs::read(project.join("end"))?, b"clear me");
    assert!(!project.join("undeclared").exists());
    let invalid = "printf partially-changed > edit\nrm end";
    let unsupported = tools
        .clone()
        .prepare_scoped_review(
            registry.clone(),
            profile.with_shell_command(invalid)?,
            pinned.clone(),
        )
        .await?
        .run()
        .await?;
    assert_eq!(unsupported["changes"], serde_json::json!([]));
    assert!(
        unsupported["changes_notice"]
            .as_str()
            .unwrap()
            .contains("删除")
    );
    let plain = tools
        .prepare_scoped(registry, profile.with_shell_command(command)?, pinned)
        .await?
        .run()
        .await?;
    assert!(plain.get("changes").is_none());
    assert!(plain.get("changes_notice").is_none());
    Ok(())
}
