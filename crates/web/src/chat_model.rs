use std::collections::HashMap;
use std::rc::Rc;

use blazar_core_types::{EntryKind, McpServerStatus, NormalizedEntry, RateLimitWindow};
use serde::Deserialize;
use serde_json::Value;

mod approvals;
mod builder;
mod finish;
mod groups;
mod tools;

pub use approvals::{
    ALWAYS_UNMATCHABLE_EN, ALWAYS_UNMATCHABLE_ZH, ApprovalKey, always_rule, always_scope_en,
    always_scope_zh, always_unmatchable, approval_choices, approval_key, approval_title,
    approval_what, first_open, fleet_ask,
};
pub use builder::Model;
#[cfg(test)]
pub use builder::build;
pub use finish::step_sig;
pub use groups::{Group, group_sig, group_steps};
pub use tools::{
    SHELL_TOOLS, edit_diff, fleet_target, is_fleet, raw_input, rel_path, tool_name, tool_title,
    write_preview,
};

/// Account known to the composer ahead of dispatch. A fresh automatic selection is resolved by the hub.
pub fn claude_picker_account<'a>(
    requested: Option<&'a str>,
    prior_token: Option<&'a str>,
    configured: Option<&'a str>,
) -> Option<&'a str> {
    let selection = match requested {
        Some("auto") => return prior_token,
        Some(id) if !id.is_empty() => id,
        _ => prior_token.or(configured).unwrap_or("default"),
    };
    match selection {
        "auto" => None,
        "" | "default" => Some("claude-default"),
        id => Some(id),
    }
}

pub fn claude_mode_allowed(mode: &str, native: bool) -> bool {
    !native || matches!(mode, "default" | "plan" | "acceptEdits")
}

