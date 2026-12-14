use super::*;

fn options() -> Value {
    json!([
        { "id": "mode", "category": "mode", "type": "select", "currentValue": "accept-edits",
          "options": [{ "value": "accept-edits", "name": "Code" }] },
        { "id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "swe-2-flash-medium",
          "options": [
              { "value": "swe-2-flash-medium", "name": "SWE-2 Flash Medium", "_meta": { "cognition.ai/supportsImages": false } },
              { "value": "swe-1-6-slow", "name": "SWE-1.6 Slow", "_meta": { "cognition.ai/supportsImages": true } }
          ] }
    ])
}

#[test]
fn the_menu_lists_only_the_models_this_account_can_use() {
    let list = parse_options(&options()).unwrap();
    assert_eq!(list.current.as_deref(), Some("swe-2-flash-medium"));
    let listing = reply(&list, false, None);
    assert!(validate(&listing, "swe-1-6-slow").is_ok());
    assert!(
        validate(&listing, "claude-fable-5-2-high")
            .unwrap_err()
            .contains("swe-2-flash-medium, swe-1-6-slow")
    );
    let menu = rows(&list);
    let ids: Vec<&str> = menu.iter().filter_map(|r| r["id"].as_str()).collect();
    assert_eq!(ids, ["", "swe-2-flash-medium", "swe-1-6-slow"]);
    assert_eq!(menu[0]["desc"], "Uses SWE-2 Flash Medium");
    assert_eq!(menu[0]["images"], false, "默认型号看不了图");
    assert_eq!(menu[2]["images"], true);
    assert_eq!(menu[1]["efforts"], json!([]), "档位已经写在型号名里");
    assert!(parse_options(&json!([{ "id": "mode", "options": [] }])).is_none());
    assert_eq!(
        rows(&Listing::default())[0]["desc"],
        "Uses Devin's default model"
    );
}

#[test]
fn runs_keep_the_menu_fresh_without_moving_the_default() {
    let new = json!({ "jsonrpc": "2.0", "id": "blazar-new",
                      "result": { "sessionId": "maddening-mallet", "configOptions": options() } });
    remember(&new.to_string());
    let switched = json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "maddening-mallet",
        "update": { "sessionUpdate": "config_option_update", "configOptions": [
            { "id": "model", "currentValue": "swe-1-6-slow", "options": [
                { "value": "swe-2-flash-medium", "name": "SWE-2 Flash Medium" },
                { "value": "swe-1-6-slow", "name": "SWE-1.6 Slow" },
                { "value": "swe-2-max", "name": "SWE-2 Max" }
            ] }
        ] } } });
    remember(&switched.to_string());
    let (_, list) = CACHE.lock().unwrap().clone().unwrap();
    assert_eq!(list.models.len(), 3, "账号能用的型号变了就跟着变");
    assert_eq!(
        list.current.as_deref(),
        Some("swe-2-flash-medium"),
        "某个会话换了型号不等于默认型号变了"
    );
    remember("{\"configOptions\": broken");
    remember("{}");
}

/// Behaves like Devin ≥ 3000.15: a `session/new` that arrives before
/// `initialize` has been answered is rejected with -32600.
async fn strict_agent(io: tokio::io::DuplexStream, init_error: bool) {
    let (r, mut w) = tokio::io::split(io);
    let mut lines = BufReader::new(r).lines();
    let reply = async |w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, v: Value| {
        w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    };
    let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["method"], "initialize");
    let mut answered_init = false;
    loop {
        let next = if answered_init {
            lines.next_line().await.ok().flatten()
        } else {
            match tokio::time::timeout(Duration::from_millis(150), lines.next_line()).await {
                Ok(l) => l.ok().flatten(),
                Err(_) => {
                    answered_init = true;
                    let v = if init_error {
                        json!({ "jsonrpc": "2.0", "id": init["id"], "error": { "code": -32603, "message": "not logged in" } })
                    } else {
                        json!({ "jsonrpc": "2.0", "id": init["id"], "result": { "protocolVersion": 1 } })
                    };
                    reply(&mut w, v).await;
                    continue;
                }
            }
        };
        let Some(l) = next else { return };
        let v: Value = serde_json::from_str(&l).unwrap();
        let out = if answered_init && v["method"] == "session/new" {
            json!({ "jsonrpc": "2.0", "id": v["id"], "result": { "sessionId": "s-1", "configOptions": options() } })
        } else {
            json!({ "jsonrpc": "2.0", "id": v["id"], "error": { "code": -32600,
                "message": "ACP initialization must complete before `session/new` can be used" } })
        };
        reply(&mut w, out).await;
    }
}

#[tokio::test]
async fn the_session_opens_only_after_initialize_answers() {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let agent = tokio::spawn(strict_agent(theirs, false));
    let (r, mut w) = tokio::io::split(ours);
    let mut lines = BufReader::new(r).lines();
    let opened = handshake(&mut w, &mut lines, "/tmp").await.unwrap();
    assert!(opened.get("error").is_none(), "{opened}");
    assert_eq!(opened["result"]["sessionId"], "s-1");
    assert!(parse_options(&opened["result"]["configOptions"]).is_some());
    drop(w);
    drop(lines);
    agent.await.unwrap();
}

#[tokio::test]
async fn a_failed_initialize_never_sends_session_new() {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let agent = tokio::spawn(strict_agent(theirs, true));
    let (r, mut w) = tokio::io::split(ours);
    let mut lines = BufReader::new(r).lines();
    let err = handshake(&mut w, &mut lines, "/tmp").await.unwrap_err();
    assert_eq!(err, "not logged in");
    drop(w);
    drop(lines);
    agent.await.unwrap();
}
