use super::*;

mod glance;
mod history;
mod install;
use crate::agent::native_chat::owner_lease::OwnerLease;

pub use glance::workspace_glance;
pub use history::{EventsQuery, HistoryQuery, session_events, workspace_history};
use install::{ensure_installed, install_agent};

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct PromptRequest {
    pub text: String,

    #[serde(default)]
    pub resume: bool,

    #[serde(default)]
    pub resume_session: Option<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    /// CLI callers requesting per-process environment need an explicit error
    /// when the chosen account's runner isolates all workspace variables.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_env: bool,

    #[serde(default)]
    pub permission_mode: Option<String>,

    /// Bind an explicit composer choice to the runtime for which it was selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_runtime: Option<String>,

    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherited_full_access: bool,

    #[serde(default)]
    pub agent: Option<String>,

    #[serde(default)]
    pub wait_secs: u64,

    #[serde(default)]
    pub brain: Option<String>,

    #[serde(default)]
    pub profile: Option<String>,

    #[serde(default)]
    pub model: Option<String>,

    #[serde(default)]
    pub effort: Option<String>,

    #[serde(default)]
    pub images: Vec<blazar_runtime::ImageInput>,

    #[serde(default)]
    pub output_style: Option<String>,

    #[serde(default)]
    pub fast_mode: Option<bool>,

    #[serde(default)]
    pub thinking: Option<bool>,

    #[serde(default)]
    pub context_file: Option<String>,

    #[serde(default)]
    pub resume_at_last: bool,

    #[serde(default)]
    pub interject: bool,

    /// A session whose input is already closed and which only lives on for
    /// background tasks can't take this message; end it (and its background
    /// tasks) first so the message goes out now through a resumed process.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end_background_tasks: bool,

    #[serde(default)]
    pub retry_thread: Option<String>,

    #[serde(default)]
    pub account: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_accounts: Vec<String>,

    #[serde(skip)]
    pub bot: Option<String>,
    /// Set only by the Hub when it replays an existing subscription session's request.
    #[serde(skip)]
    pub(crate) automatic_source_session: Option<SessionId>,
    /// A job completion may only resume this previously verified thread head.
    #[serde(skip)]
    pub(crate) job_target_session: Option<SessionId>,
    #[serde(skip)]
    pub(crate) required_location_grant: Option<String>,
    // Present on queue delivery. A legacy queue entry has an empty grant.
    #[serde(skip)]
    pub(crate) queued_location_grant: Option<String>,
    #[serde(skip)]
    pub(crate) queued_credential_tag: Option<String>,
    #[serde(skip)]
    pub(crate) queued_auto_credentials: Option<std::collections::BTreeMap<String, String>>,
}

impl PromptRequest {
    /// A dispatcher's broad default must not replace an explicit destination
    /// policy. Leave native subscription modes to their stricter launch path.
    fn resolve_inherited_access(&mut self, native: bool, destination: Option<&str>) {
        if self.inherited_full_access
            && self.permission_mode.as_deref() == Some("bypassPermissions")
        {
            if native {
                self.permission_mode = None;
            } else if let Some(mode) = destination.filter(|m| !m.is_empty()) {
                self.permission_mode = Some(mode.to_owned());
            }
        }
    }

    fn requested_account<'a>(
        &'a self,
        profile: Option<&'a crate::agents::Agent>,
    ) -> Option<&'a str> {
        self.account
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .or_else(|| profile.and_then(|p| p.account.as_deref()))
    }
}

const MAX_STORED_REQUEST: usize = 2 * 1024 * 1024;

const INHERITED_API_ENV: [&str; 3] = [
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
];

pub(crate) fn with_editor_context(text: &str, file: Option<&str>) -> String {
    let file = file
        .map(str::trim)
        .filter(|f| !f.is_empty() && f.chars().count() <= 400 && !f.chars().any(char::is_control));
    match file {
        Some(f) if !is_slash_command(text) => {
            format!(
                "{text}\n\n(I have `{f}` open in my editor, for reference only; ignore it if it's unrelated.)"
            )
        }
        _ => text.to_owned(),
    }
}

pub(crate) fn sees_images(runtime: &str, endpoint: Option<&crate::accounts::Endpoint>) -> bool {
    runtime == "claude" && endpoint.is_none_or(|e| e.images)
}

pub(crate) fn check_images(images: &[blazar_runtime::ImageInput]) -> Result<(), String> {
    const TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
    if images.len() > 8 {
        return Err("At most 8 images per message".into());
    }
    for i in images {
        if !TYPES.contains(&i.media_type.as_str()) {
            return Err(format!("Unsupported image type {}", i.media_type));
        }

        if i.data.len() > 5 * 1024 * 1024 * 4 / 3 + 16 {
            return Err("Each image must be 5MB or smaller".into());
        }
        if !i
            .data
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        {
            return Err("Image data is not valid base64".into());
        }
    }
    Ok(())
}

