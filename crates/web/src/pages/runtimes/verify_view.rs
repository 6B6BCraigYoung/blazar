//! Wording for 「重新验证」 and for the two times a mirrored account's quota
//! carries. Pure functions so the text can be tested without a browser.

/// Status column text for a failed verification. `None` for a pass, which
/// leaves the ordinary status in place.
#[must_use]
pub fn status_label(outcome: &str) -> Option<&'static str> {
    match outcome {
        "auth_failed" => Some("认证失败"),
        "rate_limited" => Some("限流中"),
        "unreachable" => Some("连不上"),
        _ => None,
    }
}

/// What a verification found, in one sentence for a toast or the dialog.
#[must_use]
pub fn result_line(label: &str, outcome: &str, detail: &str) -> String {
    let why = if detail.is_empty() {
        String::new()
    } else {
        format!("（{detail}）")
    };
    match outcome {
        "ok" => format!("「{label}」验证通过，令牌有效"),
        "auth_failed" => {
            format!("「{label}」认证失败，令牌被拒绝{why}。在 AMA 上换好令牌后再点「重新验证」")
        }
        "rate_limited" => {
            format!("「{label}」令牌有效，但账号正在限流{why}，等额度恢复就能用")
        }
        _ => format!("「{label}」这次没连上，没能确认令牌，状态保持不变{why}"),
    }
}

/// Hover text for the status of an account whose last verification failed.
#[must_use]
pub fn status_hint(outcome: &str, detail: &str, when: &str) -> String {
    let head = match outcome {
        "auth_failed" => "重新验证时认证失败：令牌被拒绝，在 AMA 上换好令牌后再验证",
        "rate_limited" => "重新验证时遇到限流：令牌本身有效，额度恢复后就能用",
        _ => "重新验证时没连上 Anthropic：令牌状态未知，账号状态没有改动",
    };
    if detail.is_empty() {
        format!("{head}。{when}验证")
    } else {
        format!("{head}。{detail}。{when}验证")
    }
}

/// The two times behind a mirrored account's quota: when this hub last
/// copied it, and when the usage itself was observed. Either may be unknown.
/// Both arguments are already formatted as 「3 分钟前」.
#[must_use]
pub fn quota_times(synced: Option<&str>, observed: Option<&str>) -> String {
    let synced = synced.map_or_else(
        || "上次同步：未同步".to_owned(),
        |t| format!("上次同步：{t}"),
    );
    let observed =
        observed.map_or_else(|| "额度观测：暂无".to_owned(), |t| format!("额度观测：{t}"));
    format!("{synced} · {observed}")
}
