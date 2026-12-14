use crate::action_gate::ActionGate;
use crate::components::status::StateOf;
use crate::components::toast::{toast, toast_error};
use crate::{api, app_state::use_app, realtime::use_bus};
use blazar_core_types::api::ServerEvent;
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::{Value, json};

pub fn decide_approval(
    gate: RwSignal<ActionGate>,
    id: String,
    allow: bool,
    answers: Option<Value>,
    done: impl Fn() + 'static,
) {
    if gate.try_write().is_some_and(|mut g| g.begin(&id)) {
        send_decision(gate, id, allow, answers, None, false, done);
    }
}

fn send_decision(
    gate: RwSignal<ActionGate>,
    id: String,
    allow: bool,
    answers: Option<Value>,
    saved_rule: Option<(String, &'static str)>,
    remember_session: bool,
    done: impl Fn() + 'static,
) {
    spawn_local(async move {
        let mut body =
            json!({ "allow": allow, "message": "", "remember_session": remember_session });
        if let Some(a) = answers {
            body["answers"] = a;
        }
        let result = api::send::<Value>("POST", &format!("/api/approvals/{id}"), &body).await;
        // Saving the rule and delivering this decision are independent. Keep undo
        // available even when the latter fails or its outcome is unknown.
        if let Some((rule, success)) = saved_rule {
            let message = if result.is_ok_and(|r| r["delivered"] == true) {
                success
            } else {
                "本次审批未确认送达，来源工作区已保存规则"
            };
            offer_rule_undo(rule, message);
        } else {
            match result {
                Ok(r) if r["delivered"] == true => {
                    toast(if allow { "已允许" } else { "已拒绝" })
                }
                Ok(r) => toast_error("没能送达", r["reason"].as_str().unwrap_or_default()),
                Err(e) => toast_error("没能送达", &e),
            }
        }
        let _ = gate.try_update(|g| {
            g.complete(&id, false);
        });
        done();
    });
}

/// What "allow always" means for a Codex MCP tool confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpScope {
    /// Not a Codex MCP confirmation: the usual rule flow applies.
    Rule,
    /// Nothing to remember (the user backed out, or Codex can't remember it).
    Cancel,
    /// Codex remembers this tool for the rest of its session.
    Session,
    /// Save an approval rule, the usual "always allow".
    Always,
}

/// Codex can remember an MCP tool for its session. Asks how far to allow it:
/// for this session (Codex's own grant) or always (a Blazar rule, where rules
/// may answer it).
pub async fn mcp_scope(request: &Value, zh: bool) -> McpScope {
    let manual = request["manual_only"] == true;
    if request["codex_mcp_session"] != true {
        if !manual {
            return McpScope::Rule;
        }
        toast(if zh {
            "此请求需要逐次确认，请选择允许或拒绝"
        } else {
            "This request has to be confirmed each time; choose Allow or Deny"
        });
        return McpScope::Cancel;
    }
    let input = &request["input"];
    let server = input["server"].as_str().unwrap_or_default();
    let tool = input["tool"].as_str().unwrap_or_default();
    use crate::components::dialog::{Choice, ask};
    let (title, body, choices) = if zh {
        (
            "授权范围",
            format!("允许 Codex 使用 {server} 的 {tool} 工具：只在当前会话内记住，还是总是允许？"),
            ["取消", "在本会话允许", "总是允许"],
        )
    } else {
        (
            "Allow scope",
            format!(
                "Allow Codex to use {server}'s {tool} tool: remember it for this Codex session only, or always?"
            ),
            ["Cancel", "Allow for this session", "Always allow"],
        )
    };
    let n = if manual { 2 } else { 3 };
    match ask(
        title,
        &body,
        choices[..n].iter().map(|c| Choice::plain(*c)).collect(),
    )
    .await
    {
        Some(1) => McpScope::Session,
        Some(2) => McpScope::Always,
        _ => McpScope::Cancel,
    }
}

/// Only a plain Bash request can match the Hub's word-for-word command rule.
/// Never repeat the user's command or paths in labels, dialogs or toasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RuleHint {
    Exact,
    Prefix,
    Other,
}

impl RuleHint {
    pub(super) fn for_request(request: &Value) -> Self {
        if request["tool_name"] != "Bash"
            || request["manual_only"] == true
            || request["codex_mcp_session"] == true
            || crate::chat_model::always_unmatchable(request)
        {
            return Self::Other;
        }
        let (_, pattern) = crate::chat_model::always_rule(request);
        if pattern.is_empty() {
            Self::Other
        } else if pattern
            .strip_prefix('=')
            .is_some_and(|s| request["input"]["command"] == s)
        {
            Self::Exact
        } else {
            Self::Prefix
        }
    }