fn apply_profile(spec: &mut SessionSpec, p: &crate::agents::Agent, caps: crate::library::Caps) {
    for (k, v) in &p.env {
        spec.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    if spec.model.is_none() {
        spec.model = p.model.clone();
    }
    if spec.permission_mode.is_none() {
        spec.permission_mode = p.permission_mode.clone();
    }
    if spec.effort.is_none() {
        spec.effort = p.thinking_level.clone();
    }
    spec.instructions = Some(p.instructions.clone()).filter(|s| !s.trim().is_empty());

    spec.extra_args.extend(p.custom_args.iter().cloned());

    for (k, v) in caps.env {
        spec.env.entry(k).or_insert(v);
    }
    spec.mcp_servers.extend(caps.mcp);
    if p.runtime == "claude" {
        spec.add_dirs.extend(caps.skill_root);
    } else {
        let brief = crate::library::skills_briefing(&caps.skills);
        if !brief.is_empty() {
            spec.instructions = Some(match spec.instructions.take() {
                Some(i) => format!("{i}\n\n{brief}"),
                None => brief,
            });
        }
    }
}

fn apply_runtime_config(spec: &mut SessionSpec, c: &AgentConfigView) {
    for (k, v) in &c.custom_env {
        spec.env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    if spec.model.is_none() {
        spec.model = c.model.clone();
    }
    if spec.permission_mode.is_none() {
        spec.permission_mode = c.permission_mode.clone();
    }

    spec.extra_args.splice(0..0, c.custom_args.iter().cloned());
}

pub async fn prompt(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let transports = st.clone();
    prompt_using(st, id, req, move |node| transports.transport(node)).await
}

pub(crate) async fn prompt_for_bot(
    st: Shared,
    id: String,
    req: PromptRequest,
) -> Result<serde_json::Value, String> {
    let transports = st.clone();
    prompt_using(st, id, req, move |node| transports.transport(node))
        .await
        .map(|Json(v)| v)
        .map_err(|e| e.message())
}

async fn prompt_using(
    st: Shared,
    id: String,
    req: PromptRequest,
    transport_for: impl Fn(&str) -> Arc<dyn blazar_transport::NodeTransport> + Send + Sync + 'static,
) -> ApiResult<Json<serde_json::Value>> {
    tokio::spawn(prompt_inner(st, id, req, transport_for))
        .await
        .map_err(ApiError::from)?
}

async fn beside(
    st: &Shared,
    ws: WorkspaceId,
    test_review_only: bool,
    job_thread: Option<&str>,
) -> Option<crate::state::AdmitGuard> {
    let admission = st.quiesce(ws).ok()?;
    let running = crate::run::sessions_in(st, ws).await;
    if test_review_only && running.len() != 1 {
        return None;
    }
    if running
        .iter()
        .any(|(_, live)| live.as_ref().is_none_or(|l| !l.interactive))
    {
        return None;
    }
    let persisted: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, COALESCE(thread_id,id) FROM sessions WHERE workspace_id = ?1 AND status = 'running'",
    )
    .bind(ws.to_string())
    .fetch_all(st.db.pool())
    .await
    .ok()?;
    if (job_thread.is_some() && persisted.len() != running.len())
        || persisted.iter().any(|(sid, thread)| {
            job_thread == Some(thread.as_str())
                || !running.iter().any(|(id, _)| id.to_string() == *sid)
        })
    {
        return None;
    }
    if job_thread.is_none() {
        for (sid, _) in &running {
            if !crate::run::release_idle_input(st, *sid, test_review_only).await && test_review_only
            {
                return None;
            }
        }
    }
    Some(admission)
}

/// Why a message wasn't admitted, said the way every send path says it. A
/// session whose input is already closed is named with its background tasks
/// rather than as an ordinary running turn.
async fn refused(
    st: &Shared,
    ws: WorkspaceId,
    preferred: Option<SessionId>,
    fallback: String,
) -> serde_json::Value {
    let mut running: Vec<SessionId> = crate::run::sessions_in(st, ws)
        .await
        .into_iter()
        .map(|(sid, _)| sid)
        .collect();
    if let Some(p) = preferred {
        running.retain(|s| *s == p);
    }
    for sid in running {
        let gate = crate::run::gate(st, sid).await;
        match gate {
            crate::run::Gate::Closed { background } => {
                return serde_json::json!({
                    "admitted": false,
                    "reason": gate.refusal().unwrap_or(fallback),
                    "input_closed": true,
                    "background_tasks": background,
                    "running_session_id": sid.to_string(),
                    "running_interactive": false,
                    "hint": "Queue the message, or send it again with end_background_tasks to end those tasks and send it now",
                });
            }
            crate::run::Gate::MidTurn => {
                return serde_json::json!({
                    "admitted": false,
                    "reason": format!("A turn is in progress in session {sid}; interject to add the message to it, or queue it for after the turn"),
                    "running_session_id": sid.to_string(),
                    "running_interactive": true,
                });
            }
            _ => {}
        }
    }
    serde_json::json!({
        "admitted": false,
        "reason": fallback,
        "hint": "Interrupt the running session first, or wait for it to finish",
    })
}

async fn prompt_inner(
    st: Shared,
    id: String,
    mut req: PromptRequest,
    transport_for: impl Fn(&str) -> Arc<dyn blazar_transport::NodeTransport> + Send + Sync,
) -> ApiResult<Json<serde_json::Value>> {
    for key in req.env.keys() {
        blazar_transport::validate_env_key(key)
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
    }
    let (node, path) = locate(&st, &id).await?;
    let workspace_id = WorkspaceId(id.parse()?);
    let mut named_thread = req
        .resume_session
        .as_ref()
        .filter(|t| req.resume && !t.is_empty())
        .cloned();
    let (shelved, thread_exists): (Option<String>, bool) = sqlx::query_as(
        "SELECT archived_at, (?2 IS NULL OR EXISTS (
           SELECT 1 FROM sessions WHERE workspace_id=?1 AND COALESCE(thread_id,id)=?2))
         FROM workspaces WHERE id=?1",
    )
    .bind(&id)
    .bind(named_thread.as_deref())
    .fetch_one(st.db.pool())
    .await?;
    if !thread_exists {
        return Err(ApiError::bad_request(
            "在当前工作区找不到指定的会话，请重新选择",
        ));
    }
    if shelved.is_some() {
        if req.automatic_source_session.is_some() || req.required_location_grant.is_some() {
            return Err(ApiError::bad_request("工作区已归档，已停止重试"));
        }
        super::workspaces::restore(&st, &id).await?;
        st.emit(ServerEvent::WorkspacesChanged);
    }
    let location_grant: Option<String> = sqlx::query_scalar(
        "SELECT w.claude_location_grant FROM workspaces w JOIN nodes n ON n.id=w.node_id
         WHERE w.id=? AND w.path=? AND n.name=? AND w.archived_at IS NULL",
    )
    .bind(&id)
    .bind(&path)
    .bind(&node)
    .fetch_optional(st.db.pool())
    .await?
    .flatten();
    if req
        .required_location_grant
        .as_ref()
        .is_some_and(|g| Some(g) != location_grant.as_ref())
    {
        return Err(ApiError::bad_request("原工作区的位置已变化，已停止重试"));
    }
    let assistant = super::assistant::is_assistant(&st, &id).await;
    if req
        .allowed_tools
        .iter()
        .any(|tool| tool.is_empty() || tool.starts_with('-') || tool.chars().any(char::is_control))
    {
        return Err(ApiError::bad_request("预批准工具规则无效"));
    }
    if let Err(e) = check_images(&req.images) {
        return Err(ApiError(anyhow::anyhow!(e)));
    }

    let mut local_brain = node != "local" && req.brain.as_deref() != Some("node");
    let mut run_node = if local_brain {
        "local".to_owned()
    } else {
        node.clone()
    };

    let replay_binding: Option<(String, String)> = if let Some(source) =
        req.automatic_source_session
    {
        let (account, tag): (String, String) = sqlx::query_as(
            "SELECT s.account_id, s.claude_credential_tag FROM sessions_at_current_location s JOIN accounts a ON a.id=s.account_id
             WHERE s.id=? AND s.workspace_id=? AND s.runtime_kind IN ('claude','claude_cli')
             AND s.claude_execution_node=a.egress_node AND s.claude_location_grant=?
             AND s.claude_credential_tag IS NOT NULL AND a.provider='claude' AND a.auth_mode='token'",
        ).bind(source.to_string()).bind(&id).bind(&location_grant).fetch_optional(st.db.pool()).await?
         .ok_or_else(|| ApiError::bad_request("原会话缺少可验证的订阅凭据绑定或工作区位置已变化，已停止自动重试"))?;
        req.agent = Some("claude".into());
        req.account = Some(account.clone());
        Some((account, tag))
    } else {
        None
    };
    if req.interject && req.end_background_tasks {
        return Err(ApiError::bad_request(
            "Choose interject for a live turn or end_background_tasks to resume after it closes",
        ));
    }
    if req.end_background_tasks {
        for (sid, _) in crate::run::sessions_in(&st, workspace_id).await {
            if matches!(
                crate::run::gate(&st, sid).await,
                crate::run::Gate::Closed { .. }
            ) {
                crate::run::end_background(&st, sid)
                    .await
                    .map_err(ApiError::bad_request)?;
            }
        }
    }
    let _admit = match st.admit(workspace_id).await {
        Ok(g) => g,
        Err(reason) if req.job_target_session.is_some() => {
            let guard = match (assistant, req.resume_session.as_deref()) {
                (true, Some(thread)) => beside(&st, workspace_id, false, Some(thread)).await,
                _ => None,
            };
            let Some(guard) = guard else {
                return Ok(Json(serde_json::json!({"admitted":false,"reason":reason})));
            };
            guard
        }
        Err(reason) if replay_binding.is_some() || req.queued_location_grant.is_some() => {
            return Ok(Json(refused(&st, workspace_id, None, reason).await));
        }
        Err(reason) => {
            // An implicit follow-up belongs to the most recent turn. An older
            // process may still be interactive, even in that same thread.
            let requested_thread = req.resume_session.as_deref().filter(|t| !t.is_empty());
            let head: Option<(String, String)> = sqlx::query_as(
                "SELECT id,COALESCE(thread_id,id) FROM sessions WHERE workspace_id=?1
                 AND rewound_at IS NULL AND (?2 IS NULL OR COALESCE(thread_id,id)=?2)
                 ORDER BY created_at DESC,rowid DESC LIMIT 1",
            )
            .bind(&id)
            .bind(requested_thread)
            .fetch_optional(st.db.pool())
            .await?;
            let head_id = head
                .as_ref()
                .map(|(sid, _)| sid.parse().map(SessionId))
                .transpose()?;
            if req.resume && requested_thread.is_none() {
                named_thread = head.as_ref().map(|(_, thread)| thread.clone());
                req.resume_session.clone_from(&named_thread);
            }
            let profile = match req.profile.as_deref().filter(|p| !p.is_empty()) {
                Some(id) => Some(
                    crate::agents::get(&st, id)
                        .await
                        .ok_or_else(|| ApiError::bad_request("找不到所选 Agent"))?,
                ),
                None => None,
            };
            let wanted = profile
                .as_ref()
                .map(|p| p.runtime.as_str())
                .or(req.agent.as_deref());
            if wanted == Some("devin")
                && let Some(model) = req.model.as_deref().filter(|s| !s.is_empty())
            {
                let listing = crate::agent::devin_models::models(&st, &run_node, false).await;
                crate::agent::devin_models::validate(&listing, model)
                    .map_err(ApiError::bad_request)?;
                let current: Option<String> = sqlx::query_scalar(
                    "SELECT json_extract(payload,'$.model') FROM events WHERE session_id=?
                     AND type='session_started' ORDER BY seq DESC LIMIT 1",
                )
                .bind(head_id.map(|sid| sid.to_string()))
                .fetch_optional(st.db.pool())
                .await?
                .flatten();
                if current.as_deref() != Some(model) {
                    return Ok(Json(serde_json::json!({
                        "admitted": false, "requested_model": model, "current_model": current,
                        "reason": "The running Devin session has a different or unconfirmed model",
                    })));
                }
            }
            let account = req.requested_account(profile.as_ref());
            let joined = if let Some(head_id) = head_id.filter(|_| req.resume) {
                crate::run::send_to_idle_target(
                    &st,
                    workspace_id,
                    crate::run::IdleTarget::Session(head_id),
                    wanted
                        .or(Some("claude"))
                        .filter(|r| *r != crate::routing::AUTO),
                    account,
                    &req.text,
                    &with_editor_context(&req.text, req.context_file.as_deref()),
                    &req.images,
                )
                .await?
            } else {
                None
            };
            if let Some((sid, thread)) = joined {
                return Ok(Json(serde_json::json!({
                    "session_id": sid.to_string(),
                    "thread_id": thread,
                    "resumed": true,
                    "interjected": true,
                    "node": node,
                    "activity": { "started": true },
                    "interactive": true,
                })));
            }
            let wanted_thread = req.resume_session.as_deref().filter(|t| !t.is_empty());
            let running = crate::run::sessions_in(&st, workspace_id).await;
            let running_session = if req.resume || req.interject {
                running.iter().find(|(sid, _)| Some(*sid) == head_id)
            } else {
                running.first()
            }
            .map(|(sid, live)| (*sid, live.as_ref().is_some_and(|l| l.interactive)));
            let steer_target = match running_session {
                Some((sid, true))
                    if crate::run::session_target_matches(&st, sid, wanted, account).await =>
                {
                    crate::run::thread_of(&st, sid)
                        .await
                        .filter(|(thread, _)| wanted_thread.is_none_or(|wanted| wanted == thread))
                        .map(|(thread, _)| (sid, thread))
                }
                _ => None,
            };
            if req.interject
                && let Some((sid, ref thread)) = steer_target
            {
                let sent = with_editor_context(&req.text, req.context_file.as_deref());
                return Ok(Json(
                    match crate::run::interject(&st, sid, &req.text, &sent, &req.images).await {
                        Ok(_) => serde_json::json!({
                            "session_id": sid.to_string(),
                            "thread_id": thread,
                            "resumed": true,
                            "interjected": true,
                            "node": node,
                            "activity": { "started": true },
                            "interactive": true,
                        }),
                        Err(why) => serde_json::json!({
                            "admitted": false,
                            "reason": why.strip_prefix(crate::run::HOOK_BLOCKED).unwrap_or(&why),
                            "running_session_id": sid.to_string(),
                            "running_interactive": true,
                        }),
                    },
                ));
            }
            let other_conversation = match (req.resume, wanted_thread) {
                (false, _) => true,
                (true, Some(t)) => crate::run::running_in_thread(&st, workspace_id, t)
                    .await
                    .is_none(),
                (true, None) => false,
            };
            let beside = if assistant && req.retry_thread.is_none() && other_conversation {
                beside(&st, workspace_id, false, None).await
            } else if !req.interject
                && req.retry_thread.is_none()
                && (other_conversation || steer_target.is_none())
            {
                // A completed turn held solely for notebook test review must not block
                // a new chat or an explicit account switch in the same workspace.
                beside(&st, workspace_id, true, None).await
            } else {
                None
            };
            match beside {
                Some(guard) => guard,
                None => {
                    let mut v = refused(
                        &st,
                        workspace_id,
                        running_session.map(|(sid, _)| sid),
                        reason,
                    )
                    .await;
                    v["running_session_id"] =
                        serde_json::json!(running_session.map(|(sid, _)| sid.to_string()));
                    v["running_interactive"] = serde_json::json!(steer_target.is_some());
                    return Ok(Json(v));
                }
            }
        }
    };

    if req.interject {
        return Ok(Json(
            serde_json::json!({"admitted": false, "reason": "No matching live session to interject into"}),
        ));
    }
    // A new process is about to start in the workspace folder: if it is gone,
    // say so (with ways out) instead of letting run.sh exit 96.
    if node == "local" && !std::path::Path::new(&path).is_dir() {
        let options = super::workspaces::missing_options(&st, &id).await;
        return Err(super::WorkspaceMissing {
            workspace: id.clone(),
            node,
            path,
            options,
        }
        .into());
    }
    let now = Utc::now().to_rfc3339();

    let profile = match req.profile.as_deref().filter(|p| !p.is_empty()) {
        Some(pid) => {
            let p = crate::agents::get(&st, pid).await.ok_or_else(|| {
                ApiError(anyhow::anyhow!("No such agent (it may have been deleted)"))
            })?;
            if p.archived_at.is_some() {
                return Err(ApiError(anyhow::anyhow!(
                    "Agent \"{}\" is archived; restore it to use it",
                    p.name
                )));
            }
            Some(p)
        }
        None => None,
    };
    let requested_runtime = profile
        .as_ref()
        .map(|p| p.runtime.as_str())
        .or(req.agent.as_deref())
        .unwrap_or("claude");
    let named = |a: &str| !matches!(a.trim(), "" | "auto" | "default");
    let system_default = req.requested_account(profile.as_ref()) == Some("default");
    let follows_account = req.resume
        && matches!(requested_runtime, "auto" | "claude" | "claude_cli")
        && req
            .requested_account(profile.as_ref())
            .is_none_or(|a| !named(a));
    let named_auto_account = requested_runtime == crate::routing::AUTO
        && req.requested_account(profile.as_ref()).is_some_and(named);
    if req.queued_credential_tag.is_some()
        && (req.queued_location_grant.is_none()
            || !req.account.as_deref().is_some_and(named)
            || !matches!(requested_runtime, "auto" | "claude" | "claude_cli"))
    {
        return Err(ApiError::bad_request(
            "排队消息没有确定的 Claude 账号，请重新输入",
        ));
    }
    #[derive(sqlx::FromRow)]
    struct Prior {
        thread: String,
        subscription: bool,
        provider_session_id: Option<String>,
        last_uuid: Option<String>,
        account_id: Option<String>,
        runtime_kind: String,
        node: String,
        claude_credential_tag: Option<String>,
        claude_execution_node: Option<String>,
        claude_location_grant: Option<String>,
    }
    let prior: Option<Prior> = if req.resume {
        sqlx::query_as(
            "WITH candidates AS (
             SELECT id,created_at,rewound_at,provider_session_id,last_uuid,account_id,runtime_kind,node,
                    claude_credential_tag,claude_execution_node,claude_location_grant,
                    sessions.rowid AS turn_order,COALESCE(thread_id,id) AS thread,
                    (rewound_at IS NULL AND provider_session_id IS NOT NULL AND EXISTS (
                        SELECT 1 FROM events e WHERE e.session_id=sessions.id
                        AND e.type = 'session_started')) AS started,
                    (runtime_kind IN ('claude','claude_cli') AND (
                        claude_execution_node IS NOT NULL OR claude_credential_tag IS NOT NULL OR
                        NOT EXISTS (SELECT 1 FROM accounts a WHERE a.id=sessions.account_id) OR
                        EXISTS (SELECT 1 FROM accounts a WHERE a.id=sessions.account_id AND a.provider='claude' AND a.auth_mode='token')
                    )) AS subscription
             FROM sessions
             WHERE workspace_id = ?1 AND (rewound_at IS NULL OR (?6 AND ?3 IS NOT NULL))
               AND (?3 IS NULL OR COALESCE(thread_id, id) = ?3)
               AND (?5 IS NULL OR id = ?5)
               AND (?4 IS NULL OR EXISTS (
                   SELECT 1 FROM sessions source WHERE source.id = ?4
                     AND COALESCE(source.thread_id, source.id) = COALESCE(sessions.thread_id, sessions.id)
                     AND source.account_id = sessions.account_id
                     AND source.claude_credential_tag = sessions.claude_credential_tag
                     AND source.claude_execution_node = sessions.claude_execution_node
                     AND source.claude_location_grant = sessions.claude_location_grant
                     AND sessions.created_at <= source.created_at))
             ), head AS (
                 SELECT * FROM candidates WHERE started OR (?6 AND subscription)
                 ORDER BY (rewound_at IS NULL) DESC, created_at DESC, turn_order DESC LIMIT 1
             ), initialized AS (
                 SELECT * FROM candidates WHERE started AND thread=(SELECT thread FROM head)
                 ORDER BY created_at DESC, turn_order DESC LIMIT 1
             )
             SELECT h.thread,h.subscription,i.provider_session_id,i.last_uuid,h.account_id,h.runtime_kind,
                    COALESCE(h.node,?2) AS node,h.claude_credential_tag,h.claude_execution_node,h.claude_location_grant
             FROM head h LEFT JOIN initialized i ON i.id=h.id OR (
                 h.rewound_at IS NULL AND h.subscription AND i.subscription
                 AND h.account_id=i.account_id AND h.claude_credential_tag=i.claude_credential_tag
                 AND h.claude_execution_node=i.claude_execution_node AND h.claude_location_grant=i.claude_location_grant
                 AND NOT EXISTS (SELECT 1 FROM candidates hop WHERE hop.thread=h.thread AND hop.rewound_at IS NULL
                     AND (hop.created_at,hop.turn_order) > (i.created_at,i.turn_order)
                     AND (hop.created_at,hop.turn_order) < (h.created_at,h.turn_order)
                     AND (NOT hop.subscription OR hop.account_id IS NOT h.account_id
                         OR hop.claude_credential_tag IS NOT h.claude_credential_tag
                         OR hop.claude_execution_node IS NOT h.claude_execution_node
                         OR hop.claude_location_grant IS NOT h.claude_location_grant)))",
        )
        .bind(&id)
        .bind(&run_node)
        .bind(req.resume_session.as_deref().filter(|s| !s.is_empty()))
        .bind(req.automatic_source_session.map(|sid| sid.to_string()))
        .bind(req.job_target_session.map(|sid| sid.to_string()))
        .bind(follows_account || named_auto_account)
        .fetch_optional(st.db.pool())
        .await?
    } else {
        None
    };
    // A subscription remains the destination even when the previous native
    // process failed before initialization. A router would see the message and
    // chat history before it decided whether to keep this account.
    let subscription_origin = prior.as_ref().filter(|p| follows_account && p.subscription);
    let inherit_subscription = subscription_origin.is_some() && !system_default;
    if subscription_origin.is_some() {
        req.agent = Some("claude".into());
    }
    if let Some(p) = subscription_origin.filter(|_| !system_default) {
        let id = p
            .account_id
            .as_ref()
            .filter(|a| named(a))
            .ok_or_else(|| ApiError::bad_request("无法确认原 Claude 账号，请重新选择"))?;
        if req.exclude_accounts.contains(id) {
            return Err(ApiError::bad_request(
                "原订阅账号已被排除，请明确选择其他账号",
            ));
        }
        req.account = Some(id.clone());
    }
    let selected = req.requested_account(profile.as_ref()).filter(|a| named(a));
    if let Some(id) = selected {
        let account = crate::accounts::get(&st, id)
            .await
            .ok_or_else(|| ApiError::bad_request("找不到所选账号，请重新选择"))?;
        let runtime = profile
            .as_ref()
            .map(|p| p.runtime.as_str())
            .or(req.agent.as_deref())
            .unwrap_or("claude");
        if (inherit_subscription || req.queued_credential_tag.is_some())
            && (account.provider != "claude"
                || (account.kind != "token"
                    && !(account.kind == "endpoint"
                        && account.endpoint.as_ref().is_some_and(|e| e.direct))))
        {
            return Err(ApiError::bad_request("原订阅账号的类型已变化，请重新选择"));
        }
        if account.provider == "claude" && !account.usable() {
            if account.kind == "token" && !account.disabled && account.status != "logged_out" {
                return Err(ApiError::bad_request(
                    crate::accounts::NATIVE_ENROLLMENT_REQUIRED,
                ));
            }
            return Err(ApiError::bad_request("所选 Claude 账号当前不可用"));
        }
        // 直连端点承诺工作区自己持有上游入口（常驻隧道回环），Claude 必须
        // 在节点上运行才能让 127.0.0.1 指向隧道，同时进程也不落在 hub 机。
        if account.endpoint.as_ref().is_some_and(|e| e.direct) {
            local_brain = false;
            run_node = node.clone();
        }
        let leaving_subscription = prior.as_ref().is_some_and(|p| p.subscription);
        if runtime == crate::routing::AUTO && (account.provider == "claude" || leaving_subscription)
        {
            // A named destination can receive the handover directly. A model
            // judge isn't part of the old subscription or that chosen account.
            if !account.usable() {
                return Err(ApiError::bad_request("所选账号当前不可用"));
            }
            req.agent = Some(account.provider);
        } else if runtime != crate::routing::AUTO
            && account.provider != runtime
            && (account.provider == "claude" || runtime == "claude")
        {
            return Err(ApiError::bad_request(format!(
                "所选账号属于 {}，与运行时 {runtime} 不匹配",
                account.provider
            )));
        }
    }
    let routed = if profile.is_none() && req.agent.as_deref() == Some(crate::routing::AUTO) {
        let on = crate::routing::settings(&st).await.enabled;
        let decision = match (on, prior.as_ref()) {
            (true, None) => Some(
                crate::routing::decide(
                    &st,
                    crate::routing::Ask {
                        text: &req.text,
                        images: !req.images.is_empty(),
                        remote: node != "local",
                        run_node: &run_node,
                    },
                )
                .await,
            ),
            (true, Some(p)) => {
                let cur = crate::routing::current(
                    &st,
                    &p.thread,
                    &p.runtime_kind,
                    p.account_id.as_deref(),
                )
                .await;
                Some(
                    crate::routing::follow(
                        &st,
                        crate::routing::Ask {
                            text: &req.text,
                            images: !req.images.is_empty(),
                            remote: node != "local",
                            run_node: &run_node,
                        },
                        &cur,
                    )
                    .await,
                )
            }
            (false, Some(p)) => {
                req.agent = Some(p.runtime_kind.clone());
                None
            }
            (false, None) => {
                req.agent = Some(crate::routing::quiet_runtime(&st).await);
                None
            }
        };
        if let Some(d) = &decision {
            req.agent = Some(d.runtime.clone());
            if req.model.as_deref().is_none_or(str::is_empty) {
                req.model.clone_from(&d.model);
            }
            if req.effort.as_deref().is_none_or(str::is_empty) {
                req.effort.clone_from(&d.effort);
            }
            if d.runtime == "claude" {
                // An automatic model choice must not override a user's account
                // or move a continuing Claude conversation onto another seat.
                if req
                    .account
                    .as_deref()
                    .is_none_or(|m| matches!(m, "" | "auto"))
                {
                    let previous = prior
                        .as_ref()
                        .filter(|p| p.runtime_kind == "claude")
                        .and_then(|p| p.account_id.clone());
                    req.account = previous.or_else(|| d.account.clone());
                }
            } else if d.account.is_some() {
                req.account.clone_from(&d.account);
            }
        }
        decision
    } else {
        None
    };
    let agent_id: String = profile
        .as_ref()
        .map(|p| p.runtime.clone())
        .or_else(|| req.agent.clone())
        .unwrap_or_else(|| "claude".into());
    let agent_id = agent_id.as_str();
    if req.permission_mode.is_some()
        && req
            .permission_runtime
            .as_deref()
            .is_some_and(|rt| rt != agent_id)
    {
        return Err(ApiError::bad_request(
            "自动路由已切换运行时。请选定要使用的 Agent 并确认该对话的权限。",
        ));
    }
    if agent_id == "claude" && is_claude_auth_command(&req.text) {
        return Err(ApiError::bad_request(CLAUDE_AUTH_COMMAND_DENIED));
    }
    let cfg = effective_agent_config(&st, &run_node, agent_id).await;
    crate::agents::validate_session_args(
        agent_id,
        cfg.iter()
            .flat_map(|c| &c.custom_args)
            .chain(profile.iter().flat_map(|p| &p.custom_args)),
    )
    .map_err(ApiError::bad_request)?;

    if local_brain && !blazar_runtime::supports_remote_hands(agent_id) {
        return Err(ApiError(anyhow::anyhow!(
            "{} only works in local workspaces: it can't send files and commands to {node}",
            blazar_runtime::spec::find(agent_id).map_or(agent_id, |s| s.label)
        )));
    }

    let continuing = req
        .resume
        .then(|| {
            req.resume_session
                .clone()
                .filter(|t| !t.is_empty())
                .or_else(|| prior.as_ref().map(|p| p.thread.clone()))
        })
        .flatten();
    let chosen = super::model_choice::for_turn(
        &st,
        &id,
        continuing.as_deref(),
        agent_id,
        super::model_choice::Choice {
            model: req.model.clone(),
            effort: req.effort.clone(),
        },
        super::model_choice::Choice {
            model: profile.as_ref().and_then(|p| p.model.clone()),
            effort: profile.as_ref().and_then(|p| p.thinking_level.clone()),
        },
    )
    .await;
    let want_model = chosen.model.clone().filter(|m| !m.trim().is_empty());
    if agent_id == "devin"
        && let Some(model) = want_model.as_deref()
    {
        let listing = crate::agent::devin_models::models(&st, &run_node, false).await;
        crate::agent::devin_models::validate(&listing, model).map_err(ApiError::bad_request)?;
    }
    let account = crate::accounts::resolve(
        &st,
        agent_id,
        &run_node,
        req.requested_account(profile.as_ref()),
        prior
            .as_ref()
            .filter(|p| {
                p.runtime_kind == agent_id
                    && (p.claude_execution_node.is_some() || p.node == run_node)
            })
            .and_then(|p| p.account_id.as_deref()),
        want_model.as_deref(),
        &req.exclude_accounts,
    )
    .await
    .map_err(|e| ApiError(anyhow::anyhow!(e)))?;
    if account
        .as_ref()
        .is_some_and(|c| c.endpoint.as_ref().is_some_and(|e| e.direct))
    {
        local_brain = false;
        run_node = node.clone();
        // The key goes to the workspace and the traffic to the peer hub; ask
        // the peer which AMA it leaves through before starting (fail closed).
        if let Some(c) = account.as_ref()
            && let Some(full) = crate::accounts::get(&st, &c.id).await
        {
            crate::accounts::verify_direct_egress(&st, &full)
                .await
                .map_err(ApiError::bad_request)?;
        }
    }
    let native = account.as_ref().and_then(|a| a.native.as_ref());
    if matches!(agent_id, "claude" | "claude_cli")
        && !account
            .as_ref()
            .is_some_and(|a| a.native.is_some() || a.endpoint.is_some())
    {
        return Err(ApiError::bad_request("Claude 只能在账号绑定的 AMA 上启动"));
    }
    if inherit_subscription
        && native.is_none()
        && !account
            .as_ref()
            .is_some_and(|a| a.endpoint.as_ref().is_some_and(|e| e.direct))
    {
        return Err(ApiError::bad_request("原订阅账号已变化，请重新选择"));
    }
    if req.queued_location_grant.is_some() {
        let queued_matches = match (native, req.queued_credential_tag.as_ref()) {
            (Some((_, tag)), Some(expected)) => tag == expected,
            (Some((_, tag)), None) => {
                !inherit_subscription
                    && account.as_ref().is_some_and(|a| {
                        req.queued_auto_credentials
                            .as_ref()
                            .and_then(|candidates| candidates.get(&a.id))
                            == Some(tag)
                    })
            }
            (None, expected) => expected.is_none(),
        };
        if !queued_matches {
            return Err(ApiError::bad_request(
                "排队消息缺少原订阅凭据绑定或该绑定已变化，请重新输入",
            ));
        }
    }
    let native_location = native
        .map(|_| {
            location_grant
                .as_deref()
                .ok_or_else(|| ApiError::bad_request("工作区位置授权已失效"))
        })
        .transpose()?;
    if let (Some(queued), Some(current)) = (&req.queued_location_grant, native_location)
        && queued != current
    {
        return Err(ApiError::bad_request(
            "排队后工作区的位置已变化，请在当前工作区重新输入消息",
        ));
    }
    let location_changed = prior.as_ref().is_some_and(|p| {
        (native.is_some() || p.claude_execution_node.is_some())
            && (p.claude_location_grant.is_none() || p.claude_location_grant != location_grant)
    });
    let execution_node = native.map(|(node, _)| node.as_str());
    let switched = prior.as_ref().is_some_and(|p| {
        let previous_runtime = if p.subscription && p.runtime_kind == "claude_cli" {
            "claude"
        } else {
            p.runtime_kind.as_str()
        };
        previous_runtime != agent_id
            || p.node != run_node
            || p.claude_execution_node.as_deref() != execution_node
    });
    let proxy_grant = match account.as_ref().filter(|a| a.proxy) {
        Some(a) => {
            let secret = crate::proxy::secret(&st, &a.id)
                .await
                .map_err(|e| ApiError(anyhow::anyhow!(e)))?;
            Some((a.id.clone(), secret))
        }
        None => None,
    };
    let credential_tag = native.map(|(_, tag)| tag.clone());
    if let Some((id, tag)) = replay_binding
        && (credential_tag.as_deref() != Some(tag.as_str())
            || account.as_ref().is_none_or(|a| a.id != id))
    {
        return Err(ApiError::bad_request(
            "原会话的订阅凭据已变化，已停止自动重试",
        ));
    }
    let proxy_env = match proxy_grant {
        Some((id, grant)) => {
            let port = crate::proxy::ensure_tunnel(&st, &run_node)
                .await
                .map_err(|e| ApiError(anyhow::anyhow!(e)))?;
            Some((port, id, grant))
        }
        None => None,
    };
    let credential_changed = agent_id == "claude"
        && prior.as_ref().is_some_and(|p| {
            matches!(p.runtime_kind.as_str(), "claude" | "claude_cli")
                && p.account_id.as_deref() == account.as_ref().map(|a| a.id.as_str())
                && p.claude_credential_tag != credential_tag
        });
    let crossed = match prior.as_ref().filter(|_| !switched) {
        Some(p) => {
            (agent_id == "claude"
                && (p.account_id.as_deref() != account.as_ref().map(|a| a.id.as_str())
                    || credential_changed))
                || crate::accounts::endpoint::base_of(&st, p.account_id.as_deref()).await
                    != account
                        .as_ref()
                        .and_then(|a| a.endpoint.as_ref())
                        .map(|e| e.base_url.clone())
        }
        None => false,
    };
    let switched = switched || crossed || location_changed;
    let resume_id = prior
        .as_ref()
        .filter(|_| !switched)
        .and_then(|p| p.provider_session_id.clone());
    let resume_at = prior
        .as_ref()
        .filter(|_| req.resume_at_last && resume_id.is_some())
        .and_then(|p| p.last_uuid.clone());
    req.resolve_inherited_access(
        native.is_some(),
        profile
            .as_ref()
            .and_then(|p| p.permission_mode.as_deref())
            .or_else(|| cfg.as_ref().and_then(|c| c.permission_mode.as_deref())),
    );
    let stored_request = serde_json::to_string(&req)
        .ok()
        .filter(|s| s.len() <= MAX_STORED_REQUEST);

    let session_id = SessionId::new();

    let thread_id = match (&prior, resume_id.is_some() || switched) {
        _ if location_changed => session_id.to_string(),
        (Some(p), true) => p.thread.clone(),
        _ => req
            .retry_thread
            .clone()
            .filter(|t| !t.is_empty())
            .or_else(|| named_thread.clone())
            .unwrap_or_else(|| session_id.to_string()),
    };
    if thread_id != session_id.to_string()
        && let Err(why) =
            crate::leftover::clear(&st, &id, &thread_id, req.job_target_session.is_none()).await
    {
        return Ok(Json(serde_json::json!({
            "admitted": false,
            "reason": why,
        })));
    }
    let inserted = sqlx::query(
        "INSERT INTO sessions (id, workspace_id, runtime_kind, status, created_at, agent_profile, thread_id,
                               account_id, account_auto, request, route, claude_credential_tag, claude_execution_node, claude_location_grant)
         SELECT ?1, ?2, ?4, 'running', ?3, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
         WHERE (?14 IS NULL OR EXISTS (SELECT 1 FROM workspaces WHERE id=?2 AND archived_at IS NULL AND claude_location_grant=?14))
           AND (?16 IS NULL OR EXISTS (SELECT 1 FROM sessions WHERE workspace_id=?2 AND COALESCE(thread_id,id)=?16))
           AND (?15 IS NULL OR EXISTS (
             SELECT 1 FROM sessions_at_current_location prev WHERE prev.id=?15
               AND prev.id=(SELECT id FROM sessions WHERE workspace_id=?2 AND COALESCE(thread_id,id)=?6
                            ORDER BY created_at DESC,rowid DESC LIMIT 1)
               AND prev.rewound_at IS NULL AND prev.account_id IS ?7
               AND (prev.runtime_kind=?4 OR (prev.runtime_kind='claude_cli' AND ?4='claude'))
               AND prev.claude_execution_node IS ?12 AND prev.claude_credential_tag IS ?11))",
    )
    .bind(session_id.to_string())
    .bind(&id)
    .bind(&now)
    .bind(agent_id)
    .bind(profile.as_ref().map(|p| p.id.clone()))
    .bind(&thread_id)
    .bind(account.as_ref().map(|a| a.id.clone()))
    .bind(i64::from(account.as_ref().is_some_and(|a| a.auto)))
    .bind(&stored_request)
    .bind(routed.as_ref().and_then(|d| serde_json::to_string(d).ok()))
    .bind(&credential_tag)
    .bind(execution_node)
    .bind(&location_grant)
    .bind(native_location.or(req.required_location_grant.as_deref()))
    .bind(req.job_target_session.map(|sid| sid.to_string()))
    .bind(named_thread.as_deref())
    .execute(st.db.pool())
    .await?;
    if inserted.rows_affected() != 1 {
        if req.job_target_session.is_some() {
            return Err(ApiError::bad_request(
                "后台任务的原会话、账号或工作区已变化",
            ));
        }
        if named_thread.is_some() {
            return Err(ApiError::bad_request(
                "原会话或工作区的位置已变化，请重新选择",
            ));
        }
        return Err(ApiError::bad_request("工作区位置已变化，请重新开始会话"));
    }
    super::model_choice::remember_turn(&st, &thread_id, agent_id, &chosen).await;

    let mut attempted: Option<crate::run::Ctx> = None;
    let result: ApiResult<Json<serde_json::Value>> = async {
        let host_automation = Some(blazar_hooks::HookContext {
            workspace: id.clone(),
            node: node.clone(),
            cwd: path.clone(),
            session_id: session_id.to_string(),
            tool_name: None,
            extra: Default::default(),
        });
        if let Some(ctx) = &host_automation && let Some(reason) = fire_hooks(
            &st,
            blazar_hooks::HookEvent::TurnStart,
            ctx.clone(),
            Some(transport_for(&node)),
        )
        .await
        {
            fail_start(&st, session_id, workspace_id, &reason).await?;
            return Ok(Json(serde_json::json!({
                "session_id": session_id.to_string(),
                "blocked_by_hook": reason,
            })));
        }

        let cwd = if local_brain {
            brain_dir(&st, &id)?
        } else {
            path.clone()
        };
        let handover = match prior.as_ref().filter(|_| switched && !credential_changed && !location_changed) {
            Some(p) => {
                crate::chat::preface_for_source(
                    &st,
                    &p.thread,
                    &now,
                    "Earlier turns were handled by another AI assistant; the workspace files reflect its changes.",
                    req.automatic_source_session,
                    native_location,
                )
                .await
            }
            None => String::new(),
        };
        let mut spec = SessionSpec::new(
            &cwd,
            format!(
                "{handover}{}",
                with_editor_context(&req.text, req.context_file.as_deref())
            ),
        );

        spec.disallowed_tools = req.disallowed_tools;
        spec.allowed_tools = req.allowed_tools;
        // Callers may hand over another agent's spelling (a Codex dispatcher
        // passes on `workspaceWrite`). Claude only takes its own modes, on the
        // CLI and on an AMA alike; Codex's are mapped when it is launched.
        spec.permission_mode = req.permission_mode.and_then(|mode| match agent_id {
            "claude" => blazar_runtime::permission::claude_mode(&mode).map(str::to_owned),
            _ => Some(mode),
        });

        spec.model = chosen
            .model
            .clone()
            .filter(|m| !m.is_empty() && super::model_choice::valid_model(m));
        spec.effort = chosen
            .effort
            .clone()
            .filter(|e| blazar_runtime::cli_runtime::EFFORTS.contains(&e.as_str()));
        spec.images = req.images.clone();
        spec.output_style = req
            .output_style
            .clone()
            .filter(|s| blazar_runtime::valid_style(s.trim()));
        spec.fast_mode = req.fast_mode;
        spec.thinking = req.thinking;
        spec.resume_at = resume_at;
        spec.env.extend(req.env);

        if native.is_some() {
            spec.model = spec.model.or_else(|| cfg.as_ref().and_then(|c| c.model.clone()));
            // The chat composer may send the saved automatic preference explicitly.
            if spec.permission_mode.as_deref() == Some("auto") {
                spec.permission_mode = Some("default".into());
            }
            // Older profiles may default to a broad local CLI mode. Never grant
            // those privileges on an AMA. Explicit requests are still validated.
            spec.permission_mode = spec.permission_mode.or_else(|| {
                profile.as_ref().and_then(|p| p.permission_mode.clone())
                    .or_else(|| cfg.as_ref().and_then(|c| c.permission_mode.clone()))
                    .filter(|mode| matches!(mode.as_str(), "default" | "plan" | "acceptEdits"))
            });
            spec.instructions = profile.as_ref().map(|p| p.instructions.clone())
                .filter(|s| !s.trim().is_empty());
        }
        {
            if !local_brain {
                for (k, v) in task_env_of(&st, &id)
                    .await
                    .ok()
                    .flatten()
                    .map(|te| te.env_vars())
                    .unwrap_or_default()
                {
                    spec.env.entry(k).or_insert(v);
                }
            }
            spec.env_unset.extend(INHERITED_API_ENV.iter().map(|k| (*k).to_owned()));
            if let Some(m) = crate::office::mcp_spec(&st).await {
                spec.mcp_servers.push(m);
            }
            let bot = match req.bot.as_deref() {
                Some(b) => crate::bots::get(&st, b).await,
                None => crate::bots::by_home(&st, &id).await,
            };
            let caller = bot.as_ref().map(|b| crate::bots::Caller {
                bot: b.id.clone(),
                handle: b.handle.clone(),
                role: b.role.clone(),
                session: Some(session_id.to_string()),
            });
            let children = crate::fleet::children_of(&st, &id).await;
            let mut can_ask = false;
            match crate::fleet::mcp_spec(
                &st,
                session_id,
                &run_node,
                assistant || !children.is_empty() || bot.is_some(),
                caller,
            )
            .await
            {
                Ok(Some(m)) => {
                    spec.mcp_servers.push(m);
                    spec.allowed_tools.extend(
                        crate::fleet::READ_ONLY_TOOLS
                            .iter()
                            .map(|t| format!("mcp__{}__{t}", blazar_mcp::fleet::SERVER_NAME)),
                    );
                    can_ask = true;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    target: "blazar::fleet",
                    "{run_node} 的调度回程没打通，这轮不挂调度工具: {error}"
                ),
            }

            if let Some(p) = &profile {
                let caps = crate::library::for_agent(&st, &p.id).await;
                apply_profile(&mut spec, p, caps);
            }
            if let Some(c) = &cfg {
                apply_runtime_config(&mut spec, c);
            }
            let mut brief = if assistant {
                super::assistant::briefing(&st).await
            } else {
                String::new()
            };
            if can_ask && !assistant && !crate::fleet::has_parent(&st, &id).await {
                if !brief.is_empty() {
                    brief.push_str("\n\n");
                }
                brief.push_str(crate::fleet::ASK_RULE);
                brief.push_str("\n\n");
                brief.push_str(crate::fleet::REPORT_RULE);
                for tool in ["ask_user", "close_ask", "report"] {
                    spec.allowed_tools.push(format!(
                        "mcp__{}__{tool}",
                        blazar_mcp::fleet::SERVER_NAME
                    ));
                }
            }
            let kids = crate::fleet::briefing(&id, &children);
            if !kids.is_empty() {
                if !brief.is_empty() {
                    brief.push_str("\n\n");
                }
                brief.push_str(&kids);
            }
            if let Some(b) = &bot {
                let block = crate::bots::briefing(&st, b).await;
                if !brief.is_empty() {
                    brief.push_str("\n\n");
                }
                brief.push_str(&block);
                spec.mcp_servers.extend(crate::bots::hands(&st, b).await);
            }
            if !brief.is_empty() {
                spec.instructions = Some(match spec.instructions.take() {
                    Some(i) => format!("{i}\n\n{brief}"),
                    None => brief,
                });
            }
            match account.as_ref().and_then(|a| a.endpoint.as_ref()) {
                Some(e) => {
                    let model = crate::accounts::endpoint::model_for(e, spec.model.as_deref());
                    crate::accounts::endpoint::apply(&mut spec.env, &mut spec.env_unset, e, &model);
                    if e.direct
                        && let Some(id) = account.as_ref().map(|a| a.id.clone())
                        && let Some(a) = crate::accounts::get(&st, &id).await
                        && let Some(dir) = a.config_dir
                        && let Ok(key) = std::fs::read_to_string(
                            std::path::Path::new(&dir).join(crate::accounts::KEY_FILE),
                        ) {
                        spec.env.insert("ANTHROPIC_AUTH_TOKEN".into(), key.trim().to_owned());
                    }
                    spec.model = Some(model);
                    spec.effort = None;
                    spec.fast_mode = None;
                }
                None => {}
            }
            if let Some((k, v)) = account.as_ref().and_then(|a| a.env.clone()) {
                if account.as_ref().is_some_and(|a| a.endpoint.is_some()) {
                    spec.env.insert(k, v);
                } else {
                    spec.env.entry(k).or_insert(v);
                }
            }
            if run_node != "local" {
                for (k, v) in crate::proxy::node_net_env(&st, &run_node).await {
                    spec.env.entry(k).or_insert(v);
                }
            }
            if let Some((port, account_id, secret)) = proxy_env {
                if agent_id == "codex" {
                    let remote =
                        crate::codex_proxy::prepare_remote(&st, &run_node, &account_id, port)
                            .await
                            .map_err(|e| ApiError(anyhow::anyhow!(e)))?;
                    spec.env.extend(remote.env);
                    spec.extra_args.extend(remote.args);
                } else {
                    crate::proxy::point_at_proxy(&mut spec.env, port, secret);
                }
                crate::proxy::bypass_loopback(&mut spec.env);
            }
            // Workspace shells often set http(s)_proxy for their own downloads.
            // Claude's endpoint is a loopback tunnel to ali → AMA and must never
            // be sent to that proxy; everything else keeps using it.
            let base_url = account
                .as_ref()
                .and_then(|a| a.endpoint.as_ref())
                .map(|e| e.base_url.as_str());
            if crate::proxy::needs_loopback_bypass(&spec.env, base_url) {
                crate::proxy::bypass_loopback(&mut spec.env);
            }
            if local_brain {
                let exe = std::env::current_exe()
                    .map_err(|e| ApiError(anyhow::anyhow!("Can't find this program's path to attach remote tools: {e}")))?;
                let mut args = vec![
                    blazar_mcp::remote::SUBCOMMAND.to_owned(),
                    "--node".into(),
                    node.clone(),
                    "--root".into(),
                    path.clone(),
                ];
                if !sees_images(agent_id, account.as_ref().and_then(|a| a.endpoint.as_ref())) {
                    args.push("--no-images".into());
                }
                spec.remote_hands = Some(blazar_runtime::RemoteHands {
                    node: node.clone(),
                    root: path.clone(),
                    command: exe.display().to_string(),
                    args,
                });
            }

        }

        if agent_id == "claude" && account.as_ref().is_none_or(|a| a.endpoint.is_none())
            && let Some(model) = spec.model.as_deref()
            && crate::accounts::endpoint::endpoint_only(&st, model).await
        {
            spec.model = None;
        }
        if matches!(agent_id, "claude" | "claude_cli") {
            // Claude leaves only through its AMA-backed base URL: no proxy,
            // key or OAuth token in its environment, inherited or injected.
            crate::proxy::guard_claude_env(&mut spec.env, &spec.env_files, &mut spec.env_unset)
                .map_err(ApiError::bad_request)?;
        }
        let transport = crate::run::detached_transport(&st, &run_node, false, &transport_for);
        let mut runtime = CliRuntime::by_id(transport.clone(), agent_id)
            .ok_or_else(|| ApiError(anyhow::anyhow!("Unknown agent: {agent_id}")))?;

        if let Some(p) = cfg.as_ref().and_then(|c| c.program_path.clone()) {
            runtime = runtime.with_program(p);
        }
        let needs_install = cfg.as_ref().and_then(|c| c.program_path.as_ref()).is_none()
            && run_node != "local"
            && ensure_installed(&st, &run_node, agent_id).await?;

        let interactive = runtime.interactive();
        let app_server = runtime.app_server();
        let acp = runtime.acp();
        let first_text = if acp {
            blazar_runtime::acp::first_text(&spec, resume_id.is_some())
        } else {
            spec.prompt.clone()
        };
        let first_images = spec.images.clone();
        let resume_pid = resume_id.clone().map(ProviderSessionId);
        let new_pid = resume_pid
            .is_none()
            .then(crate::run::new_provider_session_id);
        let plan =
            runtime.detached_plan(&spec, resume_pid.as_ref(), new_pid.as_ref().map(|p| p.0.as_str()));
        let owner: Option<OwnerLease> = None;

        if let Some((_,snap)) = crate::checkpoint::automatic_snapshot(&st, session_id).await {
            crate::checkpoint::record(&st, &id, snap, Some(&session_id.to_string()), Some(1), "").await;
        }
        let root = resolve_run_root(transport.clone(), &run_node).await?;
        let run = blazar_transport::detached::DetachedRun::attach(
            transport.clone(), root.join(session_id.to_string()).display().to_string(), session_id.to_string(),
        );
        sqlx::query(
            "UPDATE sessions SET run_dir = ?1, node = ?2, interactive = ?3,
                    provider_session_id = COALESCE(?4, provider_session_id), model_arg = ?6
             WHERE id = ?5",
        )
        .bind(&run.dir)
        .bind(&run_node)
        .bind(i64::from(interactive))
        .bind(new_pid.as_ref().or(resume_pid.as_ref()).map(|p| p.0.clone()))
        .bind(session_id.to_string())
        .bind(spec.model.as_deref())
        .execute(st.db.pool())
        .await?;

        let user_entry = NormalizedEntry {
            seq: 1,
            ts: Utc::now(),
            parent_tool_use_id: None,
            kind: blazar_core_types::EntryKind::UserMessage {
                text: with_image_note(&req.text, req.images.len()),
            },
        };
        st.db
            .append_event(session_id, workspace_id, &user_entry)
            .await?;
        st.emit(ServerEvent::Entry {
            workspace_id,
            session_id,
            entry: Box::new(user_entry),
        });
        let mut next_seq = 2;
        if location_changed {
            crate::routing::announce(&st, session_id, workspace_id, next_seq,
                "工作区位置已变化，本条消息已开始新对话。").await.map_err(ApiError)?;
            next_seq += 1;
        } else if credential_changed {
            crate::routing::announce(&st, session_id, workspace_id, next_seq,
                "本次凭据与上次会话的绑定无法匹配。Blazar 保留历史消息，Claude 将从本条消息开始新会话。")
                .await.map_err(ApiError)?;
            next_seq += 1;
        }
        if let Some(d) = routed.as_ref().filter(|d| !d.note.is_empty()) {
            crate::routing::announce(&st, session_id, workspace_id, next_seq, &d.note)
                .await
                .map_err(ApiError)?;
            next_seq += 1;
        }
        if needs_install {
            install_agent(&st, session_id, workspace_id, &run_node, agent_id, &mut next_seq).await?;
        }

        let live = Arc::new(crate::run::Live {
            run,
            interactive,
            state: tokio::sync::Mutex::new(crate::run::LiveState {
                next_seq,

                pending_user: u32::from(interactive && !is_slash_command(&req.text)),
                unreplayed: Vec::new(),
                user_no: 1,
                eof_sent: false,
                interrupt_requested: false,
                interrupted_at: None,
                bg: std::collections::HashSet::new(),
                idle: false,
                test_review_until: None,
                finished_at: None,
                app: crate::run::AppTurn {
                    enabled: app_server,
                    acp,
                    first: (app_server || acp).then(|| (first_text.clone(), first_images.clone())),
                    open: acp.then(|| blazar_runtime::acp::open_session(&spec, resume_id.as_deref())),
                    mode: spec.permission_mode.clone().filter(|_| acp || app_server),
                    model: spec.model.clone().filter(|_| acp),
                    ..crate::run::AppTurn::default()
                },
            }),
        });

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let ctx = crate::run::Ctx {
            st: st.clone(),
            sid: session_id,
            ws: workspace_id,
            node: run_node.clone(),
            live: live.clone(),
            runtime: Arc::new(runtime),
            host_automation,
        };
        attempted = Some(ctx.clone());
        blazar_transport::detached::DetachedRun::launch_in(
            transport,
            &root,
            &session_id.to_string(),
            &plan.spec,
            plan.first_input.as_deref(),
            plan.mode,
        )
        .await
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to start agent on {run_node}: {e}")))?;
        if let Some(owner) = owner {
            tokio::spawn(owner.serve());
        }
        crate::tasks::on_run_started(&st, &thread_id).await;
        st.services
            .spawn(crate::titles::maybe_title(st.clone(), session_id, workspace_id));
        crate::run::register(ctx, 0, Some(started_tx)).await;
        attempted = None;

        let mut activity = if req.wait_secs > 0 {
            match tokio::time::timeout(std::time::Duration::from_secs(req.wait_secs), started_rx).await
            {
                Ok(Ok(Ok(()))) => serde_json::json!({ "started": true }),
                Ok(Ok(Err(msg))) => serde_json::json!({
                    "started": false, "failed": true, "reason": msg,
                    "failure_class": blazar_core_types::FailureClass::classify(&msg),
                }),

                Ok(Err(_)) => serde_json::json!({
                    "started": false, "stalled": true, "reason": "The session ended before producing any events",
                }),
                Err(_) => serde_json::json!({
                    "started": false, "stalled": true,
                    "reason": format!("No agent activity within {} seconds (check that the CLI is installed, credentials, and network egress)",
                                      req.wait_secs),
                }),
            }
        } else {
            serde_json::json!({ "started": null })
        };

        if acp && let Some(model) = spec.model.as_deref() {
            activity["requested_model"] = serde_json::json!(model);
            activity["model_selection"] = serde_json::json!(match activity["started"].as_bool() {
                Some(true) => "confirmed",
                _ if activity["failed"] == true => "failed",
                _ => "pending",
            });
        }
        Ok(Json(serde_json::json!({
            "session_id": session_id.to_string(),
            "thread_id": thread_id,
            "resumed": resume_id.is_some(),
            "node": node,

            "brain": if native.is_some() { "account" } else if local_brain { "local" } else { "node" },
            "account": account.as_ref().map(|a| a.id.clone()),
            "run_node": &run_node,
            "activity": activity,

            "interactive": interactive,
        })))
    }
    .await;
    if let Err(error) = result {
        if let Some(ctx) = attempted
            && let Err(cleanup) = ctx.live.run.hard_kill().await
        {
            crate::run::register(ctx, 0, None).await;
            return Err(ApiError(anyhow::anyhow!(
                "{}; failed to stop the starting process: {cleanup}. The run record is kept and still being checked; don't start it again",
                error.message(),
            )));
        }
        if let Err(compensation) = fail_start(&st, session_id, workspace_id, &error.message()).await
        {
            return Err(ApiError(anyhow::anyhow!(
                "{}; failed to save the start failure: {}",
                error.message(),
                compensation.message()
            )));
        }
        return Err(error);
    }
    result
}

