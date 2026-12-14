use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use leptos::prelude::*;

use crate::api::Accounts;
use crate::chat_model::{Model, Row, Transcript};
use crate::refresh_gate::RefreshGate;
use crate::storage;

use super::super::diff_panel::{Comment, DiffState};
use super::super::files::Files;
use super::super::git_panel::Git;

#[path = "delivery.rs"]
mod delivery;
pub use delivery::{Deliveries, edit_request, unsent_key};

#[path = "send_context.rs"]
mod send_context;

#[path = "history.rs"]
mod history;
use history::HistoryRequests;

#[path = "approval_delivery.rs"]
mod approval_delivery;
use approval_delivery::ApprovalDeliveries;

mod actions;
mod catalog;
mod conversations;
mod permissions;
mod sending;
mod types;

pub use types::*;

#[derive(Clone, Copy)]
pub struct Chat {
    pub ws: StoredValue<String>,
    pub root: StoredValue<String>,
    pub node: StoredValue<String>,
    pub files: Files,
    pub diff: DiffState,
    pub git: Git,
    pub running: Signal<bool>,
    pub show_aux: Callback<()>,
    pub show_diff: Callback<()>,

    pub tabs: RwSignal<Vec<Option<String>>>,
    pub view: RwSignal<Option<String>>,
    pub view_confirmed: RwSignal<Option<bool>>,
    view_revision: StoredValue<u64>,
    history_requests: StoredValue<HistoryRequests>,
    refresh_pending: StoredValue<bool>,
    threads_pending: StoredValue<bool>,
    pub threads: RwSignal<Vec<Thread>>,
    pub rows: RwSignal<Vec<Row>>,
    rows_epoch: StoredValue<u64>,
    model: StoredValue<Model, LocalStorage>,
    pub subagents: RwSignal<HashMap<String, SubLoad>>,
    row_buffer: StoredValue<Vec<Row>>,
    flush_scheduled: StoredValue<bool>,
    fs_refresh_pending: StoredValue<bool>,
    seen: StoredValue<HashSet<String>>,
    sessions: StoredValue<HashSet<String>>,
    pub transcript: RwSignal<Rc<Transcript>, LocalStorage>,
    pub decided: RwSignal<ApprovalDeliveries>,
    pub denials: RwSignal<ApprovalDeliveries>,
    owner: StoredValue<Owner>,
    pub pending: RwSignal<Vec<PendingMsg>>,
    pub deliveries: RwSignal<Deliveries>,
    pub editing_queue: RwSignal<Option<Queued>>,
    orphans: StoredValue<HashMap<String, Vec<Row>>>,
    pub local_errors: RwSignal<Vec<String>>,
    pub loading: RwSignal<bool>,
    pub queue: RwSignal<Vec<Queued>>,
    pub checkpoints: RwSignal<HashMap<String, String>>,

    pub prompt: RwSignal<String>,
    pub attach: RwSignal<Vec<Attach>>,
    pub shells: RwSignal<Vec<ShellRun>>,
    pub(super) block_draft: RwSignal<Option<super::shell_block::BlockDraft>>,
    pub shell_busy: RwSignal<bool>,
    pub fresh: RwSignal<bool>,
    pub agent: RwSignal<String>,
    mode_picks: RwSignal<HashMap<send_context::ModeScope, String>>,
    mode_request: StoredValue<u64>,
    pub ctx_on: RwSignal<Option<String>>,
    pub prefs: RwSignal<Prefs>,
    pub model_rev: RwSignal<u32>,
    pub model_live: RwSignal<Option<(String, String)>>,
    pub choices: RwSignal<Choices>,
    /// Picks made in a new conversation before its first message gives it a home on the hub.
    pub fresh_pick: RwSignal<HashMap<String, ModelSel>>,
    account_picks: StoredValue<HashMap<String, String>>,
    pub acc_rev: RwSignal<u32>,
    pub busy: RwSignal<u32>,

    pub agents: RwSignal<Vec<AgentInfo>>,
    mode_defaults: RwSignal<Vec<PermissionDefault>>,
    pub installed: RwSignal<Option<Vec<String>>>,
    pub routing: RwSignal<Option<bool>>,
    /// 本机一个智能体都没装：输入框换成一行说明和「Install」。
    pub no_local_agent: RwSignal<bool>,
    pub profiles: RwSignal<Vec<Profile>>,
    pub accounts: RwSignal<Option<Accounts>>,
    accounts_fetch: StoredValue<RefreshGate>,
    pub models: RwSignal<HashMap<String, ModelList>>,
    pub models_busy: RwSignal<HashSet<String>>,
    pub catalog: RwSignal<Option<Catalog>>,
    pub catalog_query: RwSignal<Option<String>>,
    pub snippets: RwSignal<Vec<Snippet>>,
    app: Option<crate::app_state::AppData>,
}

pub fn thread_live(status: Option<&str>) -> bool {
    matches!(status, Some("running" | "awaiting_approval"))
}

