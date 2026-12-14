#[path = "../src/pages/workspace/chat/queue_notes.rs"]
mod queue_notes;

use queue_notes::{background_note, send_failure_text};

#[test]
fn the_send_toast_names_the_reason() {
    assert_eq!(
        send_failure_text(
            "发送失败",
            Some("A turn is still in progress in this workspace")
        ),
        "Couldn't send: A turn is still in progress in this workspace"
    );
    assert_eq!(send_failure_text("Boom", None), "Couldn't send: Boom");
    assert_eq!(send_failure_text("", None), "Couldn't send");
    let long = "x".repeat(500);
    assert!(send_failure_text(&long, None).chars().count() <= "Couldn't send: ".len() + 200);
}

#[test]
fn says_how_many_background_tasks_are_running() {
    assert_eq!(background_note(0, false), None);
    assert!(
        background_note(1, false)
            .unwrap()
            .starts_with("1 background task is")
    );
    assert!(
        background_note(3, false)
            .unwrap()
            .starts_with("3 background tasks are")
    );
}
