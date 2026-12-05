//! 内联消息（inline mode）框架：宿主**统一**派发内联查询、收结果、追踪内联消息。
//!
//! 三条链路，插件一条都不用自己接：
//!
//! 1. **查询**：`updateNewInlineQuery` 进来，宿主按登记表的 `pattern` 找出认领这条查询的
//!    处理器，给每个归属发一条 `inlineQuery` 事件（`emit_scoped`，负载 = 原始更新 +
//!    `handler` 字段）。插件用 `fuyubot.host.inline` 的 `answer` 回结果。
//! 2. **选择**：`updateNewChosenInlineResult` 进来，按 `result_id` 找到回答它的归属
//!    （结果 id 在 `answer` 时就登记过），发 `inlineChosenResult`。
//! 3. **按钮回调**：`updateNewInlineCallbackQuery` 进来（内联消息上的内联键盘），
//!    按 `inline_message_id` 找到归属，发 `inlineCallbackQuery`；插件用
//!    `answerCallbackQuery`（`fuyubot-simplify` 已有 `answer_callback_query`）回。
//!
//! 同一个查询可以被多个插件认领（`pattern` 不重叠就不会）：宿主**先派发、再等齐、最后才发**。
//! 每个被派到的插件都必须 `answer` 一次，**所有人都回答之后**（或到 `[inline].timeout_ms`
//! 的期限）宿主才把各家的结果**合并成一条** `answerInlineQuery` 发出去——TDLib 一次查询只认
//! 一次回答，先答先赢会把慢的插件的结果丢掉。晚到的回答返回明确的错误（窗口已关），不会静默丢。
//! 查不到归属的内联消息（比如插件重启后旧消息上的按钮）按**全局**派发，谁订阅谁看得到——宁可多给，不吞事件。
//!
//! 编辑已经发出去的内联消息走 `fuyubot.host.inline` 的 `edit`：
//! `editInlineMessageText` / `editInlineMessageMedia` / `editInlineMessageReplyMarkup`
//! 由宿主按负载形状选，插件不用记三个方法名。

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use serde_json::{Value, json};

use crate::keywords::KeywordMatch;

/// 会话状态（结果 id → 归属、内联消息 id → 归属）的容量。
///
/// 都是 FIFO 淘汰：内联查询是一次性的，旧记录留着只会涨内存。
const STATE_CAPACITY: usize = 256;

/// 同时在等的聚合窗口上限。超了就把**最老的一次**（用已到的部分）先发出去，不无限攒着。
pub const PENDING_CAPACITY: usize = 64;
/// 聚合窗口的默认等待上限（毫秒）：够慢插件答一轮，又不会让用户盯着转圈。
pub const DEFAULT_INLINE_TIMEOUT_MS: u64 = 1_500;
/// 聚合窗口允许配置的最大等待（毫秒）。Telegram 自己的查询也会过期，等太久没意义。
pub const MAX_INLINE_TIMEOUT_MS: u64 = 10_000;

/// 一条内联处理器登记。
///
/// 一个插件可以登记多条（用不同的 `id`），例如「点歌」与「查图」各一条、
/// 各自 `pattern` 认领不同的前缀。
#[derive(Debug, Clone)]
pub struct InlineHandler {
    /// 归属内唯一的处理器名（缺省 = 插件名）。
    pub id: String,
    pub description: String,
    pub plugin: Option<String>,
    pub owner: u64,
    pub scope: u64,
    /// 认领哪些查询文本：`None` = 全部认领。
    pub pattern: Option<String>,
    pub matcher: KeywordMatch,
    pub case_sensitive: bool,
}

impl InlineHandler {
    /// 这条查询该不该派给它。
    pub fn matches(&self, query: &str) -> bool {
        match &self.pattern {
            None => true,
            Some(pattern) => self.matcher.matches(query, pattern, self.case_sensitive),
        }
    }

    /// 给事件负载 / `list` 的 JSON 形状。
    ///
    /// `plugin` / `pattern` 没有就**不写**（缺字段 ≠ 空串）：`pattern` 缺字段才算
    /// 「全收」，写成空串会被读成「认领空查询」，两种语义不能混。
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "id": &self.id,
            "description": &self.description,
            "match": self.matcher.as_str(),
            "case_sensitive": self.case_sensitive,
        });
        if let Some(plugin) = &self.plugin {
            value["plugin"] = json!(plugin);
        }
        if let Some(pattern) = &self.pattern {
            value["pattern"] = json!(pattern);
        }
        value
    }
}

/// 宿主侧的内联处理器表。
///
/// 与命令表（[crate::commands]）/ 关键词表（[crate::keywords]）不同：`id` **不是**全局主键，
/// 只在一个 owner 内唯一。派发按 `pattern` 匹配走，不是按 id 查，所以两个插件
/// 各自登记 `id = "song"` 互不干扰。
#[derive(Debug, Default)]
pub struct InlineRegistry {
    entries: Mutex<Vec<InlineHandler>>,
}

