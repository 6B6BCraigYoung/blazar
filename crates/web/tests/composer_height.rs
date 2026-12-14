#[path = "../src/pages/workspace/chat/composer/height.rs"]
mod height;

use height::{MAX, Plan, after_auto, plan};

/// 一行 21px，上下内边距 16px：自然高度 37px。
const ONE: i32 = 37;
const LINE: i32 = 21;

#[test]
fn typing_within_a_line_writes_nothing() {
    // 自然高度、内容放得下：不管打字还是删字都不动。
    assert_eq!(plan(false, false, ONE, ONE), Plan::Keep);
    assert_eq!(plan(true, false, ONE, ONE), Plan::Keep);
    // 已经被撑到三行，在第三行里继续打字：只读不写。
    let three = ONE + 2 * LINE;
    assert_eq!(plan(false, true, three, three), Plan::Keep);
}

#[test]
fn a_new_line_grows_to_fit() {
    assert_eq!(plan(false, false, ONE, ONE + LINE), Plan::Set(ONE + LINE));
    assert_eq!(
        plan(false, true, ONE + LINE, ONE + 2 * LINE),
        Plan::Set(ONE + 2 * LINE)
    );
}

#[test]
fn growth_stops_at_the_cap() {
    assert_eq!(plan(false, true, ONE + 6 * LINE, 400), Plan::Set(MAX));
    // 到顶以后输入框自己滚，再长也不写。
    assert_eq!(plan(false, true, MAX, 400), Plan::Keep);
    assert_eq!(plan(true, true, MAX, 380), Plan::Keep);
}

#[test]
fn only_deleting_from_a_grown_box_measures() {
    assert_eq!(plan(true, true, ONE + LINE, ONE + LINE), Plan::Measure);
    // 没被撑高过就没什么可缩的。
    assert_eq!(plan(true, false, ONE, ONE), Plan::Keep);
    // 没变短就不量。
    assert_eq!(plan(false, true, ONE + LINE, ONE + LINE), Plan::Keep);
}

#[test]
fn after_measuring_back_to_natural_or_a_capped_height() {
    assert_eq!(after_auto(ONE, ONE), None);
    assert_eq!(after_auto(ONE, ONE + LINE), Some(ONE + LINE));
    assert_eq!(after_auto(ONE, 500), Some(MAX));
}
