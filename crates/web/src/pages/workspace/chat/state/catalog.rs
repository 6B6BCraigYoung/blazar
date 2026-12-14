use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api::{self, Account, Accounts};
use crate::refresh_gate::refresh;
use crate::storage;

use super::{
    AUTO_AGENT, AgentInfo, Catalog, Chat, Mode, ModelInfo, ModelList, ModelSel, Prefs, Profile,
    Snippet, default_mode, modes_for,
};

#[derive(serde::Serialize, serde::Deserialize)]
struct AccountPick {
    id: String,
    agent: String,
    provider: String,
}

impl Chat {
    pub fn profile(self) -> Option<Profile> {
        let a = self.agent.get();
        let id = a.strip_prefix("p:")?;
        self.profiles
            .with(|p| p.iter().find(|x| x.id == id).cloned())
    }

    pub fn runtime(self) -> String {
        let a = self.agent.get();
        if a == AUTO_AGENT {
            return self.auto_runtime().unwrap_or_else(|| "auto".into());
        }
        self.runtime_of(&a)
    }

    pub fn auto_runtime(self) -> Option<String> {
        let id = self.view.get()?;
        self.threads
            .with(|t| t.iter().find(|x| x.id == id).map(|x| x.runtime.clone()))
            .filter(|r| !r.is_empty())
            .map(|r| {
                if r == "claude_cli" {
                    "claude".to_owned()
                } else {
                    r
                }
            })
    }

    pub fn runtime_of(self, a: &str) -> String {
        if let Some(id) = a.strip_prefix("p:") {
            return self
                .profiles
                .with(|p| p.iter().find(|x| x.id == id).map(|x| x.runtime.clone()))
                .unwrap_or_else(|| "claude".into());
        }
        a.strip_prefix("r:").unwrap_or("claude").to_owned()
    }

    pub fn runtime_label(self, rt: &str) -> String {
        self.agents
            .with(|l| l.iter().find(|x| x.id == rt).map(|x| x.label.clone()))
            .unwrap_or_else(|| rt.to_owned())
    }

    pub fn agent_label(self) -> String {
        let a = self.agent.get();
        if let Some(p) = self.profile() {
            return if let Some(label) = self
                .selected_claude_account()
                .filter(|_| !self.acc_sel().is_empty())
            {
                format!("{} · {}", p.name, label.label)
            } else {
                format!("{} · {}", p.name, p.runtime_label)
            };
        }
        if a == AUTO_AGENT {
            return match self.auto_runtime() {
                Some(rt) => format!("Auto · {}", self.runtime_label(&rt)),
                None => "Auto".into(),
            };
        }
        let rt = a.strip_prefix("r:").unwrap_or("");
        if rt == "claude"
            && let Some(account) = self.selected_claude_account()
        {
            return format!("Claude · {}", account.label);
        }
        self.agents
            .with(|l| l.iter().find(|x| x.id == rt).map(|x| x.label.clone()))
            .unwrap_or_else(|| "Choose agent".into())
    }

    pub fn git_draft_source(self) -> (Option<String>, Option<String>) {
        let thread = self.view.get().filter(|id| {
            self.threads.with(|threads| {
                threads
                    .iter()
                    .find(|t| &t.id == id)
                    .is_none_or(|t| matches!(t.runtime.as_str(), "claude" | "claude_cli"))
            })
        });
        let account = (self.runtime() == "claude")
            .then(|| {
                self.model_account("claude")
                    .or_else(|| self.profile().and_then(|p| p.account))
            })
            .flatten();
        (thread, account)
    }

    fn native_claude_available(self) -> bool {
        self.accounts.with(|list| {
            list.as_ref().is_some_and(|list| {
                list.accounts
                    .iter()
                    .any(|a| a.native_claude() && a.usable())
            })
        })
    }

    pub fn no_agent(self) -> bool {
        self.no_local_agent.get()
            && !self.native_claude_available()
            && (self.acc_sel().is_empty() || self.account_block_reason().is_none())
    }