impl InlineRegistry {
    /// 登记 / 覆盖一条处理器（同一个 `(owner, id)` 是更新，不是新增）。
    ///
    /// `owner` / `scope` 由宿主从调用者栈与作用域栈取出，**不读入参**。
    pub fn register(
        &self,
        owner: u64,
        scope: u64,
        plugin: Option<String>,
        input: &Value,
    ) -> Result<InlineHandler, String> {
        let object = input
            .as_object()
            .ok_or_else(|| "入参必须是 JSON 对象".to_owned())?;
        // id 的缺省链是「入参 → 插件名 → default」：宿主自己登记、或插件只登记
        // 一条处理器时不必重复写 id。
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| plugin.clone())
            .unwrap_or_else(|| "default".to_owned());
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        // pattern 缺省 / 空串 = 全收（`None`）；Matcher 的缺省是 exact，但全收根本不走匹配。
        let pattern = object
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .map(str::to_owned);
        let matcher = KeywordMatch::parse(object.get("match"))?;
        let case_sensitive = match object.get("case_sensitive") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| "case_sensitive 必须是 true / false".to_owned())?,
        };

        let handler = InlineHandler {
            id: id.clone(),
            description,
            plugin,
            owner,
            scope,
            pattern,
            matcher,
            case_sensitive,
        };
        let mut entries = self.lock();
        // 同一个 (owner, id) 就地替换：覆盖不报错，别的 owner 的同 id 各自留着。
        match entries
            .iter()
            .position(|entry| entry.owner == owner && entry.id == id)
        {
            Some(index) => entries[index] = handler.clone(),
            None => entries.push(handler.clone()),
        }
        Ok(handler)
    }

    /// 注销自己的处理器（`owner == 0` 可以注销任何一条）。入参 `{id}`。
    pub fn unregister(&self, owner: u64, input: &Value) -> Result<InlineHandler, String> {
        let Some(id) = input
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Err("缺 id 或 id 不是非空字符串".to_owned());
        };
        let mut entries = self.lock();
        let found = entries
            .iter()
            .position(|entry| entry.id == id && (owner == 0 || entry.owner == owner));
        match found {
            Some(index) => Ok(entries.remove(index)),
            None => Err(format!("没有找到内联处理器 \"{id}\"")),
        }
    }

    /// 全部处理器（按 `owner`、再按 `id` 排序，稳定）。
    pub fn list(&self) -> Vec<InlineHandler> {
        let mut handlers = self.lock().clone();
        sort_handlers(&mut handlers);
        handlers
    }

    /// 认领这条查询的全部处理器（宿主派发用）。
    pub fn matching(&self, query: &str) -> Vec<InlineHandler> {
        let mut handlers = self
            .lock()
            .iter()
            .filter(|handler| handler.matches(query))
            .cloned()
            .collect::<Vec<_>>();
        sort_handlers(&mut handlers);
        handlers
    }

    /// 插件卸载 / 加载失败：整批摘掉。
    pub fn remove_owner(&self, owner: u64) {
        if owner == 0 {
            return;
        }
        self.lock().retain(|entry| entry.owner != owner);
    }

    /// 脚本子作用域回滚。
    pub fn remove_scope(&self, scope: u64) {
        if scope == 0 {
            return;
        }
        self.lock().retain(|entry| entry.scope != scope);
    }

    fn lock(&self) -> MutexGuard<'_, Vec<InlineHandler>> {
        lock(&self.entries)
    }
}

/// `list` / `matching` 统一排序：先 owner 再 id。
///
/// 派发顺序影响「谁先答」，所以不能跟着登记顺序飘；同一条查询每次派发顺序一致，
/// 插件看到的行为才可复现。
fn sort_handlers(handlers: &mut [InlineHandler]) {
    handlers.sort_by(|left, right| (left.owner, &left.id).cmp(&(right.owner, &right.id)));
}

/// 内联会话状态：`result_id` / `inline_message_id` → 归属。
///
/// 只服务**选中结果**与**按钮回调**的路由；查询本身的聚合在 [`InlineAggregator`] 里。
/// **不是**持久状态：进程重启就没了，重启后旧内联消息上的按钮回调会按全局派发。
#[derive(Debug, Default)]
pub struct InlineState {
    /// `result_id` → 回答它的归属（只在结果**真正发出去**时登记）。
    results: Mutex<VecDeque<(String, u64)>>,
    /// `inline_message_id` → 发它的归属。
    messages: Mutex<VecDeque<(String, u64)>>,
}

impl InlineState {
    /// 记下一条**已经发出去**的结果属于谁；返回同一个 id 原来的归属（查重用）。
    ///
    /// 只在聚合窗口 flush 时登记：插件交上来的结果可能因为超时 / 部分发送被丢掉，
    /// 没发出去的结果不该在路由表里留记录。
    pub fn record_result(&self, result_id: &str, owner: u64) -> Option<u64> {
        let mut results = lock(&self.results);
        let previous = results
            .iter()
            .rev()
            .find(|(existing, _)| existing.as_str() == result_id)
            .map(|(_, owner)| *owner);
        push_capped(
            &mut results,
            (result_id.to_owned(), owner),
            |left, right| left.0 == right.0,
        );
        previous
    }

    /// 这条结果 id 属于谁（`updateNewChosenInlineResult` 路由）。
    pub fn owner_of_result(&self, result_id: &str) -> Option<u64> {
        let results = lock(&self.results);
        results
            .iter()
            .rev()
            .find(|(existing, _)| existing.as_str() == result_id)
            .map(|(_, owner)| *owner)
    }

    /// 这条内联消息属于谁（`updateNewInlineCallbackQuery` 路由）。
    pub fn owner_of_message(&self, inline_message_id: &str) -> Option<u64> {
        let messages = lock(&self.messages);
        messages
            .iter()
            .rev()
            .find(|(existing, _)| existing.as_str() == inline_message_id)
            .map(|(_, owner)| *owner)
    }

    /// 记下内联消息的归属（选中结果时 `inline_message_id` 才出现）。
    pub fn remember_message(&self, inline_message_id: &str, owner: u64) {
        // 空串进不来：TDLib 偶尔在非内联消息上带空字段，记进去只会污染路由。
        let inline_message_id = inline_message_id.trim();
        if inline_message_id.is_empty() {
            return;
        }
        let mut messages = lock(&self.messages);
        push_capped(
            &mut messages,
            (inline_message_id.to_owned(), owner),
            |left, right| left.0 == right.0,
        );
    }

