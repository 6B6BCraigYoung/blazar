#[path = "../src/pages/runtimes/verify_view.rs"]
mod verify_view;

use verify_view::{quota_times, result_line, status_hint, status_label};

#[test]
fn three_failure_kinds_read_differently() {
    let labels = ["auth_failed", "rate_limited", "unreachable"].map(|o| status_label(o).unwrap());
    assert_eq!(labels, ["认证失败", "限流中", "连不上"]);
    assert_eq!(status_label("ok"), None, "通过时沿用平常的状态");
    assert!(
        labels.iter().all(|l| *l != "密钥无效"),
        "限流和连不上都不能说成密钥无效"
    );
}

#[test]
fn result_lines_say_what_to_do_next() {
    assert!(result_line("B", "ok", "").contains("验证通过"));
    let refused = result_line("B", "auth_failed", "Anthropic 拒绝了这个令牌（401）");
    assert!(refused.contains("认证失败") && refused.contains("401"));
    let limited = result_line("B", "rate_limited", "");
    assert!(limited.contains("令牌有效") && limited.contains("限流"));
    let down = result_line("B", "unreachable", "连不上 ama-1");
    assert!(down.contains("没连上") && down.contains("状态保持不变"));
    assert!(status_hint("unreachable", "", "3 分钟前").contains("没有改动"));
}

#[test]
fn sync_and_observation_are_two_separate_times() {
    assert_eq!(
        quota_times(Some("2 分钟前"), Some("3 小时前")),
        "上次同步：2 分钟前 · 额度观测：3 小时前"
    );
    assert_eq!(quota_times(None, None), "上次同步：未同步 · 额度观测：暂无");
}
