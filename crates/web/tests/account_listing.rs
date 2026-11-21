#[path = "../src/pages/runtimes/listing.rs"]
mod listing;

use listing::split_disabled;

#[test]
fn disabled_accounts_stay_out_of_the_list() {
    let list = vec![("a", false), ("default", true), ("b", false)];
    let (shown, off) = split_disabled(list, |x| x.1, false);
    assert_eq!(shown.iter().map(|x| x.0).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(off.iter().map(|x| x.0).collect::<Vec<_>>(), ["default"]);
}

#[test]
fn a_deep_link_still_shows_its_disabled_account() {
    let (shown, off) = split_disabled(vec![("default", true)], |x| x.1, true);
    assert_eq!(shown.len(), 1);
    assert!(off.is_empty());
}