    /// 插件卸载：它名下的**结果 / 消息**路由记录全部清掉（不留悬空归属）。
    ///
    /// 还在聚合窗口里的查询由 [`InlineAggregator::close_owner`] 处理。
    pub fn clear_owner(&self, owner: u64) {
        lock(&self.results).retain(|(_, existing)| *existing != owner);
        lock(&self.messages).retain(|(_, existing)| *existing != owner);
    }
}

/// 一条插件交上来的回答（还没发出去）。
#[derive(Debug, Clone)]
pub struct InlineAnswer {
    pub owner: u64,
    pub results: Vec<Value>,
    pub cache_time: i64,
    pub next_offset: String,
    pub is_personal: bool,
    pub button: Value,
}

impl InlineAnswer {
    /// 从 `answer` 服务的入参解析：`results` 必填且非空，每条结果必须有非空字符串 `id`。
    pub fn from_input(owner: u64, input: &Value) -> Result<Self, String> {
        let results = input
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| "缺少 results 数组".to_owned())?;
        if results.is_empty() {
            return Err("results 不能为空（只想给一个按钮请用 button 字段）".to_owned());
        }
        for result in &results {
            let id = result
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty());
            if id.is_none() {
                return Err("每条结果都要有非空字符串 id".to_owned());
            }
        }
        Ok(Self {
            owner,
            results,
            cache_time: input
                .get("cache_time")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0),
            next_offset: input
                .get("next_offset")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            is_personal: input
                .get("is_personal")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            button: input
                .get("button")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or(Value::Null),
        })
    }
}

/// 合并之后要发给 TDLib 的一份答案（多个插件的回答拼成一条 `answerInlineQuery`）。
#[derive(Debug, Clone, PartialEq)]
pub struct MergedAnswer {
    /// 每一条结果连同它的归属（选中结果 / 内联按钮回调靠它路由）。
    pub results: Vec<(u64, Value)>,
    /// 取所有回答里**最小**的（最保守：宁可让客户端早点回来刷新）。
    pub cache_time: i64,
    /// 第一个非空的。多插件各自翻页没法合成一个字符串，见 [`InlineAggregator`]。
    pub next_offset: String,
    /// 有多个插件给了**不同**的 `next_offset`（宿主会告警一次）。
    pub next_offset_conflicts: bool,
    /// 任一回答要 personal 就算 personal（别把人的结果串给别人看）。
    pub is_personal: bool,
    /// 第一个非空按钮。
    pub button: Value,
}

/// 一次内联查询的聚合窗口。
#[derive(Debug)]
pub struct PendingQuery {
    pub query_id: i64,
    /// 该回答的归属（按派发顺序，`(owner, 处理器 id)`）——「全部返回」就按它判。
    pub expected: Vec<(u64, String)>,
    /// 已经交上来的回答（到达顺序；合并时按 `expected` 排）。
    pub answers: Vec<InlineAnswer>,
    /// 到点还没答齐就按策略收摊。
    pub deadline: Instant,
}

impl PendingQuery {
    /// 该回答的**全部**都回答了吗（空 `expected` 也算齐：没人该答）。
    pub fn is_complete(&self) -> bool {
        self.expected.iter().all(|(owner, _)| self.answered(*owner))
    }

    /// 这个归属回答过没有。
    pub fn answered(&self, owner: u64) -> bool {
        self.answers.iter().any(|answer| answer.owner == owner)
    }

    /// 还差哪些归属（日志 / 给慢插件点名用）。
    pub fn remaining(&self) -> Vec<u64> {
        self.expected
            .iter()
            .map(|(owner, _)| *owner)
            .filter(|owner| !self.answered(*owner))
            .collect()
    }

    /// 合并：结果按**派发顺序**拼、`cache_time` 取最小、`next_offset` 取第一个非空、
    /// `is_personal` 任一为真、`button` 取第一个非空。
    pub fn merge(&self) -> MergedAnswer {
        let mut results = Vec::new();
        let mut cache_time: Option<i64> = None;
        let mut next_offset = String::new();
        let mut next_offset_conflicts = false;
        let mut is_personal = false;
        let mut button = Value::Null;
        // 先按**派发顺序**排；已经回答、后来又被从 expected 里摘掉的归属
        // （插件卸载时 close_owner 干的）也要补上——否则它的结果会跟着插件一起消失。
        let mut ordered: Vec<&InlineAnswer> = Vec::new();
        for (owner, _) in &self.expected {
            if let Some(answer) = self.answers.iter().find(|answer| answer.owner == *owner) {
                ordered.push(answer);
            }
        }
        for answer in &self.answers {
            if !self
                .expected
                .iter()
                .any(|(owner, _)| *owner == answer.owner)
            {
                ordered.push(answer);
            }
        }
        for answer in ordered {
            let owner = answer.owner;
            for result in &answer.results {
                results.push((owner, result.clone()));
            }
            cache_time = Some(match cache_time {
                Some(current) => current.min(answer.cache_time),
                None => answer.cache_time,
            });
            is_personal |= answer.is_personal;
            if !answer.next_offset.is_empty() {
                if next_offset.is_empty() {
                    next_offset = answer.next_offset.clone();
                } else if next_offset != answer.next_offset {
                    next_offset_conflicts = true;
                }
            }
            if button.is_null() {
                button = answer.button.clone();
            }
        }
        MergedAnswer {
            results,
            cache_time: cache_time.unwrap_or(0),
            next_offset,
            next_offset_conflicts,
            is_personal,
            button,
        }
    }
}

