#[path = "../src/pages/runtimes/freshness.rs"]
mod freshness;

use chrono::{DateTime, Utc};
use freshness::{
    bar_level, now_from_ms, percent, recent_ok, short_ago, window_expired, window_secs,
};

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

#[test]
fn windows_know_their_length() {
    assert_eq!(window_secs("five_hour"), Some(18_000));
    assert_eq!(window_secs("seven_day"), Some(604_800));
    assert_eq!(window_secs("seven_day_opus"), Some(604_800));
    assert_eq!(window_secs("blocked"), None);
}

#[test]
fn a_record_older_than_its_window_is_expired() {
    let now = t("2026-11-20T16:30:00Z");
    // 5-hour window recorded six hours ago: whatever it said has rolled over.
    assert!(window_expired(
        "five_hour",
        Some("2026-11-20T10:29:00Z"),
        None,
        now
    ));
    // Recorded 3 minutes ago with the reset still ahead: live.
    assert!(!window_expired(
        "five_hour",
        Some("2026-11-20T16:27:00Z"),
        Some("2026-11-20T21:00:00Z"),
        now
    ));
    // A 7-day record from yesterday is still inside its window...
    assert!(!window_expired(
        "seven_day",
        Some("2026-11-19T04:34:36Z"),
        Some("2026-11-20T21:00:00Z"),
        now
    ));
    // ...until its reported reset passes.
    assert!(window_expired(
        "seven_day",
        Some("2026-11-19T04:34:36Z"),
        Some("2026-11-20T21:00:00Z"),
        t("2026-11-20T21:00:01Z")
    ));
    // No timestamps: nothing to judge by.
    assert!(!window_expired("five_hour", None, None, now));
}

#[test]
fn only_a_recent_success_vouches_for_an_account() {
    let now = t("2026-11-20T16:30:00Z");
    assert_eq!(recent_ok(Some("2026-11-20T16:29:30Z"), now), Some(30));
    assert_eq!(recent_ok(Some("2026-11-20T16:21:00Z"), now), Some(540));
    assert_eq!(recent_ok(Some("2026-11-20T16:19:59Z"), now), None);
    assert_eq!(recent_ok(None, now), None);
    assert_eq!(recent_ok(Some("not a time"), now), None);
    assert_eq!(short_ago(30), "刚刚");
    assert_eq!(short_ago(540), "9 分钟前");
}

#[test]
fn browser_clock_milliseconds_become_utc_times() {
    assert_eq!(now_from_ms(1_795_165_849_000.0), t("2026-11-20T09:10:49Z"));
}

#[test]
fn utilization_rounds_to_a_clamped_percentage() {
    assert_eq!(percent(0.0), 0.0);
    assert_eq!(percent(0.304), 30.0);
    assert_eq!(percent(0.996), 100.0);
    assert_eq!(percent(1.7), 100.0);
    assert_eq!(percent(-0.2), 0.0);
}

#[test]
fn an_expired_record_dims_however_full_it_was() {
    assert_eq!(bar_level(100.0, true), "stale");
    assert_eq!(bar_level(12.0, true), "stale");
    assert_eq!(bar_level(100.0, false), "bad");
    assert_eq!(bar_level(90.0, false), "warn");
    assert_eq!(bar_level(89.0, false), "ok");
}
