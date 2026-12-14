use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use super::*;

fn deepseek() -> Endpoint {
    valid_endpoint(&EndpointInput {
        base_url: "https://api.deepseek.com/anthropic/".into(),
        models: vec!["deepseek-v4-pro".into(), "deepseek-flash".into()],
        default_model: None,
        preset: Some("deepseek".into()),
        direct: None,
    })
    .unwrap()
}

#[test]
fn base_urls_are_normalized_and_kept_off_plain_http() {
    assert_eq!(
        valid_base_url(" https://api.deepseek.com/anthropic/ ").unwrap(),
        "https://api.deepseek.com/anthropic"
    );
    assert_eq!(
        valid_base_url("https://gw.example.com/anthropic/v1").unwrap(),
        "https://gw.example.com/anthropic",
        "Claude Code 会自己补 /v1/messages"
    );
    assert_eq!(
        valid_base_url("https://gw.example.com/v1/messages").unwrap(),
        "https://gw.example.com"
    );
    assert_eq!(
        valid_base_url("http://127.0.0.1:4000").unwrap(),
        "http://127.0.0.1:4000"
    );
    assert!(
        valid_base_url("http://10.0.0.8:30000").is_err(),
        "密钥不能明文走网络"
    );
    assert!(valid_base_url("https://user:pw@gw.example.com").is_err());
    assert!(valid_base_url("https://gw.example.com/x?key=1").is_err());
    assert!(valid_base_url("api.deepseek.com").is_err());
}

#[test]
fn keys_are_trimmed_and_subscription_tokens_are_refused() {
    assert_eq!(valid_key("  sk-abc12345\n").unwrap(), "sk-abc12345");
    assert_eq!(valid_key("Bearer sk-abc12345").unwrap(), "sk-abc12345");
    assert!(valid_key("sk-abc 12345").is_err());
    assert!(valid_key("short").is_err());
    assert!(valid_key("sk-ant-oat01-xyz-long-enough").is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn stored_endpoint_keys_reject_symlinks_and_imported_subscriptions() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("external-key");
    std::fs::write(&key, "fixture-api-key").unwrap();
    let path = tmp.path().join(KEY_FILE);
    std::os::unix::fs::symlink(&key, &path).unwrap();
    assert!(read_key(&path).await.is_err());
    std::fs::write(&key, "Bearer sk-ant-oat01-fixture").unwrap();
    assert!(read_key(&key).await.is_err());
    std::fs::write(&key, "a".repeat(2048)).unwrap();
    assert!(read_key(&key).await.is_err());
}

#[test]
fn the_deepseek_preset_brings_its_small_model() {
    let e = deepseek();
    assert_eq!(e.base_url, "https://api.deepseek.com/anthropic");
    assert_eq!(e.default_model, "deepseek-v4-pro");
    assert_eq!(e.small_model.as_deref(), Some("deepseek-flash"));
    assert_eq!(e.preset.as_deref(), Some("deepseek"));
    assert_eq!(e.host(), "api.deepseek.com");
    assert!(!e.images, "DeepSeek 的兼容接口看不了图");
}

#[test]
fn a_known_preset_decides_whether_images_go_through() {
    let stored: Endpoint = serde_json::from_value(json!({
        "base_url": "https://api.deepseek.com/anthropic",
        "models": ["deepseek-v4-pro"],
        "default_model": "deepseek-v4-pro",
        "preset": "deepseek",
    }))
    .unwrap();
    assert!(stored.images, "旧记录没有这一项时默认能看图");
    assert!(!settled(stored).images, "已知预设以 Blazar 自带的为准");
}

#[test]
fn a_preset_only_sticks_to_its_own_address() {
    let e = valid_endpoint(&EndpointInput {
        base_url: "https://gw.example.com/anthropic".into(),
        models: vec![" glm-5 ".into(), "glm-5".into(), String::new()],
        default_model: Some("glm-5".into()),
        preset: Some("deepseek".into()),
        direct: None,
    })
    .unwrap();
    assert_eq!(e.models, vec!["glm-5".to_owned()], "去空格、去重");
    assert_eq!(e.preset, None);
    assert_eq!(e.small_model, None);
    assert!(e.images, "不认识的接口不拦图片");
}

#[test]
fn endpoint_input_is_checked() {
    let base = || EndpointInput {
        base_url: "https://gw.example.com".into(),
        models: vec!["m1".into()],
        default_model: None,
        preset: None,
        direct: None,
    };
    assert_eq!(valid_endpoint(&base()).unwrap().default_model, "m1");
    let mut none = base();
    none.models.clear();
    assert!(valid_endpoint(&none).is_err());
    let mut stray = base();
    stray.default_model = Some("m2".into());
    assert!(valid_endpoint(&stray).is_err());
    let mut bad = base();
    bad.models = vec!["m 1".into()];
    assert!(valid_endpoint(&bad).is_err());
    let mut unknown = base();
    unknown.preset = Some("nope".into());
    assert!(valid_endpoint(&unknown).is_err());
}

#[test]
fn claude_models_fall_back_to_the_account_default() {
    let e = deepseek();
    assert_eq!(model_for(&e, Some("deepseek-flash")), "deepseek-flash");
    assert_eq!(model_for(&e, Some("opus")), "deepseek-v4-pro");
    assert_eq!(model_for(&e, Some("claude-fable-5-2")), "deepseek-v4-pro");
    assert_eq!(model_for(&e, None), "deepseek-v4-pro");
}

#[test]
fn a_run_points_every_alias_at_the_endpoint_and_drops_other_credentials() {
    let e = deepseek();
    let mut env = BTreeMap::from([
        ("ANTHROPIC_AUTH_TOKEN".to_owned(), "from-profile".to_owned()),
        (
            "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
            "sk-ant-oat01-x".to_owned(),
        ),
        (
            "ANTHROPIC_BASE_URL".to_owned(),
            "https://elsewhere".to_owned(),
        ),
        ("KEEP".to_owned(), "1".to_owned()),
    ]);
    let mut unset = BTreeSet::new();
    apply(&mut env, &mut unset, &e, "deepseek-flash");
    assert_eq!(
        env["ANTHROPIC_BASE_URL"],
        "https://api.deepseek.com/anthropic"
    );
    for alias in ["FABLE", "OPUS", "SONNET"] {
        assert_eq!(
            env[&format!("ANTHROPIC_DEFAULT_{alias}_MODEL")],
            "deepseek-flash"
        );
    }
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "deepseek-flash");
    for k in [
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        "DISABLE_AUTOUPDATER",
        "DISABLE_TELEMETRY",
        "DISABLE_ERROR_REPORTING",
        "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL",
    ] {
        assert_eq!(
            env.get(k).map(String::as_str),
            Some("1"),
            "{k}: 端点会话的 CLI 只该访问 base_url"
        );
    }

    assert_eq!(env["KEEP"], "1");
    assert!(
        !env.contains_key("ANTHROPIC_AUTH_TOKEN"),
        "密钥只从账号目录的文件里读"
    );
    assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
    assert!(unset.contains("CLAUDE_CODE_OAUTH_TOKEN"));
    assert!(unset.contains("ANTHROPIC_API_KEY"));
}

