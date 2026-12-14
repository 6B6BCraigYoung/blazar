use blazar_core_types::{
    ApprovalDecision, ApprovalId, EntryKind, Outcome, Provider, ProviderSessionId, RateLimit,
    RateLimitWindow, TokenUsage, ToolId,
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};

use crate::{ImageInput, SessionSpec};

pub const INIT_ID: &str = "blazar-init";
pub const THREAD_REQ: &str = "blazar-thread";
pub const TURN_REQ: &str = "blazar-turn";

pub const SANDBOXES: &[&str] = &["read-only", "workspace-write", "danger-full-access"];

pub fn launch_args(extra: &[String]) -> (Vec<String>, Option<String>) {
    let mut out = vec!["app-server".to_owned()];
    let mut sandbox = None;
    let mut it = extra.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" | "--config" => {
                if let Some(v) = it.next() {
                    out.push("-c".into());
                    out.push(v.clone());
                }
            }
            "--disable" => {
                if let Some(f) = it.next() {
                    out.push("-c".into());
                    out.push(format!("features.{f}=false"));
                }
            }
            "--enable" => {
                if let Some(f) = it.next() {
                    out.push("-c".into());
                    out.push(format!("features.{f}=true"));
                }
            }
            "-s" | "--sandbox" => sandbox = it.next().cloned(),
            _ => {}
        }
    }
    (out, sandbox)
}

fn line(id: &str, v: &Value) -> String {
    format!("{id}\t{v}")
}

fn request(id: &str, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub fn user_input(text: &str, images: &[ImageInput]) -> Vec<Value> {
    let mut out: Vec<Value> = images
        .iter()
        .map(|i| {
            json!({
                "type": "image",
                "url": format!("data:{};base64,{}", i.media_type, i.data),
            })
        })
        .collect();
    out.push(json!({ "type": "text", "text": text, "text_elements": [] }));
    out
}

pub fn first_input(session: &SessionSpec, resume: Option<&str>, sandbox: Option<&str>) -> String {
    let sandbox = sandbox
        .filter(|s| SANDBOXES.contains(s))
        .unwrap_or("workspace-write");
    let cwd = session.cwd.display().to_string();
    let init = request(
        INIT_ID,
        "initialize",
        json!({
            "clientInfo": { "name": "blazar", "title": "Blazar", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": null,
        }),
    );
    let initialized = json!({ "jsonrpc": "2.0", "method": "initialized" });
    let mut params = json!({
        "cwd": cwd,
        "approvalPolicy": crate::permission::codex_approval(sandbox),
        "sandbox": sandbox,
    });
    if let Some(m) = session.model.as_deref().filter(|m| !m.trim().is_empty()) {
        params["model"] = json!(m);
    }
    let thread = match resume {
        Some(id) => {
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
            request(THREAD_REQ, "thread/resume", params)
        }
        None => request(THREAD_REQ, "thread/start", params),
    };
    [
        line("init", &init),
        line("initialized", &initialized),
        line("thread", &thread),
    ]
    .join("\n")
}

/// `sandboxPolicy` and `approvalPolicy` for a `turn/start`, so the session's
/// current permission mode holds from this turn on even when it changed after
/// `thread/start`. `reported` is the policy the app server reported for the
/// thread: while the mode's sandbox is the same kind it is sent back as is,
/// keeping what came from config (writable roots, network access); a mode
/// that switches kind gets that kind's defaults. With no mode the thread
/// keeps the sandbox it reported.
#[must_use]
pub fn turn_policy(mode: Option<&str>, reported: Option<&Value>) -> Value {
    let sandbox = mode
        .and_then(crate::permission::codex_sandbox)
        .or_else(|| {
            reported
                .and_then(|r| r["type"].as_str())
                .and_then(crate::permission::codex_sandbox)
        })
        .unwrap_or("workspace-write");
    let kind = match sandbox {
        "read-only" => "readOnly",
        "danger-full-access" => "dangerFullAccess",
        _ => "workspaceWrite",
    };
    let policy = reported
        .filter(|r| r["type"] == kind)
        .cloned()
        .unwrap_or_else(|| json!({ "type": kind }));
    json!({
        "sandboxPolicy": policy,
        "approvalPolicy": crate::permission::codex_approval(sandbox),
    })
}

pub fn turn_start(
    thread: &str,
    text: &str,
    images: &[ImageInput],
    client_id: &str,
    policy: &Value,
) -> String {
    let mut params = json!({ "threadId": thread, "input": user_input(text, images), "clientUserMessageId": client_id });
    if let (Some(params), Some(policy)) = (params.as_object_mut(), policy.as_object()) {
        params.extend(policy.clone());
    }
    request(TURN_REQ, "turn/start", params).to_string()
}

pub fn steer(
    thread: &str,
    turn: &str,
    text: &str,
    images: &[ImageInput],
    client_id: &str,
) -> String {
    request(
        &format!("blazar-steer-{client_id}"),
        "turn/steer",
        json!({
            "threadId": thread,
            "expectedTurnId": turn,
            "input": user_input(text, images),
            "clientUserMessageId": client_id,
        }),
    )
    .to_string()
}

pub fn interrupt(thread: &str, turn: &str, req_id: &str) -> String {
    request(
        req_id,
        "turn/interrupt",
        json!({ "threadId": thread, "turnId": turn }),
    )
    .to_string()
}

pub fn compact(thread: &str, req_id: &str) -> String {
    request(
        req_id,
        "thread/compact/start",
        json!({ "threadId": thread }),
    )
    .to_string()
}

pub fn review(thread: &str, instructions: &str) -> String {
    let target = if instructions.trim().is_empty() {
        json!({ "type": "uncommittedChanges" })
    } else {
        json!({ "type": "custom", "instructions": instructions.trim() })
    };
    request(
        TURN_REQ,
        "review/start",
        json!({ "threadId": thread, "target": target, "delivery": "inline" }),
    )
    .to_string()
}

pub fn first_turn(
    thread: &str,
    text: &str,
    images: &[ImageInput],
    client_id: &str,
    policy: &Value,
) -> String {
    let t = text.trim();
    if t == "/compact" {
        return compact(thread, "blazar-compact");
    }
    if let Some(rest) = t.strip_prefix("/review")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return review(thread, rest);
    }
    turn_start(thread, text, images, client_id, policy)
}

const APPROVAL_METHODS: &[&str] = &[
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "execCommandApproval",
    "applyPatchApproval",
];

const ELICITATION: &str = "mcpServer/elicitation/request";

fn has_approval_card(v: &Value, method: &str) -> bool {
    let p = &v["params"];
    APPROVAL_METHODS.contains(&method)
        || (method == ELICITATION
            && p["mode"] == "form"
            && p["requestedSchema"]["type"] == "object"
            && p["requestedSchema"]["properties"]
                .as_object()
                .is_some_and(|fields| fields.is_empty()))
}

fn unsupported_method(v: &Value) -> Option<&str> {
    v.get("id")?;
    let method = v.get("method").and_then(Value::as_str)?;
    (!has_approval_card(v, method)).then_some(method)
}

#[must_use]
pub fn unsupported_reply(raw_request: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw_request).ok()?;
    let method = unsupported_method(&v)?;
    let id = v["id"].clone();
    Some(
        if method == ELICITATION {
            json!({ "jsonrpc": "2.0", "id": id, "result": { "action": "decline" } })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Blazar doesn't handle {method}") },
            })
        }
        .to_string(),
    )
}

