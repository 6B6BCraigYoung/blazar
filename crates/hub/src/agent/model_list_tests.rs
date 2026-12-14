use super::*;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn a_menu_open_rechecks_the_version_and_an_old_list_is_fetched_again() {
    assert_eq!(step(None, false), Step::Fetch);
    assert_eq!(step(None, true), Step::Fetch);
    assert_eq!(step(Some((secs(5), secs(5))), false), Step::Cached);
    assert_eq!(step(Some((secs(5), secs(5))), true), Step::Check);
    assert_eq!(
        step(Some((secs(600), RECHECK_AFTER)), false),
        Step::Check,
        "隔一阵子没核对版本，后台取列表时也核对一次"
    );
    assert_eq!(
        step(Some((REFETCH_AFTER, secs(1))), true),
        Step::Fetch,
        "版本没变但列表太旧，打开菜单时整份重取"
    );
    assert_eq!(step(Some((REFETCH_AFTER, secs(1))), false), Step::Cached);
}

#[test]
fn versions_compare_by_number_not_by_text() {
    assert!(same_version(Some("2.1.321"), Some("2.1.321 (Claude Code)")));
    assert!(!same_version(Some("2.1.302"), Some("2.1.321")));
    assert!(!same_version(None, Some("2.1.321")));
    assert!(!same_version(Some("garbage"), Some("garbage")));
}

const INIT: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"blazar-models","response":{"models":[{"value":"default","displayName":"Default (recommended)","description":"Use the default model (currently Opus 5.5) · $4/$20 per Mtok","supportedEffortLevels":["low","high"]},{"value":"fable","displayName":"Fable","description":"Fable 5.2 · Most capable for your hardest and longest-running tasks · $8/$40 per Mtok"}],"account":{"email":"someone@example.com","organization":"Org"},"pid":42}}}"#;

#[test]
fn the_answer_keeps_only_the_models_and_the_cli_version() {
    let other = r#"{"type":"control_response","response":{"request_id":"someone-else","response":{"models":[{"value":"x"}]}}}"#;
    let out = format!("noise\n{VERSION_MARK} 1794000000 2.1.321 (Claude Code)\n{other}\n{INIT}\n");
    let probe = parse(&out);
    assert_eq!(probe.version.as_deref(), Some("2.1.321"));
    assert_eq!(
        probe.installed,
        Some(1_794_000_000),
        "顺带读出这个版本装上的时间"
    );
    assert_eq!(
        parse(&format!("{VERSION_MARK} 0 ")).version,
        None,
        "没装命令行时版本为空"
    );
    let list = rows(&probe.models.unwrap());
    assert_eq!(list.len(), 2, "别人的应答不算");
    assert_eq!(list[0]["id"], "", "default 记成空，表示交给命令行的默认");
    assert_eq!(list[0]["efforts"], json!(["low", "high"]));
    assert_eq!(list[1]["id"], "fable");
    assert_eq!(list[1]["label"], "Fable");
    assert!(list[1]["desc"].as_str().unwrap().starts_with("Fable 5.2"));
    let text = serde_json::to_string(&list).unwrap();
    assert!(
        !text.contains("someone@example.com") && !text.contains("Org"),
        "账号信息不能经 API 流出: {text}"
    );
}

#[test]
fn secrets_travel_on_stdin_and_never_in_the_command() {
    let mut env = RunEnv::default();
    env.vars
        .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "sekret-proxy-key".into());
    env.vars
        .insert("CLAUDE_CONFIG_DIR".into(), "/acct dir/it's".into());
    env.vars.insert("BAD KEY".into(), "x".into());
    env.files.insert(
        "TOKEN_FROM_FILE".into(),
        "/acct dir/.blazar-oauth-token".into(),
    );
    env.unset = vec!["ANTHROPIC_API_KEY".into(), "X;rm".into()];
    let block = env_block(&env);
    assert!(block.contains("unset ANTHROPIC_API_KEY\n"));
    assert!(!block.contains("X;rm"), "{block}");
    assert!(!block.contains("BAD KEY"), "{block}");
    assert!(block.contains("export CLAUDE_CONFIG_DIR='/acct dir/it'\\''s'\n"));
    assert!(block.contains(
        "export TOKEN_FROM_FILE=\"$(cat -- '/acct dir/.blazar-oauth-token' 2>/dev/null)\"\n"
    ));
    let cmd = script("/opt/claude bin/claude");
    assert!(!cmd.contains("sekret"), "令牌不能出现在命令行里");
    assert!(cmd.contains("P='/opt/claude bin/claude'"));
    let input = payload(&env);
    assert!(!input.contains("sekret"), "令牌只以编码后的形式走标准输入");
    let mut lines = input.lines();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(lines.next().unwrap())
        .unwrap();
    assert_eq!(String::from_utf8(decoded).unwrap(), block);
    let init: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(init["request"]["subtype"], "initialize");
    assert_eq!(init["request_id"], REQUEST_ID);
}

