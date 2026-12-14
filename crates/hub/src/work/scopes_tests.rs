use super::*;
use axum::body::to_bytes;

/// Example commands for comparing generated assets against a baseline and
/// reading a build log on a remote test runner.
const LIST_OUTPUT: &str = "cd /srv/demo/build && ls product reference";
const GREP_CHECK: &str = "cd /srv/demo && grep -rn 'check_assets' tests 2>/dev/null | head";
const RUN_CHECK: &str = "cd /srv/demo && python3 tools/check_assets.py --formats html,css";
const SSH_LOG: &str = "ssh runner-a 'cd /srv/demo/build; grep -o \"error[^;]*\" run.log | sort | uniq -c | head; tail -8 post.log | cut -c1-300'";

fn bash(command: &str) -> Value {
    json!({ "tool_name": "Bash", "input": { "command": command, "description": "x" } })
}

fn step(command: &str, why: &str) -> Step {
    Step {
        command: command.into(),
        why: why.into(),
    }
}

#[test]
fn only_an_identical_shell_command_is_in_scope() {
    let steps = vec![
        step(LIST_OUTPUT, "列出输出目录"),
        step(SSH_LOG, "读构建日志"),
    ];
    assert_eq!(step_of(&steps, &bash(LIST_OUTPUT)), Some(0));
    assert_eq!(step_of(&steps, &bash(&format!("  {SSH_LOG}\n"))), Some(1));
    for outside in [
        LIST_OUTPUT.replace(
            "ls product reference",
            "ls product reference; rm -rf product",
        ),
        SSH_LOG.replace("tail -8", "tail -80"),
        "ssh runner-a 'cat /srv/demo/other.log'".to_owned(),
        LIST_OUTPUT[..LIST_OUTPUT.len() - 10].to_owned(),
    ] {
        assert_eq!(step_of(&steps, &bash(&outside)), None, "{outside}");
    }
    let read = json!({"tool_name": "Read", "input": {"command": LIST_OUTPUT}});
    assert_eq!(step_of(&steps, &read), None);
    let edit = json!({"tool_name": "Edit", "input": {"file_path": "/w/a.py"}});
    assert_eq!(step_of(&steps, &edit), None);
}

#[test]
fn a_request_is_checked_and_the_card_lists_every_step_with_its_limits() {
    let req = |steps: Vec<Step>, minutes| ScopeRequest {
        title: "构建产物与基准文件校验".into(),
        steps,
        minutes,
    };
    assert!(check(&req(vec![], None)).is_err());
    assert!(check(&req(vec![step(" ", "")], None)).is_err());
    assert!(check(&req(vec![step("ls\u{7}", "")], None)).is_err());
    assert!(
        check(&req(
            (0..21).map(|i| step(&format!("ls {i}"), "")).collect(),
            None
        ))
        .is_err()
    );
    let (_, steps, minutes) = check(&req(
        vec![
            step(LIST_OUTPUT, "a"),
            step(&format!(" {LIST_OUTPUT} "), "b"),
            step(SSH_LOG, ""),
        ],
        Some(9999),
    ))
    .unwrap();
    assert_eq!(steps.len(), 2, "a repeated step is listed once");
    assert_eq!(minutes, MINUTES_MAX);
    assert_eq!(
        check(&req(vec![step("ls", "")], None)).unwrap().2,
        MINUTES_DEFAULT
    );

    let body = card_body(&steps, 60);
    assert!(body.contains("批准后 60 分钟"));
    assert!(body.contains("只对发起这张卡的这条对话有效"));
    assert!(body.contains("逐字相同"));
    assert!(body.contains("仍会单独请你批准"));
    assert!(body.contains(&format!("$ {LIST_OUTPUT}")));
    assert!(body.contains(&format!("$ {SSH_LOG}")));
}

async fn state() -> (tempfile::TempDir, Shared) {
    let root = tempfile::tempdir().unwrap();
    let db = blazar_db::Db::open_in_memory().await.unwrap();
    let st = crate::state::AppState::with_services(
        db,
        "local".into(),
        None,
        crate::mesh::MeshCtx::new(None, root.path().to_path_buf()),
        crate::services::Services::Isolated,
    );
    sqlx::query("INSERT INTO nodes (id, name, transport, created_at) VALUES ('node', 'local', 'local', '0')")
        .execute(st.db.pool()).await.unwrap();
    for ws in ["ws", "other-ws"] {
        sqlx::query("INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES (?1, 'node', ?1, ?2, '0')")
            .bind(ws).bind(root.path().join(ws).to_str().unwrap()).execute(st.db.pool()).await.unwrap();
    }
    for (sid, ws, thread) in [
        ("s1", "ws", None),
        ("s1-next", "ws", Some("s1")),
        ("s2", "ws", None),
        ("s3", "other-ws", None),
    ] {
        sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, thread_id, created_at) VALUES (?1, ?2, 'claude_cli', ?3, '0')")
            .bind(sid).bind(ws).bind(thread).execute(st.db.pool()).await.unwrap();
    }
    (root, st)
}