    pub(super) fn action(self) -> &'static str {
        match self {
            Self::Exact => "记住这条命令…",
            Self::Prefix => "记住命令前缀…",
            Self::Other => "授权选项…",
        }
    }

    pub(super) fn note(self) -> Option<&'static str> {
        match self {
            Self::Exact => Some("仅此命令 · 脚本或参数变化仍需批准"),
            Self::Prefix => Some("按命令前缀匹配 · 后续参数可以不同"),
            Self::Other => None,
        }
    }
}

pub fn allow_always(
    gate: RwSignal<ActionGate>,
    id: String,
    request: Value,
    workspace: String,
    done: impl Fn() + 'static,
) {
    if !gate.try_write().is_some_and(|mut g| g.begin(&id)) {
        return;
    }
    spawn_local(async move {
        let scope = mcp_scope(&request, true).await;
        if scope == McpScope::Session {
            send_decision(gate, id, true, None, None, true, done);
            return;
        }
        if scope == McpScope::Cancel {
            gate.try_update(|g| g.complete(&id, false));
            return;
        }
        // An empty workspace_id would create a global rule on the Hub.
        if workspace.trim().is_empty() {
            gate.try_update(|g| g.complete(&id, false));
            toast("找不到来源工作区，无法保存授权规则");
            return;
        }
        if crate::chat_model::always_unmatchable(&request) {
            crate::components::dialog::ask(
                "这条命令没法设成总是允许",
                crate::chat_model::ALWAYS_UNMATCHABLE_ZH,
                vec![crate::components::dialog::Choice::plain("知道了")],
            )
            .await;
            gate.try_update(|g| g.complete(&id, false));
            return;
        }
        let (tool, pattern) = crate::chat_model::always_rule(&request);
        let (title, body, confirm, success) = match RuleHint::for_request(&request) {
            RuleHint::Exact => (
                "记住这条命令？",
                "仅在来源工作区自动批准逐字相同的 Bash 命令。脚本或参数变化仍需批准。\n\n从下次请求起生效，可在「设置 → 自动批准」中关闭或删除。".to_owned(),
                "记住这条命令",
                "已允许，仅在来源工作区记住这条命令",
            ),
            RuleHint::Prefix => (
                "记住命令前缀？",
                format!(
                    "仅在来源工作区自动批准以这条命令的前 {} 个词开头的普通 Bash 命令。后续参数可以不同，组合命令仍需批准。\n\n从下次请求起生效，可在「设置 → 自动批准」中关闭或删除。",
                    pattern.split_whitespace().count()
                ),
                "记住命令前缀",
                "已允许，仅在来源工作区记住命令前缀",
            ),
            RuleHint::Other => (
                "在来源工作区保存授权规则？",
                if pattern.is_empty() {
                    crate::chat_model::always_scope_zh(&tool, "")
                } else {
                    format!(
                        "仅在来源工作区保存 {tool} 的命令前缀规则，前缀为所示命令的前 {} 个词。可在「设置 → 自动批准」中关闭或删除。",
                        pattern.split_whitespace().count()
                    )
                },
                "总是允许",
                "已允许，规则仅在来源工作区生效",
            ),
        };
        // A Codex MCP tool already picked "always" in the scope dialog.
        let ok = if scope == McpScope::Always {
            Some(1)
        } else {
            crate::components::dialog::ask(
                title,
                &body,
                vec![
                    crate::components::dialog::Choice::plain("取消"),
                    crate::components::dialog::Choice::plain(confirm),
                ],
            )
            .await
        };
        if ok != Some(1) {
            gate.try_update(|g| g.complete(&id, false));
            return;
        }
        match api::send::<Value>(
            "POST",
            "/api/approval-rules",
            &json!({ "tool": tool, "pattern": pattern, "workspace_id": workspace }),
        )
        .await
        {
            Ok(r) => {
                let Some(rule) = r["id"].as_str().filter(|r| !r.is_empty()) else {
                    gate.try_update(|g| g.complete(&id, false));
                    toast("未确认规则是否保存，请检查「设置 → 自动批准」");
                    return;
                };
                send_decision(
                    gate,
                    id,
                    true,
                    None,
                    Some((rule.to_owned(), success)),
                    false,
                    done,
                );
            }
            Err(e) => {
                gate.try_update(|g| g.complete(&id, false));
                toast_error("没能加上这条规则", &e);
            }
        }
    });
}

