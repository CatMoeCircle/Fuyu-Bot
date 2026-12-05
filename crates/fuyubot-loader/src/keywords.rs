//! 宿主侧的关键词表：插件登记关键词，宿主**统一**匹配 + 定向派发。
//!
//! 与命令能力表（[crate::commands]）是同一套设计，只差匹配方式：
//!
//! - **归属权威**：`owner` 来自 ABI v6 的调用者栈（`current_caller`），入参里没有
//!   `plugin` 字段可伪造；同一个关键词由别的 owner 注册会被拒绝。
//! - **生命周期统一**：插件卸载 / 加载失败按 owner 回滚，脚本插件按子作用域回滚。
//! - **能力前置**：`role` / `scopes` 与命令一模一样，闸门在派发前判；
//!   白名单 / 主人 / 管理员的规则共用 `[command]` 与 `[roles]` 配置。
//!
//! - **机器人不参与匹配**：发送者是机器人（缓存里 `user.type.@type == "userTypeBot"`）
//!   的消息一律不派发——两个 bot 互相命中对方的输出会无限自激。缓存里查不到就放行。
//!
//! 派发方式是**推送**：一条普通文本消息命中关键词后，宿主发一条 `keyword` 事件
//! （只给**命中条目的归属**插件，见 `emit_scoped`），负载是**原始更新 + `keyword` 字段**。
//! 插件不用自己扫每一条消息，也不会被别人的关键词打扰。
//!
//! 回复统一走 `fuyubot.host.keyword.reply`（与 `fuyubot.host.command.reply` 同一个实现）：
//! user 账户自己发的触发消息 → **编辑原消息**；bot 账户 / 白名单用户触发 → **发新消息**。

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use serde_json::{Map, Value, json};

use crate::cache::{Cache, ChatKind};
use crate::command::{AccountKind, CommandPolicy, message_text, sender_user_id};
use crate::commands::{CommandRole, CommandScope, default_scopes, parse_scopes};
use crate::trigger::{TriggerKind, TriggerMeta};

/// 关键词的匹配方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum KeywordMatch {
    /// 整段文本（去掉首尾空白）等于关键词。默认。
    #[default]
    Exact,
    /// 文本里包含关键词。
    Contains,
    /// 文本以关键词开头。
    Prefix,
    /// 文本以关键词结尾。
    Suffix,
    /// 通配：`*` 任意串（含空串），`?` 恰好一个字符。
    Glob,
}

impl KeywordMatch {
    /// 从条目入参解析：缺省 / 空串 = `exact`。
    pub fn parse(value: Option<&Value>) -> Result<Self, String> {
        let Some(value) = value else {
            return Ok(Self::Exact);
        };
        let Some(raw) = value.as_str() else {
            return Err(
                "match 必须是字符串（exact / contains / prefix / suffix / glob）".to_owned(),
            );
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "exact" => Ok(Self::Exact),
            "contains" => Ok(Self::Contains),
            "prefix" => Ok(Self::Prefix),
            "suffix" => Ok(Self::Suffix),
            "glob" => Ok(Self::Glob),
            other => Err(format!(
                "match = \"{other}\" 认不出来（exact / contains / prefix / suffix / glob）"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Contains => "contains",
            Self::Prefix => "prefix",
            Self::Suffix => "suffix",
            Self::Glob => "glob",
        }
    }

    /// 这条文本算不算命中。
    ///
    /// `case_sensitive == false` 时两边先做 Unicode 小写折叠（`to_lowercase`），
    /// **不能用 `to_ascii_lowercase`**：中文关键词没有大小写，但拉丁字母与西里尔字母
    /// 都要按用户直觉不区分大小写。
    pub fn matches(self, text: &str, keyword: &str, case_sensitive: bool) -> bool {
        if keyword.is_empty() {
            return false;
        }
        if case_sensitive {
            return self.matches_folded(text, keyword);
        }
        // Unicode 折叠：`to_lowercase` 是逐字符映射，中文原样，拉丁 / 西里尔都变小写。
        self.matches_folded(&text.to_lowercase(), &keyword.to_lowercase())
    }

    /// 已经做过大小写处理的那一层比较。
    fn matches_folded(self, text: &str, keyword: &str) -> bool {
        if keyword.is_empty() {
            return false;
        }
        match self {
            // 整段相等：两边都去掉首尾空白（用户粘进来的关键词常带空格）。
            Self::Exact => text.trim() == keyword.trim(),
            Self::Contains => text.contains(keyword),
            Self::Prefix => text.starts_with(keyword),
            Self::Suffix => text.ends_with(keyword),
            Self::Glob => glob_matches(text, keyword),
        }
    }
}

/// 字符级通配匹配：`*` 任意串（含空串），`?` 恰好一个字符。
///
/// 用「贪心 + 回溯到最近一个 `*`」的经典算法，按 `char` 而不是字节走，
/// 所以中文、emoji 都算**一个**字符（`?` 匹配它们不会劈开 UTF-8）。
fn glob_matches(text: &str, pattern: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let (mut t, mut p) = (0usize, 0usize);
    // 最近一个 `*` 的位置，以及它当时「吞」到文本的哪里（回溯点）。
    let mut star: Option<usize> = None;
    let mut resume = 0usize;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            t += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            resume = t;
            p += 1;
        } else if let Some(position) = star {
            // 回溯：让那个 `*` 多吞一个字符，再从它后面重新比。
            p = position + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    // 文本走完了，剩下的模式必须全是 `*`（它们可以匹配空串）。
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// 表里的一条关键词。
#[derive(Debug, Clone)]
pub struct KeywordEntry {
    /// 规范身份：`<match>:<keyword>`（大小写敏感时原样，不敏感时小写）。
    pub id: String,
    /// 关键词原文（保留用户写的大小写，显示用；匹配按 `case_sensitive`）。
    pub keyword: String,
    pub matcher: KeywordMatch,
    pub case_sensitive: bool,
    pub description: String,
    /// 登记它的插件名；宿主自己登记时是 `None`。
    pub plugin: Option<String>,
    /// 宿主侧 owner id：回滚与防冒名用。
    pub owner: u64,
    /// 子作用域句柄（脚本插件用；普通插件是 0）。
    pub scope: u64,
    pub role: CommandRole,
    pub scopes: Vec<CommandScope>,
    /// 不进 `/help` 渲染（关键词本来就不渲染，留着是为了以后统一展示）。
    pub hidden: bool,
    /// 同一条消息命中多条时的排序（大的在前）。
    pub priority: i32,
}

impl KeywordEntry {
    /// 闸门用：只有 `chat_id`，分不出群和频道，所以负数一律按「群或频道」放行。
    pub fn scope_allows_chat_id(&self, chat_id: i64) -> bool {
        if chat_id > 0 {
            self.scopes.contains(&CommandScope::Private)
        } else {
            self.scopes
                .iter()
                .any(|scope| matches!(scope, CommandScope::Group | CommandScope::Channel))
        }
    }

    /// 给 service / 事件负载的 JSON 形状。`plugin` 没有就**不写**（缺字段 ≠ 空串）。
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "id": &self.id,
            "keyword": &self.keyword,
            "match": self.matcher.as_str(),
            "case_sensitive": self.case_sensitive,
            "description": &self.description,
            "role": self.role.as_str(),
            "scopes": self.scopes.iter().map(|scope| scope.as_str()).collect::<Vec<_>>(),
            "hidden": self.hidden,
            "priority": self.priority,
        });
        if let Some(plugin) = &self.plugin {
            value["plugin"] = json!(plugin);
        }
        value
    }
}

