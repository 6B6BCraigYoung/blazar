use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};

fn core() -> Option<JsValue> {
    let window: JsValue = web_sys::window()?.into();
    let tauri = js_sys::Reflect::get(&window, &"__TAURI__".into()).ok()?;
    js_sys::Reflect::get(&tauri, &"core".into())
        .ok()
        .filter(|c| !c.is_undefined() && !c.is_null())
}

fn invoker() -> Option<(JsValue, js_sys::Function)> {
    let core = core()?;
    let invoke = js_sys::Reflect::get(&core, &"invoke".into())
        .ok()?
        .dyn_into()
        .ok()?;
    Some((core, invoke))
}

pub fn available() -> bool {
    invoker().is_some()
}

/// Browser requests are same-origin. A desktop window can also have a loopback URL that
/// forwards to an SSH Hub, so require its live embedded mode before accepting account data.
pub async fn local_account_edits() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let location = window.location();
    let Ok(host) = location.hostname() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if !matches!(location.protocol().as_deref(), Ok("http:" | "https:"))
        || !(host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
    {
        return false;
    }
    let window: JsValue = window.into();
    let desktop = ["__TAURI__", "__TAURI_INTERNALS__"]
        .iter()
        .any(|name| js_sys::Reflect::has(&window, &(*name).into()).unwrap_or(true));
    if !desktop {
        return true;
    }
    invoke("hub_mode", &serde_json::json!({}))
        .await
        .ok()
        .is_some_and(|mode| mode["mode"] == "embedded")
}

fn message(value: JsValue) -> String {
    value
        .as_string()
        .or_else(|| {
            js_sys::JSON::stringify(&value)
                .ok()
                .and_then(|s| s.as_string())
        })
        .unwrap_or_else(|| "桌面端没有回应".into())
}

pub async fn invoke(command: &str, args: &Value) -> Result<Value, String> {
    let (core, invoke) = invoker().ok_or_else(|| "只有桌面端能用".to_owned())?;
    let args = js_sys::JSON::parse(&args.to_string()).map_err(message)?;
    let promise: js_sys::Promise = invoke
        .call2(&core, &command.into(), &args)
        .map_err(message)?
        .dyn_into()
        .map_err(message)?;
    let out = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(message)?;
    if out.is_undefined() || out.is_null() {
        return Ok(Value::Null);
    }
    let text = js_sys::JSON::stringify(&out)
        .map_err(message)?
        .as_string()
        .unwrap_or_default();
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

pub async fn remote_hub() -> bool {
    thread_local! {
        static REMOTE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }
    if let Some(known) = REMOTE.with(std::cell::Cell::get) {
        return known;
    }
    if !available() {
        return false;
    }
    let Ok(mode) = invoke("hub_mode", &serde_json::json!({})).await else {
        return false;
    };
    let remote = mode["mode"].as_str() == Some("remote");
    REMOTE.with(|r| r.set(Some(remote)));
    remote
}
