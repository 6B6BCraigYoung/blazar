use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use blazar_runtime::ImageInput;
use blazar_transport::detached::{DetachedRun, RunState, isolated_local};
use serde_json::json;

use super::*;

const LOCATION: &str = "00112233445566778899aabbccddeeff";

#[tokio::test]
async fn workspace_location_grant_survives_database_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("workspace.db");
    let db = blazar_db::Db::open(&file).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes(id,name,transport,created_at) VALUES ('local','local','local','0')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES ('w','local','w','/fixture','0')")
        .execute(db.pool()).await.unwrap();
    let before: String =
        sqlx::query_scalar("SELECT claude_location_grant FROM workspaces WHERE id='w'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    sqlx::query("INSERT INTO sessions(id,workspace_id,runtime_kind,created_at,claude_execution_node,claude_location_grant)
        VALUES ('s','w','claude','0','ama-0',?)").bind(&before).execute(db.pool()).await.unwrap();
    db.pool().close().await;
    drop(db);
    let reopened = blazar_db::Db::open_read_only(&file).await.unwrap();
    let after: String = sqlx::query_scalar(
        "SELECT claude_location_grant FROM sessions_at_current_location WHERE id='s'",
    )
    .fetch_one(reopened.pool())
    .await
    .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn notebook_helper_preserves_stream_input_and_reattaches_to_the_same_local_run() {
    let dir = tempfile::tempdir().unwrap();
    let db_file = dir.path().join("custom hub.sqlite");
    let db = blazar_db::Db::open(&db_file).await.unwrap();
    let ws = WorkspaceId::new();
    let pid = crate::run::new_provider_session_id();
    let lease = dir.path().join("owner socket");
    let tag = "a".repeat(64);
    let mut s = SessionSpec::new("/untrusted-workspace", "修复这个文件");
    s.env.insert("BASH_ENV".into(), "workspace-startup".into());
    s.env_files
        .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "/untrusted-token".into());
    s.extra_args.push("--dangerously-skip-permissions".into());
    s.add_dirs.push("/untrusted".into());
    s.instructions = Some("private fixture instructions".into());
    s.model = Some("sonnet".into());
    s.images.push(ImageInput {
        media_type: "image/png".into(),
        data: "AQ==".into(),
    });
    let mut plan = detached_plan(
        &db,
        "claude-default",
        ws,
        &pid,
        false,
        true,
        &s,
        &lease,
        &tag,
        LOCATION,
    )
    .await
    .unwrap();
    assert_eq!(plan.mode, RunMode::Relay);
    assert_eq!(
        plan.spec.program,
        std::env::current_exe().unwrap().to_str().unwrap()
    );
    assert!(plan.spec.cwd.is_none() && plan.spec.env_files.is_empty());
    // Only the Hub's AMA roster is handed over, nothing else from its env.
    assert_eq!(
        plan.spec.env.keys().collect::<Vec<_>>(),
        [blazar_core_types::ama::AMA_NODES_ENV]
    );
    assert_eq!(
        plan.spec.env[blazar_core_types::ama::AMA_NODES_ENV],
        blazar_transport::ama_nodes().join(",")
    );
    assert_eq!(
        plan.spec.args,
        [
            "__claude-native-session",
            "--account",
            "claude-default",
            "--workspace",
            &ws.to_string(),
            "--session-id",
            &pid.0,
            "--db",
            db_file.canonicalize().unwrap().to_str().unwrap(),
            "--lease",
            lease.to_str().unwrap(),
            "--binding-tag",
            &tag,
            "--workspace-grant",
            LOCATION,
            "--writable",
            "--model",
            "sonnet",
        ]
    );
    // The fixture only echoes two stream-json records; it cannot open a network connection.
    let fixture = dir.path().join("fake hub");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
set -eu
test -z "${BASH_ENV+x}${CLAUDE_CODE_OAUTH_TOKEN+x}"
pwd -P > fixture.cwd
IFS= read -r first && printf '%s\n' "$first"
IFS= read -r second && printf '%s\n' "$second"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o700)).unwrap();
    plan.spec.program = fixture.to_str().unwrap().to_owned();
    let run = DetachedRun::launch_in(
        isolated_local(),
        &dir.path().join("runs"),
        "fixture-native",
        &plan.spec,
        plan.first_input.as_deref(),
        plan.mode,
    )
    .await
    .unwrap();
    let observed =
        DetachedRun::attach(isolated_local(), run.dir.clone(), run.run_id.clone()).observe_only();
    let approval = blazar_runtime::cli_runtime::approval_response_json(
        "approval-1",
        true,
        Some(&json!({})),
        "",
    );
    assert!(observed.append("stale", &approval).await.is_err());
    run.append("approved", &approval).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            observed.probe().await.unwrap(),
            RunState::Exited { code: 0, .. }
        ) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let log = observed.drain(0).await.unwrap();
    let cmd = std::fs::read_to_string(Path::new(&run.dir).join("cmd.sh")).unwrap();
    assert!(!cmd.contains("private fixture") && !log.contains("private fixture"));
    let mut lines = log.lines();
    let first: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(first["message"]["content"][0]["source"]["data"], "AQ==");
    assert_eq!(first["message"]["content"][1]["text"], s.prompt);
    assert_eq!(lines.next(), Some(approval.as_str()));
    let cwd = std::fs::read_to_string(Path::new(&run.dir).join("fixture.cwd")).unwrap();
    assert_eq!(
        Path::new(cwd.trim()),
        Path::new(&run.dir).canonicalize().unwrap()
    );
}

