use std::sync::Arc;

use async_trait::async_trait;
use blazar_core_types::{EntryKind, NormalizedEntry, Outcome, ProviderSessionId, RuntimeKind};
use blazar_transport::detached::RunMode;
use blazar_transport::{ExecSpec, NodeTransport};
use chrono::Utc;
use futures::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::spec::{AgentSpec, OutputFormat};
use crate::{AgentRuntime, RuntimeError, SessionHandle, SessionSpec};

pub struct CliRuntime {
    transport: Arc<dyn NodeTransport>,
    spec: &'static AgentSpec,
    program: String,
    droid: std::sync::Mutex<crate::droid::Turn>,
    acp: std::sync::Mutex<crate::acp::State>,
    codex: std::sync::Mutex<crate::codex_app::State>,
}

pub(crate) fn briefing_of(session: &SessionSpec) -> String {
    [
        session
            .instructions
            .clone()
            .filter(|s| !s.trim().is_empty()),
        session
            .remote_hands
            .as_ref()
            .map(crate::RemoteHands::briefing),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n")
}

pub use blazar_core_types::effort::EFFORTS;

fn toml_string(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

pub(crate) fn env_reference(value: &str) -> Option<&str> {
    value
        .strip_prefix("${")
        .and_then(|value| value.strip_suffix('}'))
        .filter(|name| blazar_transport::validate_env_key(name).is_ok())
}

fn toml_map(values: impl IntoIterator<Item = (String, String)>) -> String {
    format!(
        "{{{}}}",
        values
            .into_iter()
            .map(|(key, value)| format!("{}={}", toml_string(&key), toml_string(&value)))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn codex_mcp_args(server: &crate::McpServerSpec, extra: &mut Vec<String>) {
    let prefix = format!("mcp_servers.{}", server.name);
    let mut field = |name: &str, value: String| {
        extra.push("-c".into());
        extra.push(format!("{prefix}.{name}={value}"));
    };
    if server.own {
        field("default_tools_approval_mode", toml_string("approve"));
    }
    if server.http {
        field("url", toml_string(&server.url));
        let (indirect, literal): (Vec<_>, Vec<_>) = server
            .headers
            .iter()
            .partition(|(_, value)| env_reference(value).is_some());
        if !literal.is_empty() {
            field(
                "http_headers",
                toml_map(
                    literal
                        .into_iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                ),
            );
        }
        if !indirect.is_empty() {
            field(
                "env_http_headers",
                toml_map(indirect.into_iter().filter_map(|(key, value)| {
                    env_reference(value).map(|name| (key.clone(), name.to_owned()))
                })),
            );
        }
        return;
    }
    let stdio = stdio_launch(server);
    field("command", toml_string(&stdio.command));
    field("args", serde_json::json!(stdio.args).to_string());
    if !stdio.forwarded.is_empty() {
        field("env_vars", serde_json::json!(stdio.forwarded).to_string());
    }
    if !stdio.env.is_empty() {
        field("env", toml_map(stdio.env));
    }
}

/// Which remote-hands tools run without asking, by permission mode: reading
/// always; editing from workspace-write up; everything (Bash included) only in
/// full access. Anything else is asked on a card, like Codex's own tools.
fn remote_tool_approvals(mode: Option<&str>) -> Vec<(String, &'static str)> {
    let sandbox = mode.and_then(crate::permission::codex_sandbox);
    if sandbox == Some("danger-full-access") {
        return vec![("default_tools_approval_mode".into(), "approve")];
    }
    let mut tools = vec!["Read", "Glob", "Grep"];
    if sandbox == Some("workspace-write") {
        tools.extend(["Edit", "Write"]);
    }
    tools
        .into_iter()
        .map(|t| (format!("tools.{t}.approval_mode"), "approve"))
        .collect()
}

pub(crate) struct StdioLaunch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub forwarded: std::collections::BTreeSet<String>,
}

pub(crate) fn stdio_launch(server: &crate::McpServerSpec) -> StdioLaunch {
    let mut forwarded = std::collections::BTreeSet::new();
    let mut script = String::new();
    let mut env = Vec::new();
    for (key, value) in &server.env {
        if let Some(source) = env_reference(value) {
            forwarded.insert(source.to_owned());
            let key = format!("'{}'", key.replace('\'', "'\\''"));
            script.push_str(&format!(
                "export -- {key}=\"${{{source}?MCP environment variable missing}}\" || exit 1\n"
            ));
        } else {
            env.push((key.clone(), value.clone()));
        }
    }
    if forwarded.is_empty() {
        return StdioLaunch {
            command: server.command.clone(),
            args: server.args.clone(),
            env,
            forwarded,
        };
    }
    script.push_str("exec -- \"$@\"");
    let mut args = vec![
        "--noprofile".to_owned(),
        "--norc".to_owned(),
        "-c".to_owned(),
        script,
        "blazar-mcp".to_owned(),
        server.command.clone(),
    ];
    args.extend(server.args.iter().cloned());
    StdioLaunch {
        command: "bash".to_owned(),
        args,
        env,
        forwarded,
    }
}

impl CliRuntime {
    pub fn new(transport: Arc<dyn NodeTransport>, spec: &'static AgentSpec) -> Self {
        Self {
            transport,
            spec,
            program: spec.program.to_owned(),
            droid: std::sync::Mutex::default(),
            acp: std::sync::Mutex::default(),
            codex: std::sync::Mutex::default(),
        }
    }

    #[must_use]
    pub fn by_id(transport: Arc<dyn NodeTransport>, id: &str) -> Option<Self> {
        crate::spec::find(id).map(|s| Self::new(transport, s))
    }

    #[must_use]
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    #[must_use]
    pub fn spec(&self) -> &'static AgentSpec {
        self.spec
    }

    fn program_exec(&self) -> ExecSpec {
        if self.program.ends_with(".js") {
            ExecSpec::new("node").arg(&self.program)
        } else {
            ExecSpec::new(&self.program)
        }
    }

    fn exec_spec(&self, session: &SessionSpec, resume: Option<&ProviderSessionId>) -> ExecSpec {
        let cwd = session.cwd.display().to_string();
        let extra = self.extra_args(session);

        let briefing = briefing_of(session);
        let prompt = if !briefing.is_empty()
            && !matches!(self.spec.id, "claude" | "codex" | "grok" | "droid")
        {
            format!("{briefing}\n\n{}", session.prompt)
        } else {
            session.prompt.clone()
        };
        let args = self.spec.build_args(
            &prompt,
            resume.map(|r| r.0.as_str()),
            session.model.as_deref(),
            Some(&cwd),
            &extra,
        );

        let mut e = self.program_exec().args(args).cwd(&session.cwd);
        for (k, v) in &session.env {
            e = e.env(k, v);
        }
        for (k, p) in &session.env_files {
            e = e.env_file(k, p);
        }
        for k in &session.env_unset {
            e = e.env_unset(k);
        }
        e
    }

    fn extra_args(&self, session: &SessionSpec) -> Vec<String> {
        let mut extra: Vec<String> = Vec::new();
        if let Some(mode) = &session.permission_mode {
            match self.spec.id {
                "claude" => {
                    if let Some(mode) = crate::permission::claude_mode(mode) {
                        extra.push("--permission-mode".into());
                        extra.push(mode.into());
                    }
                }
                "grok" => {
                    extra.push("--permission-mode".into());
                    extra.push(mode.clone());
                }
                // With remote hands too: the user's mode is passed on as is
                // (it used to be forced to read-only, which also made Codex
                // ask for every remote tool). Local shells stay disabled.
                "codex" => {
                    if let Some(sandbox) = crate::permission::codex_sandbox(mode) {
                        extra.push("-s".into());
                        extra.push(sandbox.into());
                    }
                }
                "droid" => extra.extend(droid_autonomy(mode).iter().map(|a| (*a).to_owned())),
                _ => {}
            }
        }
        let mut allowed = session.allowed_tools.clone();
        let briefing = briefing_of(session);
        if let Some(h) = &session.remote_hands {
            match self.spec.id {
                "claude" => {
                    extra.push("--tools".into());

                    extra.push(if session.add_dirs.is_empty() {
                        "Task,TodoWrite,WebFetch,WebSearch".into()
                    } else {
                        "Task,TodoWrite,WebFetch,WebSearch,Skill".into()
                    });

                    let mut servers = serde_json::Map::new();
                    servers.insert(
                        crate::REMOTE_HANDS_SERVER.into(),
                        serde_json::json!({ "command": h.command, "args": h.args }),
                    );
                    for m in &session.mcp_servers {
                        servers
                            .entry(m.name.clone())
                            .or_insert_with(|| m.claude_json());
                    }
                    extra.push("--mcp-config".into());
                    extra.push(serde_json::json!({ "mcpServers": servers }).to_string());

                    extra.push("--strict-mcp-config".into());
                    if !briefing.is_empty() {
                        extra.push("--append-system-prompt".into());
                        extra.push(briefing.clone());
                    }

                    let t = |n: &str| format!("mcp__{}__{n}", crate::REMOTE_HANDS_SERVER);
                    allowed.extend(["Read", "Glob", "Grep"].map(t));
                    match session
                        .permission_mode
                        .as_deref()
                        .and_then(crate::permission::claude_mode)
                    {
                        Some("acceptEdits") => allowed.extend(["Edit", "Write"].map(t)),
                        Some("bypassPermissions") => {
                            allowed.extend(["Edit", "Write", "Bash"].map(t));
                        }
                        _ => {}
                    }
                }
                "codex" => {
                    for f in ["shell_tool", "unified_exec"] {
                        extra.push("--disable".into());
                        extra.push(f.into());
                    }
                    let toml_str = |s: &str| serde_json::Value::String(s.to_owned()).to_string();
                    let srv = crate::REMOTE_HANDS_SERVER;
                    extra.push("-c".into());
                    extra.push(format!(
                        "mcp_servers.{srv}.command={}",
                        toml_str(&h.command)
                    ));
                    extra.push("-c".into());
                    extra.push(format!(
                        "mcp_servers.{srv}.args=[{}]",
                        h.args
                            .iter()
                            .map(|a| toml_str(a))
                            .collect::<Vec<_>>()
                            .join(",")
                    ));

                    for (scope, mode) in remote_tool_approvals(session.permission_mode.as_deref()) {
                        extra.push("-c".into());
                        extra.push(format!("mcp_servers.{srv}.{scope}=\"{mode}\""));
                    }
                    // Only an explicit plan closes the remote tools: a Codex
                    // thread reports `readOnly` for its local placeholder, and
                    // that value flows back in when the thread is resumed.
                    let remote_read_only = session.permission_mode.as_deref() == Some("plan");
                    if remote_read_only {
                        extra.push("-c".into());
                        extra.push(format!(
                            "mcp_servers.{srv}.disabled_tools=[\"Bash\",\"Write\",\"Edit\"]"
                        ));
                    }
                    let briefing = [briefing.as_str(), &h.codex_sandbox_note(!remote_read_only)]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    extra.push("-c".into());
                    extra.push(format!("developer_instructions={}", toml_str(&briefing)));
                }
                _ => {}
            }
        } else if !briefing.is_empty() {
            match self.spec.id {
                "claude" => {
                    extra.push("--append-system-prompt".into());
                    extra.push(briefing.clone());
                }
                "codex" => {
                    extra.push("-c".into());
                    extra.push(format!(
                        "developer_instructions={}",
                        serde_json::Value::String(briefing.clone())
                    ));
                }
                "grok" => {
                    extra.push("--rules".into());
                    extra.push(briefing.clone());
                }
                "droid" => {
                    extra.push("--append-system-prompt".into());
                    extra.push(briefing.clone());
                }
                _ => {}
            }
        }
        if let Some(e) = session.effort.as_deref().filter(|e| EFFORTS.contains(e)) {
            match self.spec.id {
                "claude" | "grok" => {
                    extra.push("--effort".into());
                    extra.push(e.to_owned());
                }
                "codex" => {
                    extra.push("-c".into());
                    extra.push(format!("model_reasoning_effort=\"{e}\""));
                }
                "droid" => {
                    extra.push("--reasoning-effort".into());
                    extra.push(e.to_owned());
                }
                _ => {}
            }
        }

        if !session.mcp_servers.is_empty() {
            match self.spec.id {
                "claude" if session.remote_hands.is_none() => {
                    let servers: serde_json::Map<String, serde_json::Value> = session
                        .mcp_servers
                        .iter()
                        .map(|m| (m.name.clone(), m.claude_json()))
                        .collect();

                    extra.push("--mcp-config".into());
                    extra.push(serde_json::json!({ "mcpServers": servers }).to_string());
                }
                "codex" => {
                    for m in &session.mcp_servers {
                        if session.remote_hands.is_some() && m.name == crate::REMOTE_HANDS_SERVER {
                            continue;
                        }
                        codex_mcp_args(m, &mut extra);
                    }
                }
                _ => {}
            }
        }
        if self.spec.id == "claude" {
            for d in &session.add_dirs {
                extra.push("--add-dir".into());
                extra.push(d.clone());
            }
        }
        if self.spec.id == "codex" && session.remote_hands.is_none() && !session.add_dirs.is_empty()
        {
            let roots = session
                .add_dirs
                .iter()
                .map(|d| toml_string(d))
                .collect::<Vec<_>>()
                .join(",");
            extra.push("-c".into());
            extra.push(format!("sandbox_workspace_write.writable_roots=[{roots}]"));
        }
        if self.spec.id == "claude" {
            extra.push("--thinking-display".into());
            extra.push("summarized".into());
        }

        if self.spec.id == "claude"
            && let Some(at) = session.resume_at.as_deref().filter(|u| valid_uuid(u))
        {
            extra.push("--resume-session-at".into());
            extra.push(at.to_owned());
        }
        if self.spec.id == "claude"
            && let Some(settings) = flag_settings(session)
        {
            extra.push("--settings".into());
            extra.push(settings.to_string());
        }
        if self.spec.id == "claude" {
            if !allowed.is_empty() {
                extra.push("--allowedTools".into());
                extra.extend(allowed);
            }
            if !session.disallowed_tools.is_empty() {
                extra.push("--disallowedTools".into());
                extra.extend(session.disallowed_tools.iter().cloned());
            }
        }

        extra.extend(session.extra_args.iter().cloned());
        extra
    }

    #[must_use]
    pub fn interactive(&self) -> bool {
        self.spec.interactive || self.app_server() || self.acp()
    }

    #[must_use]
    pub fn app_server(&self) -> bool {
        self.spec.id == "codex"
    }

    #[must_use]
    pub fn acp(&self) -> bool {
        self.spec.output == OutputFormat::Acp
    }

    fn acp_plan(&self, session: &SessionSpec, resume: Option<&ProviderSessionId>) -> DetachedPlan {
        let mut spec = self
            .program_exec()
            .args(self.spec.headless_args.iter().map(|a| (*a).to_owned()))
            .cwd(&session.cwd);
        for (k, v) in &session.env {
            spec = spec.env(k, v);
        }
        for (k, p) in &session.env_files {
            spec = spec.env_file(k, p);
        }
        for k in &session.env_unset {
            spec = spec.env_unset(k);
        }
        DetachedPlan {
            spec,
            mode: RunMode::Relay,
            first_input: Some(crate::acp::first_input(
                session,
                resume.map(|r| r.0.as_str()),
            )),
        }
    }

    pub fn recover(&self, line: &str) {
        if self.acp() {
            let mut state = self
                .acp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = crate::acp::parse_line(&mut state, line);
        } else if self.app_server() {
            let mut state = self
                .codex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = crate::codex_app::parse(&mut state, line);
        }
    }

    fn app_server_plan(
        &self,
        session: &SessionSpec,
        resume: Option<&ProviderSessionId>,
    ) -> DetachedPlan {
        let (args, sandbox) = crate::codex_app::launch_args(&self.extra_args(session));
        let mut spec = self.program_exec().args(args).cwd(&session.cwd);
        for (k, v) in &session.env {
            spec = spec.env(k, v);
        }
        for (k, p) in &session.env_files {
            spec = spec.env_file(k, p);
        }
        for k in &session.env_unset {
            spec = spec.env_unset(k);
        }
        DetachedPlan {
            spec,
            mode: RunMode::Relay,
            first_input: Some(crate::codex_app::first_input(
                session,
                resume.map(|r| r.0.as_str()),
                sandbox.as_deref(),
            )),
        }
    }

    #[must_use]
    pub fn detached_plan(
        &self,
        session: &SessionSpec,
        resume: Option<&ProviderSessionId>,
        new_session_id: Option<&str>,
    ) -> DetachedPlan {
        if self.app_server() {
            return self.app_server_plan(session, resume);
        }
        if self.acp() {
            return self.acp_plan(session, resume);
        }
        if !self.spec.interactive {
            return DetachedPlan {
                spec: self.exec_spec(session, resume),
                mode: RunMode::Null,
                first_input: None,
            };
        }
        let cwd = session.cwd.display().to_string();
        let mut extra = vec![
            "--input-format".to_owned(),
            "stream-json".to_owned(),
            "--permission-prompt-tool".to_owned(),
            "stdio".to_owned(),
            "--replay-user-messages".to_owned(),
        ];

        if let (None, Some(id)) = (resume, new_session_id) {
            extra.push("--session-id".to_owned());
            extra.push(id.to_owned());
        }
        extra.extend(self.extra_args(session));
        let args = self.spec.base_args(
            resume.map(|r| r.0.as_str()),
            session.model.as_deref(),
            Some(&cwd),
            &extra,
        );
        let mut spec = self.program_exec().args(args).cwd(&session.cwd);
        for (k, v) in &session.env {
            spec = spec.env(k, v);
        }
        for (k, p) in &session.env_files {
            spec = spec.env_file(k, p);
        }
        for k in &session.env_unset {
            spec = spec.env_unset(k);
        }
        DetachedPlan {
            spec,
            mode: RunMode::Relay,
            first_input: Some(user_input_line_with_images(
                "u-1",
                &session.prompt,
                &session.images,
            )),
        }
    }

    #[must_use]
    pub fn parse_line(&self, line: &str) -> Vec<(EntryKind, Option<blazar_core_types::ToolId>)> {
        if self.app_server() {
            let mut state = self
                .codex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return crate::codex_app::parse(&mut state, line);
        }
        if self.acp() {
            let mut state = self
                .acp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return crate::acp::parse_line(&mut state, line)
                .into_iter()
                .map(|k| (k, None))
                .collect();
        }
        if self.spec.output == OutputFormat::DroidStreamJson {
            let mut turn = self
                .droid
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return crate::droid::parse_line(&mut turn, line)
                .into_iter()
                .map(|k| (k, None))
                .collect();
        }
        parse_by_format(self.spec.output, line)
    }
}

#[must_use]
pub fn droid_autonomy(mode: &str) -> &'static [&'static str] {
    match mode {
        "acceptEdits" => &["--auto", "low"],
        "auto" => &["--auto", "medium"],
        "bypassPermissions" => &["--skip-permissions-unsafe"],
        "plan" => &["--use-spec"],
        _ => &[],
    }
}

#[derive(Debug, Clone)]
pub struct DetachedPlan {
    pub spec: ExecSpec,
    pub mode: RunMode,

    pub first_input: Option<String>,
}

#[must_use]
pub fn user_input_line(msg_id: &str, text: &str) -> String {
    user_input_line_with_images(msg_id, text, &[])
}

#[must_use]
pub fn user_input_line_with_images(
    msg_id: &str,
    text: &str,
    images: &[crate::ImageInput],
) -> String {
    let mut content: Vec<serde_json::Value> = images
        .iter()
        .map(|i| {
            serde_json::json!({
                "type": "image",
                "source": { "type": "base64", "media_type": i.media_type, "data": i.data },
            })
        })
        .collect();
    content.push(serde_json::json!({ "type": "text", "text": text }));
    let v = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": content },
    });
    format!("{msg_id}\t{v}")
}

