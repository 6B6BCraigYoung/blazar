use std::sync::Arc;

use axum::Router;
use axum::routing::{delete, get, post, put};

use super::{
    AppState, accounts, agents, analytics, api, asset, auth, autopilot, bots, catalog, chat,
    checkpoint, failures, git, inbox, library, mesh, model_list, office, remote_cli, review,
    routing, rules, scopes, scripts, sims, skillhub, snippets, tasks, titles, v2_redirect, web,
};

pub fn build_router(st: Arc<AppState>) -> Router {
    let router = Router::new();
    #[cfg(unix)]
    let router = router.merge(api::workspace_tests::routes());
    router
        .route("/", get(web))
        .route(
            "/v2",
            get(|| async { axum::response::Redirect::permanent("/") }),
        )
        .route(
            "/v2/",
            get(|| async { axum::response::Redirect::permanent("/") }),
        )
        .route("/v2/{*path}", get(v2_redirect))
        .route("/vendor/{*path}", get(asset))
        .route("/img/{*path}", get(asset))
        .route("/api/state", get(api::get_state))
        .route("/api/client/panic", post(api::report_panic))
        .route("/api/client/log", post(api::report_client))
        .route("/api/dev/ui", post(crate::ui_driver::command))
        .route("/api/dev/ui/{id}", post(crate::ui_driver::result))
        .route("/api/agents", get(api::list_agents))
        .route("/api/runtimes", get(api::runtimes))
        .route("/api/runtimes/{id}/models", get(api::runtime_models))
        .route(
            "/api/model-defaults",
            get(api::get_model_defaults).put(api::put_model_default),
        )
        .route("/api/runtimes/{id}/install", post(remote_cli::install_here))
        .route("/api/runtimes/claude/catalog", get(catalog::claude_catalog))
        .route(
            "/api/agent-profiles",
            get(agents::list).post(agents::create),
        )
        .route(
            "/api/agent-profiles/{id}",
            get(agents::detail)
                .put(agents::update)
                .delete(agents::delete),
        )
        .route("/api/agent-profiles/{id}/archive", post(agents::archive))
        .route("/api/agent-profiles/{id}/restore", post(agents::restore))
        .route(
            "/api/agent-profiles/{id}/cancel-runs",
            post(agents::cancel_runs),
        )
        .route(
            "/api/agent-profiles/{id}/duplicate",
            post(agents::duplicate),
        )
        .route("/api/nodes/{name}/probe", post(api::probe_node))
        .route(
            "/api/nodes/{name}/claude-link",
            post(api::check_claude_link),
        )
        .route("/api/nodes/{name}/agents", get(api::node_agents))
        .route("/api/nodes/{name}/browse", get(api::browse_node))
        .route("/api/nodes/{name}/mkdir", post(api::mkdir_node))
        .route("/api/workspaces/{id}/copy", post(api::workspace_copy))
        .route(
            "/api/workspaces/{id}/children",
            post(api::create_child_workspace),
        )
        .route(crate::fleet::PATH, post(crate::fleet::mcp_http))
        .route(
            "/api/agent-configs",
            get(api::list_agent_configs).post(api::upsert_agent_config),
        )
        .route(
            "/api/agent-configs/permissions",
            get(api::permission_defaults),
        )
        .route("/api/agent-configs/{id}", delete(api::delete_agent_config))
        .route("/api/hooks", get(api::list_hooks).post(api::create_hook))
        .route("/api/hooks/{id}", delete(api::delete_hook))
        .route("/api/mesh/refresh", post(api::refresh_mesh))
        .route(
            "/api/ssh-hosts",
            get(api::list_ssh_hosts).post(api::add_ssh_hosts),
        )
        .route("/api/ssh-hosts/{name}", delete(api::remove_ssh_node))
        .route("/api/mesh/local", get(mesh::local))
        .route("/api/mesh/external-rpc", put(mesh::set_external_rpc))
        .route("/api/mesh/topology", get(mesh::topology))
        .route("/api/mesh/join/preview", post(mesh::preview))
        .route("/api/mesh/join", post(mesh::join).delete(mesh::dismiss))
        .route("/api/mesh/leave", post(mesh::leave))
        .route(
            "/api/mesh/config",
            get(mesh::config_get).put(mesh::config_apply),
        )
        .route("/api/mesh/config/preview", post(mesh::config_preview))
        .route(
            "/api/mesh/issuer",
            get(mesh::issuer)
                .put(mesh::set_issuer)
                .delete(mesh::clear_issuer),
        )
        .route(
            "/api/mesh/invites",
            get(mesh::list_invites).post(mesh::issue),
        )
        .route("/api/mesh/invites/{id}", delete(mesh::revoke))
        .route("/api/nodes/health", get(api::node_health))
        .route("/api/hub/health", get(api::hub_health))
        .route("/api/nodes/roles", put(api::set_node_roles))
        .route(
            "/api/workspaces",
            get(api::list_workspaces).post(api::create_workspace),
        )
        .route("/api/nodes", get(api::list_nodes))
        .route(
            "/api/assistant",
            get(api::get_assistant).post(api::open_assistant),
        )
        .route("/api/workspaces/isolated", post(api::create_isolated))
        .route("/api/workspaces/clone", post(api::clone_workspace))
        .route("/api/workspaces/{id}/push", post(api::push_workspace))
        .route("/api/nodes/{name}/branches", get(api::list_branches))
        .route("/api/nodes/{name}/leftovers", get(api::node_leftovers))
        .route("/api/approvals", get(api::list_approvals))
        .route("/api/approvals/{id}", post(api::decide_approval))
        .route("/api/sessions/{id}/input", post(api::session_input))
        .route("/api/sessions/{id}/control", post(api::session_control))
        .route("/api/sessions/{id}/denials", post(api::decide_denial))
        .route("/api/workspaces/{id}/checkpoints", get(checkpoint::list))
        .route(
            "/api/workspaces/{id}/sessions",
            get(api::workspace_sessions),
        )
        .route(
            "/api/workspaces/{id}/sessions/{thread}",
            delete(api::delete_thread),
        )
        .route("/api/sessions/{id}/title", put(titles::rename))
        .route("/api/tasks", get(tasks::list).post(tasks::create))
        .route(
            "/api/tasks/{id}",
            get(tasks::detail).put(tasks::update).delete(tasks::delete),
        )
        .route("/api/tasks/{id}/start", post(tasks::start))
        .route("/api/tasks/{id}/comments", post(tasks::comment))
        .route("/api/checkpoints/{id}/restore", post(checkpoint::restore))
        .route("/api/nodes/{name}/sweep", post(api::sweep_node))
        .route("/api/projects/board", get(api::project_board))
        .route(
            "/api/workspaces/tidy",
            get(api::tidy_preview).post(api::tidy_apply),
        )
        .route(
            "/api/workspaces/{id}",
            delete(api::delete_workspace).patch(api::update_workspace),
        )
        .route("/api/workspaces/{id}/pause", post(api::pause_workspace))
        .route("/api/workspaces/{id}/resume", post(api::resume_workspace))
        .route("/api/workspaces/{id}/commit", post(api::commit_workspace))
        .route("/api/workspaces/{id}/destroy", post(api::destroy_workspace))
        .route("/api/workspaces/{id}/tree", get(api::workspace_tree))
        .route("/api/workspaces/{id}/ls", get(api::workspace_ls))
        .route("/api/workspaces/{id}/raw", get(api::workspace_raw))
        .route("/api/images/{name}", get(crate::images::serve))
        .route(
            "/api/workspaces/{id}/download",
            get(api::workspace_download),
        )
        .route(
            "/api/workspaces/{id}/file",
            get(api::workspace_file).put(api::workspace_file_write),
        )
        .route("/api/workspaces/{id}/rename", post(api::workspace_rename))
        .route(
            "/api/workspaces/{id}/relocate",
            post(api::relocate_workspace),
        )
        .route("/api/workspaces/{id}/remove", post(api::workspace_remove))
        .route("/api/workspaces/{id}/diff", get(api::workspace_diff))
        .route("/api/workspaces/{id}/discard", post(git::discard::discard))
        .route(
            "/api/workspaces/{id}/discard/{token}/restore",
            post(git::discard::restore),
        )
        .route(
            "/api/workspaces/{id}/review-comments",
            get(review::list).post(review::save).delete(review::clear),
        )
        .route(
            "/api/workspaces/{id}/review-comments/{cid}",
            delete(review::delete_one),
        )
        .route(
            "/api/autopilots",
            get(autopilot::list).post(autopilot::create),
        )
        .route("/api/autopilots/preview", post(autopilot::preview))
        .route(
            "/api/autopilots/{id}",
            get(autopilot::detail)
                .put(autopilot::update)
                .delete(autopilot::delete),
        )
        .route("/api/autopilots/{id}/run", post(autopilot::run_now))
        .route(
            "/api/autopilots/{id}/webhook",
            post(autopilot::rotate_webhook).delete(autopilot::disable_webhook),
        )
        .route("/api/webhooks/{token}", post(autopilot::hook))
        .route(
            "/api/workspaces/{id}/scripts",
            get(scripts::get).put(scripts::put),
        )
        .route(
            "/api/workspaces/{id}/scripts/{kind}/run",
            post(scripts::run),
        )
        .route("/api/workspaces/{id}/script-runs", get(scripts::runs))
        .route("/api/workspaces/{id}/dev", get(scripts::dev_get))
        .route("/api/loopback-ports", get(scripts::loopback_ports))
        .route("/api/workspaces/{id}/dev/start", post(scripts::dev_start))
        .route("/api/workspaces/{id}/dev/stop", post(scripts::dev_stop))
        .route(
            "/api/skills",
            get(library::skills).post(library::create_skill),
        )
        .route(
            "/api/skills/import",
            get(library::import_scan).post(library::import),
        )
        .route("/api/skills/market/providers", get(skillhub::providers))
        .route("/api/skills/market/key", put(skillhub::set_key))
        .route("/api/skills/market/search", get(skillhub::search))
        .route("/api/skills/market/repo", get(skillhub::repo))
        .route("/api/skills/market/preview", post(skillhub::preview))
        .route("/api/skills/market/install", post(skillhub::install))
        .route(
            "/api/skills/{id}",
            get(library::skill).delete(library::delete_skill),
        )
        .route(
            "/api/skills/{id}/files",
            put(library::put_file).delete(library::delete_file),
        )
        .route(
            "/api/mcp-servers",
            get(library::mcp_list).post(library::mcp_create),
        )
        .route(
            "/api/mcp-servers/{id}",
            put(library::mcp_update).delete(library::mcp_delete),
        )
        .route(
            "/api/agent-profiles/{id}/capabilities",
            get(library::agent_caps).put(library::set_agent_caps),
        )
        .route(
            "/api/settings",
            get(office::get_prefs).put(office::put_prefs),
        )
        .route("/api/about", get(office::about))
        .route("/api/update", get(office::update::update))
        .route("/api/export", get(crate::transfer::export_handler))
        .route(
            "/api/import",
            post(crate::transfer::import_handler).layer(axum::extract::DefaultBodyLimit::max(
                blazar_core_types::transfer::MAX_IMPORT_BYTES,
            )),
        )
        .route("/api/office/lark", get(office::lark_status))
        .route("/api/office/lark/settings", put(office::put_lark_settings))
        .route("/api/office/lark/run", post(office::lark_run))
        .route("/api/office/lark/calls", get(office::lark_calls))
        .route("/api/office/github", get(office::github_status))
        .route("/api/office/obsidian", get(office::obsidian::status))
        .route(
            "/api/office/obsidian/settings",
            put(office::obsidian::put_settings),
        )
        .route("/api/office/obsidian/note", post(office::obsidian::note))
        .route(
            "/api/tasks/{id}/obsidian-note",
            post(office::obsidian::task_note),
        )
        .route("/api/office/{app}/connect", post(office::connect::start))
        .route("/api/office/{app}/job", get(office::connect::job))
        .route(
            "/api/office/{app}/job/cancel",
            post(office::connect::cancel),
        )
        .route("/api/office/lark/test-notify", post(office::test_notify))
        .route("/api/tasks/{id}/lark-doc", post(office::task_doc))
        .route("/api/inbox", get(inbox::list).post(inbox::mark))
        .route("/api/inbox/count", get(inbox::count))
        .route("/api/inbox/seen/{thread}", post(inbox::seen_thread))
        .route("/api/inbox/{id}/resolve", post(inbox::resolve_one))
        .route("/api/asks", post(api::create_ask))
        .route("/api/reports", post(api::create_report))
        .route("/api/asks/{id}/answer", post(api::answer_ask))
        .route("/api/asks/{id}/close", post(api::close_ask))
        .route("/api/approval-rules", get(rules::list).post(rules::create))
        .route(
            "/api/approval-scopes",
            get(scopes::list).post(scopes::request),
        )
        .route("/api/approval-scopes/{id}", delete(scopes::revoke))
        .route(
            "/api/approval-rules/{id}",
            put(rules::toggle).delete(rules::delete),
        )
        .route("/api/snippets", get(snippets::list).post(snippets::create))
        .route(
            "/api/snippets/{id}",
            put(snippets::update).delete(snippets::delete),
        )
        .route(
            "/api/workspaces/{id}/queue",
            get(chat::list).put(chat::put_bound),
        )
        .route("/api/workspaces/{id}/queue/{qid}", delete(chat::remove))
        .route("/api/workspaces/{id}/queue/{qid}/steer", post(chat::steer))
        .route(
            "/api/workspaces/{id}/queue/{qid}/send",
            post(chat::send_now),
        )
        .route("/api/workspaces/{id}/retry", post(chat::retry))
        .route(
            "/api/workspaces/{id}/failure/handled",
            post(failures::mark_handled),
        )
        .route("/api/workspaces/{id}/wait", get(chat::wait))
        .route("/api/analytics", get(analytics::overview))
        .route("/api/workspaces/{id}/git", get(git::status))
        .route("/api/workspaces/{id}/git/branches", get(git::branches))
        .route("/api/workspaces/{id}/git/describe", post(git::describe))
        .route("/api/workspaces/{id}/git/{op}", post(git::op))
        .route("/api/workspaces/{id}/pr", get(git::pr))
        .route("/api/workspaces/{id}/history", get(api::workspace_history))
        .route("/api/workspaces/{id}/glance", get(api::workspace_glance))
        .route("/api/workspaces/{id}/prompt", post(api::prompt))
        .route("/api/workspaces/{id}/account-prompt", post(api::prompt))
        .route(
            "/api/workspaces/{id}/models",
            get(api::get_model_choices).put(api::put_model_choice),
        )
        .route(
            "/api/workspaces/{id}/model-list",
            get(model_list::workspace_models),
        )
        .route("/api/workspaces/{id}/context", get(api::get_context))
        .route("/api/workspaces/{id}/context/{kind}", put(api::put_context))
        .route("/api/sessions/{id}/events", get(api::session_events))
        .route("/api/sessions/{id}/interrupt", post(api::interrupt))
        .route(
            "/api/sessions/{id}/end-background",
            post(api::end_background),
        )
        .route("/api/usage", get(api::usage))
        .route("/api/accounts", get(accounts::list).post(accounts::create))
        .route("/api/accounts/mode", put(accounts::set_mode))
        .route(
            "/api/accounts/global",
            get(accounts::global_get).put(accounts::global_put),
        )
        .route("/api/accounts/check", post(accounts::check_all))
        .route(
            "/api/routing",
            get(routing::get_settings).put(routing::put_settings),
        )
        .route(
            "/api/routing/key",
            put(routing::put_key).delete(routing::delete_key),
        )
        .route("/api/routing/test", post(routing::test))
        .route("/api/routing/resolve", post(routing::resolve_query))
        .route("/api/accounts/quota", post(accounts::quota_all))
        .route(
            "/api/accounts/endpoint-test",
            post(accounts::endpoint::test),
        )
        .route("/api/sims", get(sims::list))
        .route("/api/sims/{sw}/scan", post(sims::scan))
        .route("/api/sims/{sw}/path/{node}", put(sims::set_path))
        .route("/api/sims/{sw}/launch", post(sims::launch))
        .route("/api/sims/{sw}/install", post(sims::install::start))
        .route("/api/sims/{sw}/install/{node}", get(sims::install::status))
        .route(
            "/api/sims/{sw}/install/{node}/cancel",
            post(sims::install::cancel),
        )
        .route("/api/sims/launches/{id}", delete(sims::remove))
        .route("/api/sims/launches/{id}/stop", post(sims::stop))
        .route("/api/sims/launches/{id}/log", get(sims::log))
        .route(
            "/api/sims/display/{node}/virtual",
            post(sims::display::start_virtual),
        )
        .route(
            "/api/sims/display/setup-script",
            get(sims::display::setup_script_route),
        )
        .route("/api/sims/stream/ws", get(sims::stream::ws))
        .route(
            "/api/accounts/{id}",
            put(accounts::update).delete(accounts::remove),
        )
        .route("/api/accounts/{id}/check", post(accounts::check_one))
        .route("/api/accounts/{id}/verify", post(accounts::verify_one))
        .route("/api/accounts/{id}/token", put(accounts::set_token))
        .route(
            "/api/accounts/{id}/native-recovery",
            post(accounts::recover_native),
        )
        .route("/api/accounts/{id}/quota", post(accounts::quota))
        .route(
            "/api/accounts/{id}/models/{model}",
            delete(accounts::clear_model_block),
        )
        .route("/api/accounts/{id}/login/ws", get(accounts::login_ws))
        .route(
            "/api/nodes/{name}/login/{runtime}/ws",
            get(accounts::node_login_ws),
        )
        .route("/api/nodes/{name}/hubs", get(api::node_hubs))
        .route("/api/nodes/{name}/hubs/mode", put(api::node_hub_mode))
        .route("/api/nodes/{name}/cli-versions", get(remote_cli::versions))
        .route(
            "/api/nodes/{name}/update/{runtime}",
            post(remote_cli::update),
        )
        .route("/api/workspaces/{id}/detail", get(api::workspace_detail))
        .route("/api/workspaces/{id}/shell", post(api::workspace_shell))
        .route("/api/bots/spawn", post(bots::api::spawn_bot))
        .route(
            "/api/bots",
            get(bots::api::list_bots).post(bots::api::create_bot),
        )
        .route(
            "/api/bots/{id}",
            get(bots::api::get_bot)
                .put(bots::api::update_bot)
                .delete(bots::api::archive_bot),
        )
        .route("/api/bots/{id}/status", get(bots::api::bot_status))
        .route("/api/bots/{id}/pause", post(bots::api::pause_bot))
        .route("/api/bots/{id}/promote", post(bots::api::promote_bot))
        .route("/api/bots/{id}/restore", post(bots::api::restore_bot))
        .route("/api/bots/{id}/resume", post(bots::api::resume_bot))
        .route(
            "/api/bots/{id}/mail",
            get(bots::api::mailbox).post(bots::api::send_mail),
        )
        .route("/api/bots/{id}/threads", post(bots::api::open_thread))
        .route(
            "/api/bots/{id}/threads/{tid}/close",
            post(bots::api::close_thread),
        )
        .route("/api/fleet/status", get(bots::api::fleet_status))
        .route("/api/mail/{id}", get(bots::api::get_mail))
        .route("/api/mail/{id}/reply", post(bots::api::reply_mail))
        .route("/api/mail/{id}/wait", get(bots::api::wait_mail))
        .route(
            "/api/jobs",
            get(bots::api::list_jobs).post(bots::api::spawn_job),
        )
        .route("/api/alert-rules", get(bots::rules::list))
        .route("/api/jobs/register", post(bots::api::register_job))
        .route("/api/jobs/{id}", get(bots::api::get_job))
        .route("/api/jobs/{id}/log", get(bots::api::job_log))
        .route("/api/jobs/{id}/kill", post(bots::api::kill_job))
        .route("/api/facts", get(bots::api::list_facts))
        .route("/api/facts/report", post(bots::api::report_facts))
        .route(
            "/api/facts/token",
            get(bots::api::get_report_token).post(bots::api::rotate_report_token),
        )
        .route(
            "/api/facts/{*key}",
            get(bots::api::get_fact)
                .put(bots::api::put_fact)
                .delete(bots::api::delete_fact),
        )
        .route(
            "/api/claims",
            get(bots::api::list_claims).post(bots::api::create_claim),
        )
        .route("/api/claims/{id}", delete(bots::api::release_claim))
        .route(
            "/api/memories",
            get(bots::api::list_memories).post(bots::api::write_memory),
        )
        .route(
            "/api/memories/{id}",
            get(bots::api::get_memory).delete(bots::api::archive_memory),
        )
        .route("/api/search", get(api::search))
        .route("/api/workspaces/{id}/terminal/ws", get(api::terminal_ws))
        .route("/api/ws", get(api::ws_handler))
        .route("/api/events/head", get(api::event_head))
        .nest(
            "/ws",
            Router::new()
                .route("/api/ws", get(api::ws_handler))
                .route("/api/workspaces/{id}/terminal/ws", get(api::terminal_ws))
                .route("/api/accounts/{id}/login/ws", get(accounts::login_ws))
                .route(
                    "/api/nodes/{name}/login/{runtime}/ws",
                    get(accounts::node_login_ws),
                )
                .route("/api/sims/stream/ws", get(sims::stream::ws)),
        )
        .fallback(web)
        .layer(axum::middleware::from_fn_with_state(
            st.clone(),
            auth::guard,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(st)
}
