//! Which accounts the accounts list shows. Pure so it tests natively.

/// Rows the list shows, and the disabled accounts kept out of it (the footer
/// 「⋯」 menu re-enables those). A deep link to one account (`?account=`)
/// shows that account even when it is disabled.
pub fn split_disabled<T>(
    list: Vec<T>,
    disabled: impl Fn(&T) -> bool,
    deep_link: bool,
) -> (Vec<T>, Vec<T>) {
    if deep_link {
        return (list, Vec::new());
    }
    list.into_iter().partition(|x| !disabled(x))
}
