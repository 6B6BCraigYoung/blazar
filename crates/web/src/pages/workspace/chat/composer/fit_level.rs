//! 底栏折叠档位的选择，单独放一个文件，好在原生测试里跑（tests/composer_fit.rs）。

pub const LEVELS: u8 = 5;

/// 找最低的不拥挤档位，从 `from` 起步：拥挤就往上加，不拥挤就试着往下退，
/// 退到拥挤为止。档位越高藏得越多，拥挤与否随档位单调，所以结果和从 0 逐级试一样。
pub fn settle(from: u8, mut crowded_at: impl FnMut(u8) -> bool) -> u8 {
    let from = from.min(LEVELS);
    if crowded_at(from) {
        return (from + 1..=LEVELS)
            .find(|&l| !crowded_at(l))
            .unwrap_or(LEVELS);
    }
    let mut fits = from;
    while fits > 0 && !crowded_at(fits - 1) {
        fits -= 1;
    }
    fits
}