    pub fn selected_claude_account(self) -> Option<Account> {
        if self.runtime() != "claude" {
            return None;
        }
        let requested = self
            .model_account("claude")
            .or_else(|| self.profile().and_then(|p| p.account));
        let prior = self.view.get().and_then(|id| {
            self.threads.with(|ts| {
                ts.iter()
                    .find(|t| t.id == id && matches!(t.runtime.as_str(), "claude" | "claude_cli"))
                    .and_then(|t| t.account.clone())
            })
        });
        self.accounts.with(|list| {
            list.as_ref()?
                .selected_claude(requested.as_deref(), prior.as_deref())
                .cloned()
        })
    }

    fn selected_native_claude(self) -> bool {
        self.selected_claude_account()
            .is_some_and(|a| a.native_claude())
    }
    pub fn mode_allowed(self, mode: &str) -> bool {
        crate::chat_model::claude_mode_allowed(mode, self.selected_native_claude())
    }

    pub fn modes(self) -> Vec<Mode> {
        let native = self.selected_native_claude();
        modes_for(&self.runtime())
            .iter()
            .copied()
            .filter(|m| crate::chat_model::claude_mode_allowed(m.0, native))
            .collect()
    }

    pub fn configured_mode(self) -> Option<String> {
        let rt = self.runtime();
        let node = self.node.get_value();
        self.mode_defaults.with(|rows| {
            rows.iter()
                .rev()
                .find(|row| row.agent_id == rt && row.node.as_ref().is_none_or(|n| n == &node))
                .map(|row| row.permission_mode.clone())
        })
    }

    pub fn effective_mode(self) -> Option<Mode> {
        let list = self.modes();
        let pick = |v: &str| list.iter().find(|m| m.0 == v).copied();
        self.explicit_mode()
            .and_then(|p| pick(&p))
            .or_else(|| {
                self.profile()
                    .and_then(|x| x.permission_mode)
                    .and_then(|m| pick(&m))
            })
            .or_else(|| self.configured_mode().and_then(|m| pick(&m)))
            .or_else(|| pick(default_mode(&self.runtime())))
            .or_else(|| list.first().copied())
    }

    pub fn model_sel(self, rt: &str) -> ModelSel {
        self.model_rev.track();
        let own = self.own_sel(rt).map(|s| s.layer());
        let profile = self
            .profile()
            .filter(|p| p.runtime == rt)
            .map(|p| (p.model, p.thinking_level));
        let (model, effort) = self.choices.with(|c| {
            crate::model_pick::layered(&[
                own.as_ref(),
                profile.as_ref(),
                c.workspace.get(rt).map(ModelSel::layer).as_ref(),
                c.global.get(rt).map(ModelSel::layer).as_ref(),
            ])
        });
        ModelSel { model, effort }
    }

    /// What this conversation itself asks for, leaving the rest to the hub. `None` while a
    /// conversation's choices are still loading.
    pub fn own_sel(self, rt: &str) -> Option<ModelSel> {
        match self.view.get() {
            Some(t) => self.choices.with(|c| {
                (c.of.as_ref() == Some(&t))
                    .then(|| c.thread.get(rt).cloned())
                    .flatten()
            }),
            None => self.fresh_pick.with(|p| p.get(rt).cloned()),
        }
    }

    pub fn workspace_default(self, rt: &str) -> Option<ModelSel> {
        self.choices.with(|c| c.workspace.get(rt).cloned())
    }

