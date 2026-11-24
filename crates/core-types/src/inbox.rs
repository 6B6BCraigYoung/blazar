//! Which inbox entries wait on the user and which only tell them something.
//!
//! The hub and the web UI both sort entries with [`bucket_of`], from the row's kind, its
//! `ref_id` and (for failed runs) the failure cause. Nothing is stored, so rows written by
//! earlier versions land in the right list without a migration.

use crate::failure::FailureCause;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bucket {
    /// 「需要你处理」: the run can't go on until the user answers. These are the only
    /// entries counted in the to-do badge.
    Needs,
    /// 「运行提醒」: timeouts, retries, failures, rule alerts, reports. They can carry actions
    /// (end the job, retry), but nothing is waiting on the user.
    Notice,
}

impl Bucket {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Needs => "needs",
            Self::Notice => "notice",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "needs" => Some(Self::Needs),
            "notice" => Some(Self::Notice),
            _ => None,
        }
    }
}

/// Where an entry belongs while it is still open. An archived or resolved entry is in neither
/// list; callers check that separately.
///
/// - Approvals (`approval`), choice cards and questions (`question`: `ask_user`,
///   `report level=decision`, `AskUserQuestion`, a reply ending in a question) and commands
///   held by the safety check (`denied`) block until the user answers.
/// - A failed run escalates only when the user is the one way forward: its account has to be
///   signed in again. Every other failure, every rule alert (overdue or orphaned background
///   jobs, offline machines, full disks, long waits) and every report is a reminder.
#[must_use]
pub fn bucket_of(kind: &str, ref_id: &str, cause: Option<FailureCause>) -> Bucket {
    match kind {
        "approval" | "question" | "denied" if !ref_id.is_empty() => Bucket::Needs,
        "run_failed" if cause == Some(FailureCause::Login) => Bucket::Needs,
        _ => Bucket::Notice,
    }
}

/// What a waiting entry is waiting for, said in one line next to where it waits.
#[must_use]
pub fn waiting_for(kind: &str, ref_id: &str) -> Option<&'static str> {
    match kind {
        "approval" => Some("等你批准这一步，批准前会话停在这里"),
        "question" if ref_id.starts_with("ask:") => Some("等你选一个选项或回一句话"),
        "question" => Some("等你回答这个问题才继续"),
        "denied" => Some("这条命令被安全检查拦下，等你决定要不要放行"),
        "run_failed" => Some("账号要重新登录，登录前这个会话跑不了"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_that_block_the_run_need_you() {
        assert_eq!(bucket_of("approval", "a1", None), Bucket::Needs);
        assert_eq!(bucket_of("question", "ask:s1", None), Bucket::Needs);
        assert_eq!(bucket_of("question", "a2", None), Bucket::Needs);
        assert_eq!(bucket_of("denied", "toolu_1", None), Bucket::Needs);
    }

    #[test]
    fn an_overdue_background_job_is_only_a_reminder() {
        for r in [
            "rule:job_overdue:j1",
            "rule:job_orphan:j1",
            "job-lost:j1",
            "rule:node_offline:gpu",
            "rule:approval_waiting:a1",
            "bot:b1",
        ] {
            assert_eq!(bucket_of("alert", r, None), Bucket::Notice, "{r}");
        }
        for k in [
            "job",
            "report",
            "run_done",
            "rate_limit",
            "autopilot_paused",
            "bot_reply",
        ] {
            assert_eq!(bucket_of(k, "", None), Bucket::Notice, "{k}");
        }
    }

    #[test]
    fn a_failed_run_escalates_only_when_it_needs_a_sign_in() {
        assert_eq!(
            bucket_of("run_failed", "", Some(FailureCause::Login)),
            Bucket::Needs
        );
        for c in [
            None,
            Some(FailureCause::Network),
            Some(FailureCause::Quota),
            Some(FailureCause::Node),
            Some(FailureCause::Busy),
            Some(FailureCause::Other),
        ] {
            assert_eq!(bucket_of("run_failed", "", c), Bucket::Notice, "{c:?}");
        }
    }

    #[test]
    fn a_request_without_its_reference_can_not_be_answered() {
        assert_eq!(bucket_of("approval", "", None), Bucket::Notice);
        assert_eq!(bucket_of("question", "", None), Bucket::Notice);
    }

    #[test]
    fn every_waiting_kind_says_what_it_waits_for() {
        for (k, r) in [
            ("approval", "a"),
            ("question", "ask:s"),
            ("question", "a"),
            ("denied", "t"),
        ] {
            assert!(waiting_for(k, r).is_some(), "{k}");
        }
        assert_eq!(waiting_for("alert", "rule:job_overdue:j"), None);
        assert_eq!(Bucket::parse(Bucket::Needs.as_str()), Some(Bucket::Needs));
        assert_eq!(Bucket::parse("x"), None);
    }
}