/// Undo only removes the rule. It cannot undo an already delivered decision.
fn offer_rule_undo(rule: String, message: &'static str) {
    crate::components::toast::offer(message, "撤销", 8000, move || {
        let rule = rule.clone();
        spawn_local(async move {
            let path = format!("/api/approval-rules/{}", api::enc(&rule));
            match api::send::<Value>("DELETE", &path, &json!({})).await {
                Ok(_) => toast("已撤销这条授权规则"),
                Err(e) => toast_error("没能撤回", &e),
            }
        });
    });
}

pub fn approval_key_hint(i: usize) -> String {
    (i + 1).to_string()
}

pub use crate::components::rows::list_keys_apply;

pub fn approval_summary(request: &Value, root: &str) -> (String, String) {
    let tool = crate::chat_model::tool_name(request["tool_name"].as_str().unwrap_or(""));
    if tool == "AskUserQuestion" {
        let q = request["input"]["questions"][0]["question"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        return ("提问".into(), q);
    }
    let label = if crate::chat_model::SHELL_TOOLS.contains(&tool.as_str()) {
        "Bash".to_owned()
    } else if tool.is_empty() {
        "工具".to_owned()
    } else if crate::chat_model::is_fleet(request["tool_name"].as_str().unwrap_or("")) {
        fleet_label(&tool, &request["input"])
    } else {
        tool
    };
    (label, crate::chat_model::approval_what(request, root))
}

/// Outside a conversation a fleet call reads in Chinese and names where the work goes,
/// e.g. 「派活 → nebula-web」; the English tool words stay inside the chat.
fn fleet_label(tool: &str, input: &Value) -> String {
    let verb = match tool {
        "send_prompt" => "派活",
        "copy_files" => "拷文件",
        "job_spawn" => "起后台任务",
        "create_workspace" => return "建工作区".to_owned(),
        "job_kill" => return "结束后台任务".to_owned(),
        _ => return "调度".to_owned(),
    };
    let id = crate::chat_model::fleet_target(tool, input).unwrap_or_default();
    let name = use_context::<crate::app_state::AppData>()
        .and_then(|app| app.workspace(&id))
        .map(|w| w.name);
    match name {
        Some(n) => format!("{verb} → {n}"),
        None => verb.to_owned(),
    }
}

pub fn approval_line(request: &Value) -> String {
    let tool = crate::chat_model::tool_name(request["tool_name"].as_str().unwrap_or(""));
    let input = &request["input"];
    let field = |k: &str| {
        input[k]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| v.lines().next().unwrap_or_default().to_owned())
    };
    if crate::chat_model::SHELL_TOOLS.contains(&tool.as_str()) {
        return match (field("description"), field("command")) {
            (Some(d), _) => d,
            (None, Some(c)) => format!("运行 {}", c.chars().take(60).collect::<String>()),
            (None, None) => "运行一条命令".to_owned(),
        };
    }
    let file = field("file_path")
        .or_else(|| field("notebook_path"))
        .or_else(|| field("path"));
    let base = |f: String| f.rsplit('/').next().unwrap_or(&f).to_owned();
    match tool.as_str() {
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            file.map_or_else(|| "改一个文件".to_owned(), |f| format!("改 {}", base(f)))
        }
        "Read" => file.map_or_else(|| "读一个文件".to_owned(), |f| format!("读 {}", base(f))),
        "WebFetch" | "WebSearch" => "访问网页".to_owned(),
        _ => {
            let (label, what) = approval_summary(request, "");
            if what.is_empty() {
                label
            } else {
                format!("{label} {what}")
            }
        }
    }
}

