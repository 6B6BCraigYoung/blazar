use leptos::prelude::*;
use serde_json::{Value, json};

use super::{Chat, modes_for, send_context::ModeScope};
use crate::api;
use crate::components::toast::{toast, toast_error_en};

impl ModeScope {
    fn storage(&self) -> Option<(web_sys::Storage, String)> {
        let key = self.key()?;
        Some((web_sys::window()?.session_storage().ok()??, key))
    }
}

impl Chat {
    pub fn mode_scope_hint(self) -> &'static str {
        if self.view.get().is_none() {
            "Applies only to this draft and its first conversation. A reload clears an unsent choice."
        } else if self.running.get() && self.runtime() == "codex" {
            "This conversation, agent and account in this tab only. Codex changes take effect next turn."
        } else {
            "For this conversation, agent and account in this tab only. Other conversations keep their own settings."
        }
    }

    fn mode_scope(self) -> ModeScope {
        let thread = self.view.get();
        let runtime = self.runtime();
        let agent = self.agent.get();
        let selected = self.acc_sel();
        let prior = || {
            thread.as_ref().and_then(|id| {
                self.threads.with(|rows| {
                    rows.iter()
                        .find(|row| {
                            &row.id == id
                                && (row.runtime == runtime
                                    || (row.runtime == "claude_cli" && runtime == "claude"))
                        })
                        .and_then(|row| row.account.clone())
                })
            })
        };
        let requested = (!selected.is_empty())
            .then_some(selected)
            .or_else(|| self.profile().and_then(|p| p.account));
        let account = match requested.as_deref() {
            Some("default") => format!("{runtime}-default"),
            Some("auto") => prior().unwrap_or_else(|| "auto".into()),
            Some(id) if !id.is_empty() => id.to_owned(),
            _ => prior()
                .or_else(|| self.current_account(&runtime))
                .unwrap_or_else(|| "auto".into()),
        };
        ModeScope {
            workspace: self.ws_id(),
            thread,
            runtime,
            agent,
            account,
        }
    }

    pub fn explicit_mode(self) -> Option<String> {
        let scope = self.mode_scope();
        self.mode_picks
            .with(|map| map.get(&scope).cloned())
            .or_else(|| {
                let (store, key) = scope.storage()?;
                store.get_item(&key).ok().flatten()
            })
            .filter(|mode| {
                modes_for(&scope.runtime).iter().any(|m| m.0 == mode) && self.mode_allowed(mode)
            })
    }

    fn remember_mode(self, scope: ModeScope, mode: String) {
        if let Some((store, key)) = scope.storage()
            && store.set_item(&key, &mode).is_err()
        {
            // Do not leave an older, possibly broader choice on reload.
            let _ = store.remove_item(&key);
        }
        self.mode_picks.update(|picks| {
            picks.insert(scope, mode);
        });
    }

    pub(super) fn clear_draft_modes(self) {
        self.mode_picks
            .update(|picks| picks.retain(|scope, _| scope.thread.is_some()));
    }

    // Only migrate an explicit pick carried by the accepted first prompt.
    // An unsolicited QueueSent event has no such proof.
    pub(super) fn draft_mode(self, body: &Value) -> Option<(ModeScope, String)> {
        let scope = self.mode_scope();
        if scope.thread.is_some()
            || !body["resume_session"].is_null()
            || scope.agent.strip_prefix("r:") != body["agent"].as_str()
            || scope.agent.strip_prefix("p:") != body["profile"].as_str()
            || body["account"].as_str().unwrap_or_default() != self.acc_sel()
        {
            return None;
        }
        let mode = self.explicit_mode()?;
        (body["permission_mode"].as_str() == Some(mode.as_str())).then_some((scope, mode))
    }

    pub(super) fn note_draft_mode_sent(
        self,
        scope: ModeScope,
        mode: String,
        thread: &str,
        account: Option<&str>,
    ) {
        if !untrack(|| self.mode_scope() == scope && self.explicit_mode().as_ref() == Some(&mode)) {
            return;
        }
        if let Some(scope) = scope.into_thread(thread, account) {
            self.remember_mode(scope, mode);
        }
        self.clear_draft_modes();
    }

    pub(super) fn invalidate_mode_request(self) {
        self.mode_request
            .update_value(|id| *id = id.wrapping_add(1));
    }

    // Never aim a control at an old transcript, or a process belonging to a
    // different agent/account while a handover is waiting for the next prompt.
    fn mode_session(self, scope: &ModeScope) -> Result<Option<String>, &'static str> {
        let Some(thread) = scope.thread.as_ref() else {
            return Ok(None);
        };
        if !self.running.get() {
            return Ok(None);
        }
        let row = self
            .threads
            .with(|rows| rows.iter().find(|r| &r.id == thread).cloned())
            .ok_or("Refresh the conversation before changing permissions.")?;
        if self.thread_agent(thread).as_ref() != Some(&scope.agent)
            || row.account.as_ref().is_some_and(|a| a != &scope.account)
            || self.auto_runtime().as_ref() != Some(&scope.runtime)
        {
            return Ok(None);
        }
        let sid = self.transcript.with(|t| t.last_session.clone());
        if row.input_closed || sid.is_none() || row.latest != sid {
            return Err("The active turn changed. Refresh the conversation and try again.");
        }
        Ok(sid)
    }

    pub fn set_mode(self, value: &str) {
        let scope = untrack(|| self.mode_scope());
        if !untrack(|| self.modes().iter().any(|m| m.0 == value))
            || self.view_confirmed.get_untracked() != Some(true)
        {
            return;
        }
        self.invalidate_mode_request();
        let request = self.mode_request.get_value();
        let mode = value.to_owned();
        let sid = match untrack(|| self.mode_session(&scope)) {
            Ok(Some(sid)) => sid,
            Ok(None) => {
                self.remember_mode(scope, mode);
                if self.running.get_untracked() {
                    toast("The selected agent and account will use this mode on the next message.");
                }
                return;
            }
            Err(why) => return toast(why),
        };
        let context = self.send_context(scope.thread.clone());
        self.spawn(async move {
            let response = api::send::<Value>("POST", &format!("/api/sessions/{sid}/control"),
                &json!({ "permission_mode": mode })).await;
            if !self.context_is_current(&context) || self.mode_request.get_value() != request
                || !untrack(|| self.mode_scope() == scope
                    && self.mode_session(&scope).ok().flatten().as_ref() == Some(&sid)
                    && self.mode_allowed(&mode))
            {
                return;
            }
            match response {
                Ok(r) if r["accepted"] == true && r["applied"].as_array()
                    .is_some_and(|list| list.iter().any(|key| key == "permission_mode")) => {
                    let next = r["permission_effect"] == "next_turn" || scope.runtime == "codex";
                    self.remember_mode(scope, mode);
                    toast(if next {
                        "Permission mode saved for the next turn. The current turn keeps its permissions."
                    } else {
                        "Permission change requested. The agent has yet to confirm it."
                    });
                }
                Ok(r) => toast(format!("Permission mode unchanged. {}", r["reason"].as_str().unwrap_or("The agent declined the request."))),
                Err(e) => toast_error_en("Could not confirm the permission change", &e),
            }
        });
    }
}