fn unsupported_notice(v: &Value, method: &str) -> EntryKind {
    let p = &v["params"];
    let message = if method == ELICITATION {
        let server = s(p, "serverName").unwrap_or_else(|| "an MCP server".into());
        match s(p, "message") {
            Some(m) => format!("Declined {server}'s request (Blazar can't show it yet): {m}"),
            None => format!("Declined {server}'s request (Blazar can't show it yet)"),
        }
    } else {
        format!("Declined Codex's {method} request (Blazar can't show it yet)")
    };
    EntryKind::Notice { message }
}

pub const FLEET: &str = "blazar-fleet";

fn is_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The `(server, tool)` an MCP confirmation is about. Codex tags its own
/// tool-call confirmations with `_meta.codex_approval_kind = "mcp_tool_call"`
/// and names the tool in `_meta.tool_name`; any other kind is the server's
/// own question, never a tool call. Older Codex sends no `_meta`, so there
/// the fleet's fixed wording is the fallback.
fn mcp_tool(p: &Value) -> Option<(String, String)> {
    let server = p["serverName"].as_str().filter(|s| is_tool_name(s))?;
    let meta = &p["_meta"];
    let tool = match meta.get("codex_approval_kind") {
        Some(kind) if kind != "mcp_tool_call" => return None,
        Some(_) => meta["tool_name"].as_str(),
        None => None,
    }
    .or_else(|| {
        (server == FLEET)
            .then(|| p["message"].as_str())
            .flatten()?
            .strip_prefix("Allow the blazar-fleet MCP server to run tool \"")?
            .strip_suffix("\"?")
    })
    .filter(|t| is_tool_name(t))?;
    Some((server.to_owned(), tool.to_owned()))
}

/// Codex offers "allow for this session" on this tool-call confirmation.
fn offers_mcp_session(p: &Value) -> bool {
    let meta = &p["_meta"];
    let persist = &meta["persist"];
    meta["codex_approval_kind"] == "mcp_tool_call"
        && mcp_tool(p).is_some()
        && (persist == "session"
            || persist
                .as_array()
                .is_some_and(|options| options.iter().any(|v| v == "session")))
}

/// How the user answered an approval card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Answer {
    pub allow: bool,
    /// Allow this MCP tool for the rest of the Codex session, where offered.
    pub remember_session: bool,
    /// The card was dismissed rather than declined.
    pub cancel: bool,
}

impl Answer {
    #[must_use]
    pub fn allow(allow: bool) -> Self {
        Self {
            allow,
            ..Self::default()
        }
    }
}