/// 宿主侧的关键词表。
#[derive(Debug, Default)]
pub struct KeywordRegistry {
    entries: Mutex<BTreeMap<String, KeywordEntry>>,
}

impl KeywordRegistry {
    /// 登记 / 更新一条关键词。
    ///
    /// `owner` / `scope` 由宿主从调用者栈与作用域栈取出，**不读入参**。
    /// 同一个 `id`（= match + keyword + 大小写规则）只允许原 owner 更新；
    /// 别的 owner 来登记直接拒绝，避免插件互相覆盖（与命令表一致）。
    pub fn register(
        &self,
        owner: u64,
        scope: u64,
        plugin: Option<String>,
        input: &Value,
    ) -> Result<KeywordEntry, String> {
        let object = input
            .as_object()
            .ok_or_else(|| "入参必须是 JSON 对象".to_owned())?;
        let keyword = keyword_of(object.get("keyword"))?;
        let matcher = KeywordMatch::parse(object.get("match"))?;
        let case_sensitive = parse_case_sensitive(object.get("case_sensitive"))?;
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let role = CommandRole::parse(object.get("role"))?;
        let scopes = match object.get("scopes") {
            Some(value) => parse_scopes(value)?,
            None => default_scopes(role),
        };
        let hidden = match object.get("hidden") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| "hidden 必须是 true / false".to_owned())?,
        };
        let priority = match object.get("priority") {
            None => 0,
            Some(value) => {
                let raw = value
                    .as_i64()
                    .ok_or_else(|| "priority 必须是整数".to_owned())?;
                i32::try_from(raw).map_err(|_| format!("priority = {raw} 超出 i32 能表示的范围"))?
            }
        };

        let id = entry_id(matcher, &keyword, case_sensitive);
        let mut entries = self.lock();
        if let Some(existing) = entries.get(&id)
            && existing.owner != owner
        {
            return Err(format!(
                "关键词 \"{keyword}\"（{id}）已由 {} 注册",
                existing.plugin.as_deref().unwrap_or("另一个插件")
            ));
        }
        let entry = KeywordEntry {
            id: id.clone(),
            keyword,
            matcher,
            case_sensitive,
            description,
            plugin,
            owner,
            scope,
            role,
            scopes,
            hidden,
            priority,
        };
        entries.insert(id, entry.clone());
        Ok(entry)
    }

    /// 注销一条关键词。`owner == 0` 是宿主自己，允许注销任何一条；插件只能注销自己的。
    ///
    /// 入参接受 `{id}`，或 `{keyword, match?, case_sensitive?}`（拼接成 id）。
    pub fn unregister(&self, owner: u64, input: &Value) -> Result<KeywordEntry, String> {
        let object = input
            .as_object()
            .ok_or_else(|| "入参必须是 JSON 对象".to_owned())?;
        // `id` 优先；没给就按 `keyword`（+ 可选的 match / case_sensitive）拼出来。
        let id = match object.get("id").and_then(Value::as_str).map(str::trim) {
            Some(id) if !id.is_empty() => id.to_owned(),
            _ => {
                let keyword = keyword_of(object.get("keyword"))?;
                let matcher = KeywordMatch::parse(object.get("match"))?;
                let case_sensitive = parse_case_sensitive(object.get("case_sensitive"))?;
                entry_id(matcher, &keyword, case_sensitive)
            }
        };

        let mut entries = self.lock();
        match entries.get(&id) {
            Some(entry) if owner == 0 || entry.owner == owner => {}
            Some(entry) => {
                return Err(format!(
                    "关键词 \"{}\"（{id}）由 {} 注册，不能注销",
                    entry.keyword,
                    entry.plugin.as_deref().unwrap_or("另一个插件")
                ));
            }
            None => return Err(format!("关键词 {id} 没有登记")),
        }
        entries
            .remove(&id)
            .ok_or_else(|| format!("关键词 {id} 没有登记"))
    }

    /// 全部条目（按 id 排序，`BTreeMap` 天然稳定），再按 `priority` 降序。
    pub fn list(&self) -> Vec<KeywordEntry> {
        let mut entries: Vec<KeywordEntry> = self.lock().values().cloned().collect();
        // 稳定排序：同优先级保持 BTreeMap 的 id 升序。
        entries.sort_by(|left, right| right.priority.cmp(&left.priority));
        entries
    }

    /// 插件卸载 / 加载失败：整批摘掉。
    pub fn remove_owner(&self, owner: u64) {
        if owner == 0 {
            return;
        }
        self.lock().retain(|_, entry| entry.owner != owner);
    }

    /// 脚本子作用域回滚：只摘这个作用域里登记的（`scope = 0` 是插件根，不动）。
    pub fn remove_scope(&self, scope: u64) {
        if scope == 0 {
            return;
        }
        self.lock().retain(|_, entry| entry.scope != scope);
    }

    /// 一条文本命中的全部条目：`priority` 大的在前，同分按 id 升序（稳定、可预测）。
    pub fn matches(&self, text: &str) -> Vec<KeywordEntry> {
        let mut hits: Vec<KeywordEntry> = self
            .lock()
            .values()
            .filter(|entry| {
                entry
                    .matcher
                    .matches(text, &entry.keyword, entry.case_sensitive)
            })
            .cloned()
            .collect();
        // 稳定排序：同优先级保持 BTreeMap 的 id 升序。
        hits.sort_by(|left, right| right.priority.cmp(&left.priority));
        hits
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, KeywordEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// 一条命中的关键词 + 它对应的触发上下文。
#[derive(Debug, Clone)]
pub(crate) struct KeywordHit {
    pub entry: KeywordEntry,
    pub meta: TriggerMeta,
}

/// 关键词闸门：返回**应该派发**的命中（可能 0 条、也可能多条）。
///
/// 这个函数**不改** `payload`（命令闸门会改写 `.cmd` → `/cmd`，关键词不改写任何东西）。
/// 判定顺序与命令闸门一致：
///
/// 1. 只处理 `updateNewMessage` 的文本消息；其它类型 / 非文本 → 空表。
/// 2. `self_triggered` = user 账户且（`is_outgoing` 或 sender == 自己）。
/// 3. 宿主自己发出的回复（命中 `host_reply` 指纹）→ 空表（防自触发死循环）。
/// 4. 表里没有命中的关键词 → 空表（绝大多数消息走这条，不许有额外分配）。
/// 5. 发送者是机器人（缓存里 `user.type.@type == "userTypeBot"`）→ 空表：
///    两个 bot 互相命中对方的输出会无限自激。**缓存里查不到就放行**（闸门不能等 TDLib）。
/// 6. 账号 / 白名单闸门（与命令同规则）不过 → 空表。
/// 7. 每条命中再按 `role` / `scopes` 判一次（缓存没有会话类型时按 `chat_id` 符号粗判）。
pub(crate) fn gate(
    payload: &Value,
    policy: &CommandPolicy,
    account: AccountKind,
    self_user_id: Option<i64>,
    registry: &KeywordRegistry,
    cache: &Cache,
    host_reply: &mut dyn FnMut(i64, &str) -> bool,
) -> Vec<KeywordHit> {
    if payload.get("@type").and_then(Value::as_str) != Some("updateNewMessage") {
        return Vec::new();
    }
    let Some(message) = message_of(payload) else {
        return Vec::new();
    };
    // 只认 `messageText`：图片说明 / 投票 / 服务消息都不触发关键词。
    let Some(text) = message_text(message) else {
        return Vec::new();
    };
    let (Some(chat_id), Some(message_id)) = (
        message.get("chat_id").and_then(Value::as_i64),
        message.get("id").and_then(Value::as_i64),
    ) else {
        return Vec::new();
    };

    let is_outgoing = message
        .get("is_outgoing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sender = sender_user_id(message);
    let ephemeral_message_id = message
        .get("ephemeral_message_id")
        .and_then(Value::as_i64)
        .and_then(|id| i32::try_from(id).ok())
        .filter(|id| *id > 0);
    let self_triggered = account == AccountKind::User
        && (is_outgoing || sender.is_some_and(|id| Some(id) == self_user_id));
    // 宿主自己发的回复：不再派发（否则「回复本身又命中关键词」会无限自激）。
    if self_triggered && host_reply(chat_id, text) {
        return Vec::new();
    }

    // 先看表：绝大多数消息在这里就结束，下面的白名单 / 角色判定一次都不跑。
    let hits = registry.matches(text);
    if hits.is_empty() {
        return Vec::new();
    }

    // 机器人发的消息不触发关键词：两个 bot 互相命中对方的输出会无限自激
    // （你对它一句、它回你一句，谁都不停）。判据只看缓存里的 `user.type`，
    // 查不到就按「不是 bot」放行——闸门不能等 TDLib，宁可漏拦也不许吞正常触发。
    if sender.is_some_and(|id| cache.is_bot_user(id)) {
        return Vec::new();
    }

    // 账号 / 白名单闸门：与命令闸门逐条对齐（见 crate::command::gate）。
    let allowed = match account {
        AccountKind::Bot => {
            // bot 自己的出站消息不触发；白名单非空时只认表里的用户。主人 / 管理员始终放行。
            !is_outgoing
                && (policy.is_privileged(sender)
                    || policy.whitelist.is_empty()
                    || sender.is_some_and(|id| policy.whitelist.contains(&id)))
        }
        AccountKind::User => {
            // 用户账户默认白名单模式：只认自己 / 表里的用户 / 主人与管理员；
            // 关掉后任何人都能触发（`whitelist_only = false`，不建议）。
            !policy.whitelist_only
                || self_triggered
                || policy.is_privileged(sender)
                || sender.is_some_and(|id| policy.whitelist.contains(&id))
        }
    };
    if !allowed {
        return Vec::new();
    }

    let global = policy.global_role(sender, self_user_id, account, self_triggered);
    // 会话类型优先用宿主缓存；缓存没有才退回「按 chat_id 符号粗略判」。
    let kind = cache.chat_kind(chat_id);
    let mut out = Vec::new();
    for entry in hits {
        let scope_ok = match kind {
            Some(kind) => entry.scopes.iter().any(|scope| scope.matches(kind)),
            None => entry.scope_allows_chat_id(chat_id),
        };
        // `chat_admin` 能由缓存给结论就直接判；缓存没有才放行（闸门不能等 TDLib）。
        let chat_admin = if entry.role == CommandRole::ChatAdmin {
            match (kind, sender) {
                // 频道帖子由频道身份发出：能发帖的就是频道管理员。
                (Some(ChatKind::Channel), None) => Some(true),
                (_, Some(user_id)) => cache.chat_admin(chat_id, user_id),
                _ => None,
            }
        } else {
            None
        };
        if !entry.role.allows_gate(global, chat_admin) || !scope_ok {
            continue;
        }
        out.push(KeywordHit {
            entry,
            meta: TriggerMeta {
                kind: TriggerKind::Keyword,
                chat_id,
                message_id,
                self_triggered,
                ephemeral_message_id,
                receiver_user_id: sender,
            },
        });
    }
    out
}

/// 派发给插件的事件负载：**原始更新原样保留**，只多一个 `keyword` 字段。
pub(crate) fn event_payload(update: &Value, entry: &KeywordEntry) -> Value {
    let mut payload = update.clone();
    if let Value::Object(object) = &mut payload {
        object.insert("keyword".to_owned(), entry.to_json());
    }
    payload
}

/// 取出 `updateNewMessage` 里的消息对象。
fn message_of(payload: &Value) -> Option<&Map<String, Value>> {
    payload.get("message")?.as_object()
}

/// 读关键词：字符串、trim 后非空。登记与注销共用同一套规则（否则拼不出同一个 id）。
fn keyword_of(value: Option<&Value>) -> Result<String, String> {
    let Some(raw) = value.and_then(Value::as_str) else {
        return Err("缺 keyword 或不是字符串".to_owned());
    };
    let keyword = raw.trim();
    if keyword.is_empty() {
        return Err("keyword 不能为空".to_owned());
    }
    Ok(keyword.to_owned())
}

/// `case_sensitive`：缺省 false（用户直觉：不区分大小写），给了就必须是布尔。
fn parse_case_sensitive(value: Option<&Value>) -> Result<bool, String> {
    match value {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "case_sensitive 必须是 true / false".to_owned()),
    }
}

/// 规范身份：`<match>:<keyword>`；不区分大小写时关键词折成小写。
///
/// 于是 `Hello`（不敏感）与 `hello`（不敏感）是同一条，而 `Hello`（敏感）
/// 是另一条——大小写规则本身就是身份的一部分。
fn entry_id(matcher: KeywordMatch, keyword: &str, case_sensitive: bool) -> String {
    let key = if case_sensitive {
        keyword.to_owned()
    } else {
        keyword.to_lowercase()
    };
    format!("{}:{key}", matcher.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheKind;
    use serde_json::json;

    fn register(registry: &KeywordRegistry, owner: u64, input: Value) -> KeywordEntry {
        registry
            .register(owner, 0, Some(format!("p{owner}")), &input)
            .unwrap()
    }

    fn update(chat_id: i64, text: &str, outgoing: bool, sender: i64) -> Value {
        json!({
            "@type": "updateNewMessage",
            "message": {
                "id": 1,
                "chat_id": chat_id,
                "is_outgoing": outgoing,
                "sender_id": {"@type": "messageSenderUser", "user_id": sender},
                "content": {
                    "@type": "messageText",
                    "text": {"@type": "formattedText", "text": text}
                }
            }
        })
    }

    fn command_policy(whitelist: &[i64]) -> CommandPolicy {
        CommandPolicy {
            whitelist: whitelist.iter().copied().collect(),
            ..CommandPolicy::default()
        }
    }

    fn run_with(
        payload: &Value,
        policy: &CommandPolicy,
        account: AccountKind,
        self_id: Option<i64>,
        registry: &KeywordRegistry,
        cache: &Cache,
        host_reply: &mut dyn FnMut(i64, &str) -> bool,
    ) -> Vec<KeywordHit> {
        gate(
            payload, policy, account, self_id, registry, cache, host_reply,
        )
    }

    fn run(
        payload: &Value,
        policy: &CommandPolicy,
        account: AccountKind,
        self_id: Option<i64>,
        registry: &KeywordRegistry,
        cache: &Cache,
    ) -> Vec<KeywordHit> {
        let mut never = |_chat: i64, _text: &str| false;
        run_with(
            payload, policy, account, self_id, registry, cache, &mut never,
        )
    }

    fn supergroup(id: i64, is_channel: bool) -> Value {
        json!({
            "@type": "chat",
            "id": id,
            "type": {"@type": "chatTypeSupergroup", "supergroup_id": 1, "is_channel": is_channel},
            "title": "群",
            "positions": [],
            "chat_lists": []
        })
    }

    fn member(user_id: i64, admin: bool) -> Value {
        json!({
            "@type": "chatMember",
            "member_id": {"@type": "messageSenderUser", "user_id": user_id},
            "status": if admin {
                json!({"@type": "chatMemberStatusAdministrator", "rights": {"@type": "chatAdministratorRights"}})
            } else {
                json!({"@type": "chatMemberStatusMember"})
            }
        })
    }

    // ---- 匹配方式 ----

    #[test]
    fn parse_defaults_to_exact_and_accepts_all_names() {
        assert_eq!(KeywordMatch::parse(None).unwrap(), KeywordMatch::Exact);
        assert_eq!(
            KeywordMatch::parse(Some(&json!(""))).unwrap(),
            KeywordMatch::Exact,
            "空串 = exact"
        );
        for (raw, expected) in [
            ("exact", KeywordMatch::Exact),
            ("EXACT", KeywordMatch::Exact),
            (" Contains ", KeywordMatch::Contains),
            ("Prefix", KeywordMatch::Prefix),
            ("suffix", KeywordMatch::Suffix),
            ("Glob", KeywordMatch::Glob),
        ] {
            assert_eq!(
                KeywordMatch::parse(Some(&json!(raw))).unwrap(),
                expected,
                "match = {raw}"
            );
        }
    }

    #[test]
    fn parse_rejects_unknown_and_non_string_with_a_chinese_reason() {
        let error = KeywordMatch::parse(Some(&json!("regex"))).unwrap_err();
        assert!(error.contains("认不出来"), "{error}");
        assert!(error.contains("regex"), "{error}");
        let error = KeywordMatch::parse(Some(&json!(1))).unwrap_err();
        assert!(error.contains("match 必须是字符串"), "{error}");
    }

    #[test]
    fn exact_contains_prefix_suffix_are_case_sensitive_when_asked() {
        assert!(
            KeywordMatch::Exact.matches("  ping  ", "ping", true),
            "exact 去首尾空白"
        );
        assert!(!KeywordMatch::Exact.matches("ping pong", "ping", true));
        assert!(KeywordMatch::Contains.matches("请 ping 我", "ping", true));
        assert!(!KeywordMatch::Contains.matches("请 PING 我", "ping", true));
        assert!(KeywordMatch::Prefix.matches("ping pong", "ping", true));
        assert!(!KeywordMatch::Prefix.matches(" pong ping", "ping", true));
        assert!(KeywordMatch::Suffix.matches("pong ping", "ping", true));
        assert!(!KeywordMatch::Suffix.matches("ping pong", "ping", true));
    }

    #[test]
    fn case_insensitive_folds_unicode_latin_cyrillic_and_keeps_chinese() {
        // 拉丁字母：两边都变才能命中。
        assert!(KeywordMatch::Contains.matches("Hello World", "hello", false));
        assert!(!KeywordMatch::Contains.matches("Hello World", "hello", true));
        assert!(KeywordMatch::Exact.matches("  HELLO ", "hello", false));
        // 西里尔字母：`to_lowercase` 一样折叠。
        assert!(KeywordMatch::Contains.matches("Привет, мир", "привет", false));
        assert!(!KeywordMatch::Contains.matches("Привет, мир", "привет", true));
        // 中文没有大小写，两种规则都必须命中。
        assert!(KeywordMatch::Contains.matches("请帮助我", "帮助", false));
        assert!(KeywordMatch::Contains.matches("请帮助我", "帮助", true));
        assert!(KeywordMatch::Exact.matches("帮助", "帮助", true));
    }

    #[test]
    fn glob_supports_star_and_question() {
        // `*` 可以是空串，也可以吃掉一串字符。
        assert!(KeywordMatch::Glob.matches("ac", "a*c", true));
        assert!(KeywordMatch::Glob.matches("abbbc", "a*c", true));
        assert!(KeywordMatch::Glob.matches("", "*", true));
        assert!(KeywordMatch::Glob.matches("任意文本", "*", true));
        assert!(KeywordMatch::Glob.matches("请帮助我一下", "*帮助*", true));
        assert!(!KeywordMatch::Glob.matches("请勿打扰", "*帮助*", true));
        // `?` 恰好一个字符。
        assert!(KeywordMatch::Glob.matches("hello", "?ello", true));
        assert!(
            !KeywordMatch::Glob.matches("ello", "?ello", true),
            "? 不能匹配空"
        );
        assert!(
            !KeywordMatch::Glob.matches("heello", "?ello", true),
            "? 不能匹配两个"
        );
        // 中文字符级：`?` 匹配一个汉字，不会劈开 UTF-8。
        assert!(KeywordMatch::Glob.matches("帮好助", "帮?助", true));
        assert!(!KeywordMatch::Glob.matches("帮助", "帮?助", true));
        // 多个 `*` 与后缀。
        assert!(KeywordMatch::Glob.matches("文件报告2024.txt", "*报告*.txt", true));
        assert!(!KeywordMatch::Glob.matches("文件报告2024.txt", "*报告*.md", true));
    }

    #[test]
    fn an_empty_keyword_never_matches() {
        for matcher in [
            KeywordMatch::Exact,
            KeywordMatch::Contains,
            KeywordMatch::Prefix,
            KeywordMatch::Suffix,
            KeywordMatch::Glob,
        ] {
            assert!(!matcher.matches("任何文本", "", true), "{matcher:?}");
            assert!(!matcher.matches("任何文本", "", false), "{matcher:?}");
        }
    }

    // ---- 登记 ----

    #[test]
    fn register_defaults_to_user_private_group_and_no_priority() {
        let registry = KeywordRegistry::default();
        let entry = register(&registry, 1, json!({"keyword": "  Ping  "}));
        assert_eq!(entry.id, "exact:ping", "不区分大小写时 id 折成小写");
        assert_eq!(entry.keyword, "Ping", "保留用户写的大小写");
        assert_eq!(entry.matcher, KeywordMatch::Exact);
        assert!(!entry.case_sensitive);
        assert_eq!(entry.description, "");
        assert_eq!(entry.role, CommandRole::User);
        assert_eq!(
            entry.scopes,
            vec![CommandScope::Private, CommandScope::Group]
        );
        assert!(!entry.hidden);
        assert_eq!(entry.priority, 0);
        assert_eq!(entry.owner, 1);
        assert_eq!(entry.scope, 0);
        assert_eq!(entry.plugin.as_deref(), Some("p1"));
    }

    #[test]
    fn privileged_keywords_default_to_private_only() {
        let registry = KeywordRegistry::default();
        let owner = register(&registry, 1, json!({"keyword": "配置", "role": "owner"}));
        assert_eq!(owner.scopes, vec![CommandScope::Private]);
        let admin = register(&registry, 1, json!({"keyword": "重载", "role": "admin"}));
        assert_eq!(admin.scopes, vec![CommandScope::Private]);
    }

    #[test]
    fn case_sensitivity_is_part_of_the_identity() {
        let registry = KeywordRegistry::default();
        let insensitive = register(&registry, 1, json!({"keyword": "Hello"}));
        let sensitive = register(
            &registry,
            1,
            json!({"keyword": "Hello", "case_sensitive": true}),
        );
        assert_eq!(insensitive.id, "exact:hello");
        assert_eq!(sensitive.id, "exact:Hello");
        assert_eq!(registry.list().len(), 2, "两条身份不同，可以并存");
        assert!(sensitive.case_sensitive);
    }

    #[test]
    fn another_owner_cannot_overwrite_a_keyword() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let error = registry
            .register(2, 0, Some("p2".to_owned()), &json!({"keyword": "PING"}))
            .unwrap_err();
        assert!(error.contains("已由 p1 注册"), "{error}");
    }

    #[test]
    fn the_same_owner_can_update_a_keyword() {
        let registry = KeywordRegistry::default();
        register(
            &registry,
            1,
            json!({"keyword": "ping", "description": "旧"}),
        );
        let entry = register(
            &registry,
            1,
            json!({"keyword": "ping", "description": "新", "priority": 7}),
        );
        assert_eq!(entry.description, "新");
        assert_eq!(entry.priority, 7);
        assert_eq!(registry.list().len(), 1, "更新不是新增");
    }

    #[test]
    fn register_rejects_bad_metadata_with_a_reason() {
        let registry = KeywordRegistry::default();
        for input in [
            json!({}),
            json!({"keyword": ""}),
            json!({"keyword": "   "}),
            json!({"keyword": 1}),
            json!({"keyword": "ok", "match": "regex"}),
            json!({"keyword": "ok", "case_sensitive": "yes"}),
            json!({"keyword": "ok", "role": "root"}),
            json!({"keyword": "ok", "scopes": []}),
            json!({"keyword": "ok", "scopes": ["private", "space"]}),
            json!({"keyword": "ok", "hidden": "yes"}),
            json!({"keyword": "ok", "priority": "high"}),
            json!({"keyword": "ok", "priority": 3.5}),
            json!({"keyword": "ok", "priority": i64::MAX}),
            json!("不是对象"),
        ] {
            let error = registry
                .register(1, 0, Some("p".to_owned()), &input)
                .unwrap_err();
            assert!(!error.is_empty(), "{input} 应该被拒绝");
        }
    }

    // ---- 注销 / 回滚 ----

    #[test]
    fn unregister_accepts_id_or_keyword() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let removed = registry
            .unregister(1, &json!({"id": "exact:ping"}))
            .unwrap();
        assert_eq!(removed.keyword, "ping");

        register(
            &registry,
            1,
            json!({"keyword": "帮助", "match": "contains"}),
        );
        let removed = registry
            .unregister(1, &json!({"keyword": "帮助", "match": "contains"}))
            .unwrap();
        assert_eq!(removed.id, "contains:帮助");
        assert!(registry.list().is_empty());
    }

    #[test]
    fn unregister_checks_ownership_and_the_host_can_remove_anything() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));

        let error = registry
            .unregister(2, &json!({"keyword": "ping"}))
            .unwrap_err();
        assert!(error.contains("不能注销"), "{error}");
        assert!(error.contains("p1"), "错误里要带上已注册的插件名：{error}");
        assert_eq!(registry.list().len(), 1, "没注销掉");

        // owner == 0 是宿主自己，可以注销任意一条。
        let removed = registry
            .unregister(0, &json!({"id": "exact:ping"}))
            .unwrap();
        assert_eq!(removed.owner, 1);
        assert!(registry.list().is_empty());
    }

    #[test]
    fn unregister_reports_an_unknown_keyword() {
        let registry = KeywordRegistry::default();
        let error = registry
            .unregister(1, &json!({"keyword": "没登记过"}))
            .unwrap_err();
        assert!(error.contains("没有登记"), "{error}");
        let error = registry.unregister(1, &json!({})).unwrap_err();
        assert!(!error.is_empty(), "既没 id 也没 keyword 要报错");
    }

    #[test]
    fn rollback_by_owner_and_scope() {
        let registry = KeywordRegistry::default();
        registry
            .register(1, 0, Some("a".to_owned()), &json!({"keyword": "一"}))
            .unwrap();
        registry
            .register(2, 7, Some("b".to_owned()), &json!({"keyword": "二"}))
            .unwrap();
        registry.remove_scope(7);
        assert!(
            registry.list().iter().all(|entry| entry.id != "exact:二"),
            "owner 回滚后不该留下"
        );
        registry.remove_owner(1);
        assert!(
            registry.list().iter().all(|entry| entry.id != "exact:一"),
            "作用域回滚后不该留下"
        );
        assert!(registry.list().is_empty());
        // 0 什么也不摘：宿主自己的条目只能被显式注销。
        registry
            .register(0, 0, None, &json!({"keyword": "宿主的"}))
            .unwrap();
        registry.remove_owner(0);
        registry.remove_scope(0);
        assert_eq!(registry.list().len(), 1);
    }

    // ---- 排序 / JSON ----

    #[test]
    fn list_and_matches_sort_by_priority_then_id() {
        let registry = KeywordRegistry::default();
        for (keyword, priority) in [("苹果", 0), ("香蕉", 5), ("橙子", 5), ("西瓜", 9)] {
            registry
                .register(
                    1,
                    0,
                    Some("p".to_owned()),
                    &json!({"keyword": keyword, "match": "contains", "priority": priority}),
                )
                .unwrap();
        }
        let listed: Vec<String> = registry.list().into_iter().map(|entry| entry.id).collect();
        assert_eq!(
            listed,
            vec![
                "contains:西瓜",
                "contains:橙子",
                "contains:香蕉",
                "contains:苹果"
            ],
            "priority 大的在前，同分按 id 升序"
        );

        let hits: Vec<String> = registry
            .matches("苹果香蕉橙子西瓜")
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(
            hits,
            vec![
                "contains:西瓜",
                "contains:橙子",
                "contains:香蕉",
                "contains:苹果"
            ]
        );

        assert!(registry.matches("全都不命中").is_empty());
        assert!(registry.matches("").is_empty());
    }

    #[test]
    fn to_json_omits_plugin_when_the_host_owns_the_entry() {
        let registry = KeywordRegistry::default();
        let plugin_entry = register(&registry, 1, json!({"keyword": "ping", "priority": 3}));
        let value = plugin_entry.to_json();
        assert_eq!(value["id"], "exact:ping");
        assert_eq!(value["keyword"], "ping");
        assert_eq!(value["match"], "exact");
        assert_eq!(value["role"], "user");
        assert_eq!(value["scopes"], json!(["private", "group"]));
        assert_eq!(value["priority"], 3);
        assert_eq!(value["plugin"], "p1");

        let host = registry
            .register(0, 0, None, &json!({"keyword": "宿主"}))
            .unwrap();
        let value = host.to_json();
        assert!(
            value.get("plugin").is_none(),
            "宿主自己的条目不许写 plugin：{value}"
        );
    }

    #[test]
    fn event_payload_keeps_the_update_and_adds_the_keyword() {
        let registry = KeywordRegistry::default();
        let entry = register(&registry, 1, json!({"keyword": "ping"}));
        let update = update(9, "ping", false, 9);
        let payload = event_payload(&update, &entry);
        assert_eq!(payload["@type"], "updateNewMessage", "原始更新原样保留");
        assert_eq!(payload["message"]["content"]["text"]["text"], "ping");
        assert_eq!(payload["keyword"]["id"], "exact:ping");
    }

    // ---- 闸门 ----

    #[test]
    fn bot_accepts_inbound_matches_and_drops_its_own_outgoing_messages() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();
        let policy = command_policy(&[]);

        let hits = run(
            &update(9, "ping", false, 9),
            &policy,
            AccountKind::Bot,
            Some(1),
            &registry,
            &cache,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, "exact:ping");
        assert_eq!(hits[0].meta.kind, TriggerKind::Keyword);
        assert_eq!(hits[0].meta.chat_id, 9);
        assert_eq!(hits[0].meta.message_id, 1);
        assert!(!hits[0].meta.self_triggered);
        assert_eq!(hits[0].meta.ephemeral_message_id, None);
        assert_eq!(hits[0].meta.receiver_user_id, Some(9));

        // bot 自己的出站消息不触发。
        assert!(
            run(
                &update(9, "ping", true, 1),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .is_empty()
        );
    }

    /// 机器人发的消息不参与匹配（否则两个 bot 会互相触发到天荒地老）；
    /// 缓存里查不到发送者时按「不知道」放行。
    #[test]
    fn bot_senders_never_trigger_keywords() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({ "keyword": "ping" }));
        let cache = Cache::default();
        cache.put(
            CacheKind::User,
            5,
            None,
            json!({
                "@type": "user",
                "id": 5,
                "type": {"@type": "userTypeBot", "can_be_edited": false, "is_inline": false}
            }),
        );
        let policy = command_policy(&[]);
        let whitelisted = command_policy(&[5]);

        // 缓存里的 bot 不触发——它在白名单里也一样（白名单不能把循环放回来）。
        for policy in [&policy, &whitelisted] {
            assert!(
                run(
                    &update(9, "ping", false, 5),
                    policy,
                    AccountKind::Bot,
                    Some(1),
                    &registry,
                    &cache,
                )
                .is_empty(),
                "机器人发的消息不该触发关键词"
            );
        }

        // 普通用户照旧命中。
        cache.put(
            CacheKind::User,
            6,
            None,
            json!({"@type": "user", "id": 6, "type": {"@type": "userTypeRegular"}}),
        );
        assert_eq!(
            run(
                &update(9, "ping", false, 6),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1
        );

        // 缓存里没有这个用户：不知道 ≠ bot，照常放行。
        assert_eq!(
            run(
                &update(9, "ping", false, 7),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1
        );
    }

    #[test]
    fn bot_whitelist_filters_keywords() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();
        let whitelisted = command_policy(&[5]);

        assert!(
            run(
                &update(9, "ping", false, 9),
                &whitelisted,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .is_empty(),
            "白名单非空时陌生人不能触发"
        );
        assert_eq!(
            run(
                &update(5, "ping", false, 5),
                &whitelisted,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1
        );
    }

    #[test]
    fn user_account_self_triggered_messages_pass() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();

        let hits = run(
            &update(1, "ping", true, 1),
            &command_policy(&[]),
            AccountKind::User,
            Some(1),
            &registry,
            &cache,
        );
        assert_eq!(hits.len(), 1);
        assert!(hits[0].meta.self_triggered, "user 自己发的要就地编辑");

        // is_outgoing 缺失时按 sender == 自己 判。
        let mut payload = update(1, "ping", false, 1);
        payload["message"]
            .as_object_mut()
            .unwrap()
            .remove("is_outgoing");
        let hits = run(
            &payload,
            &command_policy(&[]),
            AccountKind::User,
            Some(1),
            &registry,
            &cache,
        );
        assert_eq!(hits.len(), 1);
        assert!(hits[0].meta.self_triggered);
    }

    #[test]
    fn user_account_whitelist_mode_blocks_other_people() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();

        assert!(
            run(
                &update(1, "ping", false, 9),
                &command_policy(&[]),
                AccountKind::User,
                Some(1),
                &registry,
                &cache,
            )
            .is_empty(),
            "默认白名单模式：别人不能触发"
        );
        assert_eq!(
            run(
                &update(1, "ping", false, 9),
                &command_policy(&[9]),
                AccountKind::User,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1,
            "白名单里的用户可以触发"
        );

        let mut open = command_policy(&[]);
        open.whitelist_only = false;
        assert_eq!(
            run(
                &update(1, "ping", false, 9),
                &open,
                AccountKind::User,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1,
            "whitelist_only = false 时任何人都能触发"
        );
    }

    #[test]
    fn user_account_owners_and_admins_bypass_the_whitelist() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();
        let mut policy = command_policy(&[]);
        policy.owners.insert(42);
        assert_eq!(
            run(
                &update(1, "ping", false, 42),
                &policy,
                AccountKind::User,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1,
            "主人不受白名单影响"
        );
    }

    #[test]
    fn a_host_reply_fingerprint_stops_the_loop() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();
        let payload = update(1, "ping", true, 1);

        let mut seen = None;
        let hits = run_with(
            &payload,
            &command_policy(&[]),
            AccountKind::User,
            Some(1),
            &registry,
            &cache,
            &mut |chat, text| {
                seen = Some((chat, text.to_owned()));
                true
            },
        );
        assert!(hits.is_empty(), "宿主自己的回复不许再触发");
        assert_eq!(seen, Some((1, "ping".to_owned())));

        // 不是自己发的消息，指纹根本不查（闭包不该被调用）。
        let mut called = false;
        let hits = run_with(
            &update(2, "ping", false, 9),
            &command_policy(&[9]),
            AccountKind::User,
            Some(1),
            &registry,
            &cache,
            &mut |_, _| {
                called = true;
                true
            },
        );
        assert_eq!(hits.len(), 1);
        assert!(!called);
    }

    #[test]
    fn gate_ignores_non_text_and_unrelated_updates() {
        let registry = KeywordRegistry::default();
        register(&registry, 1, json!({"keyword": "ping"}));
        let cache = Cache::default();
        let policy = command_policy(&[]);

        // 非 messageText（图片说明等）不触发。
        let mut photo = update(9, "ping", false, 9);
        photo["message"]["content"] = json!({
            "@type": "messagePhoto",
            "caption": {"@type": "formattedText", "text": "ping"},
            "photo": {"@type": "photo", "sizes": []}
        });
        assert!(
            run(
                &photo,
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache
            )
            .is_empty()
        );

        // 不是 updateNewMessage。
        let other = json!({"@type": "updateMessageContent", "chat_id": 9, "message_id": 1});
        assert!(
            run(
                &other,
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache
            )
            .is_empty()
        );

        // 缺 chat_id / id。
        let mut broken = update(9, "ping", false, 9);
        broken["message"].as_object_mut().unwrap().remove("id");
        assert!(
            run(
                &broken,
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache
            )
            .is_empty()
        );

        // 没命中。
        assert!(
            run(
                &update(9, "pong", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache
            )
            .is_empty()
        );
    }

    #[test]
    fn gate_reports_every_hit_in_priority_order() {
        let registry = KeywordRegistry::default();
        register(
            &registry,
            1,
            json!({"keyword": "帮助", "match": "contains", "priority": 0}),
        );
        register(
            &registry,
            1,
            json!({"keyword": "*帮助*", "match": "glob", "priority": 5}),
        );
        let cache = Cache::default();
        let hits = run(
            &update(9, "请帮助我", false, 9),
            &command_policy(&[]),
            AccountKind::Bot,
            Some(1),
            &registry,
            &cache,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].entry.id, "glob:*帮助*", "priority 大的在前");
        assert_eq!(hits[1].entry.id, "contains:帮助");
    }

    #[test]
    fn gate_applies_scopes_with_and_without_the_cache() {
        let registry = KeywordRegistry::default();
        register(
            &registry,
            1,
            json!({"keyword": "呐喊", "scopes": ["group"]}),
        );
        let cache = Cache::default();
        let policy = command_policy(&[]);

        // 缓存没有会话类型：负数按「群或频道」粗判放行，正数只认私聊。
        assert_eq!(
            run(
                &update(-100, "呐喊", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache
            )
            .len(),
            1
        );
        assert!(
            run(
                &update(9, "呐喊", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache
            )
            .is_empty(),
            "group-only 关键词不能出现在私聊"
        );

        // 缓存说是群：放行。
        let group = Cache::default();
        group.put(CacheKind::Chat, -100, None, supergroup(-100, false));
        assert_eq!(
            run(
                &update(-100, "呐喊", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &group
            )
            .len(),
            1
        );

        // 缓存说是频道：group-only 必须拦。
        let channel = Cache::default();
        channel.put(CacheKind::Chat, -100, None, supergroup(-100, true));
        assert!(
            run(
                &update(-100, "呐喊", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &channel,
            )
            .is_empty()
        );
    }

    #[test]
    fn gate_applies_roles_and_chat_admin_from_the_cache() {
        let cache = Cache::default();
        let policy = command_policy(&[]);

        // owner 级关键词：非主人不派发。
        let registry = KeywordRegistry::default();
        register(
            &registry,
            1,
            json!({"keyword": "配置", "role": "owner", "scopes": ["group"]}),
        );
        assert!(
            run(
                &update(-100, "配置", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .is_empty()
        );
        let mut with_owner = command_policy(&[]);
        with_owner.owners.insert(9);
        assert_eq!(
            run(
                &update(-100, "配置", false, 9),
                &with_owner,
                AccountKind::Bot,
                Some(1),
                &registry,
                &cache,
            )
            .len(),
            1,
            "主人可以触发"
        );

        // chat_admin 级关键词：缓存有结论就按结论判，没有就放行给处理器。
        let registry = KeywordRegistry::default();
        register(
            &registry,
            1,
            json!({"keyword": "警告", "role": "chat_admin", "scopes": ["group"]}),
        );
        let chat_only = Cache::default();
        chat_only.put(CacheKind::Chat, -100, None, supergroup(-100, false));
        assert_eq!(
            run(
                &update(-100, "警告", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &chat_only,
            )
            .len(),
            1,
            "缓存里没有成员：放行给处理器再判"
        );
        chat_only.put(CacheKind::ChatMember, -100, Some(9), member(9, false));
        assert!(
            run(
                &update(-100, "警告", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &chat_only,
            )
            .is_empty(),
            "缓存说不是管理员：拦下"
        );
        chat_only.put(CacheKind::ChatMember, -100, Some(9), member(9, true));
        assert_eq!(
            run(
                &update(-100, "警告", false, 9),
                &policy,
                AccountKind::Bot,
                Some(1),
                &registry,
                &chat_only,
            )
            .len(),
            1,
            "缓存说是管理员：放行"
        );
    }
}