#[test]
fn owner_settings_only_serializes_the_selected_profile_fields_and_exact_tool_denials() {
    let mut s = SessionSpec::new(".", "private fixture chat text");
    s.env.insert(
        "ANTHROPIC_API_KEY".into(),
        "private fixture endpoint".into(),
    );
    s.extra_args.push("private fixture option".into());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&owner_settings(&s, false).unwrap()).unwrap(),
        json!({
            "instructions": null, "fast_mode": null, "thinking": null, "output_style": null, "disallowed_tools": [], "allowed_tools": []
        })
    );
    s.instructions = Some("line one\nline two".into());
    s.fast_mode = Some(false);
    s.thinking = Some(true);
    s.output_style = Some(" Explanatory ".into());
    s.allowed_tools = ["Read", "List", "mcp__blazar__List"]
        .map(String::from)
        .into();
    s.disallowed_tools = ["Read", "mcp__blazar__Read", "Grep", "Edit", "Bash"]
        .map(String::from)
        .into();
    let settings = owner_settings(&s, false).unwrap();
    assert_eq!(settings.last(), Some(&b'\n'));
    assert_eq!(settings.iter().filter(|b| **b == b'\n').count(), 1);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&settings).unwrap(),
        json!({
            "instructions": "line one\nline two", "fast_mode": false, "thinking": true,
            "output_style": "Explanatory", "disallowed_tools": ["Edit", "Grep", "Read"], "allowed_tools": ["List"],
        })
    );
    s.disallowed_tools.push("Read(./credentials/*)".into());
    assert!(owner_settings(&s, false).is_err());
    s.disallowed_tools.clear();
    s.allowed_tools.push("mcp__other__Read".into());
    assert!(owner_settings(&s, false).is_err());
    s.allowed_tools.clear();
    s.output_style = Some("style\nname".into());
    assert!(owner_settings(&s, false).is_err());
    s.output_style = None;
    s.instructions = Some("bad\0text".into());
    assert!(owner_settings(&s, false).is_err());
    s.instructions = Some("\\".repeat(17_000));
    assert!(
        owner_settings(&s, false).is_err(),
        "the bound applies to escaped JSON bytes"
    );
}

#[test]
fn registered_test_guidance_preserves_role_and_limits() {
    let mut spec = SessionSpec::new(".", "fix project");
    spec.instructions = Some("Private role".into());
    let settings = |spec: &SessionSpec, enabled| -> serde_json::Value {
        serde_json::from_slice(&owner_settings(spec, enabled).unwrap()).unwrap()
    };
    let plain = settings(&spec, false);
    let with_hint = settings(&spec, true);
    assert_eq!(plain["instructions"], "Private role");
    let instructions = with_hint["instructions"].as_str().unwrap();
    assert!(instructions.starts_with("Private role\n\n"));
    assert!(instructions.contains("隔离测试"));
    assert!(instructions.contains("fenced sh"));
    assert_eq!(plain["allowed_tools"], with_hint["allowed_tools"]);
    // Include escapes so the near-maximum size is measured on the JSON wire.
    spec.instructions = Some("\\".repeat(16_260));
    assert_eq!(settings(&spec, false), settings(&spec, true));
}

#[tokio::test]
async fn notebook_helper_validates_resume_bindings_and_supported_options() {
    let dir = tempfile::tempdir().unwrap();
    let db = blazar_db::Db::open(dir.path().join("hub.sqlite"))
        .await
        .unwrap();
    let ws = WorkspaceId::new();
    let pid = crate::run::new_provider_session_id();
    let tag = "0".repeat(64);
    let lease = dir.path().join("lease");
    let mut s = SessionSpec::new(".", "continue");
    let anchor = uuid::Uuid::now_v7().to_string();
    s.resume_at = Some(anchor.clone());
    s.effort = Some("xhigh".into());
    s.permission_mode = Some("plan".into());
    let plan = detached_plan(&db, "a", ws, &pid, true, false, &s, &lease, &tag, LOCATION)
        .await
        .unwrap();
    assert!(
        plan.spec.args.ends_with(
            &[
                "--resume",
                "--resume-at",
                &anchor,
                "--effort",
                "xhigh",
                "--permission-mode",
                "plan"
            ]
            .map(String::from)
        )
    );
    assert!(!plan.spec.args.iter().any(|a| a == "--writable"));
    assert!(
        detached_plan(&db, "a", ws, &pid, false, false, &s, &lease, &tag, LOCATION)
            .await
            .is_err()
    );
    assert!(
        detached_plan(
            &db,
            "a",
            ws,
            &pid,
            true,
            false,
            &s,
            Path::new("lease"),
            &tag,
            LOCATION
        )
        .await
        .is_err()
    );
    assert!(
        detached_plan(
            &db,
            "a",
            ws,
            &pid,
            true,
            false,
            &s,
            &lease,
            "malformed",
            LOCATION
        )
        .await
        .is_err()
    );
    s.permission_mode = Some("bypassPermissions".into());
    assert!(
        detached_plan(&db, "a", ws, &pid, true, false, &s, &lease, &tag, LOCATION)
            .await
            .is_err()
    );
    s.permission_mode = None;
    s.effort = Some("ultra".into());
    assert!(
        detached_plan(&db, "a", ws, &pid, true, false, &s, &lease, &tag, LOCATION)
            .await
            .is_err()
    );
    s.effort = None;
    let memory = blazar_db::Db::open_in_memory().await.unwrap();
    assert!(
        detached_plan(
            &memory, "a", ws, &pid, true, false, &s, &lease, &tag, LOCATION
        )
        .await
        .is_err()
    );
}