    pub fn load_choices(self) {
        let ws = self.ws_id();
        let view = self.view.get_untracked();
        let q = view
            .as_deref()
            .map(|t| format!("?thread={}", api::enc(t)))
            .unwrap_or_default();
        self.spawn(async move {
            let Ok(v) = api::get::<Value>(&format!("/api/workspaces/{}/models{q}", api::enc(&ws))).await
            else {
                return;
            };
            let Ok(mut c) = serde_json::from_value::<super::Choices>(v) else {
                return;
            };
            if self.view.get_untracked() != view {
                return;
            }
            c.of = view;
            for rt in ["claude", "codex"] {
                let key = format!("blazar.model.{rt}");
                let Some(old) = storage::load::<ModelSel>(&key) else {
                    continue;
                };
                storage::remove(&key);
                if c.global.contains_key(rt) || (old.model.is_none() && old.effort.is_none()) {
                    continue;
                }
                let body = json!({ "scope": "global", "runtime": rt, "model": old.model, "effort": old.effort });
                if api::send::<Value>("PUT", &format!("/api/workspaces/{}/models", api::enc(&ws)), &body)
                    .await
                    .is_ok()
                {
                    c.global.insert(rt.to_owned(), old);
                }
            }
            let _ = self.choices.try_set(c);
        });
    }

    fn save_choice(self, scope: &'static str, rt: &str, v: &ModelSel) {
        let ws = self.ws_id();
        let body = json!({
            "scope": scope,
            "thread": self.view.get_untracked(),
            "runtime": rt,
            "model": v.model,
            "effort": v.effort,
        });
        self.spawn(async move {
            if let Err(e) = api::send::<Value>(
                "PUT",
                &format!("/api/workspaces/{}/models", api::enc(&ws)),
                &body,
            )
            .await
            {
                crate::components::toast::toast_error_en("Couldn't save the model choice", &e);
            }
        });
    }

    /// New conversations in this workspace start with `v`.
    pub fn set_workspace_default(self, rt: &str, v: &ModelSel) {
        self.choices.update(|c| {
            c.workspace.insert(rt.to_owned(), v.clone());
        });
        self.save_choice("workspace", rt, v);
        crate::components::toast::toast(
            "New conversations in this workspace will start with this model",
        );
    }

    pub fn running_model(self) -> Option<String> {
        let (sid, model) = self
            .transcript
            .with(|t| (t.last_session.clone(), t.model.clone()));
        match self.model_live.get() {
            Some((s, m)) if sid.as_deref() == Some(s.as_str()) => Some(m),
            _ => model,
        }
    }

    pub fn listed_model(self, rt: &str, id: &str) -> Option<String> {
        (!id.is_empty())
            .then(|| {
                self.models_for(rt)
                    .into_iter()
                    .find(|m| m.id == id)
                    .map(|m| m.label)
            })
            .flatten()
    }

