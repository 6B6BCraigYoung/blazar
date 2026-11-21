//! Where a model list came from, as the picker states it.

/// `source` is the hub's tag for the list; `endpoint` says the account is an
/// endpoint account. Lists the CLI reported on the account's AMA say so; an
/// endpoint account without one falls back to its configuration.
#[must_use]
pub fn note(source: Option<&str>, endpoint: bool) -> Option<&'static str> {
    match source {
        Some("ama_cli") => Some(" · 由 AMA 上的 CLI 提供"),
        _ if endpoint => Some(" · 由账号配置提供"),
        _ => None,
    }
}