/// `submit` 的结果。
#[derive(Debug)]
pub enum Submit {
    /// 收下了，还在等别人回答。
    Waiting {
        /// 还差哪些归属。
        remaining: Vec<u64>,
    },
    /// 收下了，而且**所有**该回答的都答完了 → 调用方立刻发。
    Ready(PendingQuery),
    /// 窗口已经关了（已经发出去 / 已经超时清掉）。
    Closed,
    /// 这条查询没有派发给这个归属。
    NotDispatched,
    /// 这个归属已经回答过了。
    Duplicate,
}

/// 内联查询聚合器：**等所有派发到的插件都回答（或到期限）再发**。
///
/// 为什么不能「先答先赢」：TDLib 的 `answerInlineQuery` 一次只认一条，结果集是**整体**的；
/// 先到先发等于把慢插件的结果直接丢掉。所以这里记着「该回答的人」（`expected`，就是派发
/// 时的处理器归属），齐了才 `Ready`；到 `deadline` 还没齐，就交给宿主按
/// `[inline].partial_on_timeout` 决定发部分还是作废。
///
/// 窗口是**内存态**：进程重启就没了（内联查询本来就一次性的）。
#[derive(Debug, Default)]
pub struct InlineAggregator {
    pending: Mutex<VecDeque<PendingQuery>>,
}

impl InlineAggregator {
    /// 开一个聚合窗口；返回**被挤出去**的旧窗口（同 id 重新派发 / 容量超限），
    /// 调用方负责把挤出来的按超时处理（发部分结果）。
    ///
    /// @BT@expected@BT@ 按 @BT@owner@BT@ 去重：一个插件登记了多个处理器、又都认领了同一条查询时，
    /// 它**只需要回答一次**（结果自己合并），宿主也按「一个归属一票」判齐没齐。
    pub fn begin(
        &self,
        query_id: i64,
        expected: Vec<(u64, String)>,
        deadline: Instant,
    ) -> Vec<PendingQuery> {
        let mut seen_owners = std::collections::HashSet::new();
        let expected: Vec<(u64, String)> = expected
            .into_iter()
            .filter(|(owner, _)| seen_owners.insert(*owner))
            .collect();
        let mut evicted = Vec::new();
        let mut pending = lock(&self.pending);
        let mut kept = VecDeque::with_capacity(pending.len() + 1);
        while let Some(entry) = pending.pop_front() {
            if entry.query_id == query_id {
                evicted.push(entry);
            } else {
                kept.push_back(entry);
            }
        }
        while kept.len() >= PENDING_CAPACITY {
            if let Some(oldest) = kept.pop_front() {
                evicted.push(oldest);
            }
        }
        kept.push_back(PendingQuery {
            query_id,
            expected,
            answers: Vec::new(),
            deadline,
        });
        *pending = kept;
        evicted
    }

    /// 交一份回答。
    pub fn submit(&self, query_id: i64, answer: InlineAnswer) -> Submit {
        let mut pending = lock(&self.pending);
        let Some(index) = pending.iter().position(|entry| entry.query_id == query_id) else {
            return Submit::Closed;
        };
        let entry = &mut pending[index];
        if !entry
            .expected
            .iter()
            .any(|(owner, _)| *owner == answer.owner)
        {
            return Submit::NotDispatched;
        }
        if entry.answered(answer.owner) {
            return Submit::Duplicate;
        }
        entry.answers.push(answer);
        if !entry.is_complete() {
            return Submit::Waiting {
                remaining: entry.remaining(),
            };
        }
        let Some(ready) = pending.remove(index) else {
            return Submit::Closed;
        };
        Submit::Ready(ready)
    }

    /// 到期的窗口（按插入顺序返回；调用方按超时处理）。
    pub fn take_due(&self, now: Instant) -> Vec<PendingQuery> {
        let mut pending = lock(&self.pending);
        let mut due = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(entry) = pending.pop_front() {
            if entry.deadline <= now {
                due.push(entry);
            } else {
                kept.push_back(entry);
            }
        }
        *pending = kept;
        due
    }

    /// 不管到没到期，直接摘走一条（测试 / 诊断用）。
    #[cfg(test)]
    pub fn take(&self, query_id: i64) -> Option<PendingQuery> {
        let mut pending = lock(&self.pending);
        let index = pending
            .iter()
            .position(|entry| entry.query_id == query_id)?;
        pending.remove(index)
    }

    /// 插件卸载：把它从「该回答的人」里摘掉；因此凑齐的窗口立刻返回，交给调用方去发。
    pub fn close_owner(&self, owner: u64) -> Vec<PendingQuery> {
        let mut pending = lock(&self.pending);
        let mut ready = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(mut entry) = pending.pop_front() {
            entry
                .expected
                .retain(|(expected_owner, _)| *expected_owner != owner);
            if entry.is_complete() {
                ready.push(entry);
            } else {
                kept.push_back(entry);
            }
        }
        *pending = kept;
        ready
    }

    /// 在等的窗口数（测试 / 诊断用）。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        lock(&self.pending).len()
    }
}

/// `[inline]` 段策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlinePolicy {
    /// 等插件回答的上限（毫秒）。`0` = 不等：派发完就把已到的部分发出去。
    pub timeout_ms: u64,
    /// 到期限还没全部回答时：`true` = 用已到的部分发出去；`false` = 这次查询作废（不发）。
    pub partial_on_timeout: bool,
}

impl Default for InlinePolicy {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_INLINE_TIMEOUT_MS,
            partial_on_timeout: true,
        }
    }
}

