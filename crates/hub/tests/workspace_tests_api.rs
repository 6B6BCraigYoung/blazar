#![cfg(unix)]
mod common;
#[path = "workspace_cases/literal_manifest.rs"]
mod literal_manifest;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use blazar_hub::{HubConfig, build_state_with_services, services::Services};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::net::SocketAddr;
use tower::ServiceExt;

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    body: Value,
    peer: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("X-Forwarded-For", "127.0.0.1")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    if let Some(p) = peer {
        req.extensions_mut()
            .insert(ConnectInfo(p.parse::<SocketAddr>().unwrap()));
    }
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn fixture() -> (
    tempfile::TempDir,
    std::sync::Arc<blazar_hub::AppState>,
    Router,
) {
    let temp = tempfile::tempdir().unwrap();
    blazar_hub::ensure_private_dir(temp.path()).unwrap();
    let st = build_state_with_services(
        &HubConfig {
            db_path: temp.path().join("hub.sqlite"),
            bind: ([127, 0, 0, 1], 0).into(),
            mesh_via: "local".into(),
            mesh_container: None,
            mesh_discovery: false,
            engine_dir: None,
        },
        Services::Isolated,
    )
    .await
    .unwrap();
    let app = common::authenticated_router(st.clone());
    (temp, st, app)
}

