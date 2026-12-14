//! 输入框自动长高时什么时候该动高度。单独放一个文件，好在原生测试里跑（tests/composer_height.rs）。
//!
//! 写 height 会让整页重新排版，长对话里就是把整条对话重新整形一遍。所以只在内容跨过行高边界时写：
//! 多出一行（scrollHeight 超过当前高度）才长高；删了字、而且之前被撑高过，才需要
//! 先 height=auto 量一次看能不能缩。同一行里打字、删字都只读不写。

/// 输入框的最大高度，和 chat.css 里 `.cc-box .prompt` 的 max-height 一致。
pub const MAX: i32 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// 不动。
    Keep,
    /// 长高到这个像素值。
    Set(i32),
    /// 可能少了一行：先 height=auto 再量，结果交给 [`after_auto`]。
    Measure,
}

/// `shrunk`：上次之后文字变短了；`explicit`：现在的高度是我们写上去的（不是自然高度）；
/// `client` / `scroll`：输入框当前的 clientHeight / scrollHeight。
pub fn plan(shrunk: bool, explicit: bool, client: i32, scroll: i32) -> Plan {
    if scroll > client {
        // 装不下了：多出了一行。到顶以后让它自己滚，不再写。
        return if client >= MAX {
            Plan::Keep
        } else {
            Plan::Set(scroll.min(MAX))
        };
    }
    if shrunk && explicit {
        return Plan::Measure;
    }
    Plan::Keep
}

/// height=auto 之后量到的结果：`None` 表示自然高度就放得下，去掉写上去的高度；
/// 否则写这个高度。
pub fn after_auto(client: i32, scroll: i32) -> Option<i32> {
    (scroll > client).then(|| scroll.min(MAX))
}
