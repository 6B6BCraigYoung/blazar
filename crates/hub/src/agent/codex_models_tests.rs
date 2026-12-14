use super::*;

fn answer(config: Value, models: Value) -> String {
    [
        format!("{VERSION_MARK} codex-cli 0.177.3"),
        json!({"id": "blazar-init", "result": {}}).to_string(),
        json!({"id": CONFIG_ID, "result": {"config": config}}).to_string(),
        json!({"id": MODELS_ID, "result": {"data": models}}).to_string(),
    ]
    .join("\n")
}

fn efforts(list: &[&str]) -> Value {
    Value::Array(
        list.iter()
            .map(|e| json!({"reasoningEffort": e, "description": ""}))
            .collect(),
    )
}

fn catalogue() -> Value {
    json!([
        {"model": "gpt-6.3-astra", "displayName": "GPT-6.3 Astra", "description": "Newest",
         "hidden": false, "isDefault": true,
         "supportedReasoningEfforts": efforts(&["low", "medium", "high", "xhigh", "max", "ultra", "persistent"])},
        {"model": "gpt-5.6-sol", "displayName": "GPT-5.6 Sol", "description": "Older",
         "hidden": true, "isDefault": false,
         "supportedReasoningEfforts": efforts(&["low", "medium", "high", "xhigh"])},
        {"id": "gpt-mini", "displayName": "Mini", "hidden": false,
         "supportedReasoningEfforts": efforts(&["low", "warp-speed"])},
    ])
}

#[test]
fn hidden_models_are_left_out_and_unknown_efforts_dropped() {
    let list = parse(&answer(json!({}), catalogue())).unwrap();
    assert_eq!(list.version.as_deref(), Some("0.177.3"));
    let rows = rows(&list);
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["", "gpt-6.3-astra", "gpt-mini"]);
    assert_eq!(rows[1]["label"], "GPT-6.3 Astra");
    let astra: Vec<&str> = rows[1]["efforts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert!(astra.contains(&"ultra") && astra.contains(&"persistent"));
    assert_eq!(rows[2]["efforts"], json!(["low"]));
}

#[test]
fn the_default_row_names_codex_default_and_takes_its_efforts() {
    let rows = rows(&parse(&answer(json!({}), catalogue())).unwrap());
    assert!(rows[0]["desc"].as_str().unwrap().contains("GPT-6.3 Astra"));
    assert_eq!(rows[0]["efforts"], rows[1]["efforts"]);
}

#[test]
fn the_default_row_follows_the_config_even_to_a_hidden_model() {
    let config = json!({"model": "gpt-5.6-sol", "model_reasoning_effort": "low"});
    let rows = rows(&parse(&answer(config, catalogue())).unwrap());
    let desc = rows[0]["desc"].as_str().unwrap();
    assert!(
        desc.contains("GPT-5.6 Sol") && desc.contains("Codex config") && desc.contains("Low"),
        "{desc}"
    );
    assert_eq!(
        rows[0]["efforts"],
        json!(["low", "medium", "high", "xhigh"])
    );
    assert!(
        rows.iter().all(|r| r["id"] != "gpt-5.6-sol"),
        "hidden stays out of the list"
    );
}

#[test]
fn a_missing_or_failed_list_is_an_error() {
    assert!(parse("garbage\n").is_err());
    let failed = json!({"id": MODELS_ID, "error": {"message": "boom"}}).to_string();
    assert_eq!(parse(&failed).unwrap_err(), "boom");
}

#[test]
fn the_probe_asks_for_hidden_models_and_keeps_stdin_open() {
    let s = script("/opt/codex bin/codex");
    assert!(s.contains("model/list") && s.contains("includeHidden"));
    assert!(s.contains("config/read"));
    assert!(
        s.contains("mkfifo") && s.contains("exec 3>"),
        "app-server quits at EOF"
    );
    assert!(s.contains("'/opt/codex bin/codex'"));
    assert!(!s.contains("models_cache.json"));
    let env = base64::engine::general_purpose::STANDARD
        .decode(env_line(Some("/h/codex home")).trim())
        .unwrap();
    assert_eq!(
        String::from_utf8(env).unwrap(),
        "export CODEX_HOME='/h/codex home'\n"
    );
}

#[test]
fn the_static_list_never_reads_the_shared_cache_file() {
    let list = crate::api::fixed_models("codex");
    // Without a probe only Default is offered; nothing comes from ~/.codex.
    if cached_local().is_none() {
        assert_eq!(list["models"].as_array().unwrap().len(), 1);
    }
}

/// Asks this Mac's real Codex (`cargo test -p blazar-hub --lib live_codex -- --ignored --nocapture`).
#[test]
#[ignore = "starts the real codex on this machine"]
fn live_codex_lists_its_models() {
    use std::io::Write;
    let mut child = std::process::Command::new("bash")
        .arg("-c")
        .arg(script("codex"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(env_line(None).as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let list = parse(&String::from_utf8_lossy(&out.stdout)).unwrap();
    for row in rows(&list) {
        println!(
            "{} | {} | {} | {}",
            row["id"], row["label"], row["desc"], row["efforts"]
        );
    }
}
