//! 触发上下文：命令、关键词这些「宿主认定的触发」共用的一份元数据。
//!
//! 为什么单独一个文件：回复接口（`fuyubot.host.command.reply` /
//! `fuyubot.host.keyword.reply`）判「编辑原消息还是发新消息」只看这份元数据，
//! 与「这条消息是被命令表命中的」还是「被关键词表命中的」无关。
//! 两个闸门（[crate::command]、[crate::keywords]）都往同一个环形缓冲里塞它。

/// 触发来源。宿主只把它当**标签**用（日志与调试），回复逻辑不看它。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerKind {
    /// 命令闸门放行的一条命令（`/cmd`、user 账户的 `.cmd`）。
    Command,
    /// 关键词表命中的一条普通文本消息。
    Keyword,
}

impl TriggerKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Keyword => "keyword",
        }
    }
}

/// 一条**放行的触发**的上下文：回复接口据此决定「发新消息」还是「编辑原消息」。
///
/// `self_triggered` 是唯一的判据：user 账户**自己**发的触发消息要就地编辑
/// （否则一条自动回复会把用户自己那句话再发一遍），别人的触发才发新消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TriggerMeta {
    /// 触发来源（仅用于日志 / 调试）。
    pub kind: TriggerKind,
    pub chat_id: i64,
    pub message_id: i64,
    /// 是不是用户账户**自己**发的：是的话，回复应当编辑这条消息。
    pub self_triggered: bool,
    /// 触发消息的 `ephemeral_message_id`（i32）；普通消息是 `None`。
    pub ephemeral_message_id: Option<i32>,
    /// 触发者用户 id（`sender_id.user_id`）；ephemeral 回复的 `receiver_user_id`。
    pub receiver_user_id: Option<i64>,
}
