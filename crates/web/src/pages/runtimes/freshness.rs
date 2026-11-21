//! How old an account's evidence is: quota records and recent successful
//! requests. Pure functions over RFC 3339 timestamps so they test natively.

use chrono::{DateTime, Utc};

/// A request that succeeded this recently counts as "the account works".
pub const RECENT_OK_SECS: i64 = 10 * 60;

fn at(iso: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[must_use]
pub fn now_from_ms(ms: f64) -> DateTime<Utc> {
    #[allow(clippy::cast_possible_truncation)]
    DateTime::from_timestamp_millis(ms as i64).unwrap_or_default()
}

/// Length of a rate-limit window, when its name says.
#[must_use]
pub fn window_secs(name: &str) -> Option<i64> {
    match name {
        "five_hour" => Some(5 * 3600),
        "one_day" => Some(86_400),
        "monthly" | "monthly_premium" => Some(30 * 86_400),
        n if n.starts_with("seven_day") => Some(7 * 86_400),
        _ => None,
    }
}

/// A record says nothing about now once its window has rolled over: either the
/// reported reset has passed, or the record is older than the window itself.
#[must_use]
pub fn window_expired(
    name: &str,
    observed_at: Option<&str>,
    resets_at: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    if resets_at.and_then(at).is_some_and(|r| r <= now) {
        return true;
    }
    match (observed_at.and_then(at), window_secs(name)) {
        (Some(seen), Some(len)) => (now - seen).num_seconds() >= len,
        _ => false,
    }
}

/// Seconds since the last successful request, if it is recent enough to vouch
/// for the account.
#[must_use]
pub fn recent_ok(last_ok_at: Option<&str>, now: DateTime<Utc>) -> Option<i64> {
    let secs = (now - last_ok_at.and_then(at)?).num_seconds().max(0);
    (secs <= RECENT_OK_SECS).then_some(secs)
}

/// "刚刚" / "3 分钟前" for a short span, used in the status hint.
#[must_use]
pub fn short_ago(secs: i64) -> String {
    if secs < 60 {
        "刚刚".into()
    } else {
        format!("{} 分钟前", secs / 60)
    }
}

/// Utilization (0.0–1.0) as a whole percentage clamped to 0–100.
#[must_use]
pub fn percent(utilization: f64) -> f64 {
    (utilization * 100.0).round().clamp(0.0, 100.0)
}

/// Bar tone for a quota window: an expired record dims regardless of how full
/// it was; otherwise ≥100% is "bad" and ≥90% is "warn".
#[must_use]
pub fn bar_level(pct: f64, expired: bool) -> &'static str {
    if expired {
        "stale"
    } else if pct >= 100.0 {
        "bad"
    } else if pct >= 90.0 {
        "warn"
    } else {
        "ok"
    }
}