async fn propose(st: &Shared, sid: Option<&str>, steps: &[(&str, &str)]) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    if let Some(sid) = sid {
        headers.insert(crate::bots::jobs::SESSION_HEADER, sid.parse().unwrap());
    }
    let res = request(
        State(st.clone()),
        headers,
        Json(ScopeRequest {
            title: "构建产物与基准文件校验".into(),
            steps: steps.iter().map(|(c, w)| step(c, w)).collect(),
            minutes: Some(30),
        }),
    )
    .await;
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn status_of(st: &Shared, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM approval_scopes WHERE id = ?1")
        .bind(id)
        .fetch_one(st.db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn an_approved_scope_covers_only_its_own_steps_thread_and_lifetime() {
    let (_root, st) = state().await;
    let steps = [
        (LIST_OUTPUT, "查看构建产物"),
        (GREP_CHECK, "查找检查脚本的引用"),
        (RUN_CHECK, "校验网页和样式表"),
        (SSH_LOG, "读取远端构建日志和错误统计"),
    ];
    assert_eq!(propose(&st, None, &steps).await.0, StatusCode::BAD_REQUEST);
    let (code, out) = propose(&st, Some("s1"), &steps).await;
    assert_eq!(code, StatusCode::OK, "{out}");
    let (id, card) = (out["id"].as_str().unwrap(), out["card"].as_str().unwrap());

    let (kind, body, ask): (String, String, String) =
        sqlx::query_as("SELECT kind, body, ask FROM inbox WHERE id = ?1")
            .bind(card)
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    assert_eq!(kind, "question");
    assert!(body.len() > 600, "the card isn't clipped to a preview");
    for (command, why) in steps {
        assert!(body.contains(command) && body.contains(why));
    }
    assert!(body.contains("批准后 30 分钟"));
    assert!(ask.contains(APPROVE) && ask.contains(DECLINE));

    // Before the user answers nothing is covered.
    assert!(find(&st, "s1", &bash(LIST_OUTPUT)).await.is_none());

    // Only the user's exact pick turns it on; a typed reply declines.
    assert_eq!(answered(&st, card, "好的，批准吧").await, Some(false));
    assert_eq!(status_of(&st, id).await, "declined");
    assert!(find(&st, "s1", &bash(LIST_OUTPUT)).await.is_none());
    assert_eq!(
        answered(&st, card, APPROVE).await,
        None,
        "a decided card stays decided"
    );

    let (_, out) = propose(&st, Some("s1"), &steps).await;
    let (id, card) = (out["id"].as_str().unwrap(), out["card"].as_str().unwrap());
    assert_eq!(answered(&st, card, APPROVE).await, Some(true));
    assert_eq!(status_of(&st, id).await, "approved");

    // Every listed step runs without a card, repeatedly, in the same thread,
    // including after the conversation continues in a new session.
    for (i, (command, _)) in steps.iter().enumerate() {
        for sid in ["s1", "s1", "s1-next"] {
            let hit = find(&st, sid, &bash(command)).await.expect(command);
            assert_eq!((hit.id.as_str(), hit.step), (id, i + 1));
        }
    }
    let hits: i64 = sqlx::query_scalar("SELECT hits FROM approval_scopes WHERE id = ?1")
        .bind(id)
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(hits, 12);

    // Outside the list, another tool, or another conversation: still asks.
    for outside in [
        RUN_CHECK.replace("html,css", "html,css,js"),
        SSH_LOG.replace("tail -8 post.log", "cat /srv/demo/other.log"),
        "ssh runner-a 'rm -rf /srv/demo/build'".to_owned(),
        format!("{LIST_OUTPUT} && rm -rf product"),
    ] {
        assert!(
            find(&st, "s1", &bash(&outside)).await.is_none(),
            "{outside}"
        );
    }
    let edit = json!({"tool_name": "Edit", "input": {"file_path": "/w/check_assets.py"}});
    assert!(find(&st, "s1", &edit).await.is_none());
    assert!(
        find(&st, "s2", &bash(LIST_OUTPUT)).await.is_none(),
        "another thread"
    );
    assert!(
        find(&st, "s3", &bash(LIST_OUTPUT)).await.is_none(),
        "another workspace"
    );

    // A session can't revoke for the user; the user can, at once.
    let mut agent = HeaderMap::new();
    agent.insert(crate::bots::jobs::SESSION_HEADER, "s1".parse().unwrap());
    let res = revoke(State(st.clone()), agent, Path(id.to_owned())).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(find(&st, "s1", &bash(LIST_OUTPUT)).await.is_some());

    // Past the deadline it is gone without anyone touching it.
    sqlx::query(
        "UPDATE approval_scopes SET expires_at = '2000-01-01T00:00:00+00:00' WHERE id = ?1",
    )
    .bind(id)
    .execute(st.db.pool())
    .await
    .unwrap();
    assert!(find(&st, "s1", &bash(LIST_OUTPUT)).await.is_none());

    sqlx::query(
        "UPDATE approval_scopes SET expires_at = '2999-01-01T00:00:00+00:00' WHERE id = ?1",
    )
    .bind(id)
    .execute(st.db.pool())
    .await
    .unwrap();
    assert!(find(&st, "s1", &bash(LIST_OUTPUT)).await.is_some());
    let res = revoke(State(st.clone()), HeaderMap::new(), Path(id.to_owned())).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(find(&st, "s1", &bash(LIST_OUTPUT)).await.is_none());
}

#[tokio::test]
async fn a_new_proposal_replaces_the_one_still_waiting() {
    let (_root, st) = state().await;
    let (_, first) = propose(&st, Some("s1"), &[(LIST_OUTPUT, "")]).await;
    let (_, second) = propose(&st, Some("s1"), &[(LIST_OUTPUT, ""), (SSH_LOG, "")]).await;
    assert_eq!(
        status_of(&st, first["id"].as_str().unwrap()).await,
        "revoked"
    );
    assert_eq!(
        status_of(&st, second["id"].as_str().unwrap()).await,
        "pending"
    );
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM inbox WHERE kind = 'question' AND archived_at IS NULL",
    )
    .fetch_one(st.db.pool())
    .await
    .unwrap();
    assert_eq!(open, 1, "the replaced card is withdrawn");
    assert_eq!(
        answered(&st, first["card"].as_str().unwrap(), APPROVE).await,
        None
    );
}