#[test]
fn the_menu_lists_only_the_endpoint_models() {
    let rows = rows(&deepseek());
    let ids: Vec<&str> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
    // The configured default sits first under the empty id, once; no synthetic "Default".
    assert_eq!(ids, vec!["", "deepseek-flash"]);
    assert_eq!(rows[0]["label"], "deepseek-v4-pro");
    assert_eq!(rows[0]["desc"], "账号默认模型 · 由账号配置提供");
    assert!(rows.iter().all(|r| r["label"] != "Default"));
    assert!(rows.iter().all(|r| r["efforts"] == json!([])));
}

#[test]
fn the_default_row_is_the_model_a_session_without_a_pick_gets() {
    let e = deepseek();
    let rows = rows(&e);
    assert_eq!(rows[0]["id"], "");
    assert_eq!(model_for(&e, Some("")), rows[0]["label"].as_str().unwrap());
    assert_eq!(model_for(&e, None), rows[0]["label"].as_str().unwrap());
}

#[test]
fn endpoint_answers_are_judged_by_status() {
    let listed = judge(
        200,
        &json!({ "object": "list", "data": [{ "id": "deepseek-flash" }, { "id": "deepseek-v4-pro" }] }),
    );
    assert_eq!(listed.status, "ok");
    assert_eq!(listed.models, vec!["deepseek-flash", "deepseek-v4-pro"]);
    assert_eq!(judge(401, &json!({})).status, "logged_out");
    assert_eq!(judge(403, &json!({})).status, "logged_out");
    assert_eq!(
        judge(404, &json!({})).status,
        "ok",
        "没有型号列表也算连上了"
    );
    let limited = judge(429, &json!({}));
    assert_eq!(limited.status, "ok", "限流不是密钥无效");
    assert_eq!(limited.code, Some(429));
    assert!(limited.error.unwrap().contains("429"));
    let odd = judge(502, &json!({}));
    assert_eq!(odd.status, "unknown");
    assert!(odd.error.unwrap().contains("502"));
}

