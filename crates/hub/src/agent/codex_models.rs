//! Codex's model picker, asked of the very Codex that will run the session.
//!
//! `~/.codex/models_cache.json` is shared by every Codex on the machine (the
//! ChatGPT app ships its own, older one) and the server answers by client
//! version, so whoever wrote it last decides what it holds. Instead Blazar
//! starts the program it would launch — on the machine it would launch it —
//! and asks its app-server for `config/read` and `model/list`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use blazar_transport::ExecSpec;
use serde_json::{Value, json};

use crate::api::Shared;

const FRESH: Duration = Duration::from_secs(600);
const PROBE_TIMEOUT: Duration = Duration::from_secs(40);
const CONFIG_ID: &str = "blazar-config";
const MODELS_ID: &str = "blazar-models";
const VERSION_MARK: &str = "__BLAZAR_CODEX_VERSION__";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub label: String,
    pub desc: String,
    pub efforts: Vec<String>,
    pub hidden: bool,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub models: Vec<Model>,
    /// `model` / `model_reasoning_effort` from the effective Codex config.
    pub config_model: Option<String>,
    pub config_effort: Option<String>,
    pub version: Option<String>,
}

/// Where the list was asked, by which program and with which `CODEX_HOME`.
type Key = (String, String, Option<String>);

static CACHE: LazyLock<Mutex<HashMap<Key, (Instant, Listing)>>> = LazyLock::new(Default::default);

fn known_efforts(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["reasoningEffort"].as_str().or_else(|| e.as_str()))
        .filter(|e| blazar_runtime::cli_runtime::EFFORTS.contains(e))
        .map(str::to_owned)
        .collect()
}

/// Reads the app-server's answers out of the probe's stdout.
pub fn parse(stdout: &str) -> Result<Listing, String> {
    let mut out = Listing::default();
    let mut listed = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix(VERSION_MARK) {
            out.version = crate::remote_cli::parse_version(rest.trim())
                .map(|(a, b, c)| format!("{a}.{b}.{c}"));
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["id"] == CONFIG_ID {
            let c = &v["result"]["config"];
            let text = |k: &str| c[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
            out.config_model = text("model");
            out.config_effort = text("model_reasoning_effort");
        } else if v["id"] == MODELS_ID {
            if let Some(e) = v.get("error") {
                return Err(e["message"]
                    .as_str()
                    .unwrap_or("Codex couldn't list its models")
                    .to_owned());
            }
            listed = Some(
                v["result"]["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| {
                        let id = m["model"]
                            .as_str()
                            .or_else(|| m["id"].as_str())
                            .filter(|s| !s.is_empty())?;
                        Some(Model {
                            id: id.to_owned(),
                            label: m["displayName"].as_str().unwrap_or(id).to_owned(),
                            desc: m["description"].as_str().unwrap_or_default().to_owned(),
                            efforts: known_efforts(&m["supportedReasoningEfforts"]),
                            hidden: m["hidden"].as_bool().unwrap_or(false),
                            default: m["isDefault"].as_bool().unwrap_or(false),
                        })
                    })
                    .collect::<Vec<_>>(),
            );
        }
    }
    out.models = listed.ok_or("Codex didn't answer with a model list")?;
    Ok(out)
}

fn effort_name(e: &str) -> String {
    match e {
        "xhigh" => "Extra high".to_owned(),
        other => {
            let mut c = other.chars();
            c.next()
                .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                .unwrap_or_default()
        }
    }
}

/// Picker rows: the Default row describes what Codex really falls back to
/// (the config's model, else Codex's own default) and offers that model's
/// efforts; models Codex hides from its own picker are left out.
#[must_use]
pub fn rows(list: &Listing) -> Vec<Value> {
    let by_id = |id: &str| list.models.iter().find(|m| m.id == id);
    let fallback = list.models.iter().find(|m| m.default);
    let configured = list.config_model.as_deref();
    let target = configured
        .and_then(by_id)
        .or(if configured.is_some() { None } else { fallback });
    let name = target.map_or_else(
        || configured.unwrap_or("Codex's default model").to_owned(),
        |m| m.label.clone(),
    );
    let mut desc = if configured.is_some() {
        format!("Uses {name}, set in the Codex config")
    } else {
        format!("Uses {name}, Codex's default")
    };
    if let Some(e) = list.config_effort.as_deref() {
        desc.push_str(&format!(" · {} effort", effort_name(e)));
    }
    let efforts = target
        .or(fallback)
        .map(|m| m.efforts.clone())
        .unwrap_or_default();
    let mut out = vec![json!({ "id": "", "label": "Default", "desc": desc, "efforts": efforts })];
    out.extend(
        list.models
            .iter()
            .filter(|m| !m.hidden)
            .map(|m| json!({ "id": m.id, "label": m.label, "desc": m.desc, "efforts": m.efforts })),
    );
    out
}

