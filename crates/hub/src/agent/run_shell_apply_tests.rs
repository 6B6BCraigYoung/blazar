use super::*;
use crate::api::workspace_test_delivery::{capture, capture_for_review};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

const GRANT: &str = "fedcba98fedcba98fedcba98fedcba98";
const ORIGINAL: &str = "本地未提交的内容\r\n";

async fn project() -> (tempfile::TempDir, Ctx, Arc<FakeTransport>) {
    let (dir, ctx, fake) = report_session().await;
    fs::write(dir.path().join("project/unit.txt"), ORIGINAL).unwrap();
    let task = serde_json::json!({"image":format!("vm-sha256:{}", "a".repeat(64)),
        "files":["unit.txt"], "argv":["/bin/true"]});
    sqlx::query("UPDATE workspace_test_tasks SET profile=?,task_grant=?")
        .bind(task.to_string())
        .bind(GRANT)
        .execute(ctx.st.db.pool())
        .await
        .unwrap();
    (dir, ctx, fake)
}

async fn grant(ctx: &Ctx, enabled: bool) {
    sqlx::query("UPDATE sessions SET workspace_shell_writeback_allowed=? WHERE id=?")
        .bind(enabled)
        .bind(ctx.sid.to_string())
        .execute(ctx.st.db.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn only_explicitly_reviewed_vm_files_on_a_write_enabled_session_can_be_applied() {
    let (dir, ctx, fake) = project().await;
    let file = dir.path().join("project/unit.txt");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    let inspect = capture(&ctx.st, ctx.sid, GRANT).await.unwrap();
    // A prior or read-only session can still run tests and see reports.
    assert!(!inspect.can_apply(&ctx.st).await.unwrap());
    assert!(capture_for_review(&ctx.st, ctx.sid, GRANT).await.is_err());
    grant(&ctx, true).await;
    assert!(inspect.can_apply(&ctx.st).await.unwrap());
    assert!(
        inspect
            .apply_change(&ctx.st, "unit.txt", ORIGINAL, "new")
            .await
            .is_err()
    );
    let target = capture_for_review(&ctx.st, ctx.sid, GRANT).await.unwrap();
    for (path, before, after) in [
        ("other", ORIGINAL, "new"),
        ("unit.txt", "wrong", "text"),
        ("unit.txt", ORIGINAL, "nul\0file"),
    ] {
        assert!(
            target
                .apply_change(&ctx.st, path, before, after)
                .await
                .is_err()
        );
    }
    let edited = "本地未提交的内容\r\n已确认的改动\n";
    assert_eq!(fs::read_to_string(&file).unwrap(), ORIGINAL);
    fake.probes.lock().unwrap().push_back("alive");
    target
        .apply_change(&ctx.st, "unit.txt", ORIGINAL, edited)
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o750
    );
    assert!(
        target
            .apply_change(&ctx.st, "unit.txt", ORIGINAL, edited)
            .await
            .is_err()
    );
    assert!(fake.inputs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reviewed_changes_refuse_moved_paths_replaced_files_and_changed_authority() {
    for revoke in [
        "new-file",
        "link",
        "external-edit",
        "account",
        "write",
        "grant",
        "root",
        "live",
        "private",
        "exited",
    ] {
        let (dir, ctx, fake) = project().await;
        let project = dir.path().join("project");
        let file = project.join("unit.txt");
        grant(&ctx, true).await;
        let target = capture_for_review(&ctx.st, ctx.sid, GRANT).await.unwrap();
        match revoke {
            "new-file" => {
                fs::rename(&file, project.join("old")).unwrap();
                fs::write(&file, ORIGINAL).unwrap();
            }
            "link" => {
                fs::rename(&file, project.join("old")).unwrap();
                symlink(project.join("old"), &file).unwrap();
            }
            "external-edit" => fs::write(&file, "user edits").unwrap(),
            "account" => rotate_test_subscription(&ctx.st).await,
            "write" => grant(&ctx, false).await,
            "grant" => {
                sqlx::query(
                    "UPDATE workspace_test_tasks SET task_grant=lower(hex(randomblob(16)))",
                )
                .execute(ctx.st.db.pool())
                .await
                .unwrap();
            }
            "root" => {
                fs::rename(&project, dir.path().join("old")).unwrap();
                fs::create_dir(&project).unwrap();
                fs::write(&file, ORIGINAL).unwrap();
            }
            "live" => {
                ctx.st.running.write().await.get_mut(&ctx.sid).unwrap().live =
                    Some(fixture_live(ctx.live.run.clone()));
            }
            "private" => {
                crate::workspace_bridge::record_hub_paths(ctx.st.db.pool(), [file.clone()])
                    .await
                    .unwrap()
            }
            "exited" => (),
            _ => unreachable!(),
        }
        if revoke != "exited" {
            fake.probes.lock().unwrap().push_back("alive");
        }
        assert!(
            target
                .apply_change(&ctx.st, "unit.txt", ORIGINAL, "overwrite")
                .await
                .is_err(),
            "{revoke}"
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            if revoke == "external-edit" {
                "user edits"
            } else {
                ORIGINAL
            }
        );
        assert!(fake.inputs.lock().unwrap().is_empty());
    }
}

#[test]
fn all_native_file_edit_denials_disable_writeback() {
    let mut spec = blazar_runtime::SessionSpec::new("/project", "prompt");
    assert!(crate::api::workspace_test_delivery::allows_file_edits(
        &spec
    ));
    for verb in ["Write", "Edit", "MultiEdit", "NotebookEdit"] {
        for prefix in ["", "mcp__blazar__"] {
            spec.disallowed_tools = vec![format!("{prefix}{verb}")];
            assert!(!crate::api::workspace_test_delivery::allows_file_edits(
                &spec
            ));
        }
    }
}

async fn ssh_project() -> (tempfile::TempDir, Ctx, Arc<FakeTransport>) {
    let fixture = project().await;
    let ctx = &fixture.1;
    let profile: String =
        sqlx::query_scalar("SELECT profile FROM workspace_test_tasks WHERE workspace_id=?")
            .bind(ctx.ws.to_string())
            .fetch_one(ctx.st.db.pool())
            .await
            .unwrap();
    sqlx::query("INSERT INTO nodes(id,name,transport,created_at) VALUES('remote-source','workspace-fixture','ssh','0')")
        .execute(ctx.st.db.pool()).await.unwrap();
    sqlx::query(
        "UPDATE workspaces SET node_id='remote-source',path='/synthetic/source/project' WHERE id=?",
    )
    .bind(ctx.ws.to_string())
    .execute(ctx.st.db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE sessions SET claude_location_grant=(SELECT claude_location_grant FROM workspaces WHERE id=sessions.workspace_id) WHERE id=?")
        .bind(ctx.sid.to_string()).execute(ctx.st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO workspace_test_tasks(workspace_id,profile,task_grant) VALUES(?,?,?)")
        .bind(ctx.ws.to_string())
        .bind(profile)
        .bind(GRANT)
        .execute(ctx.st.db.pool())
        .await
        .unwrap();
    grant(ctx, true).await;
    fixture
}

#[tokio::test]
async fn remote_vm_writeback_cannot_publish_across_account_or_source_changes_during_stage() {
    use crate::workspace_bridge::{test_vm_commands, test_vm_source};
    for revoke in [
        "none",
        "account",
        "location",
        "process",
        "input",
        "permission",
    ] {
        let (dir, ctx, fake) = ssh_project().await;
        let script = test_vm_source(dir.path(), "wait-stage");
        let target = capture(&ctx.st, ctx.sid, GRANT).await.unwrap();
        assert!(target.remote_vm_source().is_none());
        assert!(!dir.path().join("launch").exists());
        let target = target
            .pin_test_vm_source(&ctx.st, true, script.as_os_str())
            .await
            .unwrap();
        let source = target.remote_vm_source().unwrap();
        assert_eq!(source.snapshot().await.unwrap()[0].path, "unit.txt");
        fake.probes.lock().unwrap().push_back("alive");
        let send = ctx.st.clone();
        let apply =
            tokio::spawn(
                async move { target.apply_change(&send, "unit.txt", "old", "after").await },
            );
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.path().join("stage-open").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        match revoke {
            "account" => rotate_test_subscription(&ctx.st).await,
            "location" => {
                sqlx::query("UPDATE workspaces SET path='/synthetic/other' WHERE id=?")
                    .bind(ctx.ws.to_string())
                    .execute(ctx.st.db.pool())
                    .await
                    .unwrap();
            }
            "process" => {
                ctx.st.running.write().await.get_mut(&ctx.sid).unwrap().live =
                    Some(fixture_live(ctx.live.run.clone()));
            }
            "input" => {
                ctx.live.state.lock().await.eof_sent = true;
            }
            "permission" => grant(&ctx, false).await,
            "none" => (),
            _ => unreachable!(),
        }
        std::fs::write(dir.path().join("release"), b"").unwrap();
        let outcome = apply.await.unwrap();
        assert_eq!(outcome.is_ok(), revoke == "none", "{revoke}");
        let cmds = test_vm_commands(dir.path());
        assert_eq!(
            cmds.iter().filter(|v| v.get("publish").is_some()).count(),
            usize::from(revoke == "none")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("launch"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        if revoke != "none" {
            assert!(!source.active());
        }
        assert!(fake.inputs.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_read_only_remote_vm_lease_can_read_but_never_stages_a_file() {
    let (dir, ctx, _) = ssh_project().await;
    let script = crate::workspace_bridge::test_vm_source(dir.path(), "happy");
    let target = capture(&ctx.st, ctx.sid, GRANT)
        .await
        .unwrap()
        .pin_test_vm_source(&ctx.st, false, script.as_os_str())
        .await
        .unwrap();
    target.remote_vm_source().unwrap().snapshot().await.unwrap();
    assert!(
        target
            .apply_change(&ctx.st, "unit.txt", "old", "new")
            .await
            .is_err()
    );
    assert!(
        !crate::workspace_bridge::test_vm_commands(dir.path())
            .iter()
            .any(|v| v.get("stage").is_some())
    );
}
