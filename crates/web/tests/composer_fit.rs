#[path = "../src/pages/workspace/chat/composer/fit_level.rs"]
mod fit_level;

use fit_level::{LEVELS, settle};

/// 从 0 逐级试的老算法，作为对照。
fn from_zero(need: u8) -> u8 {
    (0..=LEVELS).find(|&l| l >= need).unwrap_or(LEVELS)
}

#[test]
fn settle_matches_scanning_from_zero_from_any_start() {
    // need = 不再拥挤的最低档位；LEVELS + 1 表示怎么折都放不下。
    for need in 0..=LEVELS + 1 {
        for from in 0..=LEVELS {
            let got = settle(from, |l| l < need);
            assert_eq!(got, from_zero(need), "need={need} from={from}");
        }
    }
}

#[test]
fn settle_reads_little_when_nothing_changed() {
    for need in 1..=LEVELS {
        let mut reads = 0;
        settle(need, |l| {
            reads += 1;
            l < need
        });
        assert_eq!(reads, 2, "档位没变时只该读当前档和下一档: need={need}");
    }
    let mut reads = 0;
    settle(0, |_| {
        reads += 1;
        false
    });
    assert_eq!(reads, 1);
}

#[test]
fn settle_from_a_stale_level_after_the_bar_widens_or_narrows() {
    // 底栏变宽：原来要 4 档，现在 1 档就够，从 4 往下退到 1。
    assert_eq!(settle(4, |l| l < 1), 1);
    // 底栏变窄：原来 1 档，现在要 3 档，从 1 往上加。
    assert_eq!(settle(1, |l| l < 3), 3);
    // 越界的起点按最高档算。
    assert_eq!(settle(LEVELS + 3, |l| l < 2), 2);
}
