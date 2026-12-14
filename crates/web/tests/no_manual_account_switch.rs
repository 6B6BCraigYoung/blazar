//! Which account a chat uses is chosen per chat or spread automatically. The
//! pages that used to switch another hub's "current account" only show it now.

const PEER_HUBS: &str = include_str!("../src/pages/nodes/hubs.rs");

#[test]
fn the_peer_hub_page_only_shows_which_account_is_used() {
    assert!(!PEER_HUBS.contains("<select"), "no account dropdown");
    assert!(
        !PEER_HUBS.contains("/hubs/mode"),
        "no request that changes the peer's account"
    );
    assert!(
        PEER_HUBS.contains("pref-text"),
        "the account in use is still shown"
    );
}