pub fn s(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}
pub fn arr(v: &Value, key: &str) -> Vec<Value> {
    v[key].as_array().cloned().unwrap_or_default()
}
pub fn nonempty(s: String) -> Value {
    if s.is_empty() {
        Value::Null
    } else {
        Value::String(s)
    }
}
pub fn assignee(v: &Value) -> String {
    if !s(v, "agent_profile").is_empty() {
        format!("p:{}", s(v, "agent_profile"))
    } else if !s(v, "runtime").is_empty() {
        format!("r:{}", s(v, "runtime"))
    } else {
        String::new()
    }
}
pub fn assignee_patch(who: &str) -> Value {
    json!({"agent_profile": who.strip_prefix("p:"), "runtime": who.strip_prefix("r:")})
}
pub fn who(v: &Value) -> String {
    if s(v, "agent_name").is_empty() {
        s(v, "runtime")
    } else {
        format!("{} {}", s(v, "agent_avatar"), s(v, "agent_name"))
            .trim()
            .to_owned()
    }
}
pub fn meta(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}
pub fn thread_link(ws: &str, thread: &str) -> String {
    format!("/w/{}?thread={}", api::enc(ws), api::enc(thread))
}
pub fn badge(v: &str) -> AnyView {
    view! { <StateOf state=v.to_owned() /> }.into_any()
}
pub fn work_revision(topic: &'static str) -> RwSignal<u32> {
    let rev = RwSignal::new(0u32);
    let bus = use_bus();
    let id = bus.subscribe(move |e| {
        if matches!(
            (topic, e),
            ("inbox", ServerEvent::InboxChanged)
                | ("tasks", ServerEvent::TasksChanged)
                | ("autopilots", ServerEvent::AutopilotsChanged)
                | ("jobs", ServerEvent::JobsChanged)
        ) {
            rev.try_update(|n| *n = n.wrapping_add(1));
        }
    });
    on_cleanup(move || bus.unsubscribe(id));
    Effect::new(move |_| {
        bus.resyncs.track();
        rev.update(|n| *n = n.wrapping_add(1));
    });
    rev
}
pub fn refresh(rev: RwSignal<u32>) {
    rev.try_update(|n| *n = n.wrapping_add(1));
}
pub fn text_field(label: &'static str, value: RwSignal<String>, rows: u32) -> AnyView {
    if rows > 0 {
        view! {
            <label class="work-field">
                <span>{label}</span>
                <textarea
                    class="input"
                    rows=rows
                    prop:value=move || value.get()
                    on:input=move |e| value.set(event_target_value(&e))
                ></textarea>
            </label>
        }
        .into_any()
    } else {
        view! {
            <label class="work-field">
                <span>{label}</span>
                <input
                    class="input"
                    prop:value=move || value.get()
                    on:input=move |e| value.set(event_target_value(&e))
                />
            </label>
        }
        .into_any()
    }
}
pub fn select_field(
    label: &'static str,
    value: RwSignal<String>,
    options: &[(&str, &str)],
) -> AnyView {
    let options = options
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect::<Vec<_>>();
    let guarded = options.iter().any(|(k, _)| k == "bypassPermissions");
    view! {
        <label class="work-field">
            <span>{label}</span>
            <select
                class="input"
                data-ui-guard=guarded.then_some("")
                prop:value=move || value.get()
                on:change=move |e| value.set(event_target_value(&e))
            >
                {options
                    .into_iter()
                    .map(|(k, v)| {
                        let selected = k.clone();
                        view! {
                            <option value=k selected=move || value.get() == selected>
                                {v}
                            </option>
                        }
                    })
                    .collect_view()}
            </select>
        </label>
    }
    .into_any()
}
pub fn filter_select(
    label: &'static str,
    value: RwSignal<String>,
    options: &[(&str, &str)],
) -> AnyView {
    let options = options
        .iter()
        .map(|(k, v)| (k.to_string(), format!("{label}：{v}")))
        .collect::<Vec<_>>();
    view! {
        <select
            class="filter"
            aria-label=label
            prop:value=move || value.get()
            on:change=move |e| value.set(event_target_value(&e))
        >
            {options
                .into_iter()
                .map(|(k, v)| {
                    let selected = k.clone();
                    view! {
                        <option value=k selected=move || value.get() == selected>
                            {v}
                        </option>
                    }
                })
                .collect_view()}
        </select>
    }
    .into_any()
}
#[component]
pub fn WorkspaceField(
    value: RwSignal<String>,
    #[prop(default = false)] locked: bool,
) -> impl IntoView {
    let app = use_app();
    view! {
        <label class="work-field">
            <span>"工作区"</span>
            <select
                class="input"
                disabled=locked
                prop:value=move || value.get()
                on:change=move |e| value.set(event_target_value(&e))
            >
                <option value="" selected=move || value.get().is_empty()>
                    "未选择"
                </option>
                {move || {
                    app.in_tree_order()
                        .into_iter()
                        .map(|(depth, w)| {
                            let selected = w.id.clone();
                            let label = crate::app_state::indented_label(depth, &w);
                            view! {
                                <option value=w.id selected=move || value.get() == selected>
                                    {label}
                                </option>
                            }
                        })
                        .collect_view()
                }}
            </select>
            {locked
                .then(|| {
                    view! { <small class="muted">"已开始的任务不能更换工作区"</small> }
                })}
        </label>
    }
}
#[component]
pub fn AssigneeField(value: RwSignal<String>) -> impl IntoView {
    let opts = LocalResource::new(|| async {
        let (profiles, runtimes) = futures::join!(
            api::get::<Vec<Value>>("/api/agent-profiles"),
            api::get::<api::Runtimes>("/api/runtimes")
        );
        (profiles, runtimes)
    });
    view! {
        <label class="work-field">
            <span>"指派给"</span>
            <select
                class="input"
                prop:value=move || value.get()
                on:change=move |e| value.set(event_target_value(&e))
            >
                <option value="" selected=move || value.get().is_empty()>
                    "未指派"
                </option>
                {move || {
                    opts.get()
                        .map(|o| {
                            let mut choices = Vec::<(String, String)>::new();
                            if let Ok(p) = &o.0 {
                                for a in p {
                                    choices
                                        .push((
                                            format!("p:{}", s(a, "id")),
                                            format!("{} {}", s(a, "avatar"), s(a, "name")),
                                        ));
                                }
                            }
                            if let Ok(r) = &o.1 {
                                for a in &r.runtimes {
                                    if a.installed {
                                        choices.push((format!("r:{}", a.id), a.label.clone()));
                                    }
                                }
                            }
                            let current = value.get_untracked();
                            if !current.is_empty() && !choices.iter().any(|(k, _)| k == &current) {
                                choices
                                    .push((
                                        current.clone(),
                                        format!("{current}（当前指派）"),
                                    ));
                            }
                            choices
                                .into_iter()
                                .map(|(k, v)| {
                                    let selected = k.clone();
                                    view! {
                                        <option value=k selected=move || value.get() == selected>
                                            {v}
                                        </option>
                                    }
                                })
                                .collect_view()
                        })
                }}
            </select>
            {move || {
                opts.get()
                    .and_then(|o| {
                        o.0
                            .as_ref()
                            .err()
                            .or_else(|| o.1.as_ref().err())
                            .map(|e| {
                                let (text, detail) = crate::vocab::lead(
                                    "指派列表加载失败",
                                    e.explained(),
                                );
                                view! {
                                    <small class="bad" title=detail>
                                        {text}
                                    </small>
                                }
                            })
                    })
            }}
        </label>
    }
}
pub async fn copy(text: String) {
    match wasm_bindgen_futures::JsFuture::from(window().navigator().clipboard().write_text(&text))
        .await
    {
        Ok(_) => crate::components::toast::toast("已复制"),
        Err(_) => crate::components::toast::toast("复制失败，请手动选中复制"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_repeatable_plain_bash_rules_offer_command_matching() {
        let mut r = json!({"tool_name":"Bash","input":{"command":"cargo test -q"}});
        assert_eq!(RuleHint::for_request(&r), RuleHint::Prefix);
        r["input"]["command"] = json!("cargo test && cargo check");
        let exact = RuleHint::for_request(&r);
        assert_eq!(exact, RuleHint::Exact);
        assert_eq!(exact.note(), Some("仅此命令 · 脚本或参数变化仍需批准"));
        for flag in ["manual_only", "codex_mcp_session"] {
            r[flag] = json!(true);
            assert_eq!(RuleHint::for_request(&r), RuleHint::Other);
            r[flag] = json!(false);
        }
        r["tool_name"] = json!("mcp__blazar__Bash");
        assert_eq!(RuleHint::for_request(&r), RuleHint::Other);
        r["tool_name"] = json!("Bash");
        r["input"]["command"] = json!("a|b\r");
        assert_eq!(RuleHint::for_request(&r), RuleHint::Other);
    }

    #[test]
    fn approvals_read_as_one_short_line() {
        let req = |tool: &str, input: Value| json!({ "tool_name": tool, "input": input });
        assert_eq!(
            approval_line(&req(
                "Bash",
                json!({ "command": "python train.py --config a.yaml", "description": "跑一轮训练" })
            )),
            "跑一轮训练"
        );
        assert_eq!(
            approval_line(&req(
                "Bash",
                json!({ "command": "python train.py --config a.yaml" })
            )),
            "运行 python train.py --config a.yaml"
        );
        assert_eq!(
            approval_line(&req("Edit", json!({ "file_path": "/srv/app/src/main.rs" }))),
            "改 main.rs"
        );
        assert_eq!(
            approval_line(&req("WebFetch", json!({ "url": "https://x.invalid" }))),
            "访问网页"
        );
        assert_eq!(approval_line(&req("Read", json!({}))), "读一个文件");
    }
}