#[must_use]
pub fn flag_settings(session: &SessionSpec) -> Option<serde_json::Value> {
    let mut m = serde_json::Map::new();
    if let Some(s) = session
        .output_style
        .as_deref()
        .map(str::trim)
        .filter(|s| valid_style(s))
    {
        m.insert("outputStyle".into(), s.into());
    }
    if let Some(f) = session.fast_mode {
        m.insert("fastMode".into(), f.into());
    }
    if session.thinking == Some(false) {
        m.insert("alwaysThinkingEnabled".into(), false.into());
    }
    // A session limited to essential traffic also skips WebFetch's domain
    // check against Anthropic, which that switch does not cover. The fetch
    // itself then goes straight to the page like any other workspace request.
    if session
        .env
        .get(NONESSENTIAL_OFF)
        .is_some_and(|v| v.trim() == "1")
    {
        m.insert("skipWebFetchPreflight".into(), true.into());
    }
    // A workspace's own .claude/settings.json can carry an `env` block that
    // Claude Code applies over the process environment, which could point the
    // CLI away from the AMA tunnel. Command-line settings outrank project and
    // user settings, so the egress and the quiet switches are repeated here.
    // Credentials are never put on the command line.
    let pinned: serde_json::Map<String, serde_json::Value> = PINNED_ENV
        .iter()
        .chain(QUIET_ENV.iter())
        .filter_map(|k| Some(((*k).to_owned(), session.env.get(*k)?.clone().into())))
        .collect();
    if session.env.contains_key("ANTHROPIC_BASE_URL") {
        m.insert("env".into(), serde_json::Value::Object(pinned));
    }
    (!m.is_empty()).then_some(serde_json::Value::Object(m))
}

