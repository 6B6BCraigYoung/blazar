use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiResult, Shared};

pub const RECHECK_AFTER: Duration = Duration::from_secs(60);

pub const REFETCH_AFTER: Duration = Duration::from_secs(30 * 60);

const REQUEST_ID: &str = "blazar-models";

const VERSION_MARK: &str = "__BLAZAR_CLI_VERSION__";

const FAMILIES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

const LAST_RUN_DAYS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Cached,
    Check,
    Fetch,
}

#[must_use]
pub fn step(cached: Option<(Duration, Duration)>, refresh: bool) -> Step {
    match cached {
        None => Step::Fetch,
        Some((age, _)) if refresh && age >= REFETCH_AFTER => Step::Fetch,
        Some((_, since_check)) if refresh || since_check >= RECHECK_AFTER => Step::Check,
        Some(_) => Step::Cached,
    }
}

#[must_use]
pub fn same_version(a: Option<&str>, b: Option<&str>) -> bool {
    match (
        a.and_then(crate::remote_cli::parse_version),
        b.and_then(crate::remote_cli::parse_version),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

#[must_use]
pub fn rows(list: &[Value]) -> Vec<Value> {
    list.iter()
        .map(|m| {
            let v = m["value"].as_str().unwrap_or_default();
            json!({
                "id": if v == "default" { "" } else { v },
                "label": m["displayName"].as_str().unwrap_or(v),
                "desc": m["description"].as_str().unwrap_or_default(),
                "efforts": m.get("supportedEffortLevels").cloned().unwrap_or_else(|| json!([])),
            })
        })
        .collect()
}

#[must_use]
pub fn pretty_model(id: &str) -> Option<String> {
    let rest = id.strip_prefix("claude-")?;
    let (core, tag) = match rest.split_once('[') {
        Some((core, tag)) => (core, Some(format!("[{tag}"))),
        None => (rest, None),
    };
    let (family, version) = core.split_once('-')?;
    if !FAMILIES.contains(&family)
        || version.is_empty()
        || !version.chars().all(|c| c.is_ascii_digit() || c == '-')
    {
        return None;
    }
    let mut name = format!("{} {}", titled(family), version.replace('-', "."));
    if let Some(tag) = tag {
        name.push(' ');
        name.push_str(&tag);
    }
    Some(name)
}

fn titled(family: &str) -> String {
    let mut chars = family.chars();
    chars
        .next()
        .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
        .unwrap_or_default()
}

fn family_of(row: &Value) -> Option<&'static str> {
    let id = row["id"].as_str().unwrap_or_default().to_ascii_lowercase();
    let label = row["label"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    FAMILIES.iter().copied().find(|f| {
        id == *f
            || id.starts_with(&format!("claude-{f}-"))
            || label.split_whitespace().next() == Some(*f)
    })
}

fn names_a_version(part: &str, family: &str) -> bool {
    part.trim()
        .to_ascii_lowercase()
        .strip_prefix(family)
        .map(str::trim_start)
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

#[must_use]
pub fn alias_rows(rows: Vec<Value>, last: &HashMap<String, String>) -> Vec<Value> {
    let mut done: Vec<&'static str> = Vec::new();
    rows.into_iter()
        .map(|mut row| {
            let Some(family) = family_of(&row).filter(|f| !done.contains(f)) else {
                return row;
            };
            done.push(family);
            let name = titled(family);
            let desc = row["desc"].as_str().unwrap_or_default().to_owned();
            let mut parts: Vec<&str> = desc.split(" · ").filter(|p| !p.trim().is_empty()).collect();
            if parts.first().is_some_and(|p| names_a_version(p, family)) {
                parts.remove(0);
            }
            let head = match last.get(family).and_then(|m| pretty_model(m)) {
                Some(ran) => vec![ran, "Last run on this machine".to_owned()],
                None => vec![format!("Newest {name} on this machine")],
            };
            let text: Vec<String> = head
                .into_iter()
                .chain(parts.into_iter().map(str::to_owned))
                .collect();
            row["id"] = json!(family);
            row["label"] = json!(name);
            row["desc"] = json!(text.join(" · "));
            row
        })
        .collect()
}

#[derive(Debug, Default, PartialEq)]
pub struct Probe {
    pub version: Option<String>,
    pub installed: Option<i64>,
    pub models: Option<Vec<Value>>,
}

#[must_use]
pub fn parse(stdout: &str) -> Probe {
    let mut out = Probe::default();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix(VERSION_MARK) {
            let rest = rest.trim_start();
            let (stamp, text) = rest.split_once(' ').unwrap_or((rest, ""));
            out.installed = stamp.parse::<i64>().ok().filter(|t| *t > 0);
            out.version =
                crate::remote_cli::parse_version(text).map(|(a, b, c)| format!("{a}.{b}.{c}"));
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] != "control_response" {
            continue;
        }
        let r = v.get("response").cloned().unwrap_or(Value::Null);
        if r["request_id"] != REQUEST_ID {
            continue;
        }
        let resp = r.get("response").cloned().unwrap_or(r);
        out.models = Some(
            resp.get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct RunEnv {
    pub vars: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
    pub unset: Vec<String>,
    pub account: Option<String>,
    pub endpoint: Option<crate::accounts::Endpoint>,
    pub native_node: Option<String>,
}

#[must_use]
pub fn env_block(env: &RunEnv) -> String {
    let ok = |k: &str| blazar_transport::validate_env_key(k).is_ok();
    let mut s = String::new();
    for k in env.unset.iter().filter(|k| ok(k)) {
        s.push_str(&format!("unset {k}\n"));
    }
    for (k, v) in env.vars.iter().filter(|(k, _)| ok(k)) {
        s.push_str(&format!(
            "export {k}={}\n",
            blazar_transport::shell_quote(v)
        ));
    }
    for (k, p) in env.files.iter().filter(|(k, _)| ok(k)) {
        s.push_str(&format!(
            "export {k}=\"$(cat -- {} 2>/dev/null)\"\n",
            blazar_transport::shell_quote(p)
        ));
    }
    s
}

fn version_line(program: &str) -> String {
    format!(
        r#"P={program}
R=$(command -v "$P" 2>/dev/null)
[ -n "$R" ] && R=$(readlink -f "$R" 2>/dev/null || printf '%s' "$R")
M=$(stat -c %Y "$R" 2>/dev/null || stat -f %m "$R" 2>/dev/null || echo 0)
printf '%s %s %s\n' '{VERSION_MARK}' "${{M:-0}}" "$("$P" --version 2>/dev/null | head -n 1)""#,
        program = blazar_transport::shell_quote(program),
    )
}

#[must_use]
pub fn script(program: &str) -> String {
    format!(
        r#"{prelude}
IFS= read -r B
eval "$(printf '%s' "$B" | base64 --decode 2>/dev/null)" 2>/dev/null
cd "$HOME" 2>/dev/null || cd /tmp
{version}
T=
command -v timeout >/dev/null 2>&1 && T="timeout 30"
exec $T "$P" -p --output-format stream-json --verbose --input-format stream-json --no-session-persistence 2>/dev/null
"#,
        prelude = blazar_transport::PATH_PRELUDE,
        version = version_line(program),
    )
}

#[must_use]
pub fn payload(env: &RunEnv) -> String {
    let init = json!({
        "type": "control_request",
        "request_id": REQUEST_ID,
        "request": { "subtype": "initialize" },
    });
    format!(
        "{}\n{init}\n",
        base64::engine::general_purpose::STANDARD.encode(env_block(env))
    )
}

pub(super) async fn prior_account(
    st: &Shared,
    ws: &str,
    thread: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    let Some(thread) = thread else {
        return Ok(None);
    };
    sqlx::query_scalar(
        "SELECT account_id FROM sessions
         WHERE workspace_id = ?1 AND COALESCE(thread_id, id) = ?2 AND account_id IS NOT NULL
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(ws)
    .bind(thread)
    .fetch_optional(st.db.pool())
    .await
}

pub async fn last_runs(st: &Shared, node: &str, installed: Option<i64>) -> HashMap<String, String> {
    let window = chrono::Utc::now() - chrono::Duration::days(LAST_RUN_DAYS);
    let since = installed
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map_or(window, |t| t.max(window))
        .to_rfc3339();
    sqlx::query_as::<_, (String, String)>(
        "SELECT asked, model FROM (
           SELECT x.asked, x.model,
                  ROW_NUMBER() OVER (PARTITION BY x.asked ORDER BY x.created_at DESC) AS rn
           FROM (
             SELECT COALESCE(NULLIF(s.model_arg, ''),
                             CASE WHEN json_valid(s.request) THEN json_extract(s.request, '$.model') END) AS asked,
                    json_extract(e.payload, '$.model') AS model,
                    s.created_at AS created_at
             FROM sessions s JOIN events e ON e.session_id = s.id
             WHERE COALESCE(s.node, 'local') = ?1 AND s.created_at > ?2
               AND e.type = 'session_started'
           ) x
           WHERE x.asked IN ('fable', 'opus', 'sonnet', 'haiku') AND x.model IS NOT NULL
         ) WHERE rn = 1",
    )
    .bind(node)
    .bind(since)
    .fetch_all(st.db.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .collect()
}

#[must_use]
pub fn endpoint_answer(
    node: &str,
    account: Option<String>,
    e: &crate::accounts::Endpoint,
    cli: Option<&Value>,
) -> Value {
    // What the account's own CLI reported on its AMA, shown as it said it;
    // without that, the models written in the account's configuration.
    if let Some(rows) = cli.map(cli_rows).filter(|r| !r.is_empty()) {
        return json!({
            "runtime": "claude",
            "source": "ama_cli",
            "node": node,
            "account": account,
            "endpoint": e.host(),
            "models": rows,
            "observed_at": cli.and_then(|c| c["observed_at"].as_str()),
            "stale": false,
            "error": null,
        });
    }
    json!({
        "runtime": "claude",
        "source": "endpoint",
        "node": node,
        "account": account,
        "endpoint": e.host(),
        "models": crate::accounts::endpoint::rows(e),
        "stale": false,
        "error": null,
    })
}

/// Picker rows from a CLI-reported list: `value` is what the CLI accepts as
/// `--model`, the rest is its own wording.
#[must_use]
pub fn cli_rows(cli: &Value) -> Vec<Value> {
    cli["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["value"].as_str()?.trim();
            (!id.is_empty()).then(|| {
                json!({
                    "id": id,
                    "label": m["displayName"].as_str().unwrap_or(id),
                    "desc": m["description"].as_str().unwrap_or_default(),
                    "efforts": m["supportedEffortLevels"].as_array().cloned().unwrap_or_default(),
                })
            })
        })
        .collect()
}

fn failed(node: &str, account: Option<String>, error: &str) -> Value {
    json!({
        "runtime": "claude",
        "source": "cli",
        "node": node,
        "account": account,
        "models": [],
        "stale": false,
        "error": error,
    })
}

pub async fn claude_for(
    st: &Shared,
    ws: &str,
    run_node: &str,
    thread: Option<&str>,
    account: Option<&str>,
    _refresh: bool,
) -> Value {
    let Ok(prior) = prior_account(st, ws, thread).await else {
        return failed(run_node, None, "无法读取会话的账号绑定");
    };
    let selected = match crate::accounts::resolve(
        st,
        "claude",
        run_node,
        account,
        prior.as_deref(),
        None,
        &[],
    )
    .await
    {
        Ok(Some(account)) => account,
        Ok(None) => return failed(run_node, None, "请先选择已登记的 Claude 账号"),
        Err(message) => return failed(run_node, None, &message),
    };
    if let Some(endpoint) = &selected.endpoint {
        let cli = crate::accounts::cli_models(st, &selected.id).await;
        return endpoint_answer(run_node, Some(selected.id), endpoint, cli.as_ref());
    }
    // Opening the model picker also sets refresh=true. Listing model aliases
    // must never issue a grant, open an SSH tunnel or start a subscription CLI.
    let mut list = crate::api::fixed_models("claude");
    list["source"] = json!("builtin");
    list["node"] = json!(
        selected
            .native
            .as_ref()
            .map_or(run_node, |(node, _)| node.as_str())
    );
    list["account"] = json!(selected.id);
    list["stale"] = json!(false);
    list
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    runtime: Option<String>,
    #[serde(default)]
    thread: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    brain: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    refresh: bool,
}

pub async fn workspace_models(
    State(st): State<Shared>,
    Path(ws): Path<String>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let runtime = q
        .runtime
        .clone()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "claude".to_owned());
    if !matches!(runtime.as_str(), "claude" | "droid" | "devin" | "codex") {
        return Ok(Json(crate::api::fixed_models(&runtime)));
    }
    let (node, _) = crate::api::locate(&st, &ws).await?;
    let run_node = if node != "local" && q.brain.as_deref() != Some("node") {
        "local".to_owned()
    } else {
        node
    };
    if runtime == "droid" {
        return Ok(Json(
            crate::agent::droid_models::models(&st, &run_node).await,
        ));
    }
    if runtime == "codex" {
        // Same machine and the same CODEX_HOME the session would get. A
        // remote Codex is asked without the account (that needs the proxy
        // tunnel); its own built-in catalogue is the fallback there.
        let account = q.account.as_deref().filter(|a| !a.is_empty());
        let home = if run_node == "local" {
            crate::agent::codex_models::account_home(&st, &run_node, account, None).await
        } else {
            None
        };
        return Ok(Json(
            crate::agent::codex_models::models(&st, &run_node, home, q.refresh).await,
        ));
    }
    if runtime == "devin" {
        return Ok(Json(
            crate::agent::devin_models::models(&st, &run_node, q.refresh).await,
        ));
    }
    let thread = q.thread.as_deref().filter(|t| !t.is_empty());
    let account = match q.account.clone().filter(|a| !a.is_empty()) {
        Some(a) => Some(a),
        None => match q.profile.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => crate::agents::get(&st, p).await.and_then(|p| p.account),
            None => None,
        },
    };
    Ok(Json(
        claude_for(&st, &ws, &run_node, thread, account.as_deref(), q.refresh).await,
    ))
}

#[cfg(test)]
#[path = "model_list_tests.rs"]
mod tests;
