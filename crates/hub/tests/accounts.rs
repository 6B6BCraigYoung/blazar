mod common;

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use blazar_hub::accounts::{Account, LocalSubscriptionImport, import_subscription};
use blazar_hub::api::Shared;
use blazar_hub::{HubConfig, build_state_with_services, services::Services};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn app() -> (axum::Router, tempfile::TempDir) {
    let (st, dir) = state().await;
    (common::authenticated_router(st), dir)
}

async fn state() -> (blazar_hub::api::Shared, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    blazar_hub::ensure_private_dir(dir.path()).unwrap();
    let cfg = HubConfig {
        db_path: dir.path().join("blazar.sqlite"),
        bind: ([127, 0, 0, 1], 0).into(),
        mesh_via: "local".into(),
        mesh_container: None,
        mesh_discovery: true,
        engine_dir: None,
    };
    let st = build_state_with_services(&cfg, Services::Isolated)
        .await
        .unwrap();
    (st, dir)
}

async fn create_local(st: &Shared, label: &str, node: &str) -> Account {
    import_subscription(
        st,
        LocalSubscriptionImport::Create {
            label: label.into(),
            egress_node: node.into(),
        },
        "sk-ant-oat01-local-fixture".into(),
    )
    .await
    .unwrap()
}

async fn replace_local(st: &Shared, id: &str, token: &str) -> Result<Account, String> {
    import_subscription(
        st,
        LocalSubscriptionImport::Replace {
            account_id: id.into(),
        },
        token.into(),
    )
    .await
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(path);
    if body.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    let mut req = b
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let remote: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(remote));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn default_logins_are_listed_and_cannot_be_deleted() {
    let (app, _dir) = app().await;
    let (s, v) = call(&app, "GET", "/api/accounts", None).await;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<&str> = v["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["claude-default", "codex-default"]);
    let cli: Vec<&str> = v["cli"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(cli, ["devin-default", "droid-default"]);
    let (s, _) = call(&app, "POST", "/api/accounts/devin-default/quota", None).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(v["accounts"][0]["builtin"].as_bool().unwrap());
    assert_eq!(v["modes"]["claude"], "");

    let (s, _) = call(&app, "DELETE", "/api/accounts/claude-default", None).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn mode_accepts_auto_and_own_accounts_only() {
    let (app, _dir) = app().await;
    let set = |mode: &str| json!({ "provider": "claude", "mode": mode });

    let (s, _) = call(&app, "PUT", "/api/accounts/mode", Some(set("auto"))).await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = call(&app, "GET", "/api/accounts", None).await;
    assert_eq!(v["modes"]["claude"], "auto");

    let (s, _) = call(
        &app,
        "PUT",
        "/api/accounts/mode",
        Some(set("codex-default")),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "不能把 Codex 的账号设给 Claude");
    let (s, _) = call(&app, "PUT", "/api/accounts/mode", Some(set("nope"))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn disabling_and_renaming_a_login() {
    let (app, _dir) = app().await;
    let (s, v) = call(
        &app,
        "PUT",
        "/api/accounts/codex-default",
        Some(json!({ "label": "  工作号 ", "disabled": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["label"], "工作号");
    assert_eq!(v["disabled"], true);

    let (s, _) = call(
        &app,
        "PUT",
        "/api/accounts/codex-default",
        Some(json!({ "label": "" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn agent_profiles_remember_their_account() {
    let (app, _dir) = app().await;
    let (s, v) = call(
        &app,
        "POST",
        "/api/agent-profiles",
        Some(json!({ "name": "审查员", "runtime": "claude", "account": "auto" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["account"], "auto");

    let id = v["id"].as_str().unwrap().to_owned();
    let mut body = v.clone();
    body["account"] = json!("");
    let (s, v) = call(
        &app,
        "PUT",
        &format!("/api/agent-profiles/{id}"),
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["account"].is_null(), "空字符串表示跟随默认设置");
}

#[tokio::test]
async fn costs_without_runs_are_a_plain_zero() {
    let (app, _dir) = app().await;
    let (s, v) = call(
        &app,
        "POST",
        "/api/agent-profiles",
        Some(json!({ "name": "空闲", "runtime": "claude" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["id"].as_str().unwrap().to_owned();
    let (s, v) = call(&app, "GET", &format!("/api/agent-profiles/{id}"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["cost_30d"].to_string(), "0.0");
    let (s, v) = call(&app, "GET", "/api/analytics", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["totals"]["cost"].to_string(), "0.0");
}

#[tokio::test]
async fn the_default_login_can_switch_to_a_setup_token() {
    let (st, _dir) = state().await;
    assert!(replace_local(&st, "claude-default", "nope").await.is_err());
    let a = replace_local(&st, "claude-default", "sk-ant-oat01-blazar-test-token")
        .await
        .unwrap();
    assert_eq!(a.kind, "token");
    assert!(!a.builtin, "转换后有了自己的账号目录");
    assert!(!serde_json::to_string(&a).unwrap().contains("sk-ant-oat01"));
    assert!(
        replace_local(&st, "codex-default", "sk-ant-oat01-x")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn every_successful_token_import_advances_its_workspace_grant_revision() {
    let (st, dir) = state().await;
    let id = "claude-default";
    let revision = async || {
        sqlx::query_scalar::<_, i64>("SELECT workspace_grant_revision FROM accounts WHERE id = ?")
            .bind(id)
            .fetch_one(st.db.pool())
            .await
            .unwrap()
    };
    let import = |token: &'static str| replace_local(&st, id, token);

    assert_eq!(revision().await, 0);
    let token = "sk-ant-oat01-revision-fixture";
    let (first, second) = tokio::join!(import(token), import(token));
    let first = first.unwrap();
    second.unwrap();
    assert_eq!(revision().await, 2);
    import("sk-ant-oat01-replacement-fixture").await.unwrap();
    assert_eq!(revision().await, 3);

    let account_dir = first.config_dir.as_ref().unwrap();
    std::fs::rename(account_dir, dir.path().join("saved-account")).unwrap();
    std::fs::write(account_dir, b"not a directory").unwrap();
    assert!(import(token).await.is_err());
    assert_eq!(revision().await, 3);
}

#[tokio::test]
async fn imported_tokens_stay_on_the_hub_and_sessions_keep_their_account() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let a = replace_local(&st, "claude-default", "sk-ant-oat01-fixture-first")
        .await
        .unwrap();
    assert_eq!(a.status, "unknown");
    assert!(a.checked_at.is_none());
    let id = a.id.as_str();
    let account_path = format!("/api/accounts/{id}");
    for workspace in ["local", "test-workstation"] {
        assert!(
            blazar_hub::accounts::resolve(&st, "claude", workspace, Some(id), None, None, &[])
                .await
                .is_err()
        );
    }
    let (status, _) = call(
        &app,
        "PUT",
        &account_path,
        Some(json!({"egress_node":"ali"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &app,
        "PUT",
        &account_path,
        Some(json!({"egress_node":"ama-0"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "PUT",
        &account_path,
        Some(json!({"egress_node":"ama-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let b = create_local(&st, "second", "ama-1").await;
    assert_eq!(b.egress_node.as_deref(), Some("ama-1"));

    for phase in ["after import", "after directory"] {
        for node in ["local", "test-workstation"] {
            let denied =
                blazar_hub::accounts::resolve(&st, "claude", node, Some(id), None, None, &[])
                    .await
                    .unwrap_err();
            assert!(denied.contains("登记"), "{phase}: {denied}");
        }
        if phase == "after import" {
            assert_eq!(
                call(
                    &app,
                    "PUT",
                    &account_path,
                    Some(json!({"native_config_dir":"/home/fixture/profile"}))
                )
                .await
                .0,
                StatusCode::OK
            );
        }
    }
    assert_eq!(
        call(
            &app,
            "PUT",
            &account_path,
            Some(json!({"native_login_email":"first@example.test"}))
        )
        .await
        .0,
        StatusCode::OK
    );
    for workspace in ["local", "test-workstation"] {
        let selected = blazar_hub::accounts::resolve(
            &st,
            "claude",
            workspace,
            Some("auto"),
            Some(id),
            None,
            &[],
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(selected.id, id);
        assert!(!selected.proxy && !selected.auto);
        assert!(selected.token_file.is_none() && selected.env.is_none());
    }
    let (status, _) = call(&app, "PUT", &account_path, Some(json!({"disabled":true}))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        blazar_hub::accounts::resolve(&st, "claude", "local", Some("auto"), Some(id), None, &[])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn reenabling_an_account_never_restores_its_previous_workspace_grant() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let a = create_local(&st, "fixture", "ama-0").await;
    let path = format!("/api/accounts/{}", a.id);
    let update = |body| call(&app, "PUT", &path, Some(body));
    let (status, enrolled) = update(json!({
        "native_config_dir":"/fixture/account",
        "native_login_email":"owner@example.test"
    }))
    .await;
    assert_eq!(status, StatusCode::OK);
    let original_revision = enrolled["workspace_grant_revision"].as_i64().unwrap();
    let original = blazar_hub::accounts::get(&st, &a.id).await.unwrap();
    let tag = original.native_binding_tag().unwrap();
    for (patch, expected_revision) in [
        (json!({"disabled":true}), original_revision + 1),
        (json!({"disabled":true}), original_revision + 1),
        (json!({"disabled":false}), original_revision + 2),
        (json!({"label":"renamed fixture"}), original_revision + 2),
        (json!({"disabled":false}), original_revision + 2),
    ] {
        let (status, saved) = update(patch).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["workspace_grant_revision"], expected_revision);
    }
    let current = blazar_hub::accounts::get(&st, &a.id).await.unwrap();
    assert!(!current.disabled);
    assert_eq!(current.native_config_dir, original.native_config_dir);
    assert_eq!(current.egress_node, original.egress_node);
    assert_ne!(current.native_binding_tag().unwrap(), tag);
}

#[tokio::test]
async fn setup_token_quota_only_reads_live_snapshots_from_sessions() {
    use blazar_core_types::{Provider, RateLimit, RateLimitWindow, SessionId};
    use chrono::{Duration, Utc};

    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    sqlx::query("UPDATE accounts SET disabled = 1")
        .execute(st.db.pool())
        .await
        .unwrap();
    let account = create_local(&st, "test", "ama-0").await;
    let id = account.id.as_str();
    assert_eq!(call(&app,"PUT",&format!("/api/accounts/{id}"),Some(json!({"native_config_dir":"/home/fixture/profile","native_login_email":"quota@example.test"}))).await.0,StatusCode::OK);
    let quota = format!("/api/accounts/{id}/quota");
    let (status, empty) = call(&app, "POST", &quota, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(empty["error"].as_str().unwrap().contains("会话上报"));

    sqlx::query("INSERT INTO nodes (id, name, transport, created_at) VALUES ('quota-node', 'quota-node', 'local', '0')")
        .execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES ('quota-ws', 'quota-node', 'test', '/fixture', '0')")
        .execute(st.db.pool()).await.unwrap();
    let sid = SessionId::new();
    let tag = blazar_hub::accounts::get(&st, id)
        .await
        .unwrap()
        .native_binding_tag()
        .unwrap();
    sqlx::query("INSERT INTO sessions (id, workspace_id, runtime_kind, created_at, account_id, claude_credential_tag, request,claude_execution_node,claude_location_grant)
        SELECT ?1,id,'claude','0',?2,?3,?4,'ama-0',claude_location_grant FROM workspaces WHERE id='quota-ws'")
        .bind(sid.to_string()).bind(id).bind(tag).bind(json!({"model":"sonnet"}).to_string())
        .execute(st.db.pool()).await.unwrap();
    let now = Utc::now();
    blazar_hub::accounts::note_rate_limit(
        &st,
        sid,
        &RateLimit {
            provider: Provider::Anthropic,
            allowed: true,
            windows: vec![
                RateLimitWindow {
                    name: "seven_day".into(),
                    utilization: 0.25,
                    resets_at: Some(now + Duration::days(2)),
                },
                RateLimitWindow {
                    name: "five_hour".into(),
                    utilization: 1.0,
                    resets_at: Some(now - Duration::hours(1)),
                },
            ],
        },
    )
    .await;
    let (status, totals) = call(&app, "POST", "/api/accounts/quota", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(totals, json!({"refreshed": 0, "total": 0, "failed": []}));
    let (status, cached) = call(&app, "POST", &quota, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cached["refreshed"], false);
    assert_eq!(cached["source"], "cache");
    assert_eq!(cached["windows"].as_array().unwrap().len(), 1);
    assert_eq!(cached["windows"][0]["name"], "seven_day");
    assert_eq!(cached["windows"][0]["utilization"], 0.25);
    let (_, list) = call(&app, "GET", "/api/accounts", None).await;
    let row = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .unwrap();
    assert_eq!(row["windows"], cached["windows"]);
    assert_eq!(row["status"], json!(account.status));
    assert_eq!(row["checked_at"], json!(account.checked_at));

    // A current session may update all three kinds of feedback.
    blazar_hub::accounts::note_failure(&st, sid, "This model requires extra usage").await;
    blazar_hub::accounts::note_failure(&st, sid, "authentication_failed").await;
    let before: (String, i64) = sqlx::query_as(
        "SELECT status, (SELECT COUNT(*) FROM account_model_blocks WHERE account_id = a.id) FROM accounts a WHERE a.id = ?"
    ).bind(id).fetch_one(st.db.pool()).await.unwrap();
    assert_eq!(before, ("logged_out".to_owned(), 1));

    sqlx::query("UPDATE accounts SET status = 'unknown' WHERE id = ?")
        .bind(id)
        .execute(st.db.pool())
        .await
        .unwrap();
    let (rotated, ()) = tokio::join!(
        replace_local(&st, id, "sk-ant-oat01-replacement-quota-fixture"),
        blazar_hub::accounts::note_failure(&st, sid, "authentication_failed")
    );
    rotated.unwrap();
    let legacy = SessionId::new();
    sqlx::query(
        "INSERT INTO sessions (id, workspace_id, runtime_kind, created_at, account_id, request)
        VALUES (?1, 'quota-ws', 'claude', '0', ?2, ?3)",
    )
    .bind(legacy.to_string())
    .bind(id)
    .bind(json!({"model":"sonnet"}).to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    for stale in [sid, legacy] {
        blazar_hub::accounts::note_failure(&st, stale, "authentication_failed").await;
        blazar_hub::accounts::note_failure(&st, stale, "rate_limit").await;
        blazar_hub::accounts::note_failure(&st, stale, "This model requires extra usage").await;
        blazar_hub::accounts::note_rate_limit(
            &st,
            stale,
            &RateLimit {
                provider: Provider::Anthropic,
                allowed: false,
                windows: vec![RateLimitWindow {
                    name: "five_hour".into(),
                    utilization: 0.99,
                    resets_at: None,
                }],
            },
        )
        .await;
    }
    let (state, limits, models): (String, i64, i64) = sqlx::query_as(
        "SELECT status, (SELECT COUNT(*) FROM rate_limit_snapshots WHERE account_id = a.id),
             (SELECT COUNT(*) FROM account_model_blocks WHERE account_id = a.id) FROM accounts a WHERE a.id = ?"
    ).bind(id).fetch_one(st.db.pool()).await.unwrap();
    assert_eq!((state.as_str(), limits, models), ("unknown", 0, 0));
    let renewed = SessionId::new();
    let tag = blazar_hub::accounts::get(&st, id)
        .await
        .unwrap()
        .native_binding_tag()
        .unwrap();
    sqlx::query("INSERT INTO sessions (id, workspace_id,runtime_kind,created_at,account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
        SELECT ?,id,'claude','0',?,?,'ama-0',claude_location_grant FROM workspaces WHERE id='quota-ws'")
        .bind(renewed.to_string()).bind(id).bind(tag).execute(st.db.pool()).await.unwrap();
    blazar_hub::accounts::note_failure(&st, renewed, "rate_limit").await;
    blazar_hub::accounts::note_rate_limit(
        &st,
        sid,
        &RateLimit {
            provider: Provider::Anthropic,
            allowed: true,
            windows: Vec::new(),
        },
    )
    .await;
    let blocked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rate_limit_snapshots WHERE account_id = ? AND window_name = 'blocked'")
        .bind(id).fetch_one(st.db.pool()).await.unwrap();
    assert_eq!(blocked, 1);
}

#[tokio::test]
async fn http_clients_cannot_import_personal_tokens_even_over_authenticated_loopback() {
    let (st, dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let dummy = "sk-ant-oat01-network-fixture";
    let local = create_local(&st, "local account", "ama-1").await;
    let file = std::path::Path::new(local.config_dir.as_ref().unwrap())
        .join(blazar_hub::accounts::TOKEN_FILE);
    let stable = std::fs::read(&file).unwrap();
    let count = async || {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM accounts")
            .fetch_one(st.db.pool())
            .await
            .unwrap()
    };
    let original = count().await;
    let token_path = format!("/api/accounts/{}/token", local.id);
    for peer in [
        None,
        Some("127.0.0.1:40000"),
        Some("[::1]:40000"),
        Some("192.0.2.1:40000"),
    ] {
        for (method, path, body) in [
            (
                "POST",
                "/api/accounts",
                json!({"provider":"claude","label":"fixture","token":dummy,"egress_node":"ama-0"}),
            ),
            (
                "POST",
                "/api/accounts",
                json!({"provider":"claude","label":"fixture","token_file":"/absent","egress_node":"ama-0"}),
            ),
            ("PUT", token_path.as_str(), json!({"token":dummy})),
        ] {
            let mut req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header("X-Forwarded-For", "127.0.0.1")
                .body(Body::from(body.to_string()))
                .unwrap();
            if let Some(peer) = peer {
                req.extensions_mut()
                    .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            }
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            assert!(!String::from_utf8_lossy(&bytes).contains(dummy));
        }
    }
    let unread = Body::from_stream(futures::stream::once(async {
        panic!("old clients' subscription replacement body must not be consumed");
        #[allow(unreachable_code)]
        Ok::<_, std::io::Error>(axum::body::Bytes::new())
    }));
    let req = Request::builder()
        .method("PUT")
        .uri(&token_path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(unread)
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(count().await, original);
    assert_eq!(std::fs::read(file).unwrap(), stable);
    assert_eq!(
        blazar_hub::accounts::get(&st, &local.id)
            .await
            .unwrap()
            .workspace_grant_revision,
        local.workspace_grant_revision
    );

    let ep = dir.path().join("endpoint");
    std::fs::create_dir(&ep).unwrap();
    let key = ep.join(blazar_hub::accounts::KEY_FILE);
    std::fs::write(&key, "fixture-external-key").unwrap();
    let config =
        json!({"base_url":"http://127.0.0.1:1","models":["fixture"],"default_model":"fixture"});
    sqlx::query("INSERT INTO accounts (id,provider,display_name,auth_mode,config_dir,endpoint,created_at) VALUES ('fixture-endpoint','claude','fixture','endpoint',?,?,'0')")
        .bind(ep.to_str().unwrap()).bind(config.to_string()).execute(st.db.pool()).await.unwrap();
    let key_input = format!("prefix-{dummy}");
    for (method, path, body) in [
        (
            "POST",
            "/api/accounts",
            json!({"provider":"claude","label":"fixture","endpoint":config,"key":key_input}),
        ),
        (
            "POST",
            "/api/accounts/endpoint-test",
            json!({"endpoint":config,"key":key_input}),
        ),
        (
            "PUT",
            "/api/accounts/fixture-endpoint/token",
            json!({"token":key_input}),
        ),
    ] {
        let (status, reply) = call(&app, method, path, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!reply.to_string().contains(dummy));
    }
    assert_eq!(std::fs::read(key).unwrap(), b"fixture-external-key");
}

#[tokio::test]
async fn a_local_import_only_updates_the_selected_notebook_profile() {
    let (notebook, home) = state().await;
    let (other, other_home) = state().await;
    let account = create_local(&notebook, "Notebook", "ama-0").await;
    let file = home
        .path()
        .join("accounts/claude")
        .join(&account.id)
        .join(blazar_hub::accounts::TOKEN_FILE);
    assert_eq!(std::fs::read(&file).unwrap(), b"sk-ant-oat01-local-fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(
        replace_local(&other, &account.id, "sk-ant-oat01-other-profile")
            .await
            .is_err()
    );
    assert!(
        !other_home
            .path()
            .join("accounts/claude")
            .join(&account.id)
            .exists()
    );
    assert!(
        blazar_hub::accounts::get(&other, &account.id)
            .await
            .is_none()
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"sk-ant-oat01-local-fixture");
}

#[tokio::test]
async fn local_import_refuses_an_unrelated_storage_path_without_touching_the_account() {
    let (st, dir) = state().await;
    let local = create_local(&st, "private", "ama-0").await;
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    sqlx::query("UPDATE accounts SET config_dir=? WHERE id=?")
        .bind(other.to_str().unwrap())
        .bind(&local.id)
        .execute(st.db.pool())
        .await
        .unwrap();
    assert!(
        replace_local(&st, &local.id, "sk-ant-oat01-replace-fixture")
            .await
            .is_err()
    );
    assert!(!other.join(blazar_hub::accounts::TOKEN_FILE).exists());
    assert_eq!(
        blazar_hub::accounts::get(&st, &local.id)
            .await
            .unwrap()
            .workspace_grant_revision,
        local.workspace_grant_revision
    );
}

async fn failed_native_account(
    st: &blazar_hub::api::Shared,
    app: &axum::Router,
    node: &str,
    checked: &str,
) -> blazar_hub::accounts::Account {
    let account = create_local(st, node, node).await;
    let id = account.id.as_str();
    let (status, _) = call(app, "PUT", &format!("/api/accounts/{id}"), Some(json!({
        "native_config_dir":"/home/fixture/.claude", "native_login_email":format!("{node}@example.test")
    }))).await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query("UPDATE accounts SET status='logged_out', checked_at=? WHERE id=?")
        .bind(checked)
        .bind(id)
        .execute(st.db.pool())
        .await
        .unwrap();
    blazar_hub::accounts::get(st, id).await.unwrap()
}

#[tokio::test]
async fn native_recovery_requires_a_local_peer_and_the_current_failed_account_snapshot() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let account = failed_native_account(&st, &app, "ama-0", "2026-01-01T00:00:00Z").await;
    let other = failed_native_account(&st, &app, "ama-1", "2026-01-01T00:01:00Z").await;
    let path = format!("/api/accounts/{}/native-recovery", account.id);
    let recovery = json!({"workspace_grant_revision":account.workspace_grant_revision,
                          "checked_at":account.checked_at});
    for peer in [None, Some("192.0.2.7:40000")] {
        let mut req = Request::builder()
            .method("POST")
            .uri(&path)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", "127.0.0.1")
            .body(Body::from(recovery.to_string()))
            .unwrap();
        if let Some(remote) = peer {
            req.extensions_mut()
                .insert(ConnectInfo(remote.parse::<SocketAddr>().unwrap()));
        }
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    for invalid in [
        json!({"workspace_grant_revision":account.workspace_grant_revision - 1, "checked_at":account.checked_at}),
        json!({"workspace_grant_revision":account.workspace_grant_revision, "checked_at":null}),
        json!({"workspace_grant_revision":account.workspace_grant_revision, "checked_at":other.checked_at}),
    ] {
        assert_eq!(
            call(&app, "POST", &path, Some(invalid)).await.0,
            StatusCode::CONFLICT
        );
    }
    let other_path = format!("/api/accounts/{}/native-recovery", other.id);
    assert_eq!(
        call(&app, "POST", &other_path, Some(recovery.clone()))
            .await
            .0,
        StatusCode::CONFLICT
    );
    for id in ["claude-default", "codex-default"] {
        sqlx::query("UPDATE accounts SET status='logged_out', checked_at=?, workspace_grant_revision=? WHERE id=?")
            .bind(&account.checked_at).bind(account.workspace_grant_revision).bind(id).execute(st.db.pool()).await.unwrap();
        let other_path = format!("/api/accounts/{id}/native-recovery");
        assert_eq!(
            call(&app, "POST", &other_path, Some(recovery.clone()))
                .await
                .0,
            StatusCode::CONFLICT
        );
    }
    sqlx::query(
        "UPDATE accounts SET auth_mode='token', egress_node='ama-0',
        native_config_dir='/home/fixture/incomplete' WHERE id='claude-default'",
    )
    .execute(st.db.pool())
    .await
    .unwrap();
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/accounts/claude-default/native-recovery",
            Some(recovery.clone())
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/accounts/missing/native-recovery",
            Some(recovery.clone())
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    for (status, disabled) in [("logged_out", true), ("unknown", false), ("ok", false)] {
        sqlx::query("UPDATE accounts SET status=?, disabled=? WHERE id=?")
            .bind(status)
            .bind(disabled)
            .bind(&account.id)
            .execute(st.db.pool())
            .await
            .unwrap();
        assert_eq!(
            call(&app, "POST", &path, Some(recovery.clone())).await.0,
            StatusCode::CONFLICT
        );
        let saved = blazar_hub::accounts::get(&st, &account.id).await.unwrap();
        assert_eq!(
            saved.workspace_grant_revision,
            account.workspace_grant_revision
        );
        assert_eq!(saved.checked_at, account.checked_at);
        assert_eq!(saved.status, status);
        assert_eq!(saved.disabled, disabled);
    }
    let saved = blazar_hub::accounts::get(&st, &other.id).await.unwrap();
    assert_eq!(
        serde_json::to_value(saved).unwrap(),
        serde_json::to_value(other).unwrap()
    );
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(sessions, 0);
}

#[tokio::test]
async fn native_recovery_consumes_the_acknowledgement_once_without_reading_the_token() {
    let (st, dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let account = failed_native_account(&st, &app, "ama-0", "2026-01-01T00:00:00Z").await;
    let other = failed_native_account(&st, &app, "ama-1", "2026-01-01T00:00:00Z").await;
    let path = format!("/api/accounts/{}/native-recovery", account.id);
    let recovery = json!({"workspace_grant_revision":account.workspace_grant_revision, "checked_at":account.checked_at});
    let token = std::path::Path::new(account.config_dir.as_ref().unwrap())
        .join(blazar_hub::accounts::TOKEN_FILE);
    assert!(token.starts_with(dir.path()));
    let original = std::fs::read(&token).unwrap();
    let saved = dir.path().join("detached-fixture-token");
    std::fs::rename(&token, &saved).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&saved, &token).unwrap();
        assert_eq!(
            call(&app, "POST", &path, Some(recovery.clone())).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(std::fs::read_link(&token).unwrap(), saved);
        std::fs::remove_file(&token).unwrap();
    }
    // The fixture credential does not exist at the registered path. Recovery
    // must still succeed without starting a provider or creating a new file.
    let (a, b) = tokio::join!(
        call(&app, "POST", &path, Some(recovery.clone())),
        call(&app, "POST", &path, Some(recovery.clone()))
    );
    let mut actual = [a.0.as_u16(), b.0.as_u16()];
    actual.sort();
    assert_eq!(actual, [204, 409]);
    assert_eq!(
        call(&app, "POST", &path, Some(recovery)).await.0,
        StatusCode::CONFLICT
    );
    assert!(!token.exists());
    assert_eq!(std::fs::read(&saved).unwrap(), original);
    std::fs::rename(saved, &token).unwrap();
    let refreshed = blazar_hub::accounts::get(&st, &account.id).await.unwrap();
    let mut expected = serde_json::to_value(&account).unwrap();
    expected["workspace_grant_revision"] = json!(account.workspace_grant_revision + 1);
    expected["status"] = json!("unknown");
    expected["checked_at"] = Value::Null;
    assert_eq!(serde_json::to_value(refreshed).unwrap(), expected);
    assert_eq!(std::fs::read(&token).unwrap(), original);
    let untouched = blazar_hub::accounts::get(&st, &other.id).await.unwrap();
    assert_eq!(
        serde_json::to_value(untouched).unwrap(),
        serde_json::to_value(other).unwrap()
    );
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert_eq!(sessions, 0);
}

#[tokio::test]
async fn native_login_email_is_explicit_local_and_pinned_across_token_replacement() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let added = create_local(&st, "native fixture", "ama-0").await;
    let id = added.id.as_str();
    let path = format!("/api/accounts/{id}");
    let expected = json!({"native_login_email":"  Person+Work@Example.org  "});
    assert_eq!(
        call(&app, "PUT", &path, Some(expected.clone())).await.0,
        StatusCode::CONFLICT
    );
    let (status, located) = call(
        &app,
        "PUT",
        &path,
        Some(json!({"native_config_dir":"/home/test/.claude"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(located["native_login_email"].is_null());
    let revision = located["workspace_grant_revision"].as_i64().unwrap();
    let mut remote = Request::builder()
        .method("PUT")
        .uri(&path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(expected.to_string()))
        .unwrap();
    remote
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.7:5000".parse::<SocketAddr>().unwrap()));
    assert_eq!(
        app.clone().oneshot(remote).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    for email in [
        "",
        "person",
        "person@@example.org",
        "p@invalid domain",
        "p\nq@example.org",
    ] {
        assert_eq!(
            call(
                &app,
                "PUT",
                &path,
                Some(json!({"native_login_email":email}))
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    for _ in 0..2 {
        let (status, saved) = call(&app, "PUT", &path, Some(expected.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["native_login_email"], "person+work@example.org");
        assert_eq!(saved["workspace_grant_revision"], revision + 1);
        assert!(saved["email"].is_null());
    }
    assert_eq!(
        call(
            &app,
            "PUT",
            &path,
            Some(json!({"label":"wrong","native_login_email":"other@example.org"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    replace_local(&st, id, "sk-ant-oat01-new-native-fixture")
        .await
        .unwrap();
    let saved = blazar_hub::accounts::get(&st, id).await.unwrap();
    assert_eq!(
        saved.native_login_email.as_deref(),
        Some("person+work@example.org")
    );
    assert!(saved.email.is_none());
    assert_eq!(saved.label, "native fixture");
    assert_eq!(saved.workspace_grant_revision, revision + 2);
}

#[tokio::test]
async fn native_cli_location_is_local_only_immutable_and_scoped_to_the_ama() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let mut ids = Vec::new();
    for (label, node) in [("a", None), ("b", Some("ama-0")), ("c", Some("ama-1"))] {
        let record = match node {
            None => replace_local(&st, "claude-default", "sk-ant-oat01-binding-fixture")
                .await
                .unwrap(),
            Some(node) => create_local(&st, label, node).await,
        };
        assert!(record.native_config_dir.is_none());
        ids.push(record.id);
    }
    let first = format!("/api/accounts/{}", ids[0]);
    let dir = "/home/service/.claude-work";
    let binding = json!({"native_config_dir":dir});
    let (status, _) = call(&app, "PUT", &first, Some(binding.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "need an explicit egress host");
    for path in [
        "",
        "/",
        "~/.claude",
        "/a//b",
        "/a/../b",
        "/a/./b",
        "/a/",
        "/a\nb",
    ] {
        let (status, _) = call(&app, "PUT", &first, Some(json!({"native_config_dir":path}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
    let combined = json!({"egress_node":"ama-0","native_config_dir":dir});
    let mut req = Request::builder()
        .method("PUT")
        .uri(&first)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(combined.to_string()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("192.0.2.4:5200".parse::<SocketAddr>().unwrap()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let (status, set) = call(&app, "PUT", &first, Some(combined)).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["native_config_dir"], dir);
    assert_ne!(
        set["config_dir"], dir,
        "remote location must stay distinct from laptop storage"
    );
    assert!(
        set["checked_at"].is_null(),
        "binding must not probe the account"
    );
    assert_eq!(
        call(&app, "PUT", &first, Some(binding.clone())).await.0,
        StatusCode::OK
    );
    for (patch, path) in [
        (json!({"native_config_dir":"/other"}), first.clone()),
        (json!({"egress_node":"ama-1"}), first.clone()),
        (
            json!({"label":"changed","native_config_dir":dir}),
            format!("/api/accounts/{}", ids[1]),
        ),
        (binding.clone(), "/api/accounts/codex-default".into()),
    ] {
        assert_eq!(
            call(&app, "PUT", &path, Some(patch)).await.0,
            StatusCode::CONFLICT
        );
    }
    let b = blazar_hub::accounts::get(&st, &ids[1]).await.unwrap();
    assert_eq!(
        b.label, "b",
        "a failed bind must not partially apply metadata"
    );
    assert!(b.native_config_dir.is_none());
    let (status, c) = call(
        &app,
        "PUT",
        &format!("/api/accounts/{}", ids[2]),
        Some(binding),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(c["native_config_dir"], dir);
    let (_, list) = call(&app, "GET", "/api/accounts", None).await;
    let persisted = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == ids[0])
        .unwrap();
    assert_eq!(persisted["egress_node"], "ama-0");
    assert_eq!(persisted["native_config_dir"], dir);
}

#[tokio::test]
async fn concurrent_bindings_claim_a_native_location_only_once() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let (a, b) = tokio::join!(
        create_local(&st, "one", "ama-1"),
        create_local(&st, "two", "ama-1")
    );
    let (a, b) = (
        format!("/api/accounts/{}", a.id),
        format!("/api/accounts/{}", b.id),
    );
    let location = json!({"native_config_dir":"/home/worker/.claude"});
    let (a, b) = tokio::join!(
        call(&app, "PUT", &a, Some(location.clone())),
        call(&app, "PUT", &b, Some(location))
    );
    assert!(matches!(
        (a.0, b.0),
        (StatusCode::OK, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::OK)
    ));
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM accounts WHERE native_config_dir IS NOT NULL")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn ama_metadata_enrollment_needs_no_local_credential() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let mut body = json!({"provider":"claude","label":"Remote","egress_node":"ama-0",
        "native_config_dir":"/root/.claude","native_login_email":"owner@example.test"});
    let (status, account) = call(&app, "POST", "/api/accounts", Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{account}");
    let dir: Option<String> = sqlx::query_scalar("SELECT config_dir FROM accounts WHERE id=?")
        .bind(account["id"].as_str().unwrap())
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert!(dir.is_none());
    body["token"] = json!("synthetic");
    assert_eq!(
        call(&app, "POST", "/api/accounts", Some(body)).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn ama_roster_admits_ama_2_and_still_refuses_unlisted_machines() {
    let (st, _dir) = state().await;
    let app = common::authenticated_router(st.clone());
    let enroll = |node: &str, dir: &str| {
        json!({"provider":"claude","label":format!("Remote {node}"),"egress_node":node,
            "native_config_dir":dir,"native_login_email":"owner@example.test"})
    };
    let (status, account) = call(
        &app,
        "POST",
        "/api/accounts",
        Some(enroll("ama-2", "/root/.claude")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{account}");
    assert_eq!(account["egress_node"], "ama-2");
    for other in ["ama-3", "AMA-2", "ama-2 ", "user@ama-2", "ali", "local", ""] {
        let (status, body) = call(
            &app,
            "POST",
            "/api/accounts",
            Some(enroll(other, "/root/.other")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{other:?}: {body}");
    }

    let (status, list) = call(&app, "GET", "/api/accounts", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["ama_nodes"], json!(["ama-0", "ama-1", "ama-2"]));
    let row = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == account["id"])
        .unwrap();
    assert_eq!(row["egress_ama"], true);

    // Refused before any egress channel is opened: no machine is contacted.
    for other in ["ama-3", "AMA-2", "user@ama-2"] {
        let refused = import_subscription(
            &st,
            LocalSubscriptionImport::Create {
                label: "x".into(),
                egress_node: other.into(),
            },
            "sk-ant-oat01-local-fixture".into(),
        )
        .await;
        assert!(refused.is_err(), "{other:?}");
    }

    // An unbound account may be pointed at ama-2, never at an unlisted machine.
    sqlx::query(
        "INSERT INTO accounts (id,provider,display_name,auth_mode,status,created_at)
                 VALUES ('unbound','claude','unbound','token','unknown','0')",
    )
    .execute(st.db.pool())
    .await
    .unwrap();
    let path = "/api/accounts/unbound";
    let (status, _) = call(&app, "PUT", path, Some(json!({"egress_node":"ama-3"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = call(&app, "PUT", path, Some(json!({"egress_node":"ama-2"}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Which machines exist is the roster's business (0071): the schema only
    // checks that a name is shaped like an SSH alias, so a new AMA needs no
    // migration, and the roster still refuses ama-3 above.
    for bad in ["AMA-3", "local", "-x", "user@ama-2", "ama 2"] {
        assert!(
            sqlx::query("UPDATE accounts SET egress_node = ? WHERE id = 'unbound'")
                .bind(bad)
                .execute(st.db.pool())
                .await
                .is_err(),
            "{bad:?}"
        );
    }
    sqlx::query("UPDATE accounts SET egress_node = 'ama-3' WHERE id = 'unbound'")
        .execute(st.db.pool())
        .await
        .unwrap();
}