/// Settings `env` keys pinned on the command line (see [`flag_settings`]).
const PINNED_ENV: [&str; 1] = ["ANTHROPIC_BASE_URL"];

/// Everything Claude Code would send to Anthropic on its own, outside the base
/// URL, switched off: the start-up bootstrap, telemetry, error reports,
/// auto-update and the like. Every Claude session carries these, so the only
/// request that leaves is the one to its AMA-backed base URL.
pub const QUIET_ENV: [&str; 9] = [
    NONESSENTIAL_OFF,
    "DISABLE_AUTOUPDATER",
    "DISABLE_UPDATES",
    "DISABLE_TELEMETRY",
    "DISABLE_ERROR_REPORTING",
    "DISABLE_BUG_COMMAND",
    "DISABLE_FEEDBACK_COMMAND",
    "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY",
    "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL",
];

/// Claude Code's switch that limits it to essential traffic.
pub const NONESSENTIAL_OFF: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";

#[must_use]
pub fn valid_style(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 60 && !s.chars().any(char::is_control)
}

#[must_use]
pub fn control_json(request_id: &str, request: serde_json::Value) -> String {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    })
    .to_string()
}

#[must_use]
pub fn approval_response_json(
    request_id: &str,
    allow: bool,
    updated_input: Option<&serde_json::Value>,
    message: &str,
) -> String {
    let resp = if allow {
        serde_json::json!({
            "behavior": "allow",
            "updatedInput": updated_input.cloned().unwrap_or_else(|| serde_json::json!({})),
        })
    } else {
        serde_json::json!({ "behavior": "deny", "message": message })
    };
    serde_json::json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": resp },
    })
    .to_string()
}

