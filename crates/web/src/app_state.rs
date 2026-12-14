use std::collections::HashMap;

mod notification_policy;

use blazar_core_types::api::{ServerEvent, StateSnapshot, WorkspaceView};
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::Value;

use crate::alerts;
use crate::api;
use crate::fmt;
use crate::realtime::Bus;
use crate::refresh_gate::{RefreshGate, refresh};
use crate::storage;

const SEEN_KEY: &str = "blazar.seen.v1";

#[derive(Clone, Copy)]
pub struct AppData {
    pub state: RwSignal<Option<StateSnapshot>>,
    pub state_error: RwSignal<Option<String>>,
    pub inbox_unread: RwSignal<u64>,
    pub inbox: RwSignal<Vec<Value>>,
    /// One lock per decision across the rail, popover and open conversation.
    pub ask_gate: RwSignal<crate::action_gate::ActionGate>,
    inbox_seen: StoredValue<Option<std::collections::HashSet<String>>>,
    pub rail_shown: RwSignal<bool>,
    pub tasks_review: RwSignal<usize>,
    pub autopilots_active: RwSignal<usize>,
    pub jobs_running: RwSignal<usize>,
    pub agents_n: RwSignal<usize>,
    pub skills_n: RwSignal<usize>,
    pub runtimes_n: RwSignal<usize>,
    pub bots: RwSignal<Vec<Value>>,
    pub chats: RwSignal<api::Assistant>,
    chats_refresh: StoredValue<bool>,
    state_fetch: StoredValue<RefreshGate>,
    chats_fetch: StoredValue<RefreshGate>,
    inbox_fetch: StoredValue<RefreshGate>,
    runtimes_fetch: StoredValue<RefreshGate>,
    pub seen: RwSignal<HashMap<String, String>>,
    pub current_ws: RwSignal<Option<String>>,
    pub selected_ws: RwSignal<Option<String>>,
    pub inspect_ws: RwSignal<Option<String>>,
    pub new_ws: RwSignal<bool>,
    /// 「处理下一件事」asked for the console rail's first card that needs you, focused and open.
    pub needs_focus: RwSignal<bool>,
    /// The Needs you sheet opened from the sidebar, on pages without the console rail.
    pub needs_open: RwSignal<bool>,
    pub new_ws_node: RwSignal<Option<String>>,
    pub new_ws_parent: RwSignal<Option<(String, String)>>,
    pub palette: RwSignal<bool>,
    pub side_collapsed: RwSignal<bool>,
    pub side_rail: RwSignal<bool>,
    pub settings_from: RwSignal<String>,
    pub alerts_open: RwSignal<bool>,
    pub alerts_rev: RwSignal<u32>,
}

pub fn is_top(w: &WorkspaceView, all: &[WorkspaceView]) -> bool {
    let Some(first) = w.parent.as_deref() else {
        return true;
    };
    let mut seen = vec![w.id.as_str()];
    let mut parent = Some(first);
    while let Some(p) = parent {
        match all.iter().find(|x| x.id == p) {
            None => return p == first,
            Some(x) if seen.contains(&x.id.as_str()) => return true,
            Some(x) => {
                seen.push(&x.id);
                parent = x.parent.as_deref();
            }
        }
    }
    false
}

pub fn tree_order(all: &[WorkspaceView]) -> Vec<(usize, WorkspaceView)> {
    let mut out: Vec<(usize, WorkspaceView)> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut stack: Vec<(usize, &WorkspaceView)> = all
        .iter()
        .filter(|w| is_top(w, all))
        .rev()
        .map(|w| (0, w))
        .collect();
    while let Some((depth, w)) = stack.pop() {
        if !seen.insert(w.id.as_str()) {
            continue;
        }
        out.push((depth, w.clone()));
        stack.extend(
            all.iter()
                .filter(|c| c.parent.as_deref() == Some(w.id.as_str()))
                .rev()
                .map(|c| (depth + 1, c)),
        );
    }
    for w in all {
        if !seen.contains(w.id.as_str()) {
            out.push((0, w.clone()));
        }
    }
    out
}

pub fn indented_label(depth: usize, w: &WorkspaceView) -> String {
    let label = crate::fmt::ws_label(&w.name, &w.node);
    if depth == 0 {
        label
    } else {
        format!("{}↳ {label}", "\u{3000}".repeat(depth - 1))
    }
}

pub fn use_app() -> AppData {
    expect_context::<AppData>()
}

impl AppData {
    pub fn workspaces(self) -> Vec<WorkspaceView> {
        self.state
            .with(|s| s.as_ref().map(|s| s.workspaces.clone()).unwrap_or_default())
    }