impl InlinePolicy {
    /// 从完整配置树解析 `[inline]`；写错只回退默认值并给告警。
    pub fn from_config(root: &Value) -> (Self, Vec<String>) {
        let mut policy = Self::default();
        let mut warnings = Vec::new();
        let Some(section) = root.get("inline") else {
            return (policy, warnings);
        };
        if let Some(raw) = section.get("timeout_ms") {
            match raw.as_u64() {
                Some(ms) if ms <= MAX_INLINE_TIMEOUT_MS => policy.timeout_ms = ms,
                Some(ms) => {
                    policy.timeout_ms = MAX_INLINE_TIMEOUT_MS;
                    warnings.push(format!(
                        "[inline].timeout_ms = {ms} 超过上限 {MAX_INLINE_TIMEOUT_MS} ms，已按上限处理"
                    ));
                }
                None => warnings.push(format!(
                    "[inline].timeout_ms = {raw} 不是整数毫秒，已按默认 {DEFAULT_INLINE_TIMEOUT_MS} 处理"
                )),
            }
        }
        if let Some(raw) = section.get("partial_on_timeout") {
            match raw.as_bool() {
                Some(value) => policy.partial_on_timeout = value,
                None => warnings.push(format!(
                    "[inline].partial_on_timeout = {raw} 不是 true / false，已按 true 处理"
                )),
            }
        }
        (policy, warnings)
    }
}

/// 去重（`same` 判为同一条）后插到队尾，超出 `STATE_CAPACITY` 从队首淘汰（FIFO）。
fn push_capped<T>(queue: &mut VecDeque<T>, value: T, same: impl Fn(&T, &T) -> bool) {
    queue.retain(|existing| !same(existing, &value));
    queue.push_back(value);
    while queue.len() > STATE_CAPACITY {
        queue.pop_front();
    }
}