async fn hub() -> (Shared, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let db = blazar_db::Db::open_in_memory().await.unwrap();
    let st = crate::state::AppState::with_services(
        db,
        "local".into(),
        None,
        crate::mesh::MeshCtx::new(None, root.path().join("mesh")),
        crate::services::Services::Isolated,
    );
    (st, root)
}

#[tokio::test]
async fn native_model_picker_uses_bound_node_and_builtin_models() {
    let (st, root) = hub().await;
    sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-1',status='unknown',config_dir=?,
                native_config_dir='/native',native_login_email='fixture@example.test' WHERE id='claude-default'")
        .bind(root.path().to_str().unwrap()).execute(st.db.pool()).await.unwrap();
    let list = claude_for(
        &st,
        "workspace",
        "local",
        None,
        Some("claude-default"),
        true,
    )
    .await;
    assert_eq!(list["source"], "builtin");
    assert_eq!(list["node"], "ama-1");
    assert_eq!(list["account"], "claude-default");
    assert_eq!(list["models"], crate::api::fixed_models("claude")["models"]);
}

#[tokio::test]
async fn registered_workspace_subscription_models_are_passive_even_when_the_picker_refreshes() {
    let (st, root) = hub().await;
    let db = st.db.pool();
    sqlx::query(
        "INSERT INTO nodes (id,name,transport,created_at) VALUES ('n','local','local','0')",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO workspaces (id,node_id,name,path,created_at) VALUES ('w','n','fixture','.','0')").execute(db).await.unwrap();
    sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-1',status='unknown',config_dir=? WHERE id='claude-default'").bind(root.path().join("missing-token").to_str().unwrap()).execute(db).await.unwrap();
    for refresh in [false, true] {
        let query = ListQuery {
            account: Some("claude-default".into()),
            refresh,
            ..Default::default()
        };
        let value = workspace_models(State(st.clone()), Path("w".into()), Query(query))
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()))
            .0;
        assert_eq!(value["error"], crate::accounts::NATIVE_ENROLLMENT_REQUIRED);
        assert_eq!(value["models"], json!([]));
        assert!(!root.path().join("proxy.key").exists());
    }
}

#[test]
fn model_ids_read_as_names() {
    assert_eq!(
        pretty_model("claude-fable-5-2").as_deref(),
        Some("Fable 5.2")
    );
    assert_eq!(
        pretty_model("claude-fable-5-1[1m]").as_deref(),
        Some("Fable 5.1 [1m]")
    );
    assert_eq!(pretty_model("claude-opus-5-5").as_deref(), Some("Opus 5.5"));
    assert_eq!(pretty_model("opus"), None);
    assert_eq!(pretty_model("claude-mythos-5-2"), None);
    assert_eq!(pretty_model("claude-fable-"), None);
}

#[test]
fn family_rows_use_the_alias_and_say_what_it_last_ran() {
    let rows = vec![
        json!({"id": "", "label": "Default (recommended)", "desc": "Sonnet 5.5 · Efficient for routine tasks", "efforts": []}),
        json!({"id": "claude-fable-5-1[1m]", "label": "Fable", "desc": "Fable 5.1 · Most capable for your hardest and longest-running tasks", "efforts": ["low"]}),
        json!({"id": "opus", "label": "Opus 5.5", "desc": "For complex work and everyday tasks", "efforts": []}),
        json!({"id": "claude-fable-5", "label": "Fable 5", "desc": "Older Fable", "efforts": []}),
    ];
    let last = HashMap::from([("fable".to_owned(), "claude-fable-5-2".to_owned())]);
    let out = alias_rows(rows, &last);
    assert_eq!(out[0]["id"], "", "Default 不动");
    assert_eq!(out[0]["desc"], "Sonnet 5.5 · Efficient for routine tasks");
    assert_eq!(
        out[1]["id"], "fable",
        "点下去存别名，由那台机器的命令行解析"
    );
    assert_eq!(out[1]["label"], "Fable");
    assert_eq!(
        out[1]["desc"],
        "Fable 5.2 · Last run on this machine · Most capable for your hardest and longest-running tasks"
    );
    assert_eq!(out[1]["efforts"], json!(["low"]));
    assert_eq!(out[2]["id"], "opus");
    assert_eq!(out[2]["label"], "Opus");
    assert_eq!(
        out[2]["desc"],
        "Newest Opus on this machine · For complex work and everyday tasks"
    );
    assert_eq!(
        out[3]["id"], "claude-fable-5",
        "同系列后面写死版本的行原样保留"
    );
}

