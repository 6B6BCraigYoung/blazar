//! Reasoning-effort levels, in one place for the runtime (which passes them to
//! the CLI), the Hub (which lists them) and the UI (which names them). A level
//! missing here is silently dropped before it reaches the CLI, so every level
//! an agent accepts must be listed.

/// Every level, weakest first. `persistent` is Codex's level above `ultra`.
pub const EFFORTS: &[&str] = &[
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// English name, as the composer shows it.
#[must_use]
pub fn label_en(effort: &str) -> &str {
    match effort {
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra high",
        "max" => "Max",
        "ultra" => "Ultra",
        "persistent" => "Persistent",
        other => other,
    }
}

/// Chinese name, as settings show it.
#[must_use]
pub fn label_zh(effort: &str) -> &str {
    match effort {
        "" => "默认强度",
        "minimal" => "最低",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "很高",
        "max" => "最高",
        "ultra" => "极限",
        "persistent" => "持续",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_level_has_both_names() {
        assert!(EFFORTS.contains(&"persistent") && EFFORTS.contains(&"ultra"));
        for e in EFFORTS {
            assert_ne!(label_en(e), *e, "{e}");
            assert_ne!(label_zh(e), *e, "{e}");
        }
    }
}
