//! 草稿写 localStorage 的节流：打字时攒着，停 250ms 再写一次；清空（发送、斜杠命令）立刻删；
//! 卸载、页面隐藏、重载前把攒着的写掉。单独放一个文件，好在原生测试里跑（tests/composer_draft.rs）。

/// 停止输入多久后写一次。
pub const DELAY_MS: u32 = 250;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Write {
    Save(String, String),
    Remove(String),
}

#[derive(Debug, Default)]
pub struct Drafts {
    pending: Option<(String, String)>,
}

impl Drafts {
    /// 草稿变了。返回要立刻做的写入：空草稿立刻删（顺带丢掉攒着的旧内容，免得稍后被写回去），
    /// 非空的只攒着，返回 `None`，调用方重新计时 [`DELAY_MS`]，到点调 [`Drafts::flush`]。
    pub fn changed(&mut self, key: &str, text: &str) -> Option<Write> {
        if text.is_empty() {
            self.pending = None;
            return Some(Write::Remove(key.to_owned()));
        }
        self.pending = Some((key.to_owned(), text.to_owned()));
        None
    }

    /// 到点、卸载、页面隐藏时调：有攒着的就交出来写掉，只写一次。
    pub fn flush(&mut self) -> Option<Write> {
        self.pending.take().map(|(k, v)| Write::Save(k, v))
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}