pub fn approval_reply(raw_request: &str, answer: Answer) -> Option<String> {
    let v: Value = serde_json::from_str(raw_request).ok()?;
    let method = v.get("method").and_then(Value::as_str)?;
    if !has_approval_card(&v, method) {
        return None;
    }
    let id = v.get("id")?.clone();
    let allow = answer.allow;
    if method == ELICITATION {
        let result = if allow && answer.remember_session && offers_mcp_session(&v["params"]) {
            json!({"action":"accept","content":{},"_meta":{"persist":"session"}})
        } else if allow {
            json!({"action":"accept","content":{}})
        } else if answer.cancel {
            json!({"action":"cancel"})
        } else {
            json!({"action":"decline"})
        };
        return Some(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string());
    }
    let decision = match (method, allow) {
        ("execCommandApproval" | "applyPatchApproval", true) => "approved",
        ("execCommandApproval" | "applyPatchApproval", false) => "denied",
        (_, true) => "accept",
        (_, false) => "decline",
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": { "decision": decision } }).to_string())
}

pub fn request_id_text(v: &Value) -> Option<String> {
    match v.get("id")? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Ids {
    /// The session's own (main) thread, from the `thread/start` or
    /// `thread/resume` answer.
    pub thread: Option<String>,
    /// The sandbox policy the app server reported for the main thread.
    pub sandbox: Option<Value>,
    pub turn: Option<String>,
    pub turn_ended: bool,
    /// The thread a `turn/started` / `turn/completed` belongs to; `None` when
    /// Codex didn't say (older versions), which means the main thread.
    pub turn_thread: Option<String>,
}

impl Ids {
    /// This turn event is the main thread's, not a sub-agent's.
    #[must_use]
    pub fn main_turn(&self, main: Option<&str>) -> bool {
        match (self.turn_thread.as_deref(), main) {
            (Some(thread), Some(main)) => thread == main,
            _ => true,
        }
    }
}

pub fn ids(line: &str) -> Ids {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Ids::default();
    };
    let mut out = Ids::default();
    if v.get("id").and_then(Value::as_str) == Some(THREAD_REQ) {
        out.thread = v["result"]["thread"]["id"].as_str().map(str::to_owned);
        out.sandbox = v["result"]
            .get("sandbox")
            .filter(|s| s["type"].is_string())
            .cloned();
    }
    if v.get("id").and_then(Value::as_str) == Some(TURN_REQ) {
        out.turn = v["result"]["turn"]["id"].as_str().map(str::to_owned);
    }
    let method = v.get("method").and_then(Value::as_str);
    if matches!(method, Some("turn/started" | "turn/completed")) {
        out.turn_thread = v["params"]["threadId"].as_str().map(str::to_owned);
    }
    match method {
        Some("turn/started") => out.turn = v["params"]["turn"]["id"].as_str().map(str::to_owned),
        Some("turn/completed") => out.turn_ended = true,
        _ => {}
    }
    out
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
}

fn window_name(mins: Option<i64>) -> String {
    match mins {
        Some(300) => "five_hour".into(),
        Some(10080) => "seven_day".into(),
        Some(m) if m % 1440 == 0 => format!("{}_day", m / 1440),
        Some(m) if m % 60 == 0 => format!("{}_hour", m / 60),
        Some(m) => format!("{m}_min"),
        None => "codex".into(),
    }
}

fn rate_limits(v: &Value) -> Option<EntryKind> {
    let rl = v.get("rateLimits")?;
    let windows: Vec<RateLimitWindow> = ["primary", "secondary"]
        .iter()
        .filter_map(|k| rl.get(*k).filter(|w| !w.is_null()))
        .map(|w| RateLimitWindow {
            name: window_name(w.get("windowDurationMins").and_then(Value::as_i64)),
            utilization: w.get("usedPercent").and_then(Value::as_f64).unwrap_or(0.0) / 100.0,
            resets_at: w
                .get("resetsAt")
                .and_then(Value::as_i64)
                .and_then(|t| chrono::DateTime::from_timestamp(t, 0)),
        })
        .collect();
    Some(EntryKind::RateLimit(RateLimit {
        provider: Provider::OpenAi,
        allowed: rl.get("rateLimitReachedType").is_none_or(Value::is_null),
        windows,
    }))
}

fn usage(v: &Value) -> Option<TokenUsage> {
    let all = v.get("tokenUsage")?;
    let u = all.get("last")?;
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Some(TokenUsage {
        input: n("inputTokens"),
        output: n("outputTokens") + n("reasoningOutputTokens"),
        cache_read: n("cachedInputTokens"),
        cache_creation: n("cacheWriteInputTokens"),
        cost_usd: None,
        context: Some(n("totalTokens")).filter(|t| *t > 0),
        window: all.get("modelContextWindow").and_then(Value::as_u64),
    })
}

fn tool_id(item: &Value) -> ToolId {
    ToolId(s(item, "id").unwrap_or_else(|| "item".to_owned()))
}

fn file_changes(item: &Value) -> Value {
    item.get("changes").cloned().unwrap_or(Value::Null)
}

fn item_started(item: &Value) -> Vec<EntryKind> {
    match item.get("type").and_then(Value::as_str).unwrap_or_default() {
        "commandExecution" => vec![EntryKind::ToolUse {
            id: tool_id(item),
            name: "Shell".to_owned(),
            input: json!({ "command": s(item, "command").unwrap_or_default() }),
        }],
        "fileChange" => vec![EntryKind::ToolUse {
            id: tool_id(item),
            name: "Edit".to_owned(),
            input: file_changes(item),
        }],
        "mcpToolCall" | "dynamicToolCall" => vec![EntryKind::ToolUse {
            id: tool_id(item),
            name: s(item, "tool").unwrap_or_else(|| "MCP".to_owned()),
            input: item.get("arguments").cloned().unwrap_or(Value::Null),
        }],
        "webSearch" => vec![EntryKind::ToolUse {
            id: tool_id(item),
            name: "WebSearch".to_owned(),
            input: json!({ "query": s(item, "query").unwrap_or_default() }),
        }],
        _ => Vec::new(),
    }
}

fn mcp_text(item: &Value) -> String {
    item.get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .or_else(|| {
            item.get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn mcp_images(item: &Value) -> Vec<blazar_core_types::ResultImage> {
    item.get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(|p| {
                    Some(blazar_core_types::ResultImage {
                        media_type: p.get("mimeType").and_then(Value::as_str)?.to_owned(),
                        data: p.get("data").and_then(Value::as_str)?.to_owned(),
                        ..Default::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn item_completed(item: &Value) -> Vec<EntryKind> {
    let status = s(item, "status").unwrap_or_default();
    match item.get("type").and_then(Value::as_str).unwrap_or_default() {
        "agentMessage" => s(item, "text")
            .map(|text| vec![EntryKind::AssistantMessage { text }])
            .unwrap_or_default(),
        "reasoning" => {
            let pick = |k: &str| {
                item.get(k)
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .filter(|t| !t.trim().is_empty())
            };
            pick("summary")
                .or_else(|| pick("content"))
                .map(|text| vec![EntryKind::Thinking { text }])
                .unwrap_or_default()
        }
        "plan" => s(item, "text")
            .map(|text| vec![EntryKind::Thinking { text }])
            .unwrap_or_default(),
        "userMessage" => {
            let text = item
                .get("content")
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            vec![EntryKind::InputConsumed { text }]
        }
        "commandExecution" => vec![EntryKind::ToolResult {
            id: tool_id(item),
            ok: status == "completed"
                && item
                    .get("exitCode")
                    .and_then(Value::as_i64)
                    .is_none_or(|c| c == 0),
            content: s(item, "aggregatedOutput").unwrap_or_else(|| {
                if status == "declined" {
                    "Declined".to_owned()
                } else {
                    String::new()
                }
            }),
            structured: None,
            images: Vec::new(),
        }],
        "fileChange" => vec![EntryKind::ToolResult {
            id: tool_id(item),
            ok: status == "completed",
            content: item
                .get("changes")
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter()
                        .filter_map(|x| x.get("path").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default(),
            structured: None,
            images: Vec::new(),
        }],
        "mcpToolCall" | "dynamicToolCall" => vec![EntryKind::ToolResult {
            id: tool_id(item),
            ok: status == "completed",
            content: mcp_text(item),
            structured: None,
            images: mcp_images(item),
        }],
        "webSearch" => vec![EntryKind::ToolResult {
            id: tool_id(item),
            ok: true,
            content: String::new(),
            structured: None,
            images: Vec::new(),
        }],
        "contextCompaction" => vec![EntryKind::Notice {
            message: "Context compacted".to_owned(),
        }],
        _ => Vec::new(),
    }
}

fn approval(v: &Value, method: &str) -> Vec<EntryKind> {
    let Some(rid) = request_id_text(v) else {
        return Vec::new();
    };
    let p = &v["params"];
    let mcp = if method == ELICITATION {
        mcp_tool(p)
    } else {
        None
    };
    let card_tool = mcp
        .as_ref()
        .map(|(server, tool)| format!("mcp__{server}__{tool}"));
    let (tool, input) = if method == ELICITATION {
        (
            card_tool.as_deref().unwrap_or("MCP"),
            json!({"server":p["serverName"],"message":p["message"],"tool":mcp.as_ref().map(|(_, t)| t)}),
        )
    } else if method.contains("fileChange") || method == "applyPatchApproval" {
        (
            "Edit",
            json!({ "changes": p.get("changes").or_else(|| p.get("fileChanges")).cloned().unwrap_or(Value::Null), "grant_root": p.get("grantRoot").cloned().unwrap_or(Value::Null) }),
        )
    } else {
        let command = match p.get("command") {
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            Some(Value::String(c)) => c.clone(),
            _ => String::new(),
        };
        (
            "Bash",
            json!({ "command": command, "cwd": p.get("cwd").cloned().unwrap_or(Value::Null) }),
        )
    };
    vec![EntryKind::Approval {
        id: ApprovalId::from_provider(&format!("codex:{rid}")),
        request: json!({
            "provider_request_id": rid,
            "tool_name": tool,
            "display_name": tool,
            "input": input,
            "description": if method == ELICITATION { &p["message"] } else { &p["reason"] },
            // Only a fleet tool may be answered by a saved rule; anything
            // else an MCP server asks is decided by hand.
            "manual_only": method == ELICITATION
                && mcp.as_ref().is_none_or(|(server, _)| server != FLEET),
            "codex_mcp_session": method == ELICITATION && offers_mcp_session(p),
            "tool_use_id": p.get("itemId").cloned().unwrap_or(Value::Null),
        }),
    }]
}

fn turn_error(turn: &Value) -> String {
    let message = turn
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("Turn failed");
    if message.eq_ignore_ascii_case("workspace routing discovery timed out") {
        format!(
            "{message} (Codex service discovery on the agent execution node; check that node's Codex account, proxy and service connectivity before retrying)"
        )
    } else {
        message.to_owned()
    }
}

/// What the parser remembers across lines: which thread is the session's own,
/// and the sub-agent threads Codex spawned from it.
#[derive(Debug, Default)]
pub struct State {
    main: Option<String>,
    children: HashMap<String, Child>,
    /// Prompts of `spawnAgent` calls whose thread hasn't shown up yet, by the
    /// thread that spawned them.
    spawning: HashMap<String, VecDeque<String>>,
}

#[derive(Debug, Default)]
struct Child {
    /// The `Task` this sub-agent's own `Task` sits under (a sub-agent's sub-agent).
    parent: Option<ToolId>,
    last_text: Option<String>,
}

/// A sub-agent shows like Claude's `Task` tool: one `Task` call whose id is the
/// sub-agent's thread, with everything that thread does nested under it.
pub const SUB_AGENT_TOOL: &str = "Task";

fn short(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        line.to_owned()
    } else {
        format!("{}…", line.chars().take(max).collect::<String>())
    }
}

impl State {
    fn is_child(&self, thread: &str) -> bool {
        self.children.contains_key(thread) || self.main.as_deref().is_some_and(|m| m != thread)
    }

    fn parent_of(&self, thread: Option<&str>) -> Option<ToolId> {
        thread
            .filter(|t| self.children.contains_key(*t))
            .map(|t| ToolId(t.to_owned()))
    }

    /// The `Task` entry for a sub-agent thread the first time it shows up.
    fn announce(
        &mut self,
        thread: &str,
        parent: Option<&str>,
        name: Option<String>,
        prompt: Option<String>,
    ) -> Option<(EntryKind, Option<ToolId>)> {
        if self.children.contains_key(thread) || self.main.as_deref() == Some(thread) {
            return None;
        }
        let from = parent.map(str::to_owned).or_else(|| self.main.clone());
        let prompt = from
            .as_ref()
            .and_then(|p| self.spawning.get_mut(p))
            .and_then(VecDeque::pop_front)
            .or(prompt)
            .filter(|p| !p.trim().is_empty());
        let description = name
            .filter(|n| !n.trim().is_empty())
            .or_else(|| prompt.as_deref().map(|p| short(p, 60)))
            .unwrap_or_else(|| "Sub-agent".to_owned());
        let parent = self.parent_of(from.as_deref());
        self.children.insert(
            thread.to_owned(),
            Child {
                parent: parent.clone(),
                last_text: None,
            },
        );
        Some((
            EntryKind::ToolUse {
                id: ToolId(thread.to_owned()),
                name: SUB_AGENT_TOOL.to_owned(),
                input: json!({ "description": description, "prompt": prompt, "thread_id": thread }),
            },
            parent,
        ))
    }

    fn spawn_call(&mut self, method: &str, p: &Value) -> Vec<(EntryKind, Option<ToolId>)> {
        let item = &p["item"];
        if item["type"] != "collabAgentToolCall" || item["tool"] != "spawnAgent" {
            return Vec::new();
        }
        let sender = s(item, "senderThreadId")
            .or_else(|| s(p, "threadId"))
            .or_else(|| self.main.clone());
        let Some(sender) = sender else {
            return Vec::new();
        };
        if method == "item/started" {
            self.spawning
                .entry(sender)
                .or_default()
                .push_back(s(item, "prompt").unwrap_or_default());
            return Vec::new();
        }
        let receivers: Vec<String> = item["receiverThreadIds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if receivers.is_empty() {
            // The spawn failed: its prompt will never get a thread.
            self.spawning.get_mut(&sender).and_then(VecDeque::pop_front);
        }
        receivers
            .iter()
            .filter_map(|r| self.announce(r, Some(&sender), None, s(item, "prompt")))
            .collect()
    }

    /// One of a sub-agent's events, nested under its `Task`. Its turn ending
    /// is the `Task`'s result, not the session's turn ending.
    fn child_entries(
        &mut self,
        thread: &str,
        kinds: Vec<EntryKind>,
    ) -> Vec<(EntryKind, Option<ToolId>)> {
        let tool = ToolId(thread.to_owned());
        let child = self.children.entry(thread.to_owned()).or_default();
        kinds
            .into_iter()
            .filter_map(|kind| {
                let kind = match kind {
                    EntryKind::Approval { .. } | EntryKind::ApprovalResolved { .. } => {
                        return Some((kind, None));
                    }
                    EntryKind::TokenUsage(_)
                    | EntryKind::InputConsumed { .. }
                    | EntryKind::SessionStarted { .. } => {
                        return None;
                    }
                    EntryKind::RateLimit(_) => return Some((kind, None)),
                    EntryKind::Finished(outcome) => {
                        let (ok, content) = match outcome {
                            Outcome::Success { .. } => {
                                (true, child.last_text.clone().unwrap_or_default())
                            }
                            Outcome::Interrupted => (false, "Interrupted".to_owned()),
                            Outcome::Failed { message } => (false, message),
                        };
                        let result = EntryKind::ToolResult {
                            id: tool.clone(),
                            ok,
                            content,
                            structured: None,
                            images: Vec::new(),
                        };
                        return Some((result, child.parent.clone()));
                    }
                    EntryKind::Error { message } => EntryKind::Notice { message },
                    EntryKind::AssistantMessage { text } => {
                        child.last_text = Some(text.clone());
                        EntryKind::AssistantMessage { text }
                    }
                    other => other,
                };
                Some((kind, Some(tool.clone())))
            })
            .collect()
    }
}

/// One app-server line as entries, each with the sub-agent `Task` it belongs
/// under (`None` for the session's own thread). Events that don't name a
/// thread (older Codex) are the main thread's.
pub fn parse(state: &mut State, line: &str) -> Vec<(EntryKind, Option<ToolId>)> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if v.get("id").and_then(Value::as_str) == Some(THREAD_REQ)
        && let Some(main) = v["result"]["thread"]["id"].as_str()
    {
        state.main = Some(main.to_owned());
        state.children.remove(main);
    }
    let method = v.get("method").and_then(Value::as_str).unwrap_or_default();
    let p = &v["params"];
    if method == "thread/started" {
        let t = &p["thread"];
        let parent = t["parentThreadId"]
            .as_str()
            .or_else(|| t["source"]["subAgent"]["thread_spawn"]["parent_thread_id"].as_str());
        return match (t["id"].as_str(), parent) {
            (Some(id), Some(parent)) => state
                .announce(
                    id,
                    Some(parent),
                    s(t, "agentNickname").or_else(|| s(t, "agentRole")),
                    None,
                )
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
    }
    let mut out = Vec::new();
    if matches!(method, "item/started" | "item/completed") {
        out = state.spawn_call(method, p);
    }
    let kinds = entries(&v);
    match p["threadId"].as_str().filter(|t| state.is_child(t)) {
        Some(thread) => {
            out.extend(state.announce(thread, None, None, None));
            out.extend(state.child_entries(thread, kinds));
        }
        None => out.extend(kinds.into_iter().map(|k| (k, None))),
    }
    out
}

/// One line on its own, as if it came from the main thread.
pub fn parse_line(line: &str) -> Vec<EntryKind> {
    serde_json::from_str::<Value>(line)
        .map(|v| entries(&v))
        .unwrap_or_default()
}

fn entries(v: &Value) -> Vec<EntryKind> {
    if let Some(id) = v.get("id").and_then(Value::as_str)
        && v.get("method").is_none()
    {
        if let Some(err) = v.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Codex returned an error")
                .to_owned();
            return if id == THREAD_REQ || id == TURN_REQ || id == INIT_ID {
                vec![EntryKind::Finished(Outcome::Failed { message })]
            } else {
                vec![EntryKind::Notice { message }]
            };
        }
        if id == THREAD_REQ {
            let r = &v["result"];
            return r["thread"]["id"]
                .as_str()
                .map(|tid| {
                    vec![EntryKind::SessionStarted {
                        provider_session_id: ProviderSessionId(tid.to_owned()),
                        model: s(r, "model"),
                        cwd: s(r, "cwd"),
                        permission_mode: r
                            .get("sandbox")
                            .and_then(|x| x.get("type"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        output_style: None,
                        fast_mode: None,
                        fast_mode_reason: None,
                        mcp_servers: Vec::new(),
                    }]
                })
                .unwrap_or_default();
        }
        return Vec::new();
    }
    let method = v.get("method").and_then(Value::as_str).unwrap_or_default();
    let p = &v["params"];
    if v.get("id").is_some() && has_approval_card(v, method) {
        return approval(v, method);
    }
    if let Some(method) = unsupported_method(v) {
        return vec![unsupported_notice(v, method)];
    }
    match method {
        "item/started" => item_started(&p["item"]),
        "item/completed" => item_completed(&p["item"]),
        "thread/tokenUsage/updated" => usage(p).map(EntryKind::TokenUsage).into_iter().collect(),
        "account/rateLimits/updated" => rate_limits(p).into_iter().collect(),
        "serverRequest/resolved" => {
            request_id_text(&json!({ "id": p.get("requestId").cloned().unwrap_or(Value::Null) }))
                .map(|rid| {
                    vec![EntryKind::ApprovalResolved {
                        id: ApprovalId::from_provider(&format!("codex:{rid}")),
                        decision: ApprovalDecision::Cancelled,
                    }]
                })
                .unwrap_or_default()
        }
        "error" => {
            let message = p["error"]["message"]
                .as_str()
                .unwrap_or("Codex error")
                .to_owned();
            if p.get("willRetry").and_then(Value::as_bool) == Some(true) {
                vec![EntryKind::Notice { message }]
            } else {
                vec![EntryKind::Error { message }]
            }
        }
        "warning" | "configWarning" | "deprecationNotice" | "guardianWarning" => s(p, "message")
            .or_else(|| s(p, "summary"))
            .map(|message| vec![EntryKind::Notice { message }])
            .unwrap_or_default(),
        "model/rerouted" => vec![EntryKind::Notice {
            message: format!(
                "Model rerouted from {} to {}",
                s(p, "fromModel").unwrap_or_default(),
                s(p, "toModel").unwrap_or_default()
            ),
        }],
        "turn/completed" => {
            let turn = &p["turn"];
            match turn
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "interrupted" => vec![EntryKind::Finished(Outcome::Interrupted)],
                "failed" => vec![EntryKind::Finished(Outcome::Failed {
                    message: turn_error(turn),
                })],
                _ => vec![EntryKind::Finished(Outcome::Success {
                    text: None,
                    usage: None,
                    denied: Vec::new(),
                    denials: Vec::new(),
                })],
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str) -> Vec<EntryKind> {
        parse_line(line)
    }

    #[test]
    fn session_grant_requires_a_native_offer_and_explicit_acceptance() {
        let mut req = json!({"id":11,"method":ELICITATION,"params":{"mode":"form",
            "serverName":"fleet","requestedSchema":{"type":"object","properties":{}},
            "_meta":{"tool_name":"probe_node","codex_approval_kind":"mcp_tool_call"}}});
        for (offer, supported) in [
            (Value::Null, false),
            (json!("always"), false),
            (json!("session"), true),
            (json!(["session", "always"]), true),
        ] {
            req["params"]["_meta"]["persist"] = offer;
            for (allow, remember) in [(true, true), (true, false), (false, true)] {
                let raw = req.to_string();
                let [EntryKind::Approval { request, .. }] = &parse_line(&raw)[..] else {
                    panic!("missing card")
                };
                assert_eq!(request["manual_only"], true);
                assert_eq!(request["codex_mcp_session"], supported);
                let reply: Value = serde_json::from_str(
                    &approval_reply(
                        &raw,
                        Answer {
                            allow,
                            remember_session: remember,
                            cancel: false,
                        },
                    )
                    .unwrap(),
                )
                .unwrap();
                assert_eq!(
                    reply["result"]["_meta"]["persist"] == "session",
                    supported && allow && remember
                );
                assert_eq!(
                    reply["result"]["action"],
                    if allow { "accept" } else { "decline" }
                );
            }
        }
        req["params"]["_meta"]["codex_approval_kind"] = json!("unknown");
        assert!(!offers_mcp_session(&req["params"]));
    }

    #[test]
    fn requests_without_a_card_are_answered_not_ignored() {
        let elicit = r#"{"method":"mcpServer/elicitation/request","id":0,"params":{"serverName":"fleet","threadId":"t","mode":"form","message":"Run memory_list?","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}}}}}"#;
        let reply: Value = serde_json::from_str(&unsupported_reply(elicit).unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc":"2.0","id":0,"result":{"action":"decline"}})
        );
        assert!(
            matches!(&kinds(elicit)[..], [EntryKind::Notice { message }] if message.contains("fleet"))
        );

        let ask = r#"{"method":"item/tool/requestUserInput","id":"7","params":{}}"#;
        let reply: Value = serde_json::from_str(&unsupported_reply(ask).unwrap()).unwrap();
        assert_eq!(reply["id"], "7");
        assert_eq!(reply["error"]["code"], -32601);

        // Handled approvals, notifications and responses are left alone.
        for line in [
            r#"{"method":"item/commandExecution/requestApproval","id":1,"params":{"command":"pwd"}}"#,
            r#"{"method":"turn/started","params":{"turn":{"id":"t"}}}"#,
            r#"{"id":"blazar-turn","result":{}}"#,
        ] {
            assert!(unsupported_reply(line).is_none(), "{line}");
        }
    }

    #[test]
    fn exec_flags_become_app_server_config() {
        let extra: Vec<String> = [
            "--disable",
            "plugins",
            "-s",
            "read-only",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--add-dir",
            "/x",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let (args, sandbox) = launch_args(&extra);
        assert_eq!(
            args,
            vec![
                "app-server",
                "-c",
                "features.plugins=false",
                "-c",
                "model_reasoning_effort=\"high\""
            ]
        );
        assert_eq!(sandbox.as_deref(), Some("read-only"));
    }

    #[test]
    fn first_input_starts_or_resumes_a_thread() {
        let mut spec = SessionSpec::new("/w", "hello");
        spec.model = Some("gpt-x".into());
        let fresh = first_input(&spec, None, Some("workspace-write"));
        let lines: Vec<&str> = fresh.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("init\t"));
        let t: Value = serde_json::from_str(lines[2].split_once('\t').unwrap().1).unwrap();
        assert_eq!(t["method"], "thread/start");
        assert_eq!(t["params"]["approvalPolicy"], "on-request");
        assert_eq!(t["params"]["model"], "gpt-x");
        let resumed = first_input(&spec, Some("thr-1"), Some("danger-full-access"));
        let t: Value =
            serde_json::from_str(resumed.lines().nth(2).unwrap().split_once('\t').unwrap().1)
                .unwrap();
        assert_eq!(t["method"], "thread/resume");
        assert_eq!(t["params"]["threadId"], "thr-1");
        assert_eq!(t["params"]["excludeTurns"], true);
        assert_eq!(t["params"]["approvalPolicy"], "never");
    }

    #[test]
    fn real_event_sequence_maps_to_entries() {
        let started = r#"{"id":"blazar-thread","result":{"thread":{"id":"01a1"},"model":"gpt-6","cwd":"/w"}}"#;
        assert!(
            matches!(&kinds(started)[..], [EntryKind::SessionStarted { provider_session_id, .. }] if provider_session_id.0 == "01a1")
        );
        assert_eq!(ids(started).thread.as_deref(), Some("01a1"));
        let turn = r#"{"method":"turn/started","params":{"threadId":"01a1","turn":{"id":"t1"}}}"#;
        assert_eq!(ids(turn).turn.as_deref(), Some("t1"));
        let msg = r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m","text":"OK"}}}"#;
        assert!(matches!(&kinds(msg)[..], [EntryKind::AssistantMessage { text }] if text == "OK"));
        let user = r#"{"method":"item/completed","params":{"item":{"type":"userMessage","id":"u","content":[{"type":"text","text":"hi"}]}}}"#;
        assert!(matches!(&kinds(user)[..], [EntryKind::InputConsumed { text }] if text == "hi"));
        let cmd_s = r#"{"method":"item/started","params":{"item":{"type":"commandExecution","id":"c1","command":"ls","status":"inProgress"}}}"#;
        assert!(matches!(&kinds(cmd_s)[..], [EntryKind::ToolUse { name, .. }] if name == "Shell"));
        let cmd_d = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"c1","command":"ls","status":"completed","exitCode":0,"aggregatedOutput":"a"}}}"#;
        assert!(
            matches!(&kinds(cmd_d)[..], [EntryKind::ToolResult { ok: true, content, .. }] if content == "a")
        );
        let usage = r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":10,"cachedInputTokens":4,"outputTokens":2,"reasoningOutputTokens":1,"cacheWriteInputTokens":0}}}}"#;
        assert!(
            matches!(&kinds(usage)[..], [EntryKind::TokenUsage(u)] if u.input == 10 && u.output == 3 && u.cache_read == 4)
        );
        let rl = r#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":60,"windowDurationMins":10080,"resetsAt":1791948763},"secondary":null,"rateLimitReachedType":null}}}"#;
        assert!(
            matches!(&kinds(rl)[..], [EntryKind::RateLimit(r)] if r.allowed && r.windows[0].name == "seven_day" && (r.windows[0].utilization - 0.6).abs() < 1e-9)
        );
        let done =
            r#"{"method":"turn/completed","params":{"turn":{"id":"t1","status":"completed"}}}"#;
        assert!(matches!(
            &kinds(done)[..],
            [EntryKind::Finished(Outcome::Success { .. })]
        ));
        assert!(ids(done).turn_ended);
        let failed = r#"{"method":"turn/completed","params":{"turn":{"id":"t1","status":"failed","error":{"message":"额度用完"}}}}"#;
        assert!(
            matches!(&kinds(failed)[..], [EntryKind::Finished(Outcome::Failed { message })] if message == "额度用完")
        );
        let bad = r#"{"id":"blazar-thread","error":{"code":-32600,"message":"no such thread"}}"#;
        assert!(matches!(
            &kinds(bad)[..],
            [EntryKind::Finished(Outcome::Failed { .. })]
        ));
    }

    #[test]
    fn fleet_confirmations_expose_only_an_unambiguous_tool() {
        for (server, message, manual) in [
            (
                "blazar-fleet",
                "Allow the blazar-fleet MCP server to run tool \"report\"?",
                false,
            ),
            (
                "other",
                "Allow the blazar-fleet MCP server to run tool \"report\"?",
                true,
            ),
            ("blazar-fleet", "Confirm this operation?", true),
        ] {
            let v = json!({"method":ELICITATION,"id":1,"params":{"mode":"form","serverName":server,"message":message,"requestedSchema":{"type":"object","properties":{}}}});
            let out = parse_line(&v.to_string());
            let [EntryKind::Approval { request, .. }] = &out[..] else {
                panic!()
            };
            assert_eq!(request["manual_only"], manual);
            if !manual {
                assert_eq!(request["tool_name"], "mcp__blazar-fleet__report");
            }
        }
    }

    #[test]
    fn approvals_round_trip_with_the_original_request_id() {
        let req = r#"{"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":"a","turnId":"t","itemId":"c1","command":"rm -rf build","cwd":"/w","reason":"needs write"}}"#;
        let [EntryKind::Approval { id, request }] = &kinds(req)[..] else {
            panic!()
        };
        assert_eq!(request["provider_request_id"], "7");
        assert_eq!(request["tool_name"], "Bash");
        assert_eq!(request["input"]["command"], "rm -rf build");
        assert_eq!(*id, ApprovalId::from_provider("codex:7"));
        let yes: Value =
            serde_json::from_str(&approval_reply(req, Answer::allow(true)).unwrap()).unwrap();
        assert_eq!(yes["id"], 7);
        assert_eq!(yes["result"]["decision"], "accept");
        let no: Value =
            serde_json::from_str(&approval_reply(req, Answer::allow(false)).unwrap()).unwrap();
        assert_eq!(no["result"]["decision"], "decline");
        let dismissed = Answer {
            cancel: true,
            ..Answer::default()
        };
        let no: Value = serde_json::from_str(&approval_reply(req, dismissed).unwrap()).unwrap();
        assert_eq!(
            no["result"]["decision"], "decline",
            "only an elicitation is cancelled"
        );
        let file = r#"{"jsonrpc":"2.0","id":"x9","method":"item/fileChange/requestApproval","params":{"itemId":"f1"}}"#;
        assert!(
            matches!(&kinds(file)[..], [EntryKind::Approval { request, .. }] if request["tool_name"] == "Edit")
        );
        assert!(approval_reply(r#"{"id":1,"method":"turn/start"}"#, Answer::allow(true)).is_none());
    }

    #[test]
    fn slash_commands_map_to_app_server_methods() {
        let c: Value =
            serde_json::from_str(&first_turn("thr", " /compact ", &[], "u-1", &Value::Null))
                .unwrap();
        assert_eq!(c["method"], "thread/compact/start");
        let r: Value =
            serde_json::from_str(&first_turn("thr", "/review", &[], "u-1", &Value::Null)).unwrap();
        assert_eq!(r["method"], "review/start");
        assert_eq!(r["params"]["target"]["type"], "uncommittedChanges");
        let r: Value = serde_json::from_str(&first_turn(
            "thr",
            "/review focus on auth",
            &[],
            "u-1",
            &Value::Null,
        ))
        .unwrap();
        assert_eq!(r["params"]["target"]["instructions"], "focus on auth");
        let t: Value = serde_json::from_str(&first_turn(
            "thr",
            "/reviewer is here",
            &[],
            "u-1",
            &Value::Null,
        ))
        .unwrap();
        assert_eq!(t["method"], "turn/start");
        let done = r#"{"method":"item/completed","params":{"item":{"type":"exitedReviewMode","id":"r","review":"Looks good"}}}"#;
        assert!(
            parse_line(done).is_empty(),
            "审查结果已经作为普通消息发过一次"
        );
    }

    #[test]
    fn steering_needs_the_active_turn() {
        let v: Value = serde_json::from_str(&steer("thr", "t1", "also do x", &[], "u-2")).unwrap();
        assert_eq!(v["method"], "turn/steer");
        assert_eq!(v["params"]["expectedTurnId"], "t1");
        assert_eq!(v["params"]["input"][0]["text"], "also do x");
        let i: Value = serde_json::from_str(&interrupt("thr", "t1", "i-1")).unwrap();
        assert_eq!(i["method"], "turn/interrupt");
    }

    #[test]
    fn mcp_tool_comes_from_meta_with_the_fleet_wording_as_fallback() {
        let card = |extra: Value| {
            let mut p = json!({"mode":"form","requestedSchema":{"type":"object","properties":{}}});
            p.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let v = json!({"method":ELICITATION,"id":1,"params":p});
            let [EntryKind::Approval { request, .. }] = &parse_line(&v.to_string())[..] else {
                panic!("no card for {v}")
            };
            request.clone()
        };
        // New Codex: the tool is named in `_meta`, whatever the message says.
        let r = card(json!({"serverName":"blazar-fleet","message":"Run it?",
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"report"}}));
        assert_eq!(r["tool_name"], "mcp__blazar-fleet__report");
        assert_eq!(r["input"]["tool"], "report");
        assert_eq!(r["manual_only"], false);
        // Another server's tool is named too, but stays a manual decision.
        let r = card(json!({"serverName":"github","message":"Run it?",
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"create_issue"}}));
        assert_eq!(r["tool_name"], "mcp__github__create_issue");
        assert_eq!(r["manual_only"], true);
        // A server's own question is never taken for a tool call, even with the fleet wording.
        let r = card(json!({"serverName":"blazar-fleet",
            "message":"Allow the blazar-fleet MCP server to run tool \"report\"?",
            "_meta":{"codex_approval_kind":"elicitation","tool_name":"report"}}));
        assert_eq!(r["tool_name"], "MCP");
        assert_eq!(r["manual_only"], true);
        // Older Codex without `_meta`: the fleet's wording still names the tool.
        let r = card(json!({"serverName":"blazar-fleet",
            "message":"Allow the blazar-fleet MCP server to run tool \"report\"?"}));
        assert_eq!(r["tool_name"], "mcp__blazar-fleet__report");
        assert_eq!(r["manual_only"], false);
        // Names that could pass for a rule selector are refused.
        let r = card(json!({"serverName":"blazar-fleet","message":"x",
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"a b*"}}));
        assert_eq!(r["tool_name"], "MCP");
        assert_eq!(r["manual_only"], true);
    }

    #[test]
    fn a_dismissed_confirmation_is_cancelled_not_declined() {
        let raw = json!({"id":4,"method":ELICITATION,"params":{"mode":"form","serverName":"blazar-fleet",
            "message":"Run?","requestedSchema":{"type":"object","properties":{}},
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"report","persist":"session"}}})
        .to_string();
        let reply = |answer| -> Value {
            serde_json::from_str(&approval_reply(&raw, answer).unwrap()).unwrap()
        };
        let cancel = Answer {
            cancel: true,
            ..Answer::default()
        };
        assert_eq!(reply(cancel)["result"], json!({"action":"cancel"}));
        assert_eq!(
            reply(Answer::allow(false))["result"],
            json!({"action":"decline"})
        );
        // Allowing wins over a stray cancel flag.
        let allow = Answer {
            allow: true,
            cancel: true,
            ..Answer::default()
        };
        assert_eq!(reply(allow)["result"]["action"], "accept");
    }

    #[test]
    fn every_turn_start_carries_the_current_permission_mode() {
        let reported = json!({"type":"workspaceWrite","writableRoots":["/extra"],"networkAccess":true,
            "excludeTmpdirEnvVar":false,"excludeSlashTmp":false});
        let turn = |mode: Option<&str>, reported: Option<&Value>| -> Value {
            let line = turn_start("thr", "hi", &[], "u-2", &turn_policy(mode, reported));
            serde_json::from_str::<Value>(&line).unwrap()["params"].clone()
        };
        // Same kind as the thread reported: config-derived settings survive.
        let t = turn(Some("acceptEdits"), Some(&reported));
        assert_eq!(t["sandboxPolicy"], reported);
        assert_eq!(t["approvalPolicy"], "on-request");
        assert_eq!(t["threadId"], "thr");
        assert_eq!(t["input"][0]["text"], "hi");
        // Switched mid-thread: the new kind wins.
        let t = turn(Some("plan"), Some(&reported));
        assert_eq!(t["sandboxPolicy"], json!({"type":"readOnly"}));
        assert_eq!(t["approvalPolicy"], "on-request");
        let t = turn(Some("bypassPermissions"), Some(&reported));
        assert_eq!(t["sandboxPolicy"], json!({"type":"dangerFullAccess"}));
        assert_eq!(t["approvalPolicy"], "never");
        // Codex's own spellings are understood too.
        let t = turn(Some("danger-full-access"), None);
        assert_eq!(t["sandboxPolicy"]["type"], "dangerFullAccess");
        // No mode known (a run picked up after a restart): keep what the thread has.
        let ro = json!({"type":"readOnly","networkAccess":false});
        let t = turn(None, Some(&ro));
        assert_eq!(t["sandboxPolicy"], ro);
        assert_eq!(t["approvalPolicy"], "on-request");
        let t = turn(None, None);
        assert_eq!(t["sandboxPolicy"], json!({"type":"workspaceWrite"}));
        // The first turn carries it as well; /compact and /review take none.
        let policy = turn_policy(Some("plan"), None);
        let f: Value = serde_json::from_str(&first_turn("thr", "go", &[], "u-1", &policy)).unwrap();
        assert_eq!(f["params"]["sandboxPolicy"]["type"], "readOnly");
        let c: Value =
            serde_json::from_str(&first_turn("thr", "/compact", &[], "u-1", &policy)).unwrap();
        assert!(c["params"].get("sandboxPolicy").is_none());
        // The thread's reported policy is picked up from the start/resume answer.
        let started = json!({"id":THREAD_REQ,"result":{"thread":{"id":"thr"},"sandbox":reported}});
        assert_eq!(ids(&started.to_string()).sandbox, Some(reported));
    }

    #[test]
    fn only_the_main_threads_turn_is_tracked() {
        let started =
            ids(r#"{"method":"turn/started","params":{"threadId":"child","turn":{"id":"ct"}}}"#);
        assert_eq!(started.turn.as_deref(), Some("ct"));
        assert!(!started.main_turn(Some("main")));
        assert!(started.main_turn(None), "before the thread is known");
        let done =
            ids(r#"{"method":"turn/completed","params":{"threadId":"main","turn":{"id":"t"}}}"#);
        assert!(done.turn_ended && done.main_turn(Some("main")));
        // Older Codex names no thread: it can only be the main one.
        let old = ids(r#"{"method":"turn/completed","params":{"turn":{"id":"t"}}}"#);
        assert!(old.main_turn(Some("main")));
    }

    fn feed(state: &mut State, v: &Value) -> Vec<(EntryKind, Option<ToolId>)> {
        parse(state, &v.to_string())
    }

    #[test]
    fn sub_agents_nest_under_a_task_and_never_end_the_turn() {
        let mut st = State::default();
        feed(
            &mut st,
            &json!({"id":THREAD_REQ,"result":{"thread":{"id":"main"}}}),
        );
        // The main thread spawns a sub-agent.
        let spawn = json!({"type":"collabAgentToolCall","id":"call1","tool":"spawnAgent",
            "senderThreadId":"main","receiverThreadIds":[],
            "prompt":"Look into the flaky test\nmore detail","status":"inProgress"});
        let started = json!({"method":"item/started","params":{"threadId":"main","item":spawn}});
        assert!(feed(&mut st, &started).is_empty());
        let out = feed(
            &mut st,
            &json!({"method":"thread/started","params":{"thread":{"id":"kid","parentThreadId":"main"}}}),
        );
        let [(EntryKind::ToolUse { id, name, input }, None)] = &out[..] else {
            panic!("{out:?}")
        };
        assert_eq!((id.0.as_str(), name.as_str()), ("kid", SUB_AGENT_TOOL));
        assert_eq!(input["description"], "Look into the flaky test");
        assert_eq!(input["prompt"], "Look into the flaky test\nmore detail");
        // The spawn completing doesn't announce the child twice.
        let mut done = spawn.clone();
        done["receiverThreadIds"] = json!(["kid"]);
        done["status"] = json!("completed");
        let completed = json!({"method":"item/completed","params":{"threadId":"main","item":done}});
        assert!(feed(&mut st, &completed).is_empty());
        let kid = Some(ToolId("kid".into()));
        // Its work is nested under the Task.
        let out = feed(
            &mut st,
            &json!({"method":"item/started","params":{"threadId":"kid",
                "item":{"type":"commandExecution","id":"c9","command":"cargo test"}}}),
        );
        assert!(
            matches!(&out[..], [(EntryKind::ToolUse { name, .. }, p)] if name == "Shell" && *p == kid)
        );
        let out = feed(
            &mut st,
            &json!({"method":"item/completed","params":{"threadId":"kid",
                "item":{"type":"agentMessage","id":"m","text":"Found it"}}}),
        );
        assert!(matches!(&out[..], [(EntryKind::AssistantMessage { .. }, p)] if *p == kid));
        // Its prompt and token use don't touch the session's own.
        for line in [
            json!({"method":"item/completed","params":{"threadId":"kid","item":{"type":"userMessage","id":"u","content":[{"type":"text","text":"go"}]}}}),
            json!({"method":"thread/tokenUsage/updated","params":{"threadId":"kid","tokenUsage":{"last":{"inputTokens":5}}}}),
        ] {
            assert!(feed(&mut st, &line).is_empty(), "{line}");
        }
        // Its errors are notes under the Task, not the session's errors.
        let out = feed(
            &mut st,
            &json!({"method":"error","params":{"threadId":"kid","error":{"message":"boom"}}}),
        );
        assert!(matches!(&out[..], [(EntryKind::Notice { .. }, p)] if *p == kid));
        // Its approval is an ordinary card.
        let out = feed(
            &mut st,
            &json!({"id":3,"method":"item/commandExecution/requestApproval","params":{"threadId":"kid","command":"rm x"}}),
        );
        assert!(matches!(&out[..], [(EntryKind::Approval { .. }, None)]));
        // Its turn ending is the Task's result, not the end of the session's turn.
        let out = feed(
            &mut st,
            &json!({"method":"turn/completed","params":{"threadId":"kid","turn":{"id":"kt","status":"completed"}}}),
        );
        let [
            (
                EntryKind::ToolResult {
                    id,
                    ok: true,
                    content,
                    ..
                },
                None,
            ),
        ] = &out[..]
        else {
            panic!("{out:?}")
        };
        assert_eq!((id.0.as_str(), content.as_str()), ("kid", "Found it"));
        // The main thread's turn ends the turn, untagged.
        let out = feed(
            &mut st,
            &json!({"method":"turn/completed","params":{"threadId":"main","turn":{"id":"t","status":"completed"}}}),
        );
        assert!(matches!(
            &out[..],
            [(EntryKind::Finished(Outcome::Success { .. }), None)]
        ));
        // Older Codex without thread ids: everything is the main thread's.
        let out = feed(
            &mut st,
            &json!({"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}),
        );
        assert!(matches!(&out[..], [(EntryKind::Finished(_), None)]));
    }

    #[test]
    fn a_sub_agent_seen_first_by_its_events_still_gets_a_task() {
        let mut st = State::default();
        feed(
            &mut st,
            &json!({"id":THREAD_REQ,"result":{"thread":{"id":"main"}}}),
        );
        let out = feed(
            &mut st,
            &json!({"method":"item/completed","params":{"threadId":"kid",
                "item":{"type":"agentMessage","id":"m","text":"hi"}}}),
        );
        let kid = Some(ToolId("kid".into()));
        assert!(matches!(&out[..], [
            (EntryKind::ToolUse { id, .. }, None),
            (EntryKind::AssistantMessage { .. }, p),
        ] if id.0 == "kid" && *p == kid));
        // A grandchild nests under its parent's Task.
        let out = feed(
            &mut st,
            &json!({"method":"thread/started","params":{"thread":{"id":"gk","agentNickname":"Ada",
                "source":{"subAgent":{"thread_spawn":{"parent_thread_id":"kid","depth":2}}}}}}),
        );
        assert!(matches!(&out[..], [(EntryKind::ToolUse { input, .. }, p)]
            if input["description"] == "Ada" && *p == kid));
        // Before the main thread is known, nothing is taken for a sub-agent.
        let mut fresh = State::default();
        let out = feed(
            &mut fresh,
            &json!({"method":"turn/completed","params":{"threadId":"x","turn":{"id":"t","status":"completed"}}}),
        );
        assert!(matches!(&out[..], [(EntryKind::Finished(_), None)]));
    }
}