/// 与 commands.rs / keywords.rs 同一套：锁中毒说明别的线程 panic 了，
/// 但表本身仍是一致的——恢复数据继续用，不把 panic 扩散给调用方。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn register(
        registry: &InlineRegistry,
        owner: u64,
        scope: u64,
        plugin: Option<&str>,
        input: Value,
    ) -> InlineHandler {
        registry
            .register(owner, scope, plugin.map(str::to_owned), &input)
            .unwrap()
    }

    fn ids(handlers: &[InlineHandler]) -> Vec<(u64, &str)> {
        handlers
            .iter()
            .map(|handler| (handler.owner, handler.id.as_str()))
            .collect()
    }

    #[test]
    fn register_fills_defaults_for_id_description_pattern_and_flags() {
        let registry = InlineRegistry::default();

        // id 缺省 = 插件名；description 空串；pattern 缺省 = 全收；默认 exact + 大小写不敏感。
        let handler = register(&registry, 1, 0, Some("p1"), json!({}));
        assert_eq!(handler.id, "p1");
        assert_eq!(handler.description, "");
        assert!(handler.pattern.is_none());
        assert_eq!(handler.matcher, KeywordMatch::Exact);
        assert!(!handler.case_sensitive);
        assert!(handler.matches("任何文本"));

        // 没有插件名（宿主自己登记）时退到 "default"。
        let handler = register(&registry, 2, 0, None, json!({}));
        assert_eq!(handler.id, "default");

        // 只写了空白的 id 也算缺省，不能变成空 id。
        let handler = register(&registry, 3, 0, Some("p3"), json!({"id": "   "}));
        assert_eq!(handler.id, "p3");

        // 空白 pattern 等同没写：全收，而不是「匹配空串」。
        let handler = register(&registry, 4, 0, Some("p4"), json!({"pattern": "  "}));
        assert!(handler.pattern.is_none());
        assert!(handler.matches("随便什么"));
    }

    #[test]
    fn register_parses_metadata_and_trims_strings() {
        let registry = InlineRegistry::default();
        let handler = register(
            &registry,
            1,
            0,
            Some("p1"),
            json!({
                "id": " song ",
                "description": " 点歌 ",
                "pattern": " /song ",
                "match": "prefix",
                "case_sensitive": true,
            }),
        );
        assert_eq!(handler.id, "song");
        assert_eq!(handler.description, "点歌");
        assert_eq!(handler.pattern.as_deref(), Some("/song"));
        assert_eq!(handler.matcher, KeywordMatch::Prefix);
        assert!(handler.case_sensitive);
    }

    #[test]
    fn register_rejects_non_object_and_bad_case_sensitive() {
        let registry = InlineRegistry::default();
        let error = registry
            .register(1, 0, Some("p1".to_owned()), &json!("不是对象"))
            .unwrap_err();
        assert!(error.contains("JSON 对象"), "{error}");
        let error = registry
            .register(
                1,
                0,
                Some("p1".to_owned()),
                &json!({"case_sensitive": "yes"}),
            )
            .unwrap_err();
        assert!(error.contains("case_sensitive"), "{error}");
    }

    #[test]
    fn same_owner_overwrites_but_other_owners_coexist() {
        let registry = InlineRegistry::default();
        register(
            &registry,
            1,
            0,
            Some("p1"),
            json!({"id": "song", "description": "旧"}),
        );
        let handler = register(
            &registry,
            1,
            0,
            Some("p1"),
            json!({"id": "song", "description": "新"}),
        );
        assert_eq!(handler.description, "新");
        assert_eq!(
            registry.list().len(),
            1,
            "同一 (owner, id) 是覆盖，不是新增"
        );

        // 别的 owner 用同一个 id 不受影响：id 只在 owner 内唯一。
        register(
            &registry,
            2,
            0,
            Some("p2"),
            json!({"id": "song", "description": "p2 的"}),
        );
        assert_eq!(ids(&registry.list()), vec![(1, "song"), (2, "song")]);
        assert_eq!(registry.list()[0].description, "新");
        register(
            &registry,
            1,
            0,
            Some("p1"),
            json!({"id": "song", "description": "又改"}),
        );
        assert_eq!(registry.list()[0].description, "又改");
        assert_eq!(registry.list().len(), 2);
    }

    #[test]
    fn unregister_respects_ownership_and_owner_zero_can_drop_anything() {
        let registry = InlineRegistry::default();
        register(&registry, 1, 0, Some("p1"), json!({"id": "song"}));
        register(&registry, 2, 0, Some("p2"), json!({"id": "song"}));

        // 别的 owner 删不掉：owner 2 只登记了同名 id，没有另外的条目，
        // 换成没有这条记录的 owner 3 来删就必须报错（不会撞掉别人的）。
        let error = registry.unregister(3, &json!({"id": "song"})).unwrap_err();
        assert!(error.contains("没有找到"), "{error}");
        assert_eq!(registry.list().len(), 2);

        // 自己的删得掉，并把删掉的条目原样返回。
        let removed = registry.unregister(1, &json!({"id": "song"})).unwrap();
        assert_eq!(removed.owner, 1);
        assert_eq!(ids(&registry.list()), vec![(2, "song")]);

        // owner == 0（宿主）可以注销任意归属的。
        let removed = registry.unregister(0, &json!({"id": "song"})).unwrap();
        assert_eq!(removed.owner, 2);
        assert!(registry.list().is_empty());

        // id 必填。
        for input in [
            json!({}),
            json!({"id": ""}),
            json!({"id": "  "}),
            json!({"id": 7}),
        ] {
            let error = registry.unregister(0, &input).unwrap_err();
            assert!(error.contains("id"), "{input} → {error}");
        }
        assert!(registry.unregister(0, &json!({"id": "没这条"})).is_err());
    }

    #[test]
    fn list_and_matching_are_sorted_by_owner_then_id() {
        let registry = InlineRegistry::default();
        // 登记顺序故意打乱，输出必须是 (owner, id) 升序。
        register(&registry, 2, 0, Some("p2"), json!({"id": "b"}));
        register(&registry, 1, 0, Some("p1"), json!({"id": "b"}));
        register(&registry, 1, 0, Some("p1"), json!({"id": "a"}));
        assert_eq!(ids(&registry.list()), vec![(1, "a"), (1, "b"), (2, "b")]);
        // 三条都没写 pattern = 全收，matching 的顺序与 list 一致。
        assert_eq!(
            ids(&registry.matching("随便")),
            vec![(1, "a"), (1, "b"), (2, "b")]
        );
    }

    #[test]
    fn matching_supports_none_glob_and_prefix() {
        let registry = InlineRegistry::default();
        register(&registry, 1, 0, Some("p1"), json!({"id": "all"}));
        register(
            &registry,
            2,
            0,
            Some("p2"),
            json!({"id": "glob", "pattern": "he*", "match": "glob"}),
        );
        register(
            &registry,
            3,
            0,
            Some("p3"),
            json!({"id": "prefix", "pattern": "/song", "match": "prefix"}),
        );

        // pattern = None 全收；glob 与 prefix 各认各的。
        assert_eq!(
            ids(&registry.matching("hello")),
            vec![(1, "all"), (2, "glob")]
        );
        assert_eq!(
            ids(&registry.matching("/song 稻香")),
            vec![(1, "all"), (3, "prefix")]
        );
        // prefix 只认开头；glob 的 * 只吃任意串。
        assert_eq!(ids(&registry.matching("点 /song")), vec![(1, "all")]);
        assert_eq!(
            ids(&registry.matching("HELLO")),
            vec![(1, "all"), (2, "glob")]
        );
    }

    #[test]
    fn matching_honours_case_sensitive() {
        let registry = InlineRegistry::default();
        register(
            &registry,
            1,
            0,
            Some("p1"),
            json!({"id": "insensitive", "pattern": "He*", "match": "glob"}),
        );
        register(
            &registry,
            2,
            0,
            Some("p2"),
            json!({"id": "sensitive", "pattern": "He*", "match": "glob", "case_sensitive": true}),
        );
        // 两条都不区分大小写时都命中；只保留 insensitive。
        assert_eq!(ids(&registry.matching("hello")), vec![(1, "insensitive")]);
        // 原样大小写时两条都命中。
        assert_eq!(
            ids(&registry.matching("Hello there")),
            vec![(1, "insensitive"), (2, "sensitive")]
        );
    }

    #[test]
    fn remove_owner_and_remove_scope_roll_back_whole_groups() {
        let registry = InlineRegistry::default();
        register(&registry, 1, 0, Some("p1"), json!({"id": "a"}));
        register(&registry, 2, 7, Some("p2"), json!({"id": "b"}));
        register(&registry, 3, 7, Some("p3"), json!({"id": "c"}));

        // 0 是「宿主自己 / 插件根」，整批回滚不能动它。
        registry.remove_owner(0);
        registry.remove_scope(0);
        assert_eq!(registry.list().len(), 3);

        // 脚本子作用域：只摘这个作用域里登记的。
        registry.remove_scope(7);
        assert_eq!(ids(&registry.list()), vec![(1, "a")]);
        // 再摘 owner 也不该误伤别的 owner。
        registry.remove_owner(1);
        assert!(registry.list().is_empty());
    }

    #[test]
    fn to_json_omits_absent_plugin_and_pattern() {
        let registry = InlineRegistry::default();
        let handler = register(
            &registry,
            1,
            0,
            None,
            json!({"id": "song", "description": "点歌"}),
        );
        let value = handler.to_json();
        assert_eq!(value["id"], json!("song"));
        assert_eq!(value["description"], json!("点歌"));
        assert_eq!(value["match"], json!("exact"));
        assert_eq!(value["case_sensitive"], json!(false));
        // 缺字段 ≠ 空串：宿主自己登记时没有 plugin，全收时没有 pattern。
        assert!(value.get("plugin").is_none(), "{value}");
        assert!(value.get("pattern").is_none(), "{value}");

        let handler = register(
            &registry,
            1,
            0,
            Some("p1"),
            json!({"id": "g", "pattern": "he*", "match": "glob", "case_sensitive": true}),
        );
        let value = handler.to_json();
        assert_eq!(value["plugin"], json!("p1"));
        assert_eq!(value["pattern"], json!("he*"));
        assert_eq!(value["match"], json!("glob"));
        assert_eq!(value["case_sensitive"], json!(true));
    }

    // ---- 路由表 ----

    #[test]
    fn record_result_keeps_the_latest_owner_and_clear_owner_drops_both_tables() {
        let state = InlineState::default();
        assert_eq!(state.record_result("r1", 7), None);
        // 同一个 result id 被另一个归属复用：返回旧归属，路由以最新为准。
        assert_eq!(state.record_result("r1", 8), Some(7));
        assert_eq!(state.owner_of_result("r1"), Some(8));
        state.remember_message("m1", 7);
        assert_eq!(state.owner_of_message("m1"), Some(7));

        // 清别人不动自己的。
        state.clear_owner(99);
        assert_eq!(state.owner_of_result("r1"), Some(8));
        state.clear_owner(8);
        assert_eq!(state.owner_of_result("r1"), None);
        state.clear_owner(7);
        assert_eq!(state.owner_of_message("m1"), None);
    }

    #[test]
    fn routing_capacity_evicts_the_oldest_records() {
        let state = InlineState::default();
        let total = STATE_CAPACITY + 44;
        for index in 0..total {
            state.record_result(&format!("r{index}"), 1);
            state.remember_message(&format!("m{index}"), 1);
        }
        let first_kept = total - STATE_CAPACITY;
        assert_eq!(state.owner_of_result("r0"), None);
        assert_eq!(state.owner_of_message("m0"), None);
        assert_eq!(
            state.owner_of_result(&format!("r{first_kept}")),
            Some(1),
            "分界点之后都还在"
        );
        assert_eq!(state.owner_of_result(&format!("r{}", total - 1)), Some(1));
    }

    // ---- 聚合窗口 ----

    fn answer(owner: u64, ids: &[&str]) -> InlineAnswer {
        InlineAnswer {
            owner,
            results: ids
                .iter()
                .map(|id| json!({"@type": "inputInlineQueryResultArticle", "id": id}))
                .collect(),
            cache_time: 0,
            next_offset: String::new(),
            is_personal: false,
            button: Value::Null,
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn a_window_waits_until_every_dispatched_owner_answers() {
        let aggregator = InlineAggregator::default();
        let evicted = aggregator.begin(7, vec![(1, "a".to_owned()), (2, "b".to_owned())], soon());
        assert!(evicted.is_empty());
        assert_eq!(aggregator.len(), 1);

        // 第一个回答：收下，但还不能发（还差 2 号）。
        assert!(matches!(
            aggregator.submit(7, answer(1, &["r1"])),
            Submit::Waiting { .. }
        ));
        // 第二个回答：齐了，窗口交出去（从此它不再在表里）。
        let Submit::Ready(pending) = aggregator.submit(7, answer(2, &["r2"])) else {
            panic!("两个都答完应该 Ready");
        };
        assert_eq!(pending.query_id, 7);
        assert_eq!(aggregator.len(), 0);
        // 窗口关了之后的回答：明确报「已关闭」，不静默丢。
        assert!(matches!(
            aggregator.submit(7, answer(1, &["r3"])),
            Submit::Closed
        ));
    }

    #[test]
    fn submit_rejects_strangers_duplicates_and_unknown_queries() {
        let aggregator = InlineAggregator::default();
        aggregator.begin(7, vec![(1, "a".to_owned()), (2, "b".to_owned())], soon());
        // 没派给 3 号。
        assert!(matches!(
            aggregator.submit(7, answer(3, &["x"])),
            Submit::NotDispatched
        ));
        assert!(matches!(
            aggregator.submit(7, answer(1, &["r1"])),
            Submit::Waiting { .. }
        ));
        // 同一个归属答两次。
        assert!(matches!(
            aggregator.submit(7, answer(1, &["r2"])),
            Submit::Duplicate
        ));
        // 根本没这条查询。
        assert!(matches!(
            aggregator.submit(99, answer(1, &["r3"])),
            Submit::Closed
        ));
    }

    #[test]
    fn merge_joins_results_in_dispatch_order_and_keeps_the_strictest_flags() {
        let aggregator = InlineAggregator::default();
        // 派发顺序故意是 2 → 1，结果就要按这个顺序拼。
        aggregator.begin(7, vec![(2, "b".to_owned()), (1, "a".to_owned())], soon());
        assert!(matches!(
            aggregator.submit(
                7,
                InlineAnswer {
                    owner: 1,
                    results: vec![json!({"id": "r1"})],
                    cache_time: 30,
                    next_offset: "p1".to_owned(),
                    is_personal: false,
                    button: Value::Null,
                }
            ),
            Submit::Waiting { .. }
        ));
        let Submit::Ready(pending) = aggregator.submit(
            7,
            InlineAnswer {
                owner: 2,
                results: vec![json!({"id": "r2a"}), json!({"id": "r2b"})],
                cache_time: 5,
                next_offset: "p2".to_owned(),
                is_personal: true,
                button: json!({"@type": "inlineQueryResultsButton", "text": "去机器人"}),
            },
        ) else {
            panic!("两个都答完应该 Ready");
        };
        let merged = pending.merge();
        let owners: Vec<u64> = merged.results.iter().map(|(owner, _)| *owner).collect();
        assert_eq!(owners, vec![2, 2, 1], "结果按派发顺序拼");
        assert_eq!(merged.cache_time, 5, "cache_time 取最小");
        assert_eq!(merged.next_offset, "p2", "next_offset 取第一个非空");
        assert!(
            merged.next_offset_conflicts,
            "两个不同的 next_offset 要标冲突"
        );
        assert!(merged.is_personal, "任一 personal 就算 personal");
        assert_eq!(
            merged.button["@type"],
            json!("inlineQueryResultsButton"),
            "button 取第一个非空"
        );
    }

    #[test]
    fn take_due_only_returns_overdue_windows() {
        let aggregator = InlineAggregator::default();
        let now = Instant::now();
        aggregator.begin(1, vec![(1, "a".to_owned())], now - Duration::from_millis(1));
        aggregator.begin(2, vec![(1, "a".to_owned())], now + Duration::from_secs(60));
        let due = aggregator.take_due(now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].query_id, 1);
        assert_eq!(aggregator.len(), 1, "没到期的窗口还留着");
    }

    #[test]
    fn the_same_query_id_replaces_the_old_window() {
        let aggregator = InlineAggregator::default();
        let evicted = aggregator.begin(5, vec![(1, "a".to_owned())], soon());
        assert!(evicted.is_empty());
        // TDLib 不会复用查询号；真复用了就换掉旧窗口（旧的那份交还调用方去发），
        // 同一个 id 同时只留一个，定时器不会把新窗口提前拍板。
        let evicted = aggregator.begin(5, vec![(2, "b".to_owned())], soon());
        assert_eq!(evicted.len(), 1, "旧窗口被挤出来交还调用方");
        assert_eq!(evicted[0].expected[0].0, 1);
        let taken = aggregator.take(5).expect("新窗口还在");
        assert_eq!(taken.expected[0].0, 2);
        assert_eq!(aggregator.len(), 0);
    }

    #[test]
    fn capacity_evicts_the_oldest_window() {
        let aggregator = InlineAggregator::default();
        for query_id in 0..(PENDING_CAPACITY as i64 + 2) {
            let evicted = aggregator.begin(query_id, vec![(1, "a".to_owned())], soon());
            assert!(evicted.len() <= 1);
        }
        assert_eq!(aggregator.len(), PENDING_CAPACITY);
        // 最老的被挤掉。
        assert!(aggregator.take(0).is_none());
        assert!(aggregator.take(1).is_none());
        assert!(aggregator.take(PENDING_CAPACITY as i64 + 1).is_some());
    }

    #[test]
    fn close_owner_completes_the_window_and_keeps_its_results() {
        let aggregator = InlineAggregator::default();
        aggregator.begin(7, vec![(1, "a".to_owned()), (2, "b".to_owned())], soon());
        assert!(matches!(
            aggregator.submit(7, answer(2, &["r2"])),
            Submit::Waiting { .. }
        ));
        // 摘掉不相干的归属：什么都不发生。
        assert!(aggregator.close_owner(99).is_empty());
        // 2 号卸载：它已经答过，窗口还差 1 号。
        assert!(aggregator.close_owner(2).is_empty());
        // 1 号卸载：没人该答了 → 窗口凑齐，交出去；2 号先前的回答不能丢。
        let ready = aggregator.close_owner(1);
        assert_eq!(ready.len(), 1);
        let merged = ready[0].merge();
        assert_eq!(merged.results.len(), 1);
        assert_eq!(merged.results[0].0, 2);
        assert_eq!(aggregator.len(), 0);
    }

    #[test]
    fn begin_dedupes_expected_owners_so_one_plugin_gets_one_vote() {
        let aggregator = InlineAggregator::default();
        // 同一个归属登记了两个处理器（两个 id 都认领了这条查询）：只算一票。
        let evicted = aggregator.begin(
            9,
            vec![
                (1, "a".to_owned()),
                (1, "b".to_owned()),
                (2, "c".to_owned()),
            ],
            soon(),
        );
        assert!(evicted.is_empty());
        // 1 号答一次就够了，不必为两个处理器各答一次。
        assert!(matches!(
            aggregator.submit(9, answer(1, &["r1"])),
            Submit::Waiting { .. }
        ));
        let Submit::Ready(pending) = aggregator.submit(9, answer(2, &["r2"])) else {
            panic!("两个归属都答完应该 Ready");
        };
        let merged = pending.merge();
        let owners: Vec<u64> = merged.results.iter().map(|(owner, _)| *owner).collect();
        assert_eq!(owners, vec![1, 2], "同一归属的结果不能重复合并");
    }

    #[test]
    fn inline_policy_reads_timeout_and_partial_flag_from_config() {
        assert_eq!(
            InlinePolicy::default().timeout_ms,
            DEFAULT_INLINE_TIMEOUT_MS
        );
        assert!(InlinePolicy::default().partial_on_timeout);

        let (policy, warnings) = InlinePolicy::from_config(&json!({
            "inline": {"timeout_ms": 300, "partial_on_timeout": false}
        }));
        assert_eq!(policy.timeout_ms, 300);
        assert!(!policy.partial_on_timeout);
        assert!(warnings.is_empty(), "{warnings:?}");

        // 上限夹住 + 类型写错：两条告警，都不影响启动。
        let (policy, warnings) = InlinePolicy::from_config(&json!({
            "inline": {"timeout_ms": 999_999, "partial_on_timeout": "yes"}
        }));
        assert_eq!(policy.timeout_ms, MAX_INLINE_TIMEOUT_MS);
        assert_eq!(warnings.len(), 2, "{warnings:?}");

        // 没有 [inline] 段：全默认。
        let (policy, warnings) = InlinePolicy::from_config(&json!({}));
        assert_eq!(policy, InlinePolicy::default());
        assert!(warnings.is_empty());
    }
}
