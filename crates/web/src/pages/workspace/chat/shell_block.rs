use super::super::test_task::ShellDraft;
use super::Chat;
use blazar_core_types::EntryKind;
use leptos::prelude::*;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Source {
    thread: String,
    session: String,
    seq: u64,
    message: Arc<str>,
}

impl Source {
    pub fn new(chat: Chat, key: &str, message: &str) -> Option<Self> {
        let (session, seq) = key.split_once(':')?;
        Some(Self {
            thread: chat.view.get_untracked()?,
            session: session.into(),
            seq: seq.parse().ok()?,
            message: message.into(),
        })
    }

    pub fn visible(&self, chat: Chat) -> bool {
        if chat.view.get().as_deref() != Some(&self.thread)
            || !matches!(chat.explicit_mode().as_deref(), None | Some("default"))
        {
            return false;
        }
        chat.threads.with(|threads| {
            threads
                .iter()
                .find(|t| t.id == self.thread)
                .is_some_and(|t| {
                    matches!(t.runtime.as_str(), "claude" | "claude_cli")
                        && t.latest.as_deref() == Some(&self.session)
                        && matches!(
                            t.status.as_deref(),
                            Some("running" | "idle" | "awaiting_approval")
                        )
                        && chat.accounts.with(|accounts| {
                            accounts.as_ref().is_some_and(|a| {
                                a.accounts.iter().any(|a| {
                                    t.account.as_ref() == Some(&a.id)
                                        && a.native_claude()
                                        && a.usable()
                                })
                            })
                        })
                })
        })
    }

    pub fn current(&self, chat: Chat) -> bool {
        self.visible(chat) && chat.rows.with(|rows| {
            let session = || rows.iter().filter(|r|
                r.session_id == self.session && r.parent.is_none() && !r.rewound && !r.elided);
            session().any(|r| r.seq == self.seq &&
                matches!(&r.kind, EntryKind::AssistantMessage { text } if text == self.message.as_ref()))
                && session().rev().find_map(|r| match &r.kind {
                    EntryKind::SessionStarted { permission_mode, .. } => Some(permission_mode.as_deref() == Some("default")),
                    _ => None,
                }) == Some(true)
        })
    }

    pub fn open(&self, chat: Chat, script: &str) {
        if !self.current(chat)
            || chat.block_draft.with_untracked(Option::is_some)
            || document()
                .query_selector("[aria-modal=true]")
                .ok()
                .flatten()
                .is_some()
        {
            return;
        }
        chat.block_draft.set(Some(BlockDraft {
            source: self.clone(),
            input: ShellDraft {
                workspace: chat.ws_id(),
                session: self.session.clone(),
                script: script.into(),
            },
        }));
    }
}

#[derive(Clone)]
pub(super) struct BlockDraft {
    pub source: Source,
    pub input: ShellDraft,
}
