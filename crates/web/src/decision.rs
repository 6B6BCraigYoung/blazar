//! Display-only formatting for Blazar decisions. Never derive an answer from these
//! fragments: the agent receives the exact option it supplied.
pub fn question<'a>(structured: Option<&'a str>, title: &'a str) -> &'a str {
    structured
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            title
                .strip_prefix("待你决定：")
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(title)
                .trim()
        })
}

/// Keep complete clauses, including conditions and punctuation. Don't split times,
/// decimal numbers, filenames or English sentences on arbitrary full stops.
pub fn points(body: &str) -> Vec<&str> {
    body.lines()
        .flat_map(|line| {
            let line = line.trim();
            let line = ["- ", "* ", "• "]
                .iter()
                .find_map(|p| line.strip_prefix(p))
                .unwrap_or(line);
            line.split_inclusive(['。', '！', '？'])
        })
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

/// Only lift explicit recommendation annotations, never infer a preference from order.
pub fn option(label: &str) -> (&str, &str, bool) {
    let text = label.trim();
    let marked = [
        "，优先推荐",
        "，推荐",
        "（推荐）",
        "（优先推荐）",
        "(推荐)",
        "(Recommended)",
    ]
    .iter()
    .find_map(|marker| text.trim_end_matches('。').strip_suffix(marker))
    .map(str::trim_end)
    .filter(|s| !s.is_empty());
    let clean = marked.unwrap_or(text);
    let (head, note) = clean
        .split_once(['，', '：', '\n'])
        .filter(|(a, b)| (2..=18).contains(&a.chars().count()) && !b.trim().is_empty())
        .map(|(a, b)| (a.trim(), b.trim()))
        .unwrap_or((clean, ""));
    (head, note, marked.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_question_or_legacy_heading() {
        assert_eq!(question(Some(" 真的继续？ "), "旧标题"), "真的继续？");
        assert_eq!(question(None, "待你决定：是否重试？"), "是否重试？");
        assert_eq!(question(Some(" "), "普通问题"), "普通问题");
    }

    #[test]
    fn keep_context_complete() {
        assert_eq!(
            points("14:30 结束。还有 3 项。\n- 检查 v1.2 的 3.5 GB\n• 若继续，先核对。"),
            [
                "14:30 结束。",
                "还有 3 项。",
                "检查 v1.2 的 3.5 GB",
                "若继续，先核对。"
            ]
        );
        assert!(points(" \n ").is_empty());
        let long = "正文无句号".repeat(80);
        assert_eq!(points(&long), [long.as_str()]);
    }

    #[test]
    fn no_implicit_recommendation() {
        assert_eq!(
            option("检查首页，对比后再决定，优先推荐。"),
            ("检查首页", "对比后再决定", true)
        );
        assert_eq!(option("延长（推荐）"), ("延长", "", true));
        assert_eq!(option("方案 A，不推荐。"), ("方案 A", "不推荐。", false));
        assert_eq!(option("先暂停"), ("先暂停", "", false));
        assert!(!option("请勿采用推荐").2);
    }
}
