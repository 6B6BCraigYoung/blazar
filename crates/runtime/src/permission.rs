//! One permission vocabulary in, each agent's own spelling out.
//!
//! Callers (send_prompt, autopilots, agent profiles, inherited modes) speak
//! the Claude vocabulary — `auto / default / acceptEdits / plan /
//! bypassPermissions` — but a mode can also arrive in Codex's sandbox
//! spelling, either kebab (`workspace-write`, the CLI flag) or camel
//! (`workspaceWrite`, what the app server reports back in `session_started`).
//! Each agent gets the mode translated to a value its CLI accepts, or nothing:
//! an unknown value must never reach a command line (Claude exits 1 on
//! `--permission-mode workspaceWrite`).

/// Modes callers may pass to `send_prompt`.
pub const NEUTRAL: &[&str] = &[
    "auto",
    "default",
    "acceptEdits",
    "plan",
    "bypassPermissions",
];

/// The Codex sandbox (`-s`, `thread/start.sandbox`) for any spelling of a mode.
#[must_use]
pub fn codex_sandbox(mode: &str) -> Option<&'static str> {
    Some(match mode {
        "read-only" | "readOnly" | "plan" => "read-only",
        "workspace-write" | "workspaceWrite" | "default" | "acceptEdits" | "auto" | "ask" => {
            "workspace-write"
        }
        "danger-full-access" | "dangerFullAccess" | "bypassPermissions" | "dontAsk" => {
            "danger-full-access"
        }
        _ => return None,
    })
}

/// Codex's approval policy that goes with a sandbox.
#[must_use]
pub fn codex_approval(sandbox: &str) -> &'static str {
    if sandbox == "danger-full-access" {
        "never"
    } else {
        "on-request"
    }
}

/// Claude's `--permission-mode` for any spelling of a mode.
#[must_use]
pub fn claude_mode(mode: &str) -> Option<&'static str> {
    Some(match mode {
        "default" => "default",
        "auto" => "auto",
        "acceptEdits" | "workspace-write" | "workspaceWrite" => "acceptEdits",
        "plan" | "read-only" | "readOnly" => "plan",
        "bypassPermissions" | "danger-full-access" | "dangerFullAccess" => "bypassPermissions",
        "dontAsk" => "dontAsk",
        _ => return None,
    })
}

/// A Codex sandbox spelling in the caller vocabulary, so a mode read back from
/// a Codex session can be handed on to any agent.
#[must_use]
pub fn neutral(mode: &str) -> Option<&'static str> {
    match mode {
        "auto" => Some("auto"),
        "dontAsk" => Some("bypassPermissions"),
        _ => claude_mode(mode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_caller_mode_reaches_codex_and_claude() {
        let table = [
            ("auto", "workspace-write", "auto"),
            ("default", "workspace-write", "default"),
            ("acceptEdits", "workspace-write", "acceptEdits"),
            ("plan", "read-only", "plan"),
            (
                "bypassPermissions",
                "danger-full-access",
                "bypassPermissions",
            ),
        ];
        for (mode, codex, claude) in table {
            assert_eq!(codex_sandbox(mode), Some(codex), "{mode}");
            assert_eq!(claude_mode(mode), Some(claude), "{mode}");
        }
        assert_eq!(table.len(), NEUTRAL.len());
    }

    #[test]
    fn codex_spellings_never_reach_claude_verbatim() {
        for (codex, claude) in [
            ("workspaceWrite", "acceptEdits"),
            ("workspace-write", "acceptEdits"),
            ("readOnly", "plan"),
            ("read-only", "plan"),
            ("dangerFullAccess", "bypassPermissions"),
            ("danger-full-access", "bypassPermissions"),
        ] {
            assert_eq!(claude_mode(codex), Some(claude));
            assert_eq!(neutral(codex), Some(claude));
        }
        assert_eq!(claude_mode("yolo"), None);
        assert_eq!(codex_sandbox("yolo"), None);
    }

    #[test]
    fn codex_camel_case_is_understood() {
        assert_eq!(codex_sandbox("workspaceWrite"), Some("workspace-write"));
        assert_eq!(codex_sandbox("readOnly"), Some("read-only"));
        assert_eq!(
            codex_sandbox("dangerFullAccess"),
            Some("danger-full-access")
        );
        assert_eq!(codex_approval("danger-full-access"), "never");
        assert_eq!(codex_approval("workspace-write"), "on-request");
    }
}