fn requests() -> String {
    let req = |id: &str, method: &str, params: Value| {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
    };
    [
        req(
            "blazar-init",
            "initialize",
            json!({
                "clientInfo": { "name": "blazar", "title": "Blazar", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": null,
            }),
        ),
        json!({ "jsonrpc": "2.0", "method": "initialized" }).to_string(),
        req(CONFIG_ID, "config/read", json!({})),
        // Hidden models too: the configured default may be one of them, and
        // the Default row still has to describe it.
        req(MODELS_ID, "model/list", json!({ "includeHidden": true })),
    ]
    .join("\n")
}

/// A shell script that runs `program app-server`, keeps its stdin open until
/// both answers arrived (it exits at EOF), then prints everything it said.
/// The first stdin line carries the environment, base64-encoded.
#[must_use]
pub fn script(program: &str) -> String {
    let wait = format!(
        r#"grep -q '"id":"{CONFIG_ID}"' "$D/out" && grep -q '"id":"{MODELS_ID}"' "$D/out""#
    );
    format!(
        r#"{prelude}
IFS= read -r B
eval "$(printf '%s' "$B" | base64 --decode 2>/dev/null)" 2>/dev/null
cd "$HOME" 2>/dev/null || cd /tmp
P={program}
printf '%s %s\n' '{VERSION_MARK}' "$("$P" --version 2>/dev/null | head -n 1)"
D=$(mktemp -d 2>/dev/null || mktemp -d -t blazar-codex) || exit 1
mkfifo "$D/in" || {{ rm -rf "$D"; exit 1; }}
"$P" app-server < "$D/in" > "$D/out" 2>/dev/null &
C=$!
exec 3>"$D/in"
printf '%s\n' {requests} >&3
i=0
while [ $i -lt 300 ]; do
  {wait} 2>/dev/null && break
  kill -0 $C 2>/dev/null || break
  sleep 0.1
  i=$((i+1))
done
exec 3>&-
kill $C 2>/dev/null
cat "$D/out" 2>/dev/null
rm -rf "$D"
"#,
        prelude = blazar_transport::PATH_PRELUDE,
        program = blazar_transport::shell_quote(program),
        requests = blazar_transport::shell_quote(&requests()),
    )
}

fn env_line(codex_home: Option<&str>) -> String {
    let block = codex_home.map_or_else(String::new, |h| {
        format!("export CODEX_HOME={}\n", blazar_transport::shell_quote(h))
    });
    format!(
        "{}\n",
        base64::engine::general_purpose::STANDARD.encode(block)
    )
}

async fn probe(
    st: &Shared,
    node: &str,
    program: &str,
    home: Option<&str>,
) -> Result<Listing, String> {
    let where_ = if node == "local" {
        "this Mac".to_owned()
    } else {
        node.to_owned()
    };
    let spec = ExecSpec::new("bash")
        .arg("-c")
        .arg(script(program))
        .stdin(env_line(home));
    let out = tokio::time::timeout(PROBE_TIMEOUT, st.transport(node).exec(spec))
        .await
        .map_err(|_| format!("Codex on {where_} didn't answer in time"))?
        .map_err(|e| format!("Couldn't reach {where_}: {e}"))?;
    let listing = parse(&out.stdout);
    if listing.is_err()
        && !out
            .stdout
            .lines()
            .any(|l| l.starts_with(VERSION_MARK) && l.len() > VERSION_MARK.len() + 1)
    {
        return Err(format!("Codex isn't installed on {where_}"));
    }
    listing
}

/// The program Blazar launches for Codex on `node`, as the session would.
pub async fn program(st: &Shared, node: &str) -> String {
    crate::api::agent_config::effective_agent_config(st, node, "codex")
        .await
        .and_then(|c| c.program_path)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "codex".to_owned())
}

fn reply(node: &str, list: &Listing, stale: bool, error: Option<String>) -> Value {
    json!({
        "runtime": "codex", "source": "cli", "node": node, "cli_version": list.version,
        "models": rows(list), "stale": stale, "error": error,
    })
}

/// Codex's model list as seen by the Codex that runs on `run_node` with
/// `codex_home` (an account's `CODEX_HOME`, `None` for the default login).
pub async fn models(
    st: &Shared,
    run_node: &str,
    codex_home: Option<String>,
    refresh: bool,
) -> Value {
    let program = program(st, run_node).await;
    let key: Key = (run_node.to_owned(), program.clone(), codex_home.clone());
    let cached = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some((_, list)) = cached
        .as_ref()
        .filter(|(at, _)| !refresh && at.elapsed() < FRESH)
    {
        return reply(run_node, list, false, None);
    }
    match probe(st, run_node, &program, codex_home.as_deref()).await {
        Ok(list) => {
            CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, (Instant::now(), list.clone()));
            reply(run_node, &list, false, None)
        }
        Err(error) => match cached {
            Some((_, list)) => reply(run_node, &list, true, Some(error)),
            None => json!({
                "runtime": "codex", "source": "cli", "node": run_node, "models": [],
                "stale": false, "error": error,
            }),
        },
    }
}

/// The models of this Mac's default Codex if they were listed recently —
/// for callers that can't wait for a probe.
#[must_use]
pub fn cached_local() -> Option<Vec<Value>> {
    let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache
        .iter()
        .filter(|((node, _, home), _)| node == "local" && home.is_none())
        .max_by_key(|(_, (at, _))| *at)
        .map(|(_, (_, list))| rows(list))
}

/// Lists this Mac's default Codex in the background unless that's fresh.
pub fn warm(st: &Shared) {
    let fresh = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|((node, _, home), (at, _))| {
            node == "local" && home.is_none() && at.elapsed() < FRESH
        });
    if !fresh {
        let hub = st.clone();
        // An isolated Hub (tests) never starts a real Codex on its own.
        st.services.spawn(async move {
            let _ = models(&hub, "local", None, false).await;
        });
    }
}

/// The `CODEX_HOME` the session would get for `account` on `run_node`.
pub async fn account_home(
    st: &Shared,
    run_node: &str,
    account: Option<&str>,
    prior: Option<&str>,
) -> Option<String> {
    crate::accounts::resolve(st, "codex", run_node, account, prior, None, &[])
        .await
        .ok()
        .flatten()
        .and_then(|c| c.env)
        .filter(|(k, _)| k == "CODEX_HOME")
        .map(|(_, v)| v)
}

#[cfg(test)]
#[path = "codex_models_tests.rs"]
mod tests;