async fn resolve_run_root(
    transport: Arc<dyn blazar_transport::NodeTransport>,
    node: &str,
) -> ApiResult<std::path::PathBuf> {
    let output = transport
        .exec(
            blazar_transport::ExecSpec::new("bash")
                .arg("-lc")
                .arg("printf '__BLAZAR_RUNS_ROOT__ %s\\n' \"$HOME/.blazar/runs\""),
        )
        .await?
        .ok()?;
    let root = output
        .lines()
        .find_map(|line| line.strip_prefix("__BLAZAR_RUNS_ROOT__ "))
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            ApiError(anyhow::anyhow!(
                "Couldn't determine the run directory on {node}"
            ))
        })?;
    Ok(root)
}

async fn fail_start(st: &Shared, sid: SessionId, ws: WorkspaceId, message: &str) -> ApiResult<()> {
    let mut tx = st.db.pool().begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE sessions SET status = 'failed' WHERE id = ?1")
        .bind(sid.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE workspaces SET activity = 'idle' WHERE id = ?1")
        .bind(ws.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let entry = NormalizedEntry {
        seq: st.db.max_seq(sid).await? + 1,
        ts: Utc::now(),
        parent_tool_use_id: None,
        kind: blazar_core_types::EntryKind::Finished(blazar_core_types::Outcome::Failed {
            message: message.to_owned(),
        }),
    };
    st.db.append_event(sid, ws, &entry).await?;
    crate::failures::record(st, sid).await;
    st.emit(ServerEvent::Entry {
        workspace_id: ws,
        session_id: sid,
        entry: Box::new(entry),
    });
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(())
}

pub(crate) fn brain_dir(st: &Shared, workspace: &str) -> ApiResult<String> {
    let base = st
        .mesh_ctx
        .staging_dir
        .parent()
        .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf);
    let dir = base.join("brain").join(workspace);
    std::fs::create_dir_all(&dir).map_err(|e| {
        ApiError(anyhow::anyhow!(
            "Failed to create the local placeholder directory: {e}"
        ))
    })?;
    Ok(dir.display().to_string())
}

#[cfg(test)]
#[path = "sessions_configuration_tests.rs"]
mod configuration_tests;

#[cfg(test)]
#[path = "sessions_start_tests.rs"]
mod startup_tests;
