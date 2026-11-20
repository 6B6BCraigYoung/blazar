use super::*;

async fn fixture() -> (Shared, WorkspaceId, SessionId, String) {
    let (st, ws) = queue_tests::queued().await;
    for (id, node) in [("account-a", "ama-0"), ("account-b", "ama-1")] {
        sqlx::query("INSERT INTO accounts (id, provider, display_name, auth_mode, status, created_at, egress_node, native_config_dir, native_login_email) VALUES (?1,'claude',?1,'token','unknown','0',?2,'/home/fixture/account','user@example.test')")
            .bind(id).bind(node).execute(st.db.pool()).await.unwrap();
    }
    let tag = crate::accounts::get(&st, "account-a")
        .await
        .unwrap()
        .native_binding_tag()
        .unwrap();
    let sid = SessionId::new();
    sqlx::query("INSERT INTO sessions (id,workspace_id,account_id,runtime_kind,status,created_at,claude_execution_node,claude_credential_tag,claude_location_grant) SELECT ?1,id,'account-a','claude','failed','1','ama-0',?2,claude_location_grant FROM workspaces WHERE id=?3")
        .bind(sid.to_string()).bind(&tag).bind(ws.to_string()).execute(st.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO events (session_id,seq,ts,payload) VALUES (?1,1,'1',?2)")
        .bind(sid.to_string())
        .bind(r#"{"type":"user_message","text":"private original"}"#)
        .execute(st.db.pool())
        .await
        .unwrap();
    (st, ws, sid, tag)
}

#[tokio::test]
async fn both_retry_branches_pin_original_subscription_before_rewinding_or_continuing() {
    for worked in [false, true] {
        let (st, ws, sid, _) = fixture().await;
        if worked {
            sqlx::query("INSERT INTO events (session_id,seq,ts,payload) VALUES (?1,2,'2',?2)")
                .bind(sid.to_string())
                .bind(r#"{"type":"assistant_message","text":"started"}"#)
                .execute(st.db.pool())
                .await
                .unwrap();
        }
        let body = RetryBody {
            session_id: sid.to_string(),
            text: None,
            options: json!({"agent":"auto","account":"auto"}),
        };
        let r = retry_using(&st, &ws.to_string(), body, |req| async move {
            assert_eq!(req.account.as_deref(), Some("account-a"));
            assert_eq!(req.agent.as_deref(), Some("claude"));
            assert_eq!(req.automatic_source_session, Some(sid));
            assert!(req.required_location_grant.is_some());
            assert_eq!(
                req.text,
                if worked {
                    CONTINUE_FAILED_TEXT
                } else {
                    "private original"
                }
            );
            Ok(Json(json!({"admitted":true})))
        })
        .await;
        assert_eq!(r.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn retry_requires_original_revision_and_location_but_accepts_explicit_account_change() {
    for mutation in ["revision", "location", "deleted", "disabled"] {
        let (st, ws, sid, _) = fixture().await;
        let q = match mutation {
            "revision" => {
                "UPDATE accounts SET workspace_grant_revision=workspace_grant_revision+1 WHERE id='account-a'"
            }
            "location" => "UPDATE workspaces SET path='/another/project'",
            "deleted" => "DELETE FROM accounts WHERE id='account-a'",
            _ => "UPDATE accounts SET disabled=1 WHERE id='account-a'",
        };
        sqlx::query(q).execute(st.db.pool()).await.unwrap();
        let body = |options| RetryBody {
            session_id: sid.to_string(),
            text: None,
            options,
        };
        let r = retry_using(&st, &ws.to_string(), body(json!({})), |_| async {
            panic!("must not send")
        })
        .await;
        assert_eq!(r.status(), StatusCode::CONFLICT, "{mutation}");
        let alive: bool = sqlx::query_scalar("SELECT rewound_at IS NULL FROM sessions WHERE id=?")
            .bind(sid.to_string())
            .fetch_one(st.db.pool())
            .await
            .unwrap();
        assert!(alive);
        if mutation == "revision" {
            let r = retry_using(
                &st,
                &ws.to_string(),
                body(json!({"account":"account-b"})),
                |req| async move {
                    assert_eq!(req.account.as_deref(), Some("account-b"));
                    assert_eq!(req.automatic_source_session, None);
                    Ok(Json(json!({"admitted":true})))
                },
            )
            .await;
            assert_eq!(r.status(), StatusCode::OK);
        }
    }
}

#[tokio::test]
async fn queue_preserves_original_account_text_images_and_revision_across_appends() {
    let (st, ws, sid, tag) = fixture().await;
    st.running.write().await.insert(
        sid,
        crate::state::RunningSession {
            workspace_id: ws,
            task: tokio::spawn(std::future::pending()),
            killer: None,
            live: None,
        },
    );
    let put_request = |request, append| {
        put(
            State(st.clone()),
            Path(ws.to_string()),
            Json(QueueBody {
                thread_id: Some(sid.to_string()),
                request,
                append,
                expected: None,
            }),
        )
    };
    let image = json!({"media_type":"image/png","data":"YQ=="});
    assert_eq!(
        put_request(
            json!({"text":"A private","resume":true,"account":"auto","images":[image.clone()]}),
            false
        )
        .await
        .status(),
        StatusCode::OK
    );
    let read = || async {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT id,request,claude_credential_tag FROM queued_messages WHERE thread_id=?",
        )
        .bind(sid.to_string())
        .fetch_one(st.db.pool())
        .await
        .unwrap()
    };
    let first = read().await;
    let saved: Value = serde_json::from_str(&first.1).unwrap();
    assert_eq!(saved["account"], "account-a");
    assert_eq!(first.2, tag);
    assert_eq!(
        put_request(json!({"text":"B private","account":"account-b"}), true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(read().await, first);
    assert_eq!(
        put_request(json!({"text":"more for A","account":"account-a"}), true)
            .await
            .status(),
        StatusCode::OK
    );
    let merged = read().await;
    let saved: Value = serde_json::from_str(&merged.1).unwrap();
    assert_eq!(saved["text"], "A private\n\nmore for A");
    assert_eq!(saved["images"], json!([image]));
    sqlx::query("UPDATE accounts SET workspace_grant_revision=1 WHERE id='account-a'")
        .execute(st.db.pool())
        .await
        .unwrap();
    assert_eq!(
        put_request(json!({"text":"after rotation","account":"account-a"}), true)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(read().await, merged);
    dispatch_using(&st, ws, &merged.0, |req| async move {
        assert_eq!(req.queued_credential_tag.as_deref(), Some(tag.as_str()));
        assert_eq!(req.account.as_deref(), Some("account-a"));
        assert!(req.queued_location_grant.is_some());
        Err(anyhow::anyhow!("changed credential").into())
    })
    .await
    .unwrap_err();
    let held: String = sqlx::query_scalar("SELECT held FROM queued_messages WHERE id=?")
        .bind(&merged.0)
        .fetch_one(st.db.pool())
        .await
        .unwrap();
    assert!(held.contains("changed credential"));
    st.running.write().await.remove(&sid).unwrap().task.abort();
}

#[tokio::test]
async fn fresh_auto_queue_freezes_credentials_and_appends_only_under_shared_revisions() {
    let (st, ws, sid, tag) = fixture().await;
    st.running.write().await.insert(
        sid,
        crate::state::RunningSession {
            workspace_id: ws,
            task: tokio::spawn(std::future::pending()),
            killer: None,
            live: None,
        },
    );
    let queue = |append| {
        put(
            State(st.clone()),
            Path(ws.to_string()),
            Json(QueueBody {
                thread_id: Some("new-thread".into()),
                request: json!({"text":"Auto content", "agent":"auto", "queued_auto_credentials":{"rogue":"bogus"}}),
                append,
                expected: None,
            }),
        )
    };
    assert_eq!(queue(false).await.status(), StatusCode::OK);
    let approved = || async {
        sqlx::query_as::<_, (String, AutoAccounts)>(
            "SELECT id,claude_auto_credentials FROM queued_messages WHERE thread_id='new-thread'",
        )
        .fetch_one(st.db.pool())
        .await
        .unwrap()
    };
    let (old_id, first) = approved().await;
    assert_eq!(first.get("account-a"), Some(&tag));
    assert!(first.contains_key("account-b") && !first.contains_key("rogue"));
    sqlx::query("UPDATE accounts SET workspace_grant_revision=1 WHERE id='account-b'")
        .execute(st.db.pool())
        .await
        .unwrap();
    assert_eq!(queue(true).await.status(), StatusCode::OK);
    let (new_id, second) = approved().await;
    assert_ne!(new_id, old_id);
    assert_eq!(second.len(), 1);
    dispatch_using(&st, ws, &new_id, |req| async move {
        assert_eq!(req.agent.as_deref(), Some("auto"));
        assert_eq!(req.account, None);
        assert_eq!(req.queued_credential_tag, None);
        assert_eq!(
            req.queued_auto_credentials.unwrap().get("account-a"),
            Some(&tag)
        );
        Ok(Json(json!({"admitted":true})))
    })
    .await
    .unwrap();
    st.running.write().await.remove(&sid).unwrap().task.abort();
}

#[tokio::test]
async fn fresh_queue_resolves_fixed_global_and_profile_accounts_once() {
    let (st, ws, _sid, tag) = fixture().await;
    sqlx::query("INSERT INTO agents(id,name,runtime,account,created_at,updated_at) VALUES('profile','fixture','claude','account-a','0','0')").execute(st.db.pool()).await.unwrap();
    crate::office::kv_put(&st, "accounts.mode.claude", &json!("account-a"))
        .await
        .unwrap();
    for mut req in [
        json!({"profile":"profile","text":"p"}),
        json!({"agent":"claude","text":"p"}),
    ] {
        let mut db = st.db.pool().acquire().await.unwrap();
        let pin = binding::capture(&mut db, &ws.to_string(), &mut req, None, None)
            .await
            .unwrap();
        assert_eq!(pin.tag.as_ref(), Some(&tag));
        assert_eq!(req["account"], "account-a");
        assert!(pin.candidates.is_none());
    }
}

#[tokio::test]
async fn legacy_queue_can_edit_codex_and_requires_bound_protocol_to_steer_claude() {
    let (st, ws) = queue_tests::queued().await;
    for (runtime, bound, show) in [
        ("codex", None, true),
        ("claude", None, false),
        ("auto", None, false),
        ("claude", Some(1), true),
    ] {
        sqlx::query("UPDATE queued_messages SET request=?")
            .bind(json!({"text":"draft","agent":runtime}).to_string())
            .execute(st.db.pool())
            .await
            .unwrap();
        let resp = list(
            State(st.clone()),
            Path(ws.to_string()),
            Query(QueueQuery { bound }),
        )
        .await;
        let v: Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 2048).await.unwrap())
                .unwrap();
        assert_eq!(v[0]["request"].is_object(), show, "{runtime} {bound:?}");
    }
}

#[tokio::test]
async fn named_rewound_native_thread_keeps_its_binding_and_conflicting_queue_thread_is_rejected() {
    let (st, ws, sid, tag) = fixture().await;
    sqlx::query("UPDATE sessions SET rewound_at='2' WHERE id=?")
        .bind(sid.to_string())
        .execute(st.db.pool())
        .await
        .unwrap();
    let mut db = st.db.pool().acquire().await.unwrap();
    let thread = sid.to_string();
    let mut req = json!({"text":"later","resume":true,"resume_session":thread,"agent":"auto"});
    assert!(
        binding::capture(
            &mut db,
            &ws.to_string(),
            &mut req,
            Some("other-thread"),
            None
        )
        .await
        .is_err()
    );
    let binding = binding::capture(&mut db, &ws.to_string(), &mut req, Some(&thread), None)
        .await
        .unwrap();
    assert_eq!(binding.source, Some(sid));
    assert_eq!(binding.tag, Some(tag));
    assert_eq!(req["account"], "account-a");
    assert!(binding.candidates.is_none());
}

#[tokio::test]
async fn unmarked_legacy_message_uses_its_original_head_after_a_thread_switch() {
    let (st, ws, sid, _) = fixture().await;
    sqlx::query(
        "UPDATE queued_messages SET thread_id=?,request=?,created_at='2' WHERE id='queued'",
    )
    .bind(sid.to_string())
    .bind(json!({"text":"old private text","agent":"auto","resume":true}).to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO sessions (id,workspace_id,thread_id,runtime_kind,status,created_at) VALUES(?,?,?,'codex','done','3')").bind(SessionId::new().to_string()).bind(ws.to_string()).bind(sid.to_string()).execute(st.db.pool()).await.unwrap();
    let err = dispatch_using(&st, ws, "queued", |_| async {
        panic!("legacy text must not reach the router")
    })
    .await
    .unwrap_err();
    assert!(err.contains("旧队列"));
    let r = put(
        State(st.clone()),
        Path(ws.to_string()),
        Json(QueueBody {
            thread_id: Some(sid.to_string()),
            request: json!({"text":"later","agent":"auto"}),
            append: true,
            expected: None,
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
}
