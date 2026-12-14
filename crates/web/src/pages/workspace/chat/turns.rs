#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub head: String,
    pub keys: Vec<String>,
}

pub fn group_turns(items: impl IntoIterator<Item = (String, bool)>) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    for (key, user) in items {
        match turns.last_mut() {
            Some(turn) if !user => turn.keys.push(key),
            _ => turns.push(Turn {
                head: key.clone(),
                keys: vec![key],
            }),
        }
    }
    turns
}

// Removing an old page can lower scrollTop while the viewport stays pinned.
// Match keepScroll in scroll.js, including one pixel of rounding tolerance.
pub fn follow_bottom(previous: bool, last: i32, top: i32, gap: i32) -> bool {
    if gap <= 1 {
        true
    } else if top + 1 < last {
        false
    } else {
        gap < 80 || previous
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_the_page_keeps_the_tail_pinned_but_scrolling_up_releases_it() {
        assert!(follow_bottom(true, 81916, 76482, 0));
        assert!(follow_bottom(true, 81916, 76482, 1));
        assert!(!follow_bottom(true, 81916, 81896, 20));
        assert!(!follow_bottom(false, 150, 160, 120));
        assert!(follow_bottom(false, 160, 220, 60));
    }

    fn turns(items: &[(&str, bool)]) -> Vec<(String, Vec<String>)> {
        group_turns(items.iter().map(|(k, u)| ((*k).to_owned(), *u)))
            .into_iter()
            .map(|t| (t.head, t.keys))
            .collect()
    }

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_owned()).collect()
    }

    #[test]
    fn each_user_message_opens_a_turn_that_holds_everything_until_the_next() {
        assert_eq!(
            turns(&[
                ("u1", true),
                ("a1", false),
                ("f1", false),
                ("u2", true),
                ("a2", false),
            ]),
            vec![
                ("u1".to_owned(), keys(&["u1", "a1", "f1"])),
                ("u2".to_owned(), keys(&["u2", "a2"])),
            ]
        );
    }

    #[test]
    fn rows_before_the_first_user_message_form_a_turn_without_a_head() {
        assert_eq!(
            turns(&[("m0", false), ("f0", false), ("u1", true), ("a1", false)]),
            vec![
                ("m0".to_owned(), keys(&["m0", "f0"])),
                ("u1".to_owned(), keys(&["u1", "a1"])),
            ]
        );
    }

    #[test]
    fn consecutive_user_messages_and_empty_input_stay_separate() {
        assert_eq!(
            turns(&[("u1", true), ("u2", true)]),
            vec![
                ("u1".to_owned(), keys(&["u1"])),
                ("u2".to_owned(), keys(&["u2"])),
            ]
        );
        assert!(turns(&[]).is_empty());
    }
}
