//! Which list an inbox entry shows in: 「需要你处理」, the open part of 「运行提醒」, or the
//! recent feed below it. Kept free of the UI so it can be tested natively.

use blazar_core_types::failure::FailureCause;
use blazar_core_types::inbox::{Bucket, bucket_of};

/// The hub's `bucket` field when it sent one; an older hub's rows are sorted here by the same
/// rule, so nothing it already listed goes missing.
#[must_use]
pub fn bucket(sent: &str, kind: &str, ref_id: &str, cause: Option<FailureCause>) -> Bucket {
    Bucket::parse(sent).unwrap_or_else(|| bucket_of(kind, ref_id, cause))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shelf {
    /// Waits on you; counted in the badge.
    Needs,
    /// A reminder still open (an alert not cleared, a failure not handled): shown with its
    /// actions, not counted.
    Notice,
    /// Everything else: done, handled, archived, reports.
    Feed,
}

#[derive(Debug, Clone, Default)]
pub struct Entry<'a> {
    pub kind: &'a str,
    pub ref_id: &'a str,
    pub session: &'a str,
    pub archived: bool,
    pub resolved: bool,
    pub handled: bool,
}

impl Entry<'_> {
    #[must_use]
    pub fn open_request(&self) -> bool {
        matches!(self.kind, "approval" | "question")
            && !self.archived
            && !self.resolved
            && !self.ref_id.is_empty()
    }

    #[must_use]
    pub fn open_denial(&self) -> bool {
        self.kind == "denied"
            && !self.archived
            && !self.resolved
            && !self.ref_id.is_empty()
            && !self.session.is_empty()
    }

    #[must_use]
    pub fn open_alert(&self) -> bool {
        self.kind == "alert" && !self.archived && !self.resolved
    }

    #[must_use]
    pub fn open_failure(&self) -> bool {
        self.kind == "run_failed" && !self.handled && !self.archived
    }

    #[must_use]
    pub fn shelf(&self, bucket: Bucket) -> Shelf {
        let open = self.open_request() || self.open_denial() || self.open_failure();
        if bucket == Bucket::Needs && open {
            Shelf::Needs
        } else if self.open_alert() || self.open_failure() {
            Shelf::Notice
        } else {
            Shelf::Feed
        }
    }
}

/// Only these requests use the approvals endpoint. Keep the key stable when
/// e.g. a workspace title changes or the same cards are sorted differently.
pub fn approval_ids<'a>(entries: impl Iterator<Item = Entry<'a>>) -> Vec<String> {
    let mut ids: Vec<_> = entries
        .filter(|e| e.open_request() && !e.ref_id.starts_with("ask:"))
        .map(|e| e.ref_id.to_owned())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_keys_ignore_order_duplicates_questions_with_own_data_and_closed_cards() {
        let card = |ref_id| Entry {
            kind: "approval",
            ref_id,
            ..Entry::default()
        };
        let question = Entry {
            kind: "question",
            ..card("b")
        };
        let closed = Entry {
            resolved: true,
            ..card("c")
        };
        let ask = Entry {
            kind: "question",
            ..card("ask:d")
        };
        let cards = [
            question.clone(),
            closed.clone(),
            card("a"),
            ask.clone(),
            card("a"),
        ];
        assert_eq!(approval_ids(cards.into_iter()), ["a", "b"]);
        assert_eq!(approval_ids([card("a"), question].into_iter()), ["a", "b"]);
        assert!(approval_ids([ask, closed].into_iter()).is_empty());
    }

    fn shelf(kind: &str, ref_id: &str, cause: Option<FailureCause>) -> Shelf {
        let e = Entry {
            kind,
            ref_id,
            session: "s1",
            ..Entry::default()
        };
        e.shelf(bucket("", kind, ref_id, cause))
    }

    #[test]
    fn requests_go_to_needs_you() {
        assert_eq!(shelf("approval", "ap-1", None), Shelf::Needs);
        assert_eq!(shelf("question", "ask:s1", None), Shelf::Needs);
        assert_eq!(shelf("denied", "toolu_1", None), Shelf::Needs);
    }

    #[test]
    fn an_overdue_job_is_a_reminder_not_a_to_do() {
        assert_eq!(shelf("alert", "rule:job_overdue:j1", None), Shelf::Notice);
        assert_eq!(shelf("alert", "job-lost:j1", None), Shelf::Notice);
        assert_eq!(
            shelf("run_failed", "", Some(FailureCause::Network)),
            Shelf::Notice
        );
        assert_eq!(shelf("report", "", None), Shelf::Feed);
        assert_eq!(shelf("job", "j1", None), Shelf::Feed);
    }

    #[test]
    fn a_run_that_needs_a_sign_in_is_escalated() {
        assert_eq!(
            shelf("run_failed", "", Some(FailureCause::Login)),
            Shelf::Needs
        );
    }

    #[test]
    fn answered_or_archived_entries_leave_both_lists() {
        let answered = Entry {
            kind: "question",
            ref_id: "ask:s1",
            resolved: true,
            ..Entry::default()
        };
        assert_eq!(answered.shelf(Bucket::Needs), Shelf::Feed);
        let handled = Entry {
            kind: "run_failed",
            handled: true,
            ..Entry::default()
        };
        assert_eq!(handled.shelf(Bucket::Notice), Shelf::Feed);
        let cleared = Entry {
            kind: "alert",
            ref_id: "rule:job_overdue:j1",
            resolved: true,
            ..Entry::default()
        };
        assert_eq!(cleared.shelf(Bucket::Notice), Shelf::Feed);
    }

    #[test]
    fn the_hub_bucket_wins_and_old_rows_fall_back_to_the_same_rule() {
        assert_eq!(bucket("notice", "approval", "ap-1", None), Bucket::Notice);
        assert_eq!(bucket("", "approval", "ap-1", None), Bucket::Needs);
        assert_eq!(
            bucket("", "alert", "rule:job_overdue:j1", None),
            Bucket::Notice
        );
    }
}