#[tokio::test]
async fn shell_previews_require_a_local_pinned_session_and_run_cannot_override_argv() {
    let (_root, _st, router) = fixture().await;
    let sid = uuid::Uuid::now_v7();
    let path = format!("/api/sessions/{sid}/workspace-test");
    let preview = format!("{path}/shell-preview");
    let request = json!({"task_grant":"a".repeat(32), "command":"printf smoke"});
    let local = Some("127.0.0.1:3111");
    for peer in [None, Some("192.0.2.5:3111")] {
        assert_eq!(
            call(&router, "POST", &preview, request.clone(), peer)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        call(&router, "POST", &preview, request.clone(), local)
            .await
            .0,
        StatusCode::CONFLICT
    );
    for field in [
        "image",
        "files",
        "argv",
        "env",
        "session_id",
        "cwd",
        "network",
    ] {
        let mut amended = request.clone();
        amended[field] = json!("unapproved");
        assert_eq!(
            call(&router, "POST", &preview, amended, local).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let injected =
        json!({"task_grant":"a".repeat(32),"attempt":"b".repeat(32),"command":"printf different"});
    assert_eq!(
        call(&router, "POST", &path, injected, local).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn sharing_and_applying_require_separate_notebook_receipts_and_reject_client_content() {
    let (_temp, st, app) = fixture().await;
    let sid = uuid::Uuid::now_v7();
    let local = Some("127.0.0.1:3333");
    let body = json!({"task_grant":"a".repeat(32),"receipt":"b".repeat(32)});
    for action in ["share", "apply"] {
        let path = format!("/api/sessions/{sid}/workspace-test/{action}");
        for peer in [None, Some("192.0.2.7:2222")] {
            assert_eq!(
                call(&app, "POST", &path, body.clone(), peer).await.0,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            call(&app, "POST", &path, body.clone(), local).await.0,
            StatusCode::CONFLICT
        );
        for key in [
            "stdout",
            "text",
            "share_preview",
            "target_session",
            "workspace_id",
            "path",
            "before",
            "after",
        ] {
            let mut injected = body.clone();
            injected[key] = json!("client supplied private text");
            assert_eq!(
                call(&app, "POST", &path, injected, local).await.0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM events")
            .fetch_one(st.db.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn only_the_notebook_can_register_a_task_for_the_exact_workspace_location() {
    let (temp, st, app) = fixture().await;
    let local = Some("127.0.0.1:4000");
    let remote = Some("192.0.2.1:4000");
    let (s, ws) = call(
        &app,
        "POST",
        "/api/workspaces",
        json!({"node":"local","name":"fixture","path":temp.path()}),
        local,
    )
    .await;
    assert!(s.is_success(), "{ws}");
    let id = ws["id"].as_str().unwrap();
    let path = format!("/api/workspaces/{id}/test-task");
    let inspect = || call(&app, "GET", &path, Value::Null, local);
    for peer in [remote, None] {
        assert_eq!(
            call(&app, "GET", &path, Value::Null, peer).await.0,
            StatusCode::FORBIDDEN
        );
    }
    let (status, empty) = inspect().await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["source_oci_supported"], cfg!(target_os = "linux"));
    assert!(empty["task_grant"].is_null());
    let location = &empty["location_grant"];
    let profile = json!({"image":format!("sha256:{}","a".repeat(64)),"argv":["/bin/sh","tests.sh"],"files":["tests.sh"]});
    let edit = json!({"profile":profile,"location_grant":location,"task_grant":null});
    assert_eq!(
        call(&app, "PUT", &path, edit.clone(), remote).await.0,
        StatusCode::FORBIDDEN
    );
    let bad = json!({"location_grant":location,"profile":{"files":[".env"],"argv":["/bin/true"],"image":profile["image"]}});
    assert_eq!(
        call(&app, "PUT", &path, bad, local).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, "PUT", &path, edit.clone(), local).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, saved) = inspect().await;
    assert_eq!(saved["profile"], profile);
    assert_eq!(saved["location_grant"], *location);
    assert!(saved["next_run"].is_null());
    assert!(saved["session_id"].is_null());
    assert!(saved["task_grant"].is_string());
    let without_new_grant =
        sqlx::query("UPDATE workspace_test_tasks SET profile='{}' WHERE workspace_id=?")
            .bind(id)
            .execute(st.db.pool())
            .await
            .unwrap_err();
    assert!(
        without_new_grant
            .to_string()
            .contains("requires a new grant")
    );
    assert_eq!(
        call(&app, "PUT", &path, edit, local).await.0,
        StatusCode::CONFLICT
    );
    let mut change =
        json!({"location_grant":location,"task_grant":saved["task_grant"],"profile":profile});
    assert_eq!(
        call(&app, "PUT", &path, change.clone(), local).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(inspect().await.1["task_grant"], saved["task_grant"]);
    change["profile"]["files"] = json!(["tests.sh", "src/lib.rs"]);
    assert_eq!(
        call(&app, "PUT", &path, change, local).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, updated) = inspect().await;
    assert_ne!(updated["task_grant"], saved["task_grant"]);
    assert_eq!(updated["location_grant"], *location);
    let malformed = json!({"location_grant":location,"task_grant":updated["task_grant"]});
    assert!(
        !call(&app, "PUT", &path, malformed, local)
            .await
            .0
            .is_success()
    );
    sqlx::query("UPDATE workspaces SET path='/different-source' WHERE id=?")
        .bind(id)
        .execute(st.db.pool())
        .await
        .unwrap();
    let (_, moved) = inspect().await;
    assert!(moved["profile"].is_null());
    assert_ne!(moved["location_grant"], *location);
    assert_eq!(
        call(
            &app,
            "PUT",
            &path,
            json!({"location_grant":location,"profile":profile}),
            local
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sessions")
            .fetch_one(st.db.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn notebook_vm_negotiation_protects_registrations_and_rejects_unavailable_sources() {
    let (temp, st, app) = fixture().await;
    let peer = Some("127.0.0.1:4000");
    let vm = json!({"image": format!("vm-sha256:{}", "a".repeat(64)), "argv":["/bin/sh","test.sh"], "files":["test.sh"]});
    let linux = json!({"image": format!("sha256:{}", "f".repeat(64)), "argv":["/bin/sh","test.sh"], "files":["test.sh"]});
    for node in ["local", "fixture-remote"] {
        // create_workspace checks the folder on its machine; the remote
        // fixture has no reachable host, so its workspace is recorded directly.
        let ws = if node == "local" {
            let (status, ws) = call(
                &app,
                "POST",
                "/api/workspaces",
                json!({"node":node,"name":node,"path":temp.path()}),
                peer,
            )
            .await;
            assert!(status.is_success(), "{ws}");
            ws
        } else {
            let id = uuid::Uuid::now_v7().to_string();
            sqlx::query("INSERT INTO nodes (id, name, transport, created_at) VALUES ('fixture-remote-node', ?1, 'ssh', '0')")
                .bind(node).execute(st.db.pool()).await.unwrap();
            sqlx::query("INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES (?1, 'fixture-remote-node', ?2, ?3, '0')")
                .bind(&id).bind(node).bind(temp.path().display().to_string()).execute(st.db.pool()).await.unwrap();
            json!({"id": id})
        };
        let id = ws["id"].as_str().unwrap();
        let legacy = format!("/api/workspaces/{id}/test-task");
        let modern = format!("{legacy}?vm=1&ssh_vm=1");
        let (status, current) = call(&app, "GET", &modern, Value::Null, peer).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            current["source_oci_supported"],
            node != "local" || cfg!(target_os = "linux")
        );
        assert_eq!(
            current["notebook_vm"],
            json!({"supported":false,"environments":[]})
        );
        let location = &current["location_grant"];
        let edit = |new: &Value, grant: &Value| json!({"location_grant":location,"task_grant":grant,"profile":new});
        for url in [&legacy, &modern] {
            assert_eq!(
                call(&app, "PUT", url, edit(&vm, &Value::Null), peer)
                    .await
                    .0,
                StatusCode::CONFLICT
            );
        }
        // A previously registered environment may have become unavailable since its last use.
        let grant = Value::String("a".repeat(32));
        sqlx::query(
            "INSERT INTO workspace_test_tasks(workspace_id,profile,task_grant) VALUES(?,?,?)",
        )
        .bind(id)
        .bind(vm.to_string())
        .bind(grant.as_str().unwrap())
        .execute(st.db.pool())
        .await
        .unwrap();
        for url in [&legacy, &format!("{legacy}?vm=0")] {
            let (status, body) = call(&app, "GET", url, Value::Null, peer).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(body.get("profile").is_none());
            for replacement in [&Value::Null, &linux] {
                assert_eq!(
                    call(&app, "PUT", url, edit(replacement, &grant), peer)
                        .await
                        .0,
                    StatusCode::CONFLICT
                );
            }
        }
        let (status, stored) = call(&app, "GET", &modern, Value::Null, peer).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stored["profile"], vm);
        assert_eq!(stored["task_grant"], grant);
        assert!(stored["next_run"].is_null());
        let old_vm_ui = format!("{legacy}?vm=1");
        let (status, old_view) = call(&app, "GET", &old_vm_ui, Value::Null, peer).await;
        if node == "local" {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(old_view["profile"], vm);
        } else {
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(old_view.get("profile").is_none() && old_view.get("next_run").is_none());
            for replacement in [&Value::Null, &linux] {
                assert_eq!(
                    call(&app, "PUT", &old_vm_ui, edit(replacement, &grant), peer)
                        .await
                        .0,
                    StatusCode::CONFLICT
                );
            }
        }
        let replacement = if node == "local" {
            &Value::Null
        } else {
            &linux
        };
        assert_eq!(
            call(&app, "PUT", &modern, edit(replacement, &grant), peer)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (status, switched) = call(&app, "GET", &legacy, Value::Null, peer).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&switched["profile"], replacement);
        assert!(switched.get("notebook_vm").is_none());
    }
}