#[test]
fn deepseek_balances_are_read_from_their_api() {
    let ok = parse_balance(
        &json!({ "is_available": true, "balance_infos": [
            { "currency": "CNY", "total_balance": "702.00", "granted_balance": "0.00", "topped_up_balance": "702.00" }
        ] }),
        "t",
    )
    .unwrap();
    assert_eq!(
        (ok.currency.as_str(), ok.total.as_str(), ok.available),
        ("CNY", "702.00", true)
    );
    let mixed = parse_balance(
        &json!({ "is_available": true, "balance_infos": [
            { "currency": "USD", "total_balance": "0.00" },
            { "currency": "CNY", "total_balance": "5.20" }
        ] }),
        "t",
    )
    .unwrap();
    assert_eq!(mixed.currency, "CNY", "有余额的那种货币优先");
    let owed = parse_balance(
        &json!({ "is_available": false, "balance_infos": [{ "currency": "CNY", "total_balance": "-0.15" }] }),
        "t",
    )
    .unwrap();
    assert!(!owed.available);
    assert_eq!(owed.total, "-0.15");
    assert!(parse_balance(&json!({ "error": "x" }), "t").is_none());
}

#[test]
fn family_aliases_pick_the_matching_listed_model() {
    let e = Endpoint {
        base_url: "http://127.0.0.1:7890".into(),
        models: vec![
            "claude-sonnet-5-5".into(),
            "claude-haiku-5-5".into(),
            "claude-opus-5-5".into(),
            "claude-fable-5-2".into(),
        ],
        default_model: "claude-sonnet-5-5".into(),
        small_model: Some("claude-haiku-5-5".into()),
        preset: None,
        images: true,
        direct: true,
        quota: None,
    };
    assert_eq!(model_for(&e, Some("opus")), "claude-opus-5-5");
    assert_eq!(model_for(&e, Some("opus[1m]")), "claude-opus-5-5");
    assert_eq!(model_for(&e, Some("Fable")), "claude-fable-5-2");
    assert_eq!(model_for(&e, Some("claude-haiku-5-5")), "claude-haiku-5-5");
    assert_eq!(model_for(&e, Some("gpt-5")), "claude-sonnet-5-5");
    assert_eq!(model_for(&e, None), "claude-sonnet-5-5");
}

#[test]
fn endpoints_never_point_at_anthropic() {
    for url in [
        "https://api.anthropic.com",
        "https://api.anthropic.com/v1",
        "https://ANTHROPIC.com/",
        "https://claude.ai/api",
        "https://downloads.claude.ai",
        "https://api.claude.com",
        "https://api.anthropic.com./v1",
    ] {
        assert_eq!(
            valid_base_url(url),
            Err(ANTHROPIC_DIRECT.to_owned()),
            "{url}"
        );
        assert!(points_at_anthropic(url), "{url}");
    }
    for url in [
        "http://127.0.0.1:7890",
        "https://api.deepseek.com/anthropic",
        "https://notanthropic.com",
        "https://anthropic.com.example.net",
    ] {
        assert!(!points_at_anthropic(url), "{url}");
    }
    assert!(valid_base_url("https://api.deepseek.com/anthropic").is_ok());
}

#[tokio::test]
async fn the_hub_never_probes_anthropic_itself() {
    let e = Endpoint {
        base_url: "https://api.anthropic.com".into(),
        models: vec!["m".into()],
        default_model: "m".into(),
        small_model: None,
        preset: None,
        images: true,
        direct: false,
        quota: None,
    };
    let r = reach(&e, "sk-fixture").await;
    assert_eq!(r.status, "unknown");
    assert_eq!(r.error.as_deref(), Some(ANTHROPIC_DIRECT));
}

#[test]
fn a_loopback_tunnel_is_probed_without_any_proxy() {
    assert!(loopback_base("http://127.0.0.1:7890/v1/models"));
    assert!(loopback_base("http://localhost:4000/v1/models"));
    assert!(!loopback_base("https://api.example.com/v1/models"));
    assert!(!loopback_base("http://127.0.0.1.evil.com/v1/models"));
}
