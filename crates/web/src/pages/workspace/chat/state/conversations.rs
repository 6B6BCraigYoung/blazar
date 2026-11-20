use std::collections::{HashMap, HashSet};

use blazar_core_types::api::ServerEvent;
use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api;
use crate::chat_model::{HistItem, Row};
use crate::components::toast::{toast, toast_error_en};
use crate::realtime::Bus;
use crate::storage;

use super::approval_delivery::ApprovalDeliveries;
use super::history::{RowKey, merge_history};
use super::send_context::clear_view_pending;
use super::{AUTO_AGENT, Chat, Deliveries, Queued, SubLoad, Thread, unsent_key};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SavedTabs {
    tabs: Vec<Option<String>>,
    active: Option<String>,
}

fn tabs_key(ws: &str) -> String {
    format!("blazar.chats.{ws}")
}

impl Chat {
    pub async fn load_threads(self) {
        let ws = self.ws_id();
        let view = self.view.get_untracked();
        let before = view.as_deref().and_then(|v| self.status_of(v));
        if let Ok(mut t) = api::get::<Vec<Thread>>(&format!("/api/workspaces/{ws}/sessions")).await
        {
            if let Some(id) = view.as_deref()
                && !t.iter().any(|r| r.id == id)
                && let Some(row) = self.fetch_thread(id).await
            {
                t.push(row);
            }
            if let Some(v) = view.as_deref()
                && let Some(now) = self.status_of(v)
                && before.as_ref() != Some(&now)
                && let Some(x) = t.iter_mut().find(|x| x.id == v)
            {
                x.status = Some(now);
            }
            let _ = self.threads.try_set(t);
        }
    }

    async fn fetch_thread(self, id: &str) -> Option<Thread> {
        let url = format!(
            "/api/workspaces/{}/sessions?thread={}",
            api::enc(&self.ws_id()),
            api::enc(id)
        );
        // Older hubs ignore the query. Always verify the row's identity.
        api::get::<Vec<Thread>>(&url)
            .await
            .ok()?
            .into_iter()
            .find(|row| row.id == id)
    }

    fn confirm_view(self, id: Option<&str>) {
        if let Some(id) = id
            && !self
                .threads
                .with_untracked(|ts| ts.iter().any(|t| t.id == id))
        {
            self.view_confirmed.set(None);
            let id = id.to_owned();
            self.spawn(async move {
                let row = self.fetch_thread(&id).await;
                if self.view.try_get_untracked().flatten().as_ref() != Some(&id) {
                    return;
                }
                if let Some(row) = row {
                    self.threads.update(|ts| {
                        if !ts.iter().any(|t| t.id == id) {
                            ts.push(row);
                        }
                    });
                    self.view_confirmed.set(Some(true));
                } else {
                    self.view_confirmed.set(Some(false));
                }
            });
        } else {
            self.view_confirmed.set(Some(true));
        }
    }

    fn status_of(self, id: &str) -> Option<String> {
        self.threads
            .try_with_untracked(|t| t.iter().find(|x| x.id == id).and_then(|x| x.status.clone()))?
    }