#[tokio::test]
async fn the_last_run_of_each_alias_is_read_per_machine() {
    let (st, _root) = hub().await;
    for q in [
        "INSERT INTO nodes (id, name, transport, status, created_at) VALUES ('n1', 'gpu', 'ssh', 'online', '0')",
        "INSERT INTO workspaces (id, node_id, name, path, created_at) VALUES ('w1', 'n1', 'w', '/tmp/w', '0')",
    ] {
        sqlx::query(q).execute(st.db.pool()).await.unwrap();
    }
    let now = chrono::Utc::now();
    let ago = |mins: i64| (now - chrono::Duration::minutes(mins)).to_rfc3339();
    let runs = [
        ("s1", "gpu", Some("fable"), None, 180, "claude-fable-5-1"),
        ("s2", "gpu", Some("fable"), None, 60, "claude-fable-5-2"),
        (
            "s3",
            "gpu",
            None,
            Some(r#"{"model":"opus"}"#),
            120,
            "claude-opus-5-5",
        ),
        ("s4", "local", Some("fable"), None, 10, "claude-fable-5-1"),
        (
            "s5",
            "gpu",
            Some("claude-fable-5-1[1m]"),
            None,
            5,
            "claude-fable-5-1",
        ),
        (
            "s6",
            "gpu",
            Some("sonnet"),
            None,
            90 * 24 * 60,
            "claude-sonnet-5",
        ),
    ];
    for (sid, node, arg, request, mins, model) in runs {
        sqlx::query(
            "INSERT INTO sessions (id, workspace_id, runtime_kind, status, created_at, node, model_arg, request)
             VALUES (?1, 'w1', 'claude', 'done', ?2, ?3, ?4, ?5)",
        )
        .bind(sid)
        .bind(ago(mins))
        .bind(node)
        .bind(arg)
        .bind(request)
        .execute(st.db.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO events (session_id, seq, ts, payload) VALUES (?1, 1, ?2, ?3)")
            .bind(sid)
            .bind(ago(mins))
            .bind(format!(
                r#"{{"type":"session_started","provider_session_id":"p-{sid}","model":"{model}","cwd":"/tmp/w","permission_mode":null}}"#
            ))
            .execute(st.db.pool())
            .await
            .unwrap();
    }
    let installed = (now - chrono::Duration::minutes(90)).timestamp();
    assert_eq!(
        last_runs(&st, "gpu", Some(installed)).await,
        HashMap::from([("fable".to_owned(), "claude-fable-5-2".to_owned())]),
        "当前这个命令行版本装上之前的运行不算，旧版本跑出的型号说明不了现在"
    );
    let last = last_runs(&st, "gpu", None).await;
    assert_eq!(
        last,
        HashMap::from([
            ("fable".to_owned(), "claude-fable-5-2".to_owned()),
            ("opus".to_owned(), "claude-opus-5-5".to_owned()),
        ]),
        "只看这台机器、按别名发起、60 天内最近的一次；旧会话没有 model_arg 时读当时的请求"
    );
}

async fn endpoint_account(st: &Shared, dir: &std::path::Path) -> String {
    let id = "endpoint-ds".to_owned();
    std::fs::write(
        dir.join(crate::accounts::KEY_FILE),
        "sk-sekret-endpoint-key",
    )
    .unwrap();
    let endpoint = serde_json::json!({
        "base_url": "https://api.deepseek.com/anthropic",
        "models": ["deepseek-v4-pro", "deepseek-flash"],
        "default_model": "deepseek-v4-pro",
        "small_model": "deepseek-flash",
        "preset": "deepseek",
    });
    sqlx::query(
        "INSERT INTO accounts (id, provider, display_name, auth_mode, status, config_dir, created_at, endpoint)
         VALUES (?1, 'claude', 'DeepSeek', 'endpoint', 'ok', ?2, '0', ?3)",
    )
    .bind(&id)
    .bind(dir.display().to_string())
    .bind(endpoint.to_string())
    .execute(st.db.pool())
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn an_endpoint_account_lists_its_own_models_without_asking_the_cli() {
    let (st, _root) = hub().await;
    let dir = tempfile::tempdir().unwrap();
    let id = endpoint_account(&st, dir.path()).await;
    let v = claude_for(&st, "ws", "local", None, Some(&id), false).await;
    assert_eq!(v["source"], "endpoint");
    assert_eq!(v["endpoint"], "api.deepseek.com");
    assert_eq!(v["account"], id.as_str());
    let ids: Vec<&str> = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    // The configured default is listed once under the empty id; no synthetic "Default" row.
    assert_eq!(ids, vec!["", "deepseek-flash"]);
    assert_eq!(v["models"][0]["label"], "deepseek-v4-pro");
    assert!(!v.to_string().contains("sk-sekret"), "密钥不能出现在回复里");

    let remote = claude_for(&st, "ws", "gpu-box", None, Some(&id), false).await;
    assert_eq!(remote["source"], "endpoint", "{remote}");
    assert_eq!(remote["node"], "gpu-box");
    assert_eq!(
        remote["models"], v["models"],
        "远端也只列接口的型号，不为此开隧道"
    );
}

#[tokio::test]
async fn an_endpoint_account_is_never_picked_by_auto_balance() {
    let (st, _root) = hub().await;
    let dir = tempfile::tempdir().unwrap();
    let id = endpoint_account(&st, dir.path()).await;
    let auto =
        crate::accounts::resolve(&st, "claude", "local", Some("auto"), None, None, &[]).await;
    assert!(auto.is_err(), "自动选择时没有可用的订阅账号");
    let picked = crate::accounts::resolve(&st, "claude", "local", Some(&id), None, None, &[])
        .await
        .unwrap()
        .unwrap();
    assert!(picked.token_file.is_none());
    assert!(picked.proxy);
    assert_eq!(
        picked.env,
        Some((
            "CLAUDE_CONFIG_DIR".into(),
            dir.path().to_str().unwrap().into()
        ))
    );
    assert!(picked.endpoint.is_some());
    let remote = crate::accounts::resolve(&st, "claude", "gpu-box", Some(&id), None, None, &[])
        .await
        .unwrap()
        .unwrap();
    assert!(remote.proxy, "远端经凭据代理，真密钥留在本机");
    assert!(remote.token_file.is_none() && remote.env.is_none());
    assert!(remote.endpoint.is_some());
}

#[test]
fn an_endpoint_prefers_the_list_its_ama_cli_reported() {
    let e = crate::accounts::Endpoint {
        base_url: "http://127.0.0.1:7890".into(),
        models: vec!["claude-sonnet-5-5".into()],
        default_model: "claude-sonnet-5-5".into(),
        small_model: None,
        preset: None,
        images: true,
        direct: true,
        quota: None,
    };
    let configured = endpoint_answer("local", Some("ep".into()), &e, None);
    assert_eq!(configured["source"], "endpoint");
    assert_eq!(
        configured["models"][0]["desc"],
        "账号默认模型 · 由账号配置提供"
    );

    let cli = json!({"observed_at": "2026-11-21T04:00:00Z", "models": [
        {"value": "default", "displayName": "Default (recommended)", "description": "Opus 5.5"},
        {"value": "sonnet", "displayName": "Sonnet", "description": "Sonnet 5.5", "supportedEffortLevels": ["low", "high"]},
        {"value": "  ", "displayName": "blank"},
        {"displayName": "no value"},
    ]});
    let reported = endpoint_answer("local", Some("ep".into()), &e, Some(&cli));
    assert_eq!(reported["source"], "ama_cli");
    assert_eq!(reported["observed_at"], "2026-11-21T04:00:00Z");
    let rows = reported["models"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        json!({"id": "default", "label": "Default (recommended)", "desc": "Opus 5.5", "efforts": []})
    );
    assert_eq!(rows[1]["efforts"], json!(["low", "high"]));

    let empty = json!({"models": []});
    assert_eq!(
        endpoint_answer("local", None, &e, Some(&empty))["source"],
        "endpoint"
    );
}