    pub fn default_model_now(self, rt: &str) -> Option<String> {
        let desc = self
            .models_for(rt)
            .into_iter()
            .find(|m| m.id.is_empty())?
            .desc;
        let at = desc.find("currently ")? + "currently ".len();
        let rest = &desc[at..];
        let name = rest[..rest.find(')').unwrap_or(rest.len())].trim();
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// Changes the model of this conversation only; a new conversation keeps the pick until its
    /// first message.
    pub fn set_model_sel(self, rt: &str, v: &ModelSel) {
        if rt != "auto" && self.agent.get_untracked() == AUTO_AGENT {
            self.agent.set(format!("r:{rt}"));
        }
        let prev = self.model_sel(rt);
        match self.view.get_untracked() {
            Some(t) => {
                self.choices.update(|c| {
                    if c.of.as_ref() != Some(&t) {
                        c.of = Some(t.clone());
                        c.thread.clear();
                    }
                    c.thread.insert(rt.to_owned(), v.clone());
                });
                self.save_choice("thread", rt, v);
            }
            None => self.fresh_pick.update(|p| {
                p.insert(rt.to_owned(), v.clone());
            }),
        }
        self.model_rev.update(|n| *n += 1);
        if prev.model != v.model {
            self.live(
                json!({ "model": v.model.clone().unwrap_or_default() }),
                "model",
            );
        }
    }

    pub fn set_prefs(self, f: impl FnOnce(&mut Prefs), live: Option<(Value, &'static str)>) {
        self.prefs.update(f);
        storage::save("blazar.prefs.claude", &self.prefs.get_untracked());
        if let Some((body, what)) = live {
            self.live(body, what);
        }
    }

    pub(super) fn acc_key(self, thread: Option<&str>) -> String {
        format!("blazar.acc.{}.{}", self.ws_id(), thread.unwrap_or("new"))
    }

    pub fn acc_sel(self) -> String {
        self.acc_rev.track();
        let v = self.view.get();
        self.account_pick(v.as_deref())
            .map(|p| p.id)
            .unwrap_or_default()
    }

    fn account_pick(self, thread: Option<&str>) -> Option<AccountPick> {
        let value = self.raw_account_pick(thread)?;
        if let Ok(pick) = serde_json::from_str(&value) {
            return Some(pick);
        }
        // Older installations persisted just the account ID. Keep that ID even
        // if the account disappeared while this workspace was closed.
        let historical = thread.and_then(|id| self.thread_agent(id));
        let agent = historical.unwrap_or_else(|| self.agent.get_untracked());
        let historical_runtime = thread.and_then(|id| {
            self.threads
                .with(|ts| ts.iter().find(|t| t.id == id).map(|t| t.runtime.clone()))
        });
        let provider = historical_runtime
            .map(|rt| {
                if rt == "claude_cli" {
                    "claude".into()
                } else {
                    rt
                }
            })
            .filter(|rt| !rt.is_empty())
            .or_else(|| (!agent.is_empty() && agent != AUTO_AGENT).then(|| self.runtime_of(&agent)))
            .or_else(|| self.account(&value).map(|a| a.provider))
            .unwrap_or_default();
        let agent =
            if !agent.is_empty() && self.runtime_of(&agent) == provider && agent != AUTO_AGENT {
                agent
            } else {
                format!("r:{provider}")
            };
        Some(AccountPick {
            id: value,
            agent,
            provider,
        })
    }

    pub(super) fn pinned_agent(self, thread: Option<&str>) -> Option<String> {
        self.account_pick(thread).map(|p| p.agent)
    }

    pub fn account_block_reason(self) -> Option<String> {
        match self.view_confirmed.get() {
            None => return Some("正在读取会话，请稍后发送。".into()),
            Some(false) => {
                return Some("找不到指定的历史会话。请选择已有会话或打开新对话后发送。".into());
            }
            Some(true) => {}
        }
        self.acc_rev.track();
        let pin = self.account_pick(self.view.get().as_deref());
        if let Some(p) = pin {
            if !super::ACC_RUNTIMES.contains(&p.provider.as_str())
                || p.agent != self.agent.get()
                || self.runtime() != p.provider
                || (p.agent.starts_with("p:") && self.profile().is_none())
            {
                return Some("所选账号与当前助手不匹配，请重新选择账号或助手。".into());
            }
            if p.id == "auto" {
                return None;
            }
            if self.accounts.with(Option::is_none) {
                return Some("正在核对所选账号；读取账号列表后即可发送。".into());
            }
            match self.account(&p.id) {
                None => return Some(format!("所选账号「{}」已移除，请选择其他账号。", p.id)),
                Some(a) if a.provider != p.provider => {
                    return Some(format!(
                        "所选账号「{}」的提供方已变化，请重新选择账号。",
                        a.label
                    ));
                }
                Some(a) => return Self::account_unavailable(&a),
            }
        }
        self.selected_claude_account()
            .as_ref()
            .and_then(Self::account_unavailable)
    }

    fn account_unavailable(a: &Account) -> Option<String> {
        if let Some(hint) = a.registration_needed() {
            Some(format!("「{}」已导入，待登记。{hint}", a.label))
        } else if a.disabled {
            Some(format!("「{}」已停用，请选择其他账号。", a.label))
        } else if !a.usable() {
            Some(format!(
                "「{}」当前不可用，请检查此账号或选择其他账号。",
                a.label
            ))
        } else {
            None
        }
    }

    pub(super) fn raw_account_pick(self, thread: Option<&str>) -> Option<String> {
        let key = self.acc_key(thread);
        self.account_picks
            .with_value(|picks| picks.get(&key).cloned())
            .or_else(|| storage::load_raw(&key))
            .filter(|value| !value.is_empty())
    }

    pub(super) fn save_account_pick(self, thread: Option<&str>, value: String) {
        self.invalidate_mode_request();
        let key = self.acc_key(thread);
        if value.is_empty() {
            storage::remove(&key);
        } else {
            storage::save_raw(&key, &value);
        }
        // A restrictive browser may deny storage. The selection still applies
        // for this visit and must reach the Hub when the user presses Send.
        self.account_picks.update_value(|picks| {
            picks.insert(key, value);
        });
        self.acc_rev.update(|n| *n += 1);
    }

    pub fn set_acc_sel(self, id: &str, thread: Option<&str>) {
        let value = if id.is_empty() {
            String::new()
        } else {
            let agent = self.agent.get_untracked();
            let provider = untrack(|| self.runtime_of(&agent));
            serde_json::to_string(&AccountPick {
                id: id.into(),
                agent,
                provider,
            })
            .expect("string-only account pick")
        };
        self.save_account_pick(thread, value);
    }

    pub fn current_account(self, rt: &str) -> Option<String> {
        let sel = self.acc_sel();
        if sel == "auto" {
            return None;
        }
        if !sel.is_empty() {
            return Some(sel);
        }
        let policy = self
            .accounts
            .with(|a| a.as_ref().and_then(|a| a.modes.get(rt).cloned()))
            .unwrap_or_default();
        match policy.as_str() {
            "" => Some(format!("{rt}-default")),
            "auto" => None,
            id => Some(id.to_owned()),
        }
    }

    pub fn image_block(self) -> Option<String> {
        if self.runtime() == "droid" {
            return Some("Factory Droid can't take images here".into());
        }
        if self.runtime() == "devin" {
            let chosen = self.model_sel("devin").model.unwrap_or_default();
            return self
                .models_for("devin")
                .into_iter()
                .find(|m| m.id == chosen)
                .filter(|m| m.images == Some(false))
                .map(|m| {
                    if m.id.is_empty() {
                        "Devin's default model can't read images".to_owned()
                    } else {
                        format!("{} can't read images", m.label)
                    }
                });
        }
        let id = self.current_account(&self.runtime())?;
        let a = self.account(&id)?;
        a.endpoint
            .filter(|e| !e.images)
            .map(|_| format!("{} can't read images", a.label))
    }

    pub fn account(self, id: &str) -> Option<Account> {
        self.accounts.with(|a| {
            a.as_ref()
                .and_then(|a| a.accounts.iter().find(|x| x.id == id).cloned())
        })
    }

    fn model_account(self, rt: &str) -> Option<String> {
        self.acc_rev.track();
        self.account_pick(self.view.get().as_deref())
            .filter(|p| p.provider == rt)
            .map(|p| p.id)
    }

    fn claude_catalog_revision(self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.accounts.with(|list| {
            if let Some(list) = list {
                list.modes.get("claude").hash(&mut hash);
                for a in list.accounts.iter().filter(|a| a.provider == "claude") {
                    (&a.id, a.workspace_grant_revision, a.usable()).hash(&mut hash);
                }
            }
        });
        hash.finish()
    }

    fn model_key(self, rt: &str) -> String {
        let revision = if rt == "claude" {
            self.claude_catalog_revision()
        } else {
            0
        };
        format!(
            "{rt}\u{1f}{revision}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.view.get().unwrap_or_default(),
            self.agent.get(),
            self.model_account(rt).unwrap_or_default(),
            self.remote()
        )
    }

    pub fn model_list(self, rt: &str) -> Option<ModelList> {
        let key = self.model_key(rt);
        let found = self.models.with(|m| m.get(&key).cloned());
        if found.is_none() {
            self.load_models(rt, false);
        }
        found
    }

    pub fn models_loading(self, rt: &str) -> bool {
        let key = self.model_key(rt);
        self.models_busy.with(|b| b.contains(&key))
    }

    pub fn models_for(self, rt: &str) -> Vec<ModelInfo> {
        self.model_list(rt).map(|l| l.models).unwrap_or_default()
    }

    pub fn load_models(self, rt: &str, refresh: bool) {
        let (key, thread, account, profile, remote) = untrack(move || {
            (
                self.model_key(rt),
                self.view.get(),
                self.model_account(rt),
                self.agent.get().strip_prefix("p:").map(str::to_owned),
                self.remote(),
            )
        });
        if untrack(|| self.models_busy.with(|b| b.contains(&key))) {
            return;
        }
        self.models_busy.update(|b| {
            b.insert(key.clone());
        });
        let mut q = vec![format!("runtime={}", api::enc(rt))];
        if let Some(t) = thread {
            q.push(format!("thread={}", api::enc(&t)));
        }
        if let Some(a) = account {
            q.push(format!("account={}", api::enc(&a)));
        }
        if let Some(p) = profile {
            q.push(format!("profile={}", api::enc(&p)));
        }
        q.push(format!("brain={}", if remote { "node" } else { "local" }));
        if refresh {
            q.push("refresh=true".into());
        }
        let url = format!(
            "/api/workspaces/{}/model-list?{}",
            api::enc(&self.ws_id()),
            q.join("&")
        );
        self.spawn(async move {
            let got = api::get::<ModelList>(&url).await;
            let _ = self.models_busy.try_update(|b| {
                b.remove(&key);
            });
            let _ = self.models.try_update(|m| match got {
                Ok(list) => {
                    m.insert(key, list);
                }
                Err(e) => {
                    let entry = m.entry(key).or_default();
                    entry.stale = !entry.models.is_empty();
                    entry.error = Some(format!("Couldn't load the model list: {e}"));
                }
            });
        });
    }

    pub fn ctx_file(self) -> Option<String> {
        let cur = self.files.current.get()?;
        (self.ctx_on.get().as_deref() == Some(cur.as_str())).then_some(cur)
    }

    pub fn load_catalogs(self) {
        self.spawn(async move {
            if let Ok(modes) =
                api::get::<Vec<super::PermissionDefault>>("/api/agent-configs/permissions").await
            {
                let _ = self.mode_defaults.try_set(modes);
            }
        });
        self.spawn(async move {
            if let Ok(a) = api::get::<Vec<AgentInfo>>("/api/agents").await {
                let _ = self.agents.try_set(a);
            }
            if let Ok(p) = api::get::<Vec<Profile>>("/api/agent-profiles").await {
                let _ = self.profiles.try_set(p);
            }
            if let Ok(r) = api::get::<Value>("/api/routing").await {
                let on = r["enabled"].as_bool().unwrap_or(false);
                let _ = self.routing.try_set(Some(on));
                if on
                    && self.view.get_untracked().is_none()
                    && untrack(|| self.pinned_agent(None)).is_none()
                    && self.agent.get_untracked() != AUTO_AGENT
                {
                    let _ = self.agent.try_set(AUTO_AGENT.to_owned());
                }
            }
            if let Ok(r) = api::get::<api::Runtimes>("/api/runtimes").await {
                let ok = r
                    .runtimes
                    .iter()
                    .filter(|x| x.installed && x.authed != Some(false))
                    .map(|x| x.id.clone())
                    .collect();
                let _ = self.installed.try_set(Some(ok));
                let none = !self.remote() && !r.runtimes.iter().any(|x| x.installed);
                let _ = self.no_local_agent.try_set(none);
            }
            self.fix_agent();
        });
        self.load_accounts();
    }

    pub fn load_accounts(self) {
        self.spawn(refresh(self.accounts_fetch, move || async move {
            if let Ok(a) = api::get::<Accounts>("/api/accounts").await {
                let _ = self.accounts.try_set(Some(a));
                if self.installed.get_untracked().is_some() {
                    self.fix_agent();
                }
            }
        }));
    }

    pub fn load_catalog(self) {
        let mut url = format!(
            "/api/runtimes/claude/catalog?workspace={}",
            api::enc(&self.ws_id())
        );
        if let Some(thread) = self.view.get() {
            url.push_str(&format!("&thread={}", api::enc(&thread)));
        }
        if let Some(account) = self.model_account("claude") {
            url.push_str(&format!("&account={}", api::enc(&account)));
        } else if let Some(profile) = self.agent.get().strip_prefix("p:") {
            url.push_str(&format!("&profile={}", api::enc(profile)));
        }
        let scope = format!("{} {url}", self.claude_catalog_revision());
        if self
            .catalog_query
            .with_untracked(|old| old.as_ref() == Some(&scope))
        {
            return;
        }
        self.catalog_query.set(Some(scope.clone()));
        self.catalog.set(Some(Catalog::default()));
        self.spawn(async move {
            if let Ok(c) = api::get::<Catalog>(&url).await
                && self
                    .catalog_query
                    .try_with_untracked(|key| key.as_ref() == Some(&scope))
                    == Some(true)
            {
                let _ = self.catalog.try_set(Some(c));
            }
        });
    }

    pub fn load_snippets(self) {
        self.spawn(async move {
            if let Ok(s) = api::get::<Vec<Snippet>>("/api/snippets").await {
                let _ = self.snippets.try_set(s);
            }
        });
    }

    pub fn runtimes(self) -> Vec<AgentInfo> {
        let installed = self.installed.get();
        let has_native = self.native_claude_available();
        let pending = self.accounts.with(|list| {
            list.as_ref().is_some_and(|list| {
                list.accounts
                    .iter()
                    .any(|a| a.registration_needed().is_some())
            })
        });
        let remote = self.remote();
        self.agents
            .get()
            .into_iter()
            .filter(|a| {
                (installed.as_ref().is_none_or(|i| i.contains(&a.id))
                    || a.id == "claude" && (has_native || pending))
                    && (!remote || a.remote_hands)
            })
            .collect()
    }

    fn fix_agent(self) {
        if !self.alive()
            || self.view.get_untracked().is_some()
            || untrack(|| self.pinned_agent(None)).is_some()
        {
            return;
        }
        let cur = self.agent.get_untracked();
        if cur == "r:claude" && self.accounts.with_untracked(Option::is_none) {
            return;
        }
        let ok = if cur == AUTO_AGENT {
            self.routing.get_untracked() != Some(false)
        } else if let Some(id) = cur.strip_prefix("p:") {
            self.profiles
                .with_untracked(|p| p.iter().any(|x| x.id == id))
        } else if let Some(id) = cur.strip_prefix("r:") {
            self.runtimes_untracked().iter().any(|x| x.id == id)
        } else {
            false
        };
        if !ok {
            let first = self
                .profiles
                .with_untracked(|p| p.first().map(|x| format!("p:{}", x.id)))
                .or_else(|| {
                    self.runtimes_untracked()
                        .first()
                        .map(|x| format!("r:{}", x.id))
                });
            if let Some(f) = first {
                self.agent.set(f);
            }
        }
    }

    fn runtimes_untracked(self) -> Vec<AgentInfo> {
        untrack(move || self.runtimes())
    }

    pub fn set_agent(self, v: String) {
        if self.agent.get_untracked() != v {
            self.set_acc_sel("", self.view.get_untracked().as_deref());
        }
        storage::save_raw(&format!("blazar.agent.{}", self.ws_id()), &v);
        self.agent.set(v);
    }
}
