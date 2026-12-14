#[path = "../src/pages/workspace/chat/composer/draft.rs"]
mod draft;

use draft::{Drafts, Write};

const KEY: &str = "blazar.draft.ws";

#[test]
fn waits_a_quarter_second_after_the_last_keystroke() {
    assert_eq!(draft::DELAY_MS, 250);
}

#[test]
fn keystrokes_are_held_and_written_once() {
    let mut d = Drafts::default();
    for text in ["h", "he", "hel", "hello"] {
        assert_eq!(d.changed(KEY, text), None, "打字时不立刻写");
        assert!(d.is_pending());
    }
    assert_eq!(d.flush(), Some(Write::Save(KEY.into(), "hello".into())));
    assert_eq!(d.flush(), None, "写过一次就不再重复写");
    assert!(!d.is_pending());
}

#[test]
fn clearing_removes_at_once_and_drops_what_was_held() {
    let mut d = Drafts::default();
    d.changed(KEY, "about to send");
    assert_eq!(d.changed(KEY, ""), Some(Write::Remove(KEY.into())));
    // 计时器稍后到点时不能把发出去的内容写回来。
    assert_eq!(d.flush(), None);
}

#[test]
fn flushing_on_hide_keeps_the_latest_text() {
    let mut d = Drafts::default();
    d.changed(KEY, "first");
    d.changed(KEY, "first draft");
    assert_eq!(
        d.flush(),
        Some(Write::Save(KEY.into(), "first draft".into()))
    );
    assert_eq!(d.flush(), None);
}