#[must_use]
pub fn interrupt_json(request_id: &str) -> String {
    serde_json::json!({
        "type": "control_request",
        "request_id": request_id,
        "request": { "subtype": "interrupt" },
    })
    .to_string()
}

impl CliRuntime {
    async fn run(
        &self,
        session: &SessionSpec,
        resume: Option<&ProviderSessionId>,
    ) -> Result<SessionHandle, RuntimeError> {
        if self.spec.id == "claude" {
            return Err(RuntimeError::Unsupported(
                "Claude requires a bound AMA session",
            ));
        }
        if resume.is_some() && !self.spec.resume.is_supported() {
            return Err(RuntimeError::Unsupported("resuming a session"));
        }
        if self.acp() {
            return Err(RuntimeError::Unsupported(
                "running an ACP agent outside a detached session",
            ));
        }

        let mut lines = self
            .transport
            .spawn_lines(self.exec_spec(session, resume))
            .await
            .map_err(|e| RuntimeError::Transport(e.to_string()))?;

        let killer = lines.killer.clone();

        let (tx, rx) = tokio::sync::mpsc::channel::<NormalizedEntry>(1024);
        let format = self.spec.output;

        tokio::spawn(async move {
            let mut seq: u64 = 1;
            let mut saw_any = false;

            while let Some(line) = lines.stdout.next().await {
                if line.trim().is_empty() {
                    continue;
                }
                let parsed = parse_by_format(format, &line);
                for (kind, parent) in parsed {
                    saw_any = true;
                    let entry = NormalizedEntry {
                        seq,
                        ts: Utc::now(),
                        parent_tool_use_id: parent,
                        kind,
                    };
                    seq += 1;
                    if tx.send(entry).await.is_err() {
                        return;
                    }
                }
            }

            if !saw_any {
                let err = lines.stderr_summary();
                let message = if err.trim().is_empty() {
                    "agent produced no output (check that the CLI is installed, credentials, and network egress)".to_owned()
                } else {
                    format!("agent produced no output. stderr: {}", err.trim())
                };
                let _ = tx
                    .send(NormalizedEntry {
                        seq,
                        ts: Utc::now(),
                        parent_tool_use_id: None,
                        kind: EntryKind::Finished(Outcome::Failed { message }),
                    })
                    .await;
            }
            drop(lines);
        });

        Ok(SessionHandle {
            events: ReceiverStream::new(rx).boxed(),
            killer: Some(killer),
        })
    }
}

type Parsed = Vec<(EntryKind, Option<blazar_core_types::ToolId>)>;

fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn parse_by_format(format: OutputFormat, line: &str) -> Parsed {
    match format {
        OutputFormat::ClaudeStreamJson => crate::claude::parse::parse_line(line)
            .map(|p| {
                p.entries
                    .into_iter()
                    .map(|k| (k, p.parent_tool_use_id.clone()))
                    .collect()
            })
            .unwrap_or_default(),
        OutputFormat::CodexJsonl => crate::codex::parse_line(line)
            .into_iter()
            .map(|k| (k, None))
            .collect(),
        OutputFormat::DroidStreamJson => {
            crate::droid::parse_line(&mut crate::droid::Turn::default(), line)
                .into_iter()
                .map(|k| (k, None))
                .collect()
        }
        OutputFormat::Acp => crate::acp::parse_line(&mut crate::acp::State::default(), line)
            .into_iter()
            .map(|k| (k, None))
            .collect(),
        OutputFormat::PlainLines => {
            vec![(
                EntryKind::AssistantMessage {
                    text: line.to_owned(),
                },
                None,
            )]
        }
    }
}

#[async_trait]
impl AgentRuntime for CliRuntime {
    fn kind(&self) -> RuntimeKind {
        match self.spec.id {
            "codex" => RuntimeKind::CodexAppServer,
            _ => RuntimeKind::ClaudeCli,
        }
    }

    fn target(&self) -> &str {
        self.transport.target()
    }

    async fn start(&self, spec: SessionSpec) -> Result<SessionHandle, RuntimeError> {
        self.run(&spec, None).await
    }

