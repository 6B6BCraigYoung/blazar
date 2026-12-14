use serde_json::{Value, json};
use std::collections::HashMap;

pub fn clear_view_pending<T, U>(pending: &mut Vec<T>, orphans: &mut HashMap<String, U>) {
    pending.clear();
    orphans.clear();
}

/// A resume can change the process ID. The thread identifies the conversation.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct ModeScope {
    pub workspace: String,
    pub thread: Option<String>,
    pub runtime: String,
    pub agent: String,
    pub account: String,
}

impl ModeScope {
    pub fn key(&self) -> Option<String> {
        let thread = self.thread.as_ref().filter(|id| !id.is_empty())?;
        let key = serde_json::to_string(&(
            &self.workspace,
            thread,
            &self.runtime,
            &self.agent,
            &self.account,
        ))
        .ok()?;
        Some(format!("blazar.mode.v1.{key}"))
    }

    pub fn into_thread(mut self, thread: &str, account: Option<&str>) -> Option<Self> {
        if self.thread.is_some() || thread.is_empty() {
            return None;
        }
        if let Some(actual) = account.filter(|s| !s.is_empty()) {
            if self.account != "auto" && self.account != actual {
                return None;
            }
            self.account = actual.to_owned();
        }
        self.thread = Some(thread.into());
        Some(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendContext {
    pub workspace: String,
    pub thread: Option<String>,
    pub revision: u64,
}

impl SendContext {
    pub fn queue_request(&self, request: &Value) -> Value {
        json!({"thread_id": self.thread, "request": request, "append": true})
    }

    pub fn matches(&self, workspace: &str, thread: Option<&str>, revision: u64) -> bool {
        self.workspace == workspace && self.thread.as_deref() == thread && self.revision == revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode_scope() -> ModeScope {
        ModeScope {
            workspace: "w".into(),
            thread: Some("t".into()),
            runtime: "codex".into(),
            agent: "p:review".into(),
            account: "a".into(),
        }
    }

    #[test]
    fn permission_choices_are_scoped_to_a_single_destination() {
        let scope = mode_scope();
        for other in [
            ModeScope {
                workspace: "elsewhere".into(),
                ..mode_scope()
            },
            ModeScope {
                thread: Some("u".into()),
                ..mode_scope()
            },
            ModeScope {
                runtime: "claude".into(),
                ..mode_scope()
            },
            ModeScope {
                agent: "r:codex".into(),
                ..mode_scope()
            },
            ModeScope {
                account: "b".into(),
                ..mode_scope()
            },
        ] {
            assert_ne!(scope.key(), other.key());
        }
        assert!(scope.into_thread("u", None).is_none());
    }

    #[test]
    fn only_an_accepted_draft_has_a_storage_key_on_its_assigned_account() {
        let draft = ModeScope {
            thread: None,
            ..mode_scope()
        };
        assert!(draft.key().is_none());
        assert!(draft.clone().into_thread("t", Some("b")).is_none());
        assert_eq!(
            draft.clone().into_thread("t", Some("a")),
            Some(mode_scope())
        );
        let automatic = ModeScope {
            account: "auto".into(),
            ..draft
        };
        assert_eq!(automatic.into_thread("t", Some("a")), Some(mode_scope()));
    }

    fn origin(thread: Option<&str>) -> SendContext {
        SendContext {
            workspace: "workspace-a".into(),
            thread: thread.map(str::to_owned),
            revision: 3,
        }
    }

    #[test]
    fn queue_fallback_uses_the_original_thread_and_complete_request() {
        let captured = origin(Some("thread-a"));
        let request = json!({"text":"hello", "resume_session":"thread-a", "account":"account-a"});
        let queued = captured.queue_request(&request);
        assert_eq!(queued["thread_id"], "thread-a");
        assert_eq!(queued["request"], request);
        assert_eq!(queued["append"], true);
        assert!(!captured.matches("workspace-a", Some("thread-b"), 4));
    }

    #[test]
    fn delayed_responses_do_not_select_another_workspace_or_new_chat() {
        let captured = origin(None);
        assert!(captured.matches("workspace-a", None, 3));
        assert!(!captured.matches("workspace-b", None, 3));
        assert!(!captured.matches("workspace-a", None, 5));
        assert!(!captured.matches("workspace-a", Some("thread-a"), 3));
        assert_eq!(
            captured.queue_request(&json!({"text":"hello"}))["thread_id"],
            Value::Null
        );
    }

    #[test]
    fn switching_conversations_removes_stale_optimistic_messages() {
        let mut pending = vec!["message from thread-a"];
        let mut orphans = HashMap::from([("session-a".into(), vec!["live reply"])]);
        clear_view_pending(&mut pending, &mut orphans);
        assert!(pending.is_empty());
        assert!(orphans.is_empty());
    }
}