impl Chat {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ws: &str,
        root: &str,
        node: &str,
        files: Files,
        diff: DiffState,
        git: Git,
        show_aux: Callback<()>,
        show_diff: Callback<()>,
    ) -> Self {
        let view = RwSignal::new(None::<String>);
        let threads = RwSignal::new(Vec::<Thread>::new());
        // A refreshed thread list need not rebuild the transcript if liveness is unchanged.
        let running = Memo::new(move |_| {
            let Some(id) = view.get() else {
                return false;
            };
            threads.with(|t| {
                t.iter()
                    .find(|x| x.id == id)
                    .is_some_and(|x| thread_live(x.status.as_deref()))
            })
        });
        Self {
            ws: StoredValue::new(ws.to_owned()),
            root: StoredValue::new(root.to_owned()),
            node: StoredValue::new(node.to_owned()),
            files,
            diff,
            git,
            running: running.into(),
            show_aux,
            show_diff,
            tabs: RwSignal::new(Vec::new()),
            view,
            view_confirmed: RwSignal::new(None),
            view_revision: StoredValue::new(0),
            history_requests: StoredValue::new(HistoryRequests::default()),
            refresh_pending: StoredValue::new(false),
            threads_pending: StoredValue::new(false),
            threads,
            rows: RwSignal::new(Vec::new()),
            rows_epoch: StoredValue::new(0),
            model: StoredValue::new_local(Model::new(root)),
            subagents: RwSignal::new(HashMap::new()),
            row_buffer: StoredValue::new(Vec::new()),
            flush_scheduled: StoredValue::new(false),
            fs_refresh_pending: StoredValue::new(false),
            seen: StoredValue::new(HashSet::new()),
            sessions: StoredValue::new(HashSet::new()),
            transcript: RwSignal::new_local(Rc::new(Transcript::default())),
            decided: RwSignal::new(ApprovalDeliveries::default()),
            denials: RwSignal::new(ApprovalDeliveries::default()),
            owner: StoredValue::new(Owner::current().unwrap_or_default()),
            pending: RwSignal::new(Vec::new()),
            deliveries: RwSignal::new({
                let mut d = Deliveries::default();
                d.restore(storage::load(&unsent_key(ws)).unwrap_or_default());
                d
            }),
            editing_queue: RwSignal::new(None),
            orphans: StoredValue::new(HashMap::new()),
            local_errors: RwSignal::new(Vec::new()),
            loading: RwSignal::new(true),
            queue: RwSignal::new(Vec::new()),
            checkpoints: RwSignal::new(HashMap::new()),
            prompt: RwSignal::new(
                storage::load_raw(&format!("blazar.draft.{ws}")).unwrap_or_default(),
            ),
            attach: RwSignal::new(Vec::new()),
            shells: RwSignal::new(Vec::new()),
            block_draft: RwSignal::new(None),
            shell_busy: RwSignal::new(false),
            fresh: RwSignal::new(false),
            agent: RwSignal::new(
                storage::load_raw(&format!("blazar.agent.{ws}")).unwrap_or_default(),
            ),
            mode_picks: RwSignal::new(HashMap::new()),
            mode_request: StoredValue::new(0),
            ctx_on: RwSignal::new(None),
            prefs: RwSignal::new(storage::load("blazar.prefs.claude").unwrap_or_default()),
            model_rev: RwSignal::new(0),
            model_live: RwSignal::new(None),
            choices: RwSignal::new(Choices::default()),
            fresh_pick: RwSignal::new(HashMap::new()),
            account_picks: StoredValue::new(HashMap::new()),
            acc_rev: RwSignal::new(0),
            busy: RwSignal::new(0),
            agents: RwSignal::new(Vec::new()),
            mode_defaults: RwSignal::new(Vec::new()),
            installed: RwSignal::new(None),
            routing: RwSignal::new(None),
            no_local_agent: RwSignal::new(false),
            profiles: RwSignal::new(Vec::new()),
            accounts: RwSignal::new(None),
            accounts_fetch: StoredValue::new(RefreshGate::default()),
            models: RwSignal::new(HashMap::new()),
            models_busy: RwSignal::new(HashSet::new()),
            catalog: RwSignal::new(None),
            catalog_query: RwSignal::new(None),
            snippets: RwSignal::new(Vec::new()),
            app: use_context::<crate::app_state::AppData>(),
        }
    }

    /// 机器连着、在重连（活还在那边跑）还是连不上。会跟踪信号。
    pub fn link(self) -> crate::link_state::NodeLink {
        let Some(app) = self.app else {
            return crate::link_state::NodeLink::Reachable;
        };
        let node = self.node.try_get_value().unwrap_or_default();
        let ws = self.ws_id();
        let w = app.workspace(&ws);
        let running = self.running.get()
            || w.as_ref()
                .is_some_and(|w| crate::link_state::running_activity(&w.activity));
        let hub_says = w.as_ref().is_some_and(|w| {
            crate::link_state::hub_says_reconnecting(w.step.as_ref().map(|s| s.kind.as_str()))
        });
        app.node_link(&node, running, hub_says)
    }

    /// 对话里用的机器名（英文）。
    pub fn machine(self) -> String {
        crate::vocab_en::machine(&self.node.try_get_value().unwrap_or_default())
    }

    pub fn ws_id(self) -> String {
        self.ws.try_get_value().unwrap_or_default()
    }

    pub(super) fn replace_rows(self, rows: Vec<Row>) {
        self.rows_epoch.update_value(|e| *e = e.wrapping_add(1));
        self.rows.set(rows);
    }

    pub(super) fn rewrite_rows(self, f: impl FnOnce(&mut Vec<Row>)) {
        self.rows_epoch.update_value(|e| *e = e.wrapping_add(1));
        self.rows.update(f);
    }

    pub(super) fn rebuild_transcript(self) {
        let running = self.running.get();
        let epoch = self.rows_epoch.get_value();
        let built = self.rows.with(|rows| {
            self.model
                .try_update_value(|m| m.update(rows, epoch, running))
        });
        if let Some(t) = built {
            self.transcript.set(Rc::new(t));
        }
    }

    pub fn spawn(self, fut: impl std::future::Future<Output = ()> + 'static) {
        if let Some(o) = self.owner.try_get_value() {
            o.with(|| leptos::task::spawn_local_scoped_with_cancellation(fut));
        }
    }

    pub fn alive(self) -> bool {
        self.ws.try_get_value().is_some()
    }

    pub fn remote(self) -> bool {
        self.node.try_with_value(|n| n != "local").unwrap_or(false)
    }
}