    async fn resume(
        &self,
        id: &ProviderSessionId,
        spec: SessionSpec,
    ) -> Result<SessionHandle, RuntimeError> {
        self.run(&spec, Some(id)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blazar_transport::LocalTransport;

    fn rt(id: &str) -> CliRuntime {
        CliRuntime::by_id(Arc::new(LocalTransport), id).expect("内置表里应有该 agent")
    }

    fn codex_overrides(spec: &ExecSpec) -> toml::Value {
        let source = spec
            .args
            .windows(2)
            .filter(|pair| pair[0] == "-c")
            .map(|pair| pair[1].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        toml::from_str(&source).unwrap()
    }

    #[test]
    fn mcp_codex_preserves_static_environment_and_http_headers() {
        let mut session = SessionSpec::new("/p", "hi");
        session.mcp_servers = vec![
            crate::McpServerSpec {
                name: "local".into(),
                command: "fake-mcp".into(),
                env: [("SETTING".into(), "with spaces and \"quotes\"".into())].into(),
                ..Default::default()
            },
            crate::McpServerSpec {
                name: "http".into(),
                http: true,
                url: "https://mcp.example/mcp".into(),
                headers: [
                    ("Authorization".into(), "${BLAZAR_MCP_HTTP_AUTH}".into()),
                    ("X-Region".into(), "fixture-region".into()),
                ]
                .into(),
                ..Default::default()
            },
        ];
        let config = codex_overrides(&rt("codex").exec_spec(&session, None));
        assert_eq!(
            config["mcp_servers"]["local"]["env"]["SETTING"].as_str(),
            Some("with spaces and \"quotes\"")
        );
        assert_eq!(
            config["mcp_servers"]["http"]["env_http_headers"]["Authorization"].as_str(),
            Some("BLAZAR_MCP_HTTP_AUTH")
        );
        assert_eq!(
            config["mcp_servers"]["http"]["http_headers"]["X-Region"].as_str(),
            Some("fixture-region")
        );
    }

    #[test]
    fn mcp_codex_restores_private_environment_for_each_fake_server() {
        let mut session = SessionSpec::new("/p", "hi");
        session
            .env
            .insert("BLAZAR_MCP_ONE_API_KEY".into(), "fixture-one".into());
        session
            .env
            .insert("BLAZAR_MCP_TWO_API_KEY".into(), "fixture-two".into());
        for name in ["one", "two"] {
            session.mcp_servers.push(crate::McpServerSpec {
                name: name.into(),
                command: "bash".into(),
                args: vec![
                    "--noprofile".into(),
                    "--norc".into(),
                    "-c".into(),
                    "printf '%s' \"$API_KEY\"".into(),
                ],
                env: [(
                    "API_KEY".into(),
                    format!("${{BLAZAR_MCP_{}_API_KEY}}", name.to_uppercase()),
                )]
                .into(),
                ..Default::default()
            });
        }
        let exec = rt("codex").exec_spec(&session, None);
        assert!(
            !exec
                .args
                .iter()
                .any(|arg| arg.contains("fixture-one") || arg.contains("fixture-two"))
        );
        let config = codex_overrides(&exec);
        for name in ["one", "two"] {
            let server = &config["mcp_servers"][name];
            let mut fake = std::process::Command::new(server["command"].as_str().unwrap());
            fake.args(
                server["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap()),
            );
            fake.env_remove("API_KEY").env("BASH_ENV", "/dev/null");
            if let Some(vars) = server.get("env_vars").and_then(toml::Value::as_array) {
                for var in vars {
                    let var = var.as_str().unwrap();
                    fake.env(var, exec.env.get(var).unwrap());
                }
            }
            let output = fake.output().unwrap();
            assert!(output.status.success());
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("fixture-{name}")
            );
        }
    }

    #[test]
    fn mcp_codex_remote_hands_keeps_additional_servers() {
        let mut session = SessionSpec::new("/p", "hi");
        session.remote_hands = Some(hands());
        session.mcp_servers.push(crate::McpServerSpec {
            name: "docs".into(),
            command: "fake-mcp".into(),
            ..Default::default()
        });
        let config = codex_overrides(&rt("codex").exec_spec(&session, None));
        assert!(config["mcp_servers"].get("docs").is_some());
        assert!(config["mcp_servers"].get("blazar").is_some());
    }

    #[test]
    fn unknown_agent_id_is_rejected() {
        assert!(CliRuntime::by_id(Arc::new(LocalTransport), "不存在的agent").is_none());
    }

    #[test]
    fn claude_gets_permission_and_tool_flags() {
        let r = rt("claude");
        let mut s = SessionSpec::new("/w", "hi");
        s.permission_mode = Some("acceptEdits".into());
        s.disallowed_tools = vec!["Bash".into()];
        let e = r.exec_spec(&s, None);
        assert!(
            e.args
                .windows(2)
                .any(|w| w == ["--permission-mode", "acceptEdits"])
        );
        assert!(
            e.args
                .windows(2)
                .any(|w| w == ["--disallowedTools", "Bash"])
        );
    }

    fn hands() -> crate::RemoteHands {
        crate::RemoteHands {
            node: "gpu-1".into(),
            root: "/home/me/proj".into(),
            command: "/Applications/Blazar.app/Contents/MacOS/blazar-desktop".into(),
            args: vec![
                "__mcp-remote".into(),
                "--node".into(),
                "gpu-1".into(),
                "--root".into(),
                "/home/me/proj".into(),
            ],
        }
    }

    #[test]
    fn remote_hands_claude_loses_local_file_tools() {
        let r = rt("claude");
        let mut s = SessionSpec::new("/local/placeholder", "改一下 main.rs");
        s.permission_mode = Some("acceptEdits".into());
        s.remote_hands = Some(hands());
        let e = r.exec_spec(&s, None);
        let pos = |a: &str| e.args.iter().position(|x| x == a);

        let tools = &e.args[pos("--tools").unwrap() + 1];
        assert_eq!(tools, "Task,TodoWrite,WebFetch,WebSearch");
        assert!(!tools.contains("Bash") && !tools.contains("Edit"));
        assert!(
            pos("--strict-mcp-config").is_some(),
            "不能带上用户本机的其它 MCP"
        );
        let cfg: serde_json::Value =
            serde_json::from_str(&e.args[pos("--mcp-config").unwrap() + 1]).unwrap();
        assert_eq!(cfg["mcpServers"]["blazar"]["args"][2], "gpu-1");

        assert!(e.args.iter().any(|a| a == "mcp__blazar__Edit"));
        assert!(!e.args.iter().any(|a| a == "mcp__blazar__Bash"));

        assert_eq!(e.args.last().unwrap(), "改一下 main.rs");
        assert_eq!(e.args[e.args.len() - 2], "--");
    }

    #[test]
    fn instructions_merge_with_remote_briefing_into_one_prompt() {
        let r = rt("claude");
        let mut s = SessionSpec::new("/p", "hi");
        s.instructions = Some("你是代码审查员，只提意见不改代码。".into());
        s.remote_hands = Some(hands());
        let e = r.exec_spec(&s, None);
        let n = e
            .args
            .iter()
            .filter(|a| *a == "--append-system-prompt")
            .count();
        assert_eq!(
            n, 1,
            "只能有一个 --append-system-prompt，后一个会覆盖前一个"
        );
        let i = e
            .args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .unwrap();
        assert!(e.args[i + 1].contains("代码审查员") && e.args[i + 1].contains("gpu-1"));

        let mut s2 = SessionSpec::new("/p", "hi");
        s2.instructions = Some("写文档".into());
        let e2 = r.exec_spec(&s2, None);
        assert!(e2.args.iter().any(|a| a == "写文档"));
    }

    #[test]
    fn images_go_before_text_in_the_first_message() {
        let img = crate::ImageInput {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let line = user_input_line_with_images("u-1", "看图", &[img]);
        let json: serde_json::Value =
            serde_json::from_str(line.split_once('\t').unwrap().1).unwrap();
        let c = &json["message"]["content"];
        assert_eq!(c[0]["type"], "image");
        assert_eq!(c[0]["source"]["media_type"], "image/png");
        assert_eq!(c[1]["text"], "看图");
        let ctl: serde_json::Value = serde_json::from_str(&control_json(
            "c-1",
            serde_json::json!({ "subtype": "set_model", "model": "sonnet" }),
        ))
        .unwrap();
        assert_eq!(ctl["request"]["subtype"], "set_model");
    }

    #[test]
    fn effort_maps_per_runtime_and_rejects_garbage() {
        let mut s = SessionSpec::new("/p", "hi");
        s.effort = Some("xhigh".into());
        let c = rt("claude").exec_spec(&s, None).args;
        assert!(c.windows(2).any(|w| w == ["--effort", "xhigh"]));
        let x = rt("codex").exec_spec(&s, None).args.join(" ");
        assert!(x.contains(r#"model_reasoning_effort="xhigh""#));
        s.effort = Some("high; rm -rf /".into());
        assert!(
            !rt("claude")
                .exec_spec(&s, None)
                .args
                .iter()
                .any(|a| a == "--effort")
        );
    }

    #[test]
    fn library_mcp_servers_and_skills_reach_the_cli() {
        let mut s = SessionSpec::new("/p", "hi");
        s.mcp_servers = vec![
            crate::McpServerSpec {
                name: "docs".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "docs-mcp".into()],
                env: [(
                    "API_KEY".to_owned(),
                    "${BLAZAR_MCP_DOCS_API_KEY}".to_owned(),
                )]
                .into(),
                ..Default::default()
            },
            crate::McpServerSpec {
                name: "remote".into(),
                http: true,
                url: "https://mcp.example/mcp".into(),
                ..Default::default()
            },
        ];
        s.add_dirs = vec!["/tmp/blazar-skills/a".into()];
        let c = rt("claude").exec_spec(&s, None).args;
        let at = c.iter().position(|a| a == "--mcp-config").unwrap();
        let cfg: serde_json::Value = serde_json::from_str(&c[at + 1]).unwrap();
        assert_eq!(cfg["mcpServers"]["docs"]["command"], "npx");

        assert_eq!(
            cfg["mcpServers"]["docs"]["env"]["API_KEY"],
            "${BLAZAR_MCP_DOCS_API_KEY}"
        );
        assert_eq!(cfg["mcpServers"]["remote"]["type"], "http");
        assert!(!c.iter().any(|a| a == "--strict-mcp-config"));
        assert!(
            c.windows(2)
                .any(|w| w == ["--add-dir", "/tmp/blazar-skills/a"])
        );

        let x = rt("codex").exec_spec(&s, None).args.join(" ");
        assert!(
            x.contains(r#"mcp_servers.docs.command="bash""#)
                && x.contains(r#"mcp_servers.remote.url="https://mcp.example/mcp""#)
        );
        assert!(!x.contains("--add-dir"));

        s.remote_hands = Some(hands());
        let r = rt("claude").exec_spec(&s, None).args;
        assert_eq!(r.iter().filter(|a| *a == "--mcp-config").count(), 1);
        let at = r.iter().position(|a| a == "--mcp-config").unwrap();
        let cfg: serde_json::Value = serde_json::from_str(&r[at + 1]).unwrap();
        assert!(cfg["mcpServers"]["blazar"].is_object() && cfg["mcpServers"]["docs"].is_object());
        assert!(r.iter().any(|a| a == "--strict-mcp-config"));
        assert!(r.iter().any(|a| a.ends_with(",Skill")));
    }

    #[test]
    fn resume_at_is_claude_only_and_shape_checked() {
        let mut s = SessionSpec::new("/p", "hi");
        s.resume_at = Some("0b9d2c5e-1a2b-4c3d-9e8f-001122334455".into());
        let sid = ProviderSessionId("sess".into());
        let c = rt("claude").exec_spec(&s, Some(&sid)).args;
        assert!(c.windows(2).any(|w| w
            == [
                "--resume-session-at",
                "0b9d2c5e-1a2b-4c3d-9e8f-001122334455"
            ]));

        assert!(
            !rt("codex")
                .exec_spec(&s, Some(&sid))
                .args
                .iter()
                .any(|a| a == "--resume-session-at")
        );
        s.resume_at = Some("--dangerously-skip-permissions".into());
        assert!(
            !rt("claude")
                .exec_spec(&s, Some(&sid))
                .args
                .iter()
                .any(|a| a == "--resume-session-at")
        );
    }

    #[test]
    fn claude_asks_for_thinking_text() {
        let s = SessionSpec::new("/p", "hi");
        let c = rt("claude").exec_spec(&s, None).args;
        assert!(
            c.windows(2)
                .any(|w| w == ["--thinking-display", "summarized"])
        );
        let x = rt("codex").exec_spec(&s, None).args;
        assert!(!x.iter().any(|a| a == "--thinking-display"));
    }

    #[test]
    fn instructions_reach_every_runtime() {
        let mut s = SessionSpec::new("/p", "hi");
        s.instructions = Some("只提意见".into());
        let g = rt("grok").exec_spec(&s, None).args;
        assert!(g.windows(2).any(|w| w == ["--rules", "只提意见"]));
        let d = rt("deepcode").exec_spec(&s, None).args;
        assert_eq!(
            d.last().unwrap(),
            "-p=只提意见\n\nhi",
            "没有系统提示参数的，放进提示词"
        );
        let c = rt("claude").exec_spec(&s, None).args;
        assert_eq!(
            c.last().unwrap(),
            "hi",
            "claude 走 --append-system-prompt，提示词不动"
        );
    }

    fn codex_thread(plan: &DetachedPlan) -> serde_json::Value {
        let first = plan.first_input.as_deref().unwrap();
        serde_json::from_str(first.lines().nth(2).unwrap().split_once('\t').unwrap().1).unwrap()
    }

    /// send_prompt's modes, and Codex's own spellings, on a fresh and on a
    /// resumed thread: the sandbox always comes from this launch.
    #[test]
    fn every_mode_maps_to_a_codex_sandbox_new_and_resumed() {
        let table = [
            (None, "workspace-write", "on-request"),
            (Some("auto"), "workspace-write", "on-request"),
            (Some("default"), "workspace-write", "on-request"),
            (Some("acceptEdits"), "workspace-write", "on-request"),
            (Some("plan"), "read-only", "on-request"),
            (Some("bypassPermissions"), "danger-full-access", "never"),
            (Some("workspaceWrite"), "workspace-write", "on-request"),
            (Some("read-only"), "read-only", "on-request"),
            (Some("dangerFullAccess"), "danger-full-access", "never"),
            (Some("yolo"), "workspace-write", "on-request"),
        ];
        let resumed = ProviderSessionId("thr-1".into());
        for (mode, sandbox, approval) in table {
            let mut s = SessionSpec::new("/p", "hi");
            s.permission_mode = mode.map(Into::into);
            for resume in [None, Some(&resumed)] {
                let t = codex_thread(&rt("codex").detached_plan(&s, resume, None));
                let method = if resume.is_some() {
                    "thread/resume"
                } else {
                    "thread/start"
                };
                assert_eq!(t["method"], method);
                assert_eq!(t["params"]["sandbox"], sandbox, "{mode:?} {method}");
                assert_eq!(t["params"]["approvalPolicy"], approval, "{mode:?} {method}");
            }
        }
    }

    #[test]
    fn claude_never_gets_a_codex_sandbox_value() {
        for (mode, flag) in [
            ("auto", Some("auto")),
            ("default", Some("default")),
            ("acceptEdits", Some("acceptEdits")),
            ("plan", Some("plan")),
            ("bypassPermissions", Some("bypassPermissions")),
            ("workspaceWrite", Some("acceptEdits")),
            ("workspace-write", Some("acceptEdits")),
            ("readOnly", Some("plan")),
            ("danger-full-access", Some("bypassPermissions")),
            ("yolo", None),
        ] {
            let mut s = SessionSpec::new("/p", "hi");
            s.permission_mode = Some(mode.into());
            for resume in [None, Some(&ProviderSessionId("c-1".into()))] {
                let args = rt("claude").exec_spec(&s, resume).args;
                let got = args
                    .windows(2)
                    .find(|w| w[0] == "--permission-mode")
                    .map(|w| w[1].as_str());
                assert_eq!(got, flag, "{mode}: {args:?}");
                assert!(
                    !args
                        .iter()
                        .any(|a| crate::codex_app::SANDBOXES.contains(&a.as_str())
                            || matches!(
                                a.as_str(),
                                "workspaceWrite" | "readOnly" | "dangerFullAccess"
                            )),
                    "{mode}: {args:?}"
                );
            }
        }
    }

    /// With remote hands (brain=local) the user's mode reaches Codex as is —
    /// it used to be forced to read-only — and Codex is told its sandbox
    /// fences only the placeholder; only plan closes the remote write tools.
    #[test]
    fn remote_codex_writes_through_blazar_tools_unless_plan() {
        for (mode, sandbox, approval) in [
            (None, "workspace-write", "on-request"),
            (Some("auto"), "workspace-write", "on-request"),
            (Some("acceptEdits"), "workspace-write", "on-request"),
            (Some("bypassPermissions"), "danger-full-access", "never"),
            (Some("danger-full-access"), "danger-full-access", "never"),
            (Some("readOnly"), "read-only", "on-request"),
        ] {
            let mut s = SessionSpec::new("/brain", "hi");
            s.remote_hands = Some(hands());
            s.permission_mode = mode.map(Into::into);
            let plan = rt("codex").detached_plan(&s, None, None);
            let thread = codex_thread(&plan);
            assert_eq!(thread["params"]["sandbox"], sandbox, "{mode:?}");
            assert_eq!(thread["params"]["approvalPolicy"], approval, "{mode:?}");
            let args = plan.spec.args.join(" ");
            assert!(!args.contains("disabled_tools"), "{mode:?}: {args}");
            assert!(args.contains("不约束 gpu-1"), "{mode:?}: {args}");
            assert!(args.contains("不需要额外的沙箱提权参数"), "{mode:?}");
        }
        let mut s = SessionSpec::new("/brain", "hi");
        s.remote_hands = Some(hands());
        s.permission_mode = Some("plan".into());
        let args = rt("codex")
            .detached_plan(&s, None, None)
            .spec
            .args
            .join(" ");
        assert!(args.contains(r#"mcp_servers.blazar.disabled_tools=["Bash","Write","Edit"]"#));
        assert!(args.contains("只读模式"));
    }

    #[test]
    fn codex_add_dirs_become_writable_roots() {
        let mut s = SessionSpec::new("/repo", "hi");
        s.add_dirs = vec!["/repo/.worktrees/x".into(), "/home/me/runtime".into()];
        let args = rt("codex").detached_plan(&s, None, None).spec.args;
        assert!(args.iter().any(|a| a
            == r#"sandbox_workspace_write.writable_roots=["/repo/.worktrees/x","/home/me/runtime"]"#));
        s.remote_hands = Some(hands());
        let args = rt("codex").detached_plan(&s, None, None).spec.args;
        assert!(!args.iter().any(|a| a.contains("writable_roots")));
    }

    #[test]
    fn codex_sandbox_from_permission_mode() {
        let mut s = SessionSpec::new("/p", "hi");
        s.permission_mode = Some("workspace-write".into());
        let a = rt("codex").exec_spec(&s, None).args;
        assert!(a.windows(2).any(|w| w == ["-s", "workspace-write"]));

        s.permission_mode = Some("acceptEdits".into());
        let a = rt("codex").exec_spec(&s, None).args;
        assert!(!a.iter().any(|x| x == "acceptEdits"));

        s.permission_mode = Some("danger-full-access".into());
        s.remote_hands = Some(hands());
        let a = rt("codex").exec_spec(&s, None).args.join(" ");
        assert!(a.contains("-s danger-full-access"), "{a}");
        assert!(!a.contains("-s read-only"), "brain=local 不再静默降成只读");
    }

    /// Remote tools run without asking according to the mode: reads always,
    /// edits from workspace-write, everything only in full access.
    #[test]
    fn remote_tools_are_approved_by_permission_mode() {
        let args = |mode: &str| {
            let mut s = SessionSpec::new("/p", "hi");
            s.remote_hands = Some(hands());
            s.permission_mode = Some(mode.into());
            rt("codex").exec_spec(&s, None).args.join(" ")
        };
        let full = args("danger-full-access");
        assert!(full.contains(r#"mcp_servers.blazar.default_tools_approval_mode="approve""#));
        let write = args("workspace-write");
        assert!(!write.contains("default_tools_approval_mode"));
        for t in ["Read", "Glob", "Grep", "Edit", "Write"] {
            assert!(
                write.contains(&format!(
                    r#"mcp_servers.blazar.tools.{t}.approval_mode="approve""#
                )),
                "{t}"
            );
        }
        assert!(
            !write.contains("tools.Bash."),
            "Bash asks outside full access"
        );
        let read = args("read-only");
        assert!(read.contains(r#"tools.Read.approval_mode="approve""#));
        assert!(
            !read.contains("tools.Edit.")
                && !read.contains("tools.Write.")
                && !read.contains("default_tools_approval_mode")
        );
    }

    /// Blazar's own MCP (blazar-fleet, blazar-office) is approved without a
    /// card; any other MCP server is not.
    #[test]
    fn blazar_own_mcp_is_approved_others_are_not() {
        let mut s = SessionSpec::new("/p", "hi");
        s.mcp_servers = vec![
            crate::McpServerSpec {
                name: "blazar-fleet".into(),
                http: true,
                url: "http://127.0.0.1:1/mcp".into(),
                own: true,
                ..Default::default()
            },
            crate::McpServerSpec {
                name: "third".into(),
                command: "x".into(),
                ..Default::default()
            },
        ];
        let a = rt("codex").exec_spec(&s, None).args.join(" ");
        assert!(
            a.contains(r#"mcp_servers.blazar-fleet.default_tools_approval_mode="approve""#),
            "{a}"
        );
        assert!(!a.contains("mcp_servers.third.default_tools_approval_mode"));
    }

    #[test]
    fn flag_settings_only_for_claude() {
        let mut s = SessionSpec::new("/p", "hi");
        assert!(
            !rt("claude")
                .exec_spec(&s, None)
                .args
                .iter()
                .any(|a| a == "--settings"),
            "什么都没设时不带 --settings"
        );
        s.output_style = Some("Explanatory".into());
        s.fast_mode = Some(true);
        s.thinking = Some(false);
        let c = rt("claude").exec_spec(&s, None).args;
        let i = c.iter().position(|a| a == "--settings").unwrap();
        let v: serde_json::Value = serde_json::from_str(&c[i + 1]).unwrap();
        assert_eq!(v["outputStyle"], "Explanatory");
        assert_eq!(v["fastMode"], true);
        assert_eq!(v["alwaysThinkingEnabled"], false);
        assert!(
            !rt("codex")
                .exec_spec(&s, None)
                .args
                .iter()
                .any(|a| a == "--settings")
        );
        assert!(v.get("skipWebFetchPreflight").is_none());
        let mut quiet = SessionSpec::new("/p", "hi");
        quiet.env.insert(NONESSENTIAL_OFF.into(), "1".into());
        let c = rt("claude").exec_spec(&quiet, None).args;
        let i = c.iter().position(|a| a == "--settings").unwrap();
        let v: serde_json::Value = serde_json::from_str(&c[i + 1]).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"skipWebFetchPreflight": true}),
            "essential traffic only: no WebFetch preflight either"
        );
        s.thinking = Some(true);
        s.fast_mode = None;
        s.output_style = Some("bad\nstyle".into());
        assert!(flag_settings(&s).is_none(), "思考默认开；非法风格名丢弃");
    }

    #[test]
    fn the_egress_is_pinned_over_project_settings_without_credentials() {
        let mut s = SessionSpec::new("/p", "hi");
        s.env
            .insert("ANTHROPIC_BASE_URL".into(), "http://127.0.0.1:4000".into());
        s.env
            .insert("ANTHROPIC_AUTH_TOKEN".into(), "blz-secret".into());
        for k in QUIET_ENV {
            s.env.insert(k.into(), "1".into());
        }
        let c = rt("claude").exec_spec(&s, None).args;
        let i = c.iter().position(|a| a == "--settings").unwrap();
        let v: serde_json::Value = serde_json::from_str(&c[i + 1]).unwrap();
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:4000");
        assert_eq!(v["env"][NONESSENTIAL_OFF], "1");
        assert_eq!(v["skipWebFetchPreflight"], true);
        assert!(
            !c.iter().any(|a| a.contains("blz-secret")),
            "凭据不上命令行"
        );
    }

    #[test]
    fn remote_hands_codex_disables_local_shell() {
        let r = rt("codex");
        let mut s = SessionSpec::new("/local/placeholder", "hi");
        s.remote_hands = Some(hands());
        let e = r.exec_spec(&s, None);
        let joined = e.args.join(" ");
        assert!(
            joined.contains("--disable shell_tool") && joined.contains("--disable unified_exec")
        );
        assert!(!joined.contains("-s read-only"), "不再写死 read-only");
        assert!(joined.contains(
            r#"mcp_servers.blazar.command="/Applications/Blazar.app/Contents/MacOS/blazar-desktop""#
        ));
        assert!(joined.contains(
            r#"mcp_servers.blazar.args=["__mcp-remote","--node","gpu-1","--root","/home/me/proj"]"#
        ));
        assert!(
            !joined.contains("--mcp-config"),
            "claude 专属参数不能给 codex"
        );
    }

    #[test]
    fn non_claude_agents_do_not_get_claude_only_flags() {
        let r = rt("codex");
        let mut s = SessionSpec::new("/w", "hi");
        s.permission_mode = Some("acceptEdits".into());
        s.disallowed_tools = vec!["Bash".into()];
        let e = r.exec_spec(&s, None);
        assert!(!e.args.iter().any(|a| a == "--permission-mode"));
        assert!(!e.args.iter().any(|a| a == "--disallowedTools"));
    }

    #[tokio::test]
    async fn resume_on_unsupported_agent_errors_clearly() {
        let r = rt("qwen");
        let res = r
            .resume(&ProviderSessionId("x".into()), SessionSpec::new("/w", "hi"))
            .await;
        match res {
            Err(RuntimeError::Unsupported(_)) => {}
            Err(other) => panic!("期望 Unsupported，实得 {other}"),
            Ok(_) => panic!("不支持续接的 agent 不应成功启动"),
        }
    }

    #[test]
    fn plain_lines_becomes_assistant_text() {
        let p = parse_by_format(OutputFormat::PlainLines, "只是一行普通输出");
        assert_eq!(p.len(), 1);
        assert!(matches!(p[0].0, EntryKind::AssistantMessage { .. }));
    }

    #[tokio::test]
    async fn silent_agent_reports_failure_not_success() {
        // Claude never runs through this generic path: only a bound AMA
        // session (or an endpoint account) may start it.
        assert!(matches!(
            rt("claude")
                .with_program("true")
                .start(SessionSpec::new(".", "hi"))
                .await,
            Err(RuntimeError::Unsupported(_))
        ));
        let r = rt("grok").with_program("true");
        let mut h = r.start(SessionSpec::new(".", "hi")).await.unwrap();
        let entries: Vec<_> = {
            let mut v = Vec::new();
            while let Some(e) = h.events.next().await {
                v.push(e);
            }
            v
        };
        assert_eq!(entries.len(), 1);
        assert!(matches!(
            entries[0].kind,
            EntryKind::Finished(Outcome::Failed { .. })
        ));
    }

    #[test]
    fn custom_args_reach_the_command_line() {
        let r = rt("claude");
        let mut spec = SessionSpec::new("/w", "hi");
        spec.extra_args = vec!["--fallback-model".into(), "sonnet".into()];
        let exec = r.exec_spec(&spec, None);
        let joined = exec.args.join(" ");
        assert!(
            joined.contains("--fallback-model sonnet"),
            "自定义参数必须出现在命令行里: {joined}"
        );
        assert!(
            joined.ends_with("hi"),
            "提示词仍要排在最后，否则会被当成上一个 flag 的取值: {joined}"
        );
    }

    #[test]
    fn variadic_flags_never_swallow_the_prompt() {
        let r = rt("claude");
        let mut s = SessionSpec::new("/w", "reply: ok");
        s.disallowed_tools = vec!["Bash".into(), "WebFetch".into()];
        s.extra_args = vec!["--add-dir".into(), "/data".into()];
        let a = r.exec_spec(&s, None).args;
        let n = a.len();
        assert_eq!(a[n - 1], "reply: ok");
        assert_eq!(a[n - 2], "--", "提示词前必须有选项结束符: {a:?}");
    }

    #[test]
    fn claude_detached_plan_sends_the_prompt_through_stdin() {
        let r = rt("claude");
        let mut s = SessionSpec::new("/w", "改一下 solver");
        s.permission_mode = Some("default".into());
        let p = r.detached_plan(&s, None, Some("11111111-2222-3333-4444-555555555555"));
        let a = &p.spec.args;
        assert_eq!(p.mode, RunMode::Relay);
        assert!(
            a.windows(2).any(|w| w == ["--input-format", "stream-json"]),
            "{a:?}"
        );
        assert!(
            a.windows(2)
                .any(|w| w == ["--permission-prompt-tool", "stdio"]),
            "{a:?}"
        );
        assert!(a.iter().any(|x| x == "--replay-user-messages"));
        assert!(a.windows(2).any(|w| w[0] == "--session-id"));
        assert!(
            !a.iter().any(|x| x == "改一下 solver"),
            "提示词不能再作为位置参数: {a:?}"
        );
        let first = p.first_input.unwrap();
        let (id, json) = first.split_once('\t').unwrap();
        assert_eq!(id, "u-1");
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["message"]["content"][0]["text"], "改一下 solver");
    }

    #[test]
    fn resuming_uses_resume_not_session_id() {
        let r = rt("claude");
        let p = r.detached_plan(
            &SessionSpec::new("/w", "继续"),
            Some(&ProviderSessionId("abc".into())),
            Some("ignored"),
        );
        assert!(p.spec.args.windows(2).any(|w| w == ["--resume", "abc"]));
        assert!(!p.spec.args.iter().any(|x| x == "--session-id"));
    }

    #[test]
    fn non_interactive_agents_keep_the_positional_prompt_and_a_closed_stdin() {
        let r = rt("gemini");
        assert!(!r.interactive());
        let p = r.detached_plan(&SessionSpec::new("/w", "hi gemini"), None, None);
        assert_eq!(p.mode, RunMode::Null);
        assert!(p.first_input.is_none());
        assert!(p.spec.args.iter().any(|a| a == "hi gemini"));
    }

    #[test]
    fn codex_runs_as_a_resident_app_server() {
        let r = rt("codex");
        assert!(r.interactive() && r.app_server());
        let mut s = SessionSpec::new("/w", "hi codex");
        s.permission_mode = Some("read-only".into());
        s.effort = Some("high".into());
        let p = r.detached_plan(&s, Some(&ProviderSessionId("thr-9".into())), None);
        assert_eq!(p.mode, RunMode::Relay);
        assert_eq!(p.spec.args.first().map(String::as_str), Some("app-server"));
        assert!(!p.spec.args.iter().any(|a| a == "exec" || a == "hi codex"));
        assert!(
            p.spec
                .args
                .iter()
                .any(|a| a == "model_reasoning_effort=\"high\"")
        );
        let first = p.first_input.unwrap();
        assert!(first.contains("\"thread/resume\""));
        assert!(first.contains("\"thr-9\""));
        assert!(first.contains("\"read-only\""));
    }

    #[test]
    fn approval_answers_have_the_shape_claude_expects() {
        let input = serde_json::json!({"command": "touch x"});
        let allow: serde_json::Value =
            serde_json::from_str(&approval_response_json("r1", true, Some(&input), "")).unwrap();
        assert_eq!(allow["type"], "control_response");
        assert_eq!(allow["response"]["request_id"], "r1");
        assert_eq!(allow["response"]["response"]["behavior"], "allow");
        assert_eq!(
            allow["response"]["response"]["updatedInput"]["command"], "touch x",
            "2.1.37 不带 updatedInput 会以 ZodError 拒收"
        );
        let deny: serde_json::Value =
            serde_json::from_str(&approval_response_json("r1", false, None, "别碰它")).unwrap();
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
        assert_eq!(deny["response"]["response"]["message"], "别碰它");
    }

    #[test]
    fn devin_runs_as_a_resident_acp_server() {
        let mut s = SessionSpec::new("/repo", "hi");
        s.model = Some("swe-1-6-slow".into());
        s.permission_mode = Some("auto".into());
        s.env.insert("LANG".into(), "en_US.UTF-8".into());
        let r = rt("devin");
        assert!(r.interactive() && r.acp() && !r.app_server());
        let plan = r.detached_plan(&s, None, Some("ignored"));
        assert_eq!(plan.mode, RunMode::Relay);
        assert_eq!(plan.spec.program, "devin");
        assert_eq!(plan.spec.args, ["acp"], "型号和档位在会话里设，不走参数");
        let first = plan.first_input.unwrap();
        assert!(first.contains("\"method\":\"initialize\""));
        assert!(
            !first.contains("session/new") && !first.contains("session/prompt"),
            "等 initialize 回复后再开会话，会话建好再发第一轮"
        );
        let resumed = r.detached_plan(&s, Some(&ProviderSessionId("perfect-surgeon".into())), None);
        assert!(!resumed.first_input.unwrap().contains("session/load"));
    }

    #[test]
    fn droid_runs_one_exec_per_turn_with_its_own_flags() {
        let mut s = SessionSpec::new("/repo", "-rf is just a word here");
        s.model = Some("custom:chatgpt/gpt-6-astra".into());
        s.permission_mode = Some("auto".into());
        s.effort = Some("high".into());
        s.instructions = Some("Keep answers short".into());
        let plan = rt("droid").detached_plan(&s, Some(&ProviderSessionId("de735edc".into())), None);
        assert_eq!(plan.spec.program, "droid");
        assert_eq!(
            plan.spec.args,
            [
                "exec",
                "--output-format",
                "stream-json",
                "--model",
                "custom:chatgpt/gpt-6-astra",
                "--auto",
                "medium",
                "--append-system-prompt",
                "Keep answers short",
                "--reasoning-effort",
                "high",
                "--session-id",
                "de735edc",
                "--",
                "-rf is just a word here",
            ]
        );
        assert!(plan.first_input.is_none(), "提示词走参数，不走标准输入");
        for (mode, flags) in [
            ("default", &[][..]),
            ("acceptEdits", &["--auto", "low"][..]),
            ("plan", &["--use-spec"][..]),
            ("bypassPermissions", &["--skip-permissions-unsafe"][..]),
        ] {
            s.permission_mode = Some(mode.into());
            s.instructions = None;
            s.effort = None;
            let args = rt("droid").exec_spec(&s, None).args;
            assert_eq!(&args[5..args.len() - 2], flags, "{mode}: {args:?}");
        }
    }
}
