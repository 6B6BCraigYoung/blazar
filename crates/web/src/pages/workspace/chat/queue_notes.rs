//! Wording for the queue and background-task notes in the chat composer.

/// "Couldn't send: <why>", in the hub's own words, because the generic failure
/// toast keeps the reason out of sight.
#[must_use]
pub fn send_failure_text(message: &str, detail: Option<&str>) -> String {
    let why = detail.unwrap_or(message).trim();
    let why: String = why.chars().take(200).collect();
    if why.is_empty() {
        "Couldn't send".to_owned()
    } else {
        format!("Couldn't send: {why}")
    }
}

/// What to tell the user while only background tasks are left running.
#[must_use]
pub fn background_note(n: u32) -> Option<String> {
    (n > 0).then(|| {
        let tasks = if n == 1 {
            "1 background task is".to_owned()
        } else {
            format!("{n} background tasks are")
        };
        format!("{tasks} still running · your message will be sent right away")
    })
}