#[cfg(test)]
#[test]
fn permission_menu_uses_only_a_resolved_native_selection() {
    assert_eq!(
        claude_picker_account(Some("legacy"), Some("native"), Some("native")),
        Some("legacy")
    );
    assert_eq!(
        claude_picker_account(Some("auto"), Some("native"), Some("legacy")),
        Some("native")
    );
    assert_eq!(
        claude_picker_account(Some("auto"), None, Some("native")),
        None
    );
    assert_eq!(claude_picker_account(None, None, Some("auto")), None);
    assert_eq!(
        claude_picker_account(None, None, None),
        Some("claude-default")
    );
    assert_eq!(
        claude_picker_account(Some("default"), Some("native"), None),
        Some("claude-default")
    );
    for mode in ["default", "plan", "acceptEdits"] {
        assert!(claude_mode_allowed(mode, true));
    }
    for mode in ["auto", "bypassPermissions"] {
        assert!(!claude_mode_allowed(mode, true));
        assert!(claude_mode_allowed(mode, false));
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub session_id: String,
    pub seq: u64,

    pub ts: i64,
    pub parent: Option<String>,
    pub rewound: bool,
    pub elided: bool,
    pub kind: EntryKind,
}

#[derive(Deserialize)]
pub struct HistRow {
    session_id: String,
    seq: u64,
    #[serde(default)]
    ts: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    rewound: bool,
    #[serde(default)]
    elided: bool,
    kind: EntryKind,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum HistItem {
    Row(Box<HistRow>),
    Unreadable(serde::de::IgnoredAny),
}

impl HistItem {
    pub fn into_row(self) -> Option<Row> {
        let Self::Row(h) = self else {
            return None;
        };
        let h = *h;
        Some(Row {
            ts: parse_ts(&h.ts),
            kind: h.kind,
            session_id: h.session_id,
            seq: h.seq,
            parent: h.parent,
            rewound: h.rewound,
            elided: h.elided,
        })
    }
}

fn parse_ts(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s).map_or(0, |t| t.timestamp_millis())
}

impl Row {
    pub fn from_live(session_id: String, e: NormalizedEntry) -> Self {
        Self {
            session_id,
            seq: e.seq,
            ts: e.ts.timestamp_millis(),
            parent: e.parent_tool_use_id.map(|t| t.0),
            rewound: false,
            elided: false,
            kind: e.kind,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum St {
    Run,
    Ok,
    Err,
}

impl St {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Ok => "ok",
            Self::Err => "err",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Todo {
    pub content: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Extra {
    None,

    Cmd(String),
    Todos(Vec<Todo>),

    Diff {
        rows: Vec<(char, String)>,
        more: usize,
        added: usize,
        removed: usize,
        start: Option<u32>,
    },
    Files(Vec<String>),
    Plan(String),
    Fleet(String),
    /// `send_prompt`：派给哪个工作区，以及派过去的原文。
    Dispatch {
        ws: String,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Res {
    pub shown: String,
    pub full: String,
    pub more: usize,

    pub cls: &'static str,

    pub wss: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub label: String,
    pub tail: String,
    pub arg: String,
    pub state: St,
    pub extra: Extra,
    pub result: Option<Res>,
    pub raw: Option<String>,
    pub ms: Option<u64>,

    pub sub: Vec<Step>,
    pub sub_calls: usize,
    pub sub_last: String,
    pub sub_elided: bool,

    pub images: Vec<ToolImage>,
}

/// 工具结果里的一张图片。`src` 指向 hub 存下的副本；`path` 是工具读的文件（Read 时才有）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolImage {
    pub src: String,
    pub name: String,
    pub path: String,
    pub big: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Thinking { text: String, secs: i64 },
    Tool(Box<Tool>),

    Text(String),

    Bg(String),

    Note(String),

    Orphan(Res),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fold {
    pub steps: Vec<Step>,
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    User {
        sid: String,
        seq: u64,
        text: String,
        first: bool,
        long: bool,
    },
    Assistant {
        text: String,
    },
    Fold(Fold),
    Error {
        text: String,
        by_account: bool,
        cause: blazar_core_types::failure::FailureCause,
    },
    Warn {
        denied: Vec<String>,
        calls: Vec<DeniedCall>,
        auto: bool,
    },
    Meta {
        text: String,
        bad: bool,
    },
    Retry {
        why: String,
        attempt: u32,
        max: u32,
        until: i64,
    },
    Rewound {
        turns: usize,
        items: Vec<Item>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeniedCall {
    pub sid: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub what: String,
    pub reason: Option<String>,
    pub detail: String,
    pub decided: Option<(bool, String)>,
    pub hard: bool,
}

impl DeniedCall {
    pub fn key(&self) -> String {
        format!("{}:{}", self.sid, self.tool_use_id)
    }

    pub fn shell(&self) -> bool {
        blazar_core_types::denial::is_shell(&self.tool_name)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub key: String,

    pub sig: u64,
    pub body: Body,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub id: String,
    pub sid: String,
    pub request: Value,
    pub ask: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub items: Vec<Rc<Item>>,
    frozen: Rc<HashMap<String, usize>>,
    index: HashMap<String, usize>,
    pub pending: Vec<Pending>,
    pub todos: Option<Vec<Todo>>,
    pub mcp: Vec<McpServerStatus>,
    pub rate: Vec<RateLimitWindow>,
    pub context: Option<(u64, u64)>,
    pub cost: f64,
    pub tokens: (u64, u64),
    pub model: Option<String>,

    pub last_session: Option<String>,

    pub turn_tokens: u64,
}

// A fold can contain thousands of consecutive tool calls. Keep each chunk
// small enough that adding a new chunk still leaves some preceding context.
const WINDOW_STEPS: usize = 120;
const FOLD_STEPS: usize = WINDOW_STEPS / 2;

impl Transcript {
    /// First item of the page directly before `end`. Charge each visible step,
    /// keeping folds intact so history expansion and deep links use stable keys.
    pub fn page_start(&self, end: usize) -> usize {
        let end = end.min(self.items.len());
        let mut start = end;
        let mut left = WINDOW_STEPS;
        while start > 0 {
            let cost = match &self.items[start - 1].body {
                Body::Fold(f) => f.steps.len().max(1),
                _ => 1,
            };
            if cost > left && start < end {
                break;
            }
            left = left.saturating_sub(cost);
            start -= 1;
        }
        start
    }

    pub fn item(&self, key: &str) -> Option<&Item> {
        self.index
            .get(key)
            .or_else(|| self.frozen.get(key))
            .and_then(|i| self.items.get(*i))
            .map(Rc::as_ref)
    }
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod synthetic;

#[cfg(test)]
mod incremental_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_skips_entries_it_cannot_read() {
        let items: Vec<HistItem> = serde_json::from_str(
            r#"[
                {"session_id":"s","seq":1,"ts":"2026-10-19T00:00:00Z","cursor":"s:1",
                 "parent":null,"rewound":false,"kind":{"type":"user_message","text":"hi"}},
                {"session_id":"s","seq":2,"kind":{"type":"from_a_newer_hub","x":1}},
                {"session_id":"s","seq":3,"parent":"t1","kind":{"type":"thinking","text":"hm"}}
            ]"#,
        )
        .unwrap();
        let rows: Vec<Row> = items.into_iter().filter_map(HistItem::into_row).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ts, parse_ts("2026-10-19T00:00:00Z"));
        assert!(matches!(&rows[0].kind, EntryKind::UserMessage { text } if text == "hi"));
        assert_eq!((rows[1].seq, rows[1].parent.as_deref()), (3, Some("t1")));
    }
}