    pub fn top_workspaces(self) -> Vec<WorkspaceView> {
        self.state.with(|s| {
            s.as_ref()
                .map(|s| {
                    s.workspaces
                        .iter()
                        .filter(|w| is_top(w, &s.workspaces))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    pub fn in_tree_order(self) -> Vec<(usize, WorkspaceView)> {
        self.state.with(|s| {
            s.as_ref()
                .map(|s| tree_order(&s.workspaces))
                .unwrap_or_default()
        })
    }

    pub fn needs_you(self, w: &WorkspaceView) -> bool {
        w.activity == "awaiting_approval"
            || self
                .children_of(&w.id)
                .iter()
                .any(|c| c.activity == "awaiting_approval")
    }

    /// This workspace or one below it waits on you. Child workspaces are not
    /// listed in the sidebar, so the top-level badge carries their state.
    pub fn attention(self, w: &WorkspaceView) -> bool {
        self.state.with(|s| {
            s.as_ref().is_some_and(|s| {
                crate::home_rows::family_needs_you(w, &s.workspaces, &|x| self.shown_activity(x))
            })
        }) || self.needs_you(w)
    }

    pub fn attention_count(self) -> usize {
        let top = self.top_workspaces();
        top.iter().filter(|w| self.attention(w)).count()
    }

    pub fn children_of(self, id: &str) -> Vec<WorkspaceView> {
        self.state.with(|s| {
            s.as_ref()
                .map(|s| {
                    s.workspaces
                        .iter()
                        .filter(|w| w.parent.as_deref() == Some(id))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    pub fn workspace(self, id: &str) -> Option<WorkspaceView> {
        self.state.with(|s| {
            s.as_ref().and_then(|s| {
                s.workspaces
                    .iter()
                    .chain(s.assistant.as_ref())
                    .find(|w| w.id == id)
                    .cloned()
            })
        })
    }

    pub fn assistant(self) -> Option<WorkspaceView> {
        self.state
            .with(|s| s.as_ref().and_then(|s| s.assistant.clone()))
    }

    pub fn is_assistant(self, id: &str) -> bool {
        self.state.with(|s| {
            s.as_ref()
                .and_then(|s| s.assistant.as_ref())
                .is_some_and(|w| w.id == id)
        })
    }

    pub fn inbox_items(self) -> Vec<crate::pages::inbox::Item> {
        let assistant = self.assistant().map(|w| w.id);
        self.inbox.with(|l| {
            l.iter()
                .map(|it| crate::pages::inbox::item_of(it, assistant.as_deref()))
                .collect()
        })
    }

    pub fn pending_count(self) -> usize {
        self.inbox.with(|l| {
            l.iter()
                .filter(|it| crate::pages::inbox::item_of(it, None).needs_you())
                .count()
        })
    }

    pub(crate) fn load_inbox(self) {
        spawn_local(refresh(self.inbox_fetch, move || async move {
            let Ok(v) = api::get::<Value>("/api/inbox?filter=all").await else {
                return;
            };
            let _ = self.inbox_unread.try_set(v["unread"].as_u64().unwrap_or(0));
            let items = v["items"].as_array().cloned().unwrap_or_default();
            let ids: std::collections::HashSet<String> = items
                .iter()
                .filter_map(|it| it["id"].as_str().map(str::to_owned))
                .collect();
            let fresh: Vec<Value> = match self.inbox_seen.try_get_value().flatten() {
                Some(seen) => items
                    .iter()
                    .filter(|it| {
                        it["read"].as_bool() != Some(true)
                            && it["id"].as_str().is_some_and(|id| !seen.contains(id))
                    })
                    .cloned()
                    .collect(),
                None => Vec::new(),
            };
            let _ = self.inbox_seen.try_set_value(Some(ids));
            let _ = self.inbox.try_set(items);
            if !fresh.is_empty() && !self.rail_shown.try_get_untracked().unwrap_or(true) {
                let assistant = self.assistant().map(|w| w.id);
                crate::components::popups::arrived(
                    fresh
                        .iter()
                        .map(|it| crate::pages::inbox::item_of(it, assistant.as_deref()))
                        .collect(),
                );
            }
        }));
    }

    pub fn load_chats(self) {
        spawn_local(refresh(self.chats_fetch, move || async move {
            if let Ok(a) = api::get::<api::Assistant>("/api/assistant").await {
                let _ = self.chats.try_set(a);
            }
        }));
    }

    fn load_chats_soon(self) {
        if self.chats_refresh.get_value() {
            return;
        }
        self.chats_refresh.set_value(true);
        gloo_timers::callback::Timeout::new(400, move || {
            let _ = self.chats_refresh.try_set_value(false);
            self.load_chats();
        })
        .forget();
    }

    pub fn node_unreachable(self, node: &str) -> bool {
        node != "local"
            && self.state.with(|s| {
                s.as_ref()
                    .and_then(|s| s.nodes.iter().find(|n| n.name == node))
                    .is_some_and(|n| n.status != "online")
            })
    }

    /// Whether a machine is known to be online right now.
    pub fn node_online(self, node: &str) -> bool {
        self.node_view(node).is_some_and(|n| n.status == "online")
    }

    fn node_view(self, node: &str) -> Option<blazar_core_types::api::NodeView> {
        self.state.with(|s| {
            s.as_ref()
                .and_then(|s| s.nodes.iter().find(|n| n.name == node).cloned())
        })
    }

    /// 机器对这个工作区来说是连着、在重连（活还在那边跑）还是连不上。
    /// `hub_reconnecting`：hub 说这个会话的机器在重连（见 [`crate::link_state::hub_says_reconnecting`]）；
    /// hub 没说时按“在跑而机器离线”自己推断。
    pub fn node_link(
        self,
        node: &str,
        running: bool,
        hub_reconnecting: bool,
    ) -> crate::link_state::NodeLink {
        let status = self.node_view(node).map(|n| n.status);
        crate::link_state::node_link(node, status.as_deref(), running, hub_reconnecting)
    }

    pub fn workspace_link(self, id: &str) -> crate::link_state::NodeLink {
        match self.workspace(id) {
            Some(w) => self.node_link(
                &w.node,
                crate::link_state::running_activity(&w.activity),
                crate::link_state::hub_says_reconnecting(w.step.as_ref().map(|s| s.kind.as_str())),
            ),
            None => crate::link_state::NodeLink::Reachable,
        }
    }

    /// 知道这台机器的延迟、而且超过 300ms：页头加灰字“较慢”。
    pub fn node_slow(self, node: &str) -> bool {
        node != "local"
            && self
                .node_view(node)
                .filter(|n| n.status == "online")
                .is_some_and(|n| crate::link_state::slow(n.latency_ms))
    }

    pub fn nodes(self) -> Vec<blazar_core_types::api::NodeView> {
        self.state
            .with(|s| s.as_ref().map(|s| s.nodes.clone()).unwrap_or_default())
    }

    pub fn unseen(self, w: &WorkspaceView) -> bool {
        if !matches!(
            w.activity.as_str(),
            "completed" | "errored" | "awaiting_approval"
        ) {
            return false;
        }
        if self
            .current_ws
            .with(|c| c.as_deref() == Some(w.id.as_str()))
        {
            return false;
        }
        let at = self.seen.with(|s| s.get(&w.id).cloned());
        match (at, &w.last_active_at) {
            (None, _) => true,
            (Some(at), Some(last)) => js_sys::Date::parse(last) > js_sys::Date::parse(&at),
            (Some(_), None) => false,
        }
    }

    pub fn shown_activity(self, w: &WorkspaceView) -> String {
        if w.ask.is_some() && matches!(w.activity.as_str(), "completed" | "idle") {
            "asking".into()
        } else if w.activity == "completed" && !self.unseen(w) {
            "idle".into()
        } else {
            w.activity.clone()
        }
    }

    pub fn mark_seen(self, id: &str) {
        let now = String::from(js_sys::Date::new_0().to_iso_string());
        self.seen.update(|s| {
            s.insert(id.to_owned(), now);
        });
        storage::save(SEEN_KEY, &self.seen.get_untracked());
    }

    pub fn load_state(self) {
        let _ = self.state_error.try_set(None);
        spawn_local(refresh(self.state_fetch, move || async move {
            match api::get::<StateSnapshot>("/api/state").await {
                Ok(s) => {
                    let _ = self.state.try_set(Some(s));
                    let _ = self.state_error.try_set(None);
                }
                Err(error) => {
                    let _ = self.state_error.try_set(Some(error.to_string()));
                }
            }
        }));
    }

    pub fn load_bots(self) {
        spawn_local(async move {
            if let Ok(v) = api::get::<Value>("/api/bots").await {
                let list = v["bots"].as_array().cloned().unwrap_or_default();
                let _ = self.bots.try_set(list);
            }
        });
    }

    fn load_counts(self, which: &'static str) {
        spawn_local(async move {
            match which {
                "inbox" => self.load_inbox(),
                "tasks" => {
                    if let Ok(v) = api::get::<Vec<Value>>("/api/tasks").await {
                        let n = v
                            .iter()
                            .filter(|t| {
                                t["parent_id"].as_str().is_none_or(str::is_empty)
                                    && t["status"].as_str() == Some("in_review")
                            })
                            .count();
                        let _ = self.tasks_review.try_set(n);
                    }
                }
                "autopilots" => {
                    if let Ok(v) = api::get::<Vec<Value>>("/api/autopilots").await {
                        let _ = self
                            .autopilots_active
                            .try_set(v.iter().filter(|a| a["status"] == "active").count());
                    }
                }
                "jobs" => {
                    if let Ok(v) = api::get::<Value>("/api/jobs?status=running").await {
                        let _ = self
                            .jobs_running
                            .try_set(v["jobs"].as_array().map_or(0, Vec::len));
                    }
                }
                "agents" => {
                    if let Ok(v) = api::get::<Vec<Value>>("/api/agent-profiles").await {
                        let _ = self.agents_n.try_set(v.len());
                    }
                }
                "skills" => {
                    if let Ok(v) = api::get::<Vec<Value>>("/api/skills").await {
                        let _ = self.skills_n.try_set(v.len());
                    }
                }
                _ => {
                    refresh(self.runtimes_fetch, move || async move {
                        if let Ok(r) = api::get::<api::Runtimes>("/api/runtimes").await {
                            let _ = self.runtimes_n.try_set(
                                r.runtimes
                                    .iter()
                                    .filter(|x| x.installed && x.authed != Some(false))
                                    .count(),
                            );
                        }
                    })
                    .await;
                }
            }
        });
    }
}

async fn notify_changes(app: AppData, fresh: Vec<WorkspaceView>) {
    let Ok(prefs) = api::get::<Value>("/api/settings").await else {
        return;
    };
    let muted: Vec<String> = prefs["inbox"]["muted"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|kind| kind.as_str().map(str::to_owned))
        .collect();
    let approvals = if fresh.iter().any(|w| w.activity == "awaiting_approval") {
        api::get::<Vec<Value>>("/api/approvals")
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let visible = document().visibility_state() == web_sys::VisibilityState::Visible;
    let current_ws = app.current_ws.get_untracked();
    let current = app.state.get_untracked().unwrap_or_default();
    let allowed: Vec<(WorkspaceView, &'static str)> = fresh
        .into_iter()
        .filter(|w| {
            !(visible && current_ws.as_deref() == Some(w.id.as_str()))
                && current.workspaces.iter().any(|now| {
                    now.id == w.id && now.session_id == w.session_id && now.activity == w.activity
                })
        })
        .filter_map(|w| {
            let tools = approvals
                .iter()
                .filter(|a| a["workspace_id"].as_str() == Some(w.id.as_str()))
                .filter_map(|a| a["request"]["tool_name"].as_str());
            notification_policy::workspace_alert_kind(&w.activity, tools, &muted)
                .map(|kind| (w, kind))
        })
        .collect();
    if !allowed.is_empty() {
        alerts::play(
            if allowed.iter().any(|(_, kind)| *kind != "run_done") {
                "attention"
            } else {
                "done"
            },
            false,
        );
    }
    if !allowed.is_empty() && alerts::notify_undecided() && alerts::notify_supported() {
        let granted = alerts::request_permission().await == "granted";
        alerts::set_notify(granted);
        let _ = app.alerts_rev.try_update(|n| *n += 1);
    }
    if !alerts::notify_on() || !alerts::notify_granted() {
        return;
    }
    for (w, kind) in allowed {
        let what = match kind {
            "run_done" => "跑完了",
            "run_failed" => "出错了",
            "question" => "在等你回答",
            _ => "在等你批准",
        };
        let href = if app.is_assistant(&w.id) {
            "/".to_owned()
        } else {
            format!("/w/{}", w.id)
        };
        alerts::notify(
            &format!("{} {what}", fmt::ws_label(&w.name, &w.node)),
            &w.path,
            &format!("blazar-{}", w.id),
            w.activity == "awaiting_approval",
            move || {
                let _ = window().location().set_href(&href);
            },
        );
    }
}

pub fn provide(bus: Bus) -> AppData {
    let app = AppData {
        state: RwSignal::new(None),
        state_error: RwSignal::new(None),
        inbox_unread: RwSignal::new(0),
        inbox: RwSignal::new(Vec::new()),
        ask_gate: RwSignal::new(Default::default()),
        inbox_seen: StoredValue::new(None),
        rail_shown: RwSignal::new(false),
        tasks_review: RwSignal::new(0),
        autopilots_active: RwSignal::new(0),
        jobs_running: RwSignal::new(0),
        agents_n: RwSignal::new(0),
        skills_n: RwSignal::new(0),
        runtimes_n: RwSignal::new(0),
        bots: RwSignal::new(Vec::new()),
        chats: RwSignal::new(api::Assistant::default()),
        chats_refresh: StoredValue::new(false),
        state_fetch: StoredValue::new(RefreshGate::default()),
        chats_fetch: StoredValue::new(RefreshGate::default()),
        inbox_fetch: StoredValue::new(RefreshGate::default()),
        runtimes_fetch: StoredValue::new(RefreshGate::default()),
        seen: RwSignal::new(storage::load(SEEN_KEY).unwrap_or_default()),
        current_ws: RwSignal::new(None),
        selected_ws: RwSignal::new(None),
        inspect_ws: RwSignal::new(None),
        new_ws: RwSignal::new(false),
        needs_focus: RwSignal::new(false),
        needs_open: RwSignal::new(false),
        new_ws_node: RwSignal::new(None),
        new_ws_parent: RwSignal::new(None),
        palette: RwSignal::new(false),
        side_collapsed: RwSignal::new(
            storage::load_raw("blazar.side.collapsed")
                .map(|s| s == "1")
                .unwrap_or_else(|| {
                    window()
                        .inner_width()
                        .ok()
                        .and_then(|v| v.as_f64())
                        .is_some_and(|w| w < 760.0)
                }),
        ),
        side_rail: RwSignal::new(false),
        settings_from: RwSignal::new("/".into()),
        alerts_open: RwSignal::new(false),
        alerts_rev: RwSignal::new(0),
    };
    provide_context(app);
    Effect::new(move |_| {
        storage::save_raw(
            "blazar.side.collapsed",
            if app.side_collapsed.get() { "1" } else { "0" },
        )
    });
    Effect::new(move |_| {
        bus.workspaces.track();
        bus.nodes.track();
        app.load_state();
    });
    Effect::new(move |_| {
        bus.workspaces.track();
        bus.resyncs.track();
        app.load_chats();
    });
    Effect::new(move |_| {
        bus.resyncs.track();
        for k in [
            "inbox",
            "tasks",
            "autopilots",
            "jobs",
            "agents",
            "skills",
            "runtimes",
        ] {
            app.load_counts(k);
        }
        app.load_bots();
    });
    bus.subscribe(move |ev| match ev {
        ServerEvent::BotsChanged => app.load_bots(),
        ServerEvent::SessionTitled { workspace_id, .. }
            if app.is_assistant(&workspace_id.to_string()) =>
        {
            app.load_chats()
        }
        ServerEvent::Entry {
            workspace_id,
            entry,
            ..
        } if app.is_assistant(&workspace_id.to_string())
            && matches!(
                entry.kind,
                blazar_core_types::EntryKind::SessionStarted { .. }
                    | blazar_core_types::EntryKind::Approval { .. }
                    | blazar_core_types::EntryKind::ApprovalResolved { .. }
                    | blazar_core_types::EntryKind::Finished(_)
            ) =>
        {
            app.load_chats_soon()
        }
        ServerEvent::InboxChanged => app.load_counts("inbox"),
        ServerEvent::TasksChanged => app.load_counts("tasks"),
        ServerEvent::AutopilotsChanged => app.load_counts("autopilots"),
        ServerEvent::JobsChanged => app.load_counts("jobs"),
        ServerEvent::AccountsChanged => app.load_counts("runtimes"),
        _ => {}
    });

    let last: StoredValue<Option<HashMap<String, String>>> = StoredValue::new(None);
    Effect::new(move |_| {
        let ws = app.workspaces();
        let n = ws
            .iter()
            .filter(|w| app.unseen(w) && (is_top(w, &ws) || w.activity == "awaiting_approval"))
            .count();
        document().set_title(&if n > 0 {
            format!("({n}) Blazar")
        } else {
            "Blazar".to_owned()
        });
        let now: HashMap<String, String> = ws
            .iter()
            .map(|w| (w.id.clone(), w.activity.clone()))
            .collect();
        let prev = last.get_value();
        last.set_value(Some(now));
        let Some(prev) = prev else { return };
        let fresh: Vec<WorkspaceView> = ws
            .iter()
            .filter(|w| {
                prev.get(&w.id) != Some(&w.activity)
                    && match w.activity.as_str() {
                        "awaiting_approval" => true,
                        "completed" | "errored" => is_top(w, &ws),
                        _ => false,
                    }
            })
            .cloned()
            .collect();
        if !fresh.is_empty() {
            spawn_local(notify_changes(app, fresh));
        }
    });
    app
}
