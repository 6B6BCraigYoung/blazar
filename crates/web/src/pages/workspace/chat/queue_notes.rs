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

/// What to tell the user while only background tasks are left running. With
/// `input_closed` the session can no longer read messages, so they wait for
/// the tasks (or for the user to end them).
#[must_use]
pub fn background_note(n: u32, input_closed: bool) -> Option<String> {
    let tasks = |one: &str, many: &str| {
        if n == 1 {
            format!("1 background task {one}")
        } else {
            format!("{n} background tasks {many}")
        }
    };
    if input_closed {
        let what = if n == 0 {
            "its background work finishes".to_owned()
        } else {
            tasks("finishes", "finish")
        };
        return Some(format!(
            "This conversation can't take messages until {what} · queued messages are sent then, or end the background tasks to send now"
        ));
    }
    (n > 0).then(|| {
        format!(
            "{} still running · your message will be sent right away",
            tasks("is", "are")
        )
    })
}

/// Shown while a remote conversation's blazar-fleet tools can't reach Blazar.
pub const FLEET_DOWN_NOTE: &str = "The tunnel back to Blazar from this machine dropped and couldn't be restored on the port this conversation was started with · Blazar keeps retrying; a new conversation gets a working connection";

/// The queued-message note: when it will actually go out.
#[must_use]
pub fn queued_when(input_closed: bool) -> &'static str {
    if input_closed {
        "Sends when the background tasks finish"
    } else {
        "Sends after this turn"
    }
}

#[cfg(test)]
mod background_tests {
    use super::*;

    #[test]
    fn notes_say_when_a_message_goes_out() {
        assert_eq!(
            background_note(2, false).unwrap(),
            "2 background tasks are still running · your message will be sent right away"
        );
        assert_eq!(
            background_note(1, false).unwrap(),
            "1 background task is still running · your message will be sent right away"
        );
        assert!(background_note(0, false).is_none());
        let closed = background_note(1, true).unwrap();
        assert!(
            closed.contains("until 1 background task finishes")
                && closed.contains("end the background tasks"),
            "{closed}"
        );
        assert!(
            background_note(0, true)
                .unwrap()
                .contains("its background work")
        );
    }
}