    pub fn thread_title(self, id: Option<&str>) -> String {
        match id {
            None => "新对话".to_owned(),
            Some(id) => self
                .threads
                .with(|t| t.iter().find(|x| x.id == id).and_then(|x| x.title.clone()))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "对话".to_owned()),
        }
    }

    pub fn thread_agent(self, id: &str) -> Option<String> {
        self.threads.with(|t| {
            t.iter()
                .find(|x| x.id == id)
                .and_then(|x| match x.profile.as_deref() {
                    Some(p) if !p.is_empty() => Some(format!("p:{p}")),
                    _ if x.auto => Some(AUTO_AGENT.to_owned()),
                    _ if x.runtime == "claude_cli" => Some("r:claude".into()),
                    _ => (!x.runtime.is_empty()).then(|| format!("r:{}", x.runtime)),
                })
        })
    }

    pub fn thread_running(self, id: &str) -> bool {
        self.threads.with(|t| {
            t.iter()
                .any(|x| x.id == id && super::thread_live(x.status.as_deref()))
        })
    }

    pub(super) fn set_thread_status(self, id: &str, status: &str) {
        let changed = self.threads.with_untracked(|t| {
            t.iter()
                .any(|x| x.id == id && x.status.as_deref() != Some(status))
        });
        if changed {
            self.threads.update(|t| {
                if let Some(x) = t.iter_mut().find(|x| x.id == id) {
                    x.status = Some(status.to_owned());
                }
            });
        }
    }

    fn note_live_entry(self, kind: &blazar_core_types::EntryKind) {
        use blazar_core_types::{EntryKind, Outcome};
        let Some(view) = self.view.get_untracked() else {
            return;
        };
        let status = match kind {
            EntryKind::Approval { .. } => "awaiting_approval",
            EntryKind::Finished(Outcome::Success { .. }) => "done",
            EntryKind::Finished(Outcome::Failed { .. }) => "failed",
            EntryKind::Finished(Outcome::Interrupted) => "interrupted",
            EntryKind::ApprovalResolved { .. }
            | EntryKind::InputConsumed { .. }
            | EntryKind::SessionStarted { .. }
            | EntryKind::UserMessage { .. }
            | EntryKind::AssistantMessage { .. }
            | EntryKind::Thinking { .. }
            | EntryKind::ToolUse { .. }
            | EntryKind::ToolResult { .. } => "running",
            _ => return,
        };
        self.set_thread_status(&view, status);
    }

    pub(super) fn save_tabs(self) {
        storage::save(
            &tabs_key(&self.ws_id()),
            &SavedTabs {
                tabs: self.tabs.get_untracked(),
                active: self.view.get_untracked(),
            },
        );
    }

    pub fn init(self, requested: Signal<Option<String>>, ready: RwSignal<bool>) {
        self.spawn(async move {
            self.load_threads().await;
            let saved: SavedTabs = storage::load(&tabs_key(&self.ws_id())).unwrap_or_default();
            let known: HashSet<String> = self
                .threads
                .with_untracked(|t| t.iter().map(|x| x.id.clone()).collect());
            let mut ids: Vec<Option<String>> = saved
                .tabs
                .into_iter()
                .filter(|t| t.as_ref().is_none_or(|id| known.contains(id)))
                .collect();
            if ids.is_empty() {
                ids.push(
                    self.threads
                        .with_untracked(|t| t.first().map(|x| x.id.clone())),
                );
            }
            let target = requested.get_untracked().or_else(|| saved.active.clone());
            if let Some(id) = &target
                && !ids.contains(&Some(id.clone()))
            {
                ids.push(Some(id.clone()));
            }
            let active = if target.is_some() {
                target
            } else if ids.contains(&saved.active) {
                saved.active
            } else {
                ids[0].clone()
            };
            let _ = self.tabs.try_set(ids);
            let _ = self.fresh.try_set(active.is_none());
            let _ = self.view.try_set(active.clone());
            self.confirm_view(active.as_deref());
            self.load_history();
            let _ = ready.try_set(true);
        });
        self.load_queue();
    }

    pub fn activate(self, id: Option<String>) {
        if let Some(agent) = untrack(|| self.pinned_agent(id.as_deref())) {
            self.agent.set(agent);
            self.perm.set(String::new());
        } else if id.is_none()
            && self.routing.get_untracked() == Some(true)
            && self.agent.get_untracked() != AUTO_AGENT
        {
            self.agent.set(AUTO_AGENT.to_owned());
            self.perm.set(String::new());
        }
        self.view_revision.update_value(|r| *r = r.wrapping_add(1));
        clear_view_pending(&mut self.pending.write(), &mut self.orphans.write_value());
        self.tabs.update(|t| {
            if !t.contains(&id) {
                t.push(id.clone());
            }
        });
        self.fresh.set(id.is_none());
        self.view.set(id.clone());
        self.confirm_view(id.as_deref());
        self.save_tabs();
        self.load_history();
    }

    pub fn new_chat(self) {
        self.activate(None);
    }

    pub fn close_tab(self, id: Option<String>) {
        let Some(i) = self
            .tabs
            .with_untracked(|t| t.iter().position(|x| *x == id))
        else {
            return;
        };
        self.tabs.update(|t| {
            t.remove(i);
            if t.is_empty() {
                t.push(None);
            }
        });
        if self.view.get_untracked() == id {
            let next = self.tabs.with_untracked(|t| t[i.min(t.len() - 1)].clone());
            self.activate(next);
        } else {
            self.save_tabs();
        }
    }

    pub fn rename(self, id: String, title: String) {
        self.spawn(async move {
            match api::send::<Value>(
                "PUT",
                &format!("/api/sessions/{id}/title"),
                &json!({ "title": title }),
            )
            .await
            {
                Ok(r) if r["ok"].as_bool() == Some(true) => {
                    let t = r["title"].as_str().unwrap_or(&title).to_owned();
                    self.threads.update(|l| {
                        if let Some(x) = l.iter_mut().find(|x| x.id == id) {
                            x.title = Some(t);
                        }
                    });
                }
                Ok(r) => toast(r["reason"].as_str().unwrap_or("Rename failed").to_owned()),
                Err(e) => toast_error_en("Rename failed", &e),
            }
        });
    }

    pub fn load_history(self) {
        let view = self.view.get_untracked();
        self.flush_rows();
        let (changed, request) = self.history_requests.write_value().begin(view.clone());
        if changed {
            clear_view_pending(&mut self.pending.write(), &mut self.orphans.write_value());
            self.sessions.set_value(view.iter().cloned().collect());
            self.seen.set_value(HashSet::new());
            self.replace_rows(Vec::new());
            self.subagents.set(HashMap::new());
        }
        let baseline: HashSet<RowKey> = self.rows.with_untracked(|rows| {
            rows.iter()
                .map(|row| (row.session_id.clone(), row.seq))
                .collect()
        });
        self.decided.update(ApprovalDeliveries::clear);
        self.local_errors.set(Vec::new());
        let Some(thread) = view else {
            self.sessions.set_value(HashSet::new());
            self.seen.set_value(HashSet::new());
            self.replace_rows(Vec::new());
            self.loading.set(false);
            return;
        };
        self.loading.set(true);
        let ws = self.ws_id();
        self.spawn(async move {
            crate::client_log::doing("loading conversation history");
            let r = api::get::<Vec<HistItem>>(&format!(
                "/api/workspaces/{ws}/history?session={}",
                api::enc(&thread)
            ))
            .await;
            crate::client_log::done();
            if self.view.try_get_untracked().flatten().as_deref() != Some(thread.as_str())
                || !self
                    .history_requests
                    .try_with_value(|requests| requests.accepts(&request))
                    .unwrap_or(false)
            {
                return;
            }
            match r {
                Ok(list) => {
                    crate::client_log::doing(&format!(
                        "rendering conversation history ({} rows)",
                        list.len()
                    ));
                    let history: Vec<Row> =
                        list.into_iter().filter_map(HistItem::into_row).collect();
                    self.flush_rows();
                    let rows = self.rows.with_untracked(|current| {
                        merge_history(
                            history,
                            current,
                            &baseline,
                            |row| (row.session_id.clone(), row.seq),
                            |row| row.elided,
                        )
                    });
                    self.sessions.set_value(
                        rows.iter()
                            .map(|r| r.session_id.clone())
                            .chain([thread.clone()])
                            .collect(),
                    );
                    self.seen.set_value(
                        rows.iter()
                            .map(|r| format!("{}:{}", r.session_id, r.seq))
                            .collect(),
                    );
                    self.replace_rows(rows);
                    crate::client_log::done();
                }
                Err(e) => self.local_errors.set(vec![
                    crate::vocab_en::lead("Couldn't load this conversation", e.explained_en()).0,
                ]),
            }
            self.loading.set(false);
            self.load_checkpoints();
        });
    }

    pub fn load_subagent(self, tool: String) {
        if self
            .subagents
            .with_untracked(|s| s.get(&tool) == Some(&SubLoad::Loading))
        {
            return;
        }
        let Some(thread) = self.view.get_untracked() else {
            return;
        };
        self.subagents.update(|s| {
            s.insert(tool.clone(), SubLoad::Loading);
        });
        let ws = self.ws_id();
        self.spawn(async move {
            let r = api::get::<Vec<HistItem>>(&format!(
                "/api/workspaces/{ws}/history?session={}&parent={}",
                api::enc(&thread),
                api::enc(&tool)
            ))
            .await;
            if self.view.try_get_untracked().flatten().as_deref() != Some(thread.as_str()) {
                return;
            }
            match r {
                Ok(list) => {
                    let mut full: HashMap<RowKey, Row> = list
                        .into_iter()
                        .filter_map(HistItem::into_row)
                        .filter(|r| !r.elided)
                        .map(|r| ((r.session_id.clone(), r.seq), r))
                        .collect();
                    self.flush_rows();
                    self.rewrite_rows(|rows| {
                        for row in rows.iter_mut().filter(|r| r.elided) {
                            if let Some(f) = full.remove(&(row.session_id.clone(), row.seq)) {
                                *row = f;
                            }
                        }
                    });
                    self.subagents.update(|s| {
                        s.remove(&tool);
                    });
                }
                Err(_) => self.subagents.update(|s| {
                    s.insert(tool, SubLoad::Failed);
                }),
            }
        });
    }

    pub fn load_checkpoints(self) {
        let ws = self.ws_id();
        self.spawn(async move {
            if let Ok(list) =
                api::get::<Vec<Value>>(&format!("/api/workspaces/{ws}/checkpoints")).await
            {
                let map = list
                    .iter()
                    .filter_map(|c| {
                        Some((
                            format!("{}:{}", c["session_id"].as_str()?, c["seq"].as_u64()?),
                            c["id"].as_str()?.to_owned(),
                        ))
                    })
                    .collect();
                let _ = self.checkpoints.try_set(map);
            }
        });
    }

    pub fn load_queue(self) {
        let ws = self.ws_id();
        self.spawn(async move {
            if let Ok(q) =
                api::get::<Vec<Queued>>(&format!("/api/workspaces/{ws}/queue?bound=1")).await
            {
                let _ = self.queue.try_set(q);
            }
        });
    }

    pub fn on_event(self, ev: &ServerEvent) {
        let ws = self.ws_id();
        match ev {
            ServerEvent::Entry {
                workspace_id,
                session_id,
                entry,
            } if workspace_id.to_string() == ws => {
                let sid = session_id.to_string();
                if matches!(entry.kind, blazar_core_types::EntryKind::Finished(_)) {
                    self.git.changed.update(|n| *n = n.wrapping_add(1));
                    self.git.reload.update(|n| *n = n.wrapping_add(1));
                    self.spawn(async move { self.load_threads().await });
                }
                if matches!(entry.kind, blazar_core_types::EntryKind::ToolResult { .. }) {
                    self.fs_changed_soon();
                }
                let row = Row::from_live(sid.clone(), (**entry).clone());
                if self.sessions.with_value(|s| s.contains(&sid)) {
                    self.note_live_entry(&row.kind);
                    self.push_row(row);
                } else if self.pending.with_untracked(|p| !p.is_empty()) {
                    let mine = matches!(&row.kind, blazar_core_types::EntryKind::UserMessage { text } if self.matches_pending(text));
                    self.orphans
                        .update_value(|o| o.entry(sid.clone()).or_default().push(row));
                    if mine {
                        self.adopt(&sid);
                        if let Some(view) = self.view.get_untracked() {
                            self.set_thread_status(&view, "running");
                        }
                    } else {
                        self.refresh_threads_soon();
                    }
                } else {
                    self.refresh_threads_soon();
                }
            }
            ServerEvent::QueueChanged { workspace_id } if workspace_id.to_string() == ws => {
                self.load_queue()
            }
            ServerEvent::QueueSent {
                workspace_id,
                queued_thread,
                thread_id,
                session_id,
            } if workspace_id.to_string() == ws => {
                if queued_thread.as_ref().map(ToString::to_string) == self.view.get_untracked() {
                    self.note_sent(Some(session_id.to_string()), Some(thread_id.to_string()));
                } else {
                    self.refresh_threads_soon();
                }
            }
            ServerEvent::SessionTitled {
                workspace_id,
                session_id,
                title,
            } if workspace_id.to_string() == ws => {
                let id = session_id.to_string();
                let known = self
                    .threads
                    .with_untracked(|t| t.iter().any(|x| x.id == id));
                if known {
                    self.threads.update(|l| {
                        if let Some(x) = l.iter_mut().find(|x| x.id == id) {
                            x.title = Some(title.clone());
                        }
                    });
                } else {
                    self.refresh_threads_soon();
                }
            }
            ServerEvent::AccountsChanged => self.load_accounts(),
            ServerEvent::WorkspacesChanged => self.threads_soon(),
            _ => {}
        }
    }

    fn threads_soon(self) {
        if self.threads_pending.get_value() {
            return;
        }
        self.threads_pending.set_value(true);
        gloo_timers::callback::Timeout::new(500, move || {
            let _ = self.threads_pending.try_set_value(false);
            if self.alive() {
                self.spawn(async move { self.load_threads().await });
            }
        })
        .forget();
    }

    fn fs_changed_soon(self) {
        if self.fs_refresh_pending.get_value() {
            return;
        }
        self.fs_refresh_pending.set_value(true);
        gloo_timers::callback::Timeout::new(3000, move || {
            let _ = self.fs_refresh_pending.try_set_value(false);
            if self.alive() {
                self.git.changed.update(|n| *n = n.wrapping_add(1));
            }
        })
        .forget();
    }

    pub(super) fn refresh_threads_soon(self) {
        if self.refresh_pending.get_value() {
            return;
        }
        self.refresh_pending.set_value(true);
        gloo_timers::callback::Timeout::new(2500, move || {
            let _ = self.refresh_pending.try_set_value(false);
            if self.alive() {
                self.spawn(async move { self.load_threads().await });
                self.load_history();
            }
        })
        .forget();
    }

    pub fn wire(self, bus: Bus) {
        let id = bus.subscribe(move |ev| self.on_event(ev));
        on_cleanup(move || bus.unsubscribe(id));
        Effect::new(move |was: Option<bool>| {
            let offline = self.link().offline();
            if crate::link_state::came_back(was, offline) {
                self.flush_when_back();
            }
            offline
        });
        Effect::new(move |_| {
            let list = self.deliveries.with(Deliveries::persistable);
            let key = unsent_key(&self.ws_id());
            if list.is_empty() {
                storage::remove(&key);
            } else {
                storage::save(&key, &list);
            }
        });
        Effect::new(move |prev: Option<()>| {
            bus.reconnects.track();
            if prev.is_some() {
                self.load_history();
                self.load_queue();
            }
        });
        Effect::new(move |_| self.rebuild_transcript());
        let synced = StoredValue::new(None::<String>);
        Effect::new(move |_| {
            let Some(id) = self.view.get() else {
                synced.set_value(None);
                if let Some(agent) = self.pinned_agent(None)
                    && agent != self.agent.get_untracked()
                {
                    self.agent.set(agent);
                }
                return;
            };
            self.acc_rev.track();
            let pinned = self.pinned_agent(Some(&id));
            if self.fresh.get()
                || (pinned.is_none() && synced.with_value(|s| s.as_deref() == Some(id.as_str())))
            {
                return;
            }
            if let Some(agent) = pinned.or_else(|| self.thread_agent(&id)) {
                synced.set_value(Some(id));
                if agent != self.agent.get_untracked() {
                    self.agent.set(agent);
                    self.perm.set(String::new());
                }
            }
        });
    }
}
