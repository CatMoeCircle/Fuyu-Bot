//! 内置插件：`/help` 从**宿主**的命令能力表渲染。
//!
//! 命令表不在这个插件里：插件在 `start()` 里经宿主预置的
//! `fuyubot.host.commands` service 登记，宿主按 owner 管生命周期（卸载即回滚）。
//! `/help` 只做两件事：
//!
//! 1. 问宿主要 `list`（命令名、说明、归属插件、角色、允许的会话）；
//! 2. 按「全局角色 × 会话类型」过滤后按插件分组渲染。
//!
//! 过滤必须在**回复线程**里做：群管理员要问 `getChatMember`，不能在接收循环上等
//! TDLib。`/help` 的回调因此起一个工作线程，先解析权限，再 `reply`。
//!
//! 可见性的两条轴（详见 [`Entry::visible`]）：
//!
//! - **角色是层级**：`owner` ⊃ `admin` ⊃ `user`。主人看得见管理员和普通命令，
//!   管理员看不见主人才能用的命令。
//! - **`chat_admin` 是会话角色**：只认本会话的 Telegram 管理员，跟全局角色分开；
//!   频道里发帖的本来就是频道身份，所以频道按「频道管理员」处理。
//!
//! **私聊是主人的管理视图**：全局主人在私聊里看得见全部未隐藏的 `user` /
//! `admin` / `owner` 命令，不受 `scopes` 限制（`chat_admin` 除外——私聊里没有
//! 会话管理员）。群 / 频道对所有人（含主人）都严格按 `scopes` 过滤。
//!
//! # 群里的 `/help` 会自己消失
//!
//! 群里的帮助是一次性的：命令回复出去之后，**一分钟后**把这条回复和触发它的
//! 那条命令一起删掉（`deleteMessages(revoke = true)`），别让命令刷屏。
//!
//! - 只对**群 / 超级群**生效；私聊不删（那是主人翻着看的说明书），频道也不删
//!   （频道帖子里删命令等于删一条历史）。
//! - 秒数在 `[plugin.fuyubot.help]` 的 `auto_delete_seconds` 里改，`0` = 关掉。
//! - user 账户自己触发时回复是**编辑**原命令消息，两者是同一条，只删一次。
//! - ephemeral 消息删不掉，那种命令整体跳过。
//! - 等这一分钟的工作线程可被 `stop()` 立刻叫醒——插件卸载不会卡在这儿一分钟。

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fuyubot_abi::{HostApi, LogLevel, Plugin, define_plugin};
use fuyubot_simplify::{
    Command, CommandSubscription, SendMessageParams, Simplify, Text, on_command,
};
use serde_json::{Value, json};

/// 宿主命令能力表 service。
const HOST_COMMANDS: &str = "fuyubot.host.commands";

/// TDLib 往返的超时（`getChat` / `getChatMember`）。
const LOOKUP_TIMEOUT_MS: u64 = 1_500;

/// 自己的插件名：`get_config` 的段名与「自己那段」的默认都按它来。
const HELP_SECTION: &str = "fuyubot.help";

/// 群里 `/help` 的存活秒数（`[plugin.fuyubot.help]` 的 `auto_delete_seconds`）。
const AUTO_DELETE_KEY: &str = "auto_delete_seconds";

/// 一分钟：群里 `/help` 的默认存活时间。
const DEFAULT_AUTO_DELETE_SECONDS: u64 = 60;

/// 删除请求等 TDLib 应答的上限（删不掉不是致命错，别让它拖住线程）。
const DELETE_TIMEOUT_MS: u64 = 5_000;

/// 「插件正在卸载」的信号：`stop()` 置位并 `notify_all`，等待中的线程立刻醒。
type StopSignal = Arc<(Mutex<bool>, Condvar)>;

/// 会话类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatKind {
    Private,
    Group,
    Channel,
}

/// 命令要求的最低角色（命令表里 `role` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    ChatAdmin,
    Admin,
    Owner,
}

impl Role {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "user" => Some(Self::User),
            "chat_admin" | "chat-admin" | "chatadmin" => Some(Self::ChatAdmin),
            "admin" => Some(Self::Admin),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }

    /// 这个人能不能看到 / 使用要求该角色的命令。
    fn allows(self, global: GlobalRole, chat_admin: bool) -> bool {
        match self {
            Self::User => true,
            Self::ChatAdmin => chat_admin,
            Self::Admin => matches!(global, GlobalRole::Admin | GlobalRole::Owner),
            Self::Owner => global == GlobalRole::Owner,
        }
    }
}

/// 配置算出的全局角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobalRole {
    User,
    Admin,
    Owner,
}

impl GlobalRole {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Self::Owner,
            "admin" => Self::Admin,
            _ => Self::User,
        }
    }
}

/// 命令表里的一条（`/help` 需要的字段）。
#[derive(Debug, Clone)]
struct Entry {
    name: String,
    description: String,
    plugin: Option<String>,
    role: Role,
    scopes: Vec<ChatKind>,
    hidden: bool,
}

impl Entry {
    /// 这一条对「当前的人 × 当前会话」可不可见。
    ///
    /// 两条轴，分开算：
    ///
    /// - **角色是层级**：`owner` ⊃ `admin` ⊃ `user`。主人看得见管理员和普通命令，
    ///   管理员看不见主人的命令。
    /// - **`chat_admin` 是会话角色**：只认本会话的 Telegram 管理员，跟全局角色
    ///   完全分开。私聊里没有会话管理员，所以那里谁都看不到 `chat_admin` 命令
    ///   （全局主人也一样）。
    ///
    /// 会话范围（`scopes`）只在群里 / 频道里挡人。**私聊是主人的管理视图**：
    /// 全局主人在这里看得见全部未隐藏的 `user` / `admin` / `owner` 命令，哪怕它
    /// 只在群里用——不用切到群里就能知道机器人到底有哪些命令。普通用户和全局
    /// 管理员仍按 `scopes` 过滤；群 / 频道对所有人（含主人）都严格按 `scopes`。
    fn visible(&self, global: GlobalRole, chat_admin: bool, kind: ChatKind) -> bool {
        if self.hidden || !self.role.allows(global, chat_admin) {
            return false;
        }
        if kind == ChatKind::Private && global == GlobalRole::Owner {
            return true;
        }
        self.scopes.contains(&kind)
    }
}

struct HelpPlugin {
    host: HostApi,
    subscription: Option<CommandSubscription>,
    /// 还在跑的异步回复（`stop()` 里 join 掉：卸载之后不能再跑库里的代码）。
    /// 群里的 `/help` 还要在这里等一分钟再删消息，所以卸载信号必须能把它们叫醒。
    sending: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// 卸载信号（见 [`StopSignal`]）。
    stop: StopSignal,
}

impl Plugin for HelpPlugin {
    fn init(host: HostApi) -> Result<Self, String> {
        Ok(Self {
            host,
            subscription: None,
            sending: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new((Mutex::new(false), Condvar::new())),
        })
    }

    fn start(&mut self, _config_json: &str) -> Result<(), String> {
        let host = self.host;

        // `/help` 自己也要在表里：它现在是普通命令，不是特例。
        register_help(host);

        let sending = Arc::clone(&self.sending);
        let stop = Arc::clone(&self.stop);
        let subscription = on_command(host, move |command: &Command| {
            if !command.is("help") {
                return;
            }
            let host = host;
            let sending = Arc::clone(&sending);
            let stop = Arc::clone(&stop);
            let command = command.clone();
            // 回调在接收循环上：权限查询可能等 TDLib，必须挪到工作线程。
            let handle = std::thread::spawn(move || {
                // 计时从**触发那一刻**算起，不含渲染 / 等 TDLib 的那点开销。
                let triggered = Instant::now();
                let (params, kind) = render(host, &command);
                match command.reply(host, &params) {
                    // 群里的帮助是一次性的：到点连命令一起删。
                    Ok(reply) => expire(host, &command, kind, &reply, &stop, triggered),
                    Err(error) => host.log(LogLevel::Error, &format!("help 插件回复失败: {error}")),
                }
            });
            if let Ok(mut sending) = sending.lock() {
                // 已经跑完的先摘掉：这个表只在 `stop()` 里 join，留着只会越积越多。
                sending.retain(|handle| !handle.is_finished());
                sending.push(handle);
            }
        });
        let subscription = subscription.ok_or_else(|| "订阅 updateNewMessage 失败".to_owned())?;
        self.subscription = Some(subscription);
        Ok(())
    }

    fn stop(&mut self) {
        self.subscription = None;
        // 先叫醒还在等「一分钟到点」的线程，再 join——否则卸载会干等一分钟。
        let (lock, cvar) = &*self.stop;
        *lock.lock().unwrap_or_else(|error| error.into_inner()) = true;
        cvar.notify_all();
        let mut sending = self
            .sending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for handle in sending.drain(..) {
            let _ = handle.join();
        }
    }

    /// `/plugins` 列表里显示的名字。
    fn display_name() -> &'static str {
        "帮助"
    }

    /// `/plugins` 列表里那一行介绍。
    fn description() -> &'static str {
        "汇总并回复 /help 的命令表"
    }
}

/// 把 `/help` 自己登记进宿主命令表。失败只留一条日志：`/help` 本身仍然能用，
/// 只是它不出现在自己的列表里。
fn register_help(host: HostApi) {
    let input = json!({
        "name": "help",
        "description": "这条帮助",
        "role": "user",
        "scopes": ["private", "group", "channel"],
    });
    match host.call_service(HOST_COMMANDS, "register", &input.to_string()) {
        Ok(_) => {}
        Err(error) => host.log(LogLevel::Warn, &format!("help 插件登记到宿主失败: {error}")),
    }
}

/// 在工作线程里算出回复参数，顺带把**会话类型**带出去（群里的回复到点要删）。
fn render(host: HostApi, command: &Command) -> (SendMessageParams, ChatKind) {
    let global = global_role(host, command.sender_user_id);
    let kind = chat_kind(host, command.chat_id);
    let chat_admin = match kind {
        ChatKind::Private => false,
        // 能在频道里发帖的本来就是频道管理员（TDLib 的发送者是 messageSenderChat）。
        ChatKind::Channel => true,
        ChatKind::Group => command
            .sender_user_id
            .is_some_and(|user_id| is_chat_admin(host, command.chat_id, user_id)),
    };
    let entries = list_entries(host);
    let text = render_help(
        &entries,
        &plugin_display_names(host),
        global,
        kind,
        chat_admin,
    );
    let params = SendMessageParams {
        text: Some(Text::markdown(text)),
        link_preview: Some(false),
        ..SendMessageParams::default()
    };
    (params, kind)
}

/// 群里 `/help` 到点自删：把回复和触发它那条命令一起删掉。
///
/// 只有**群 / 超级群**才删（见模块文档）；删不掉只留一条日志——帮助已经发出去了，
/// 清理失败不该让用户少看一份帮助。
fn expire(
    host: HostApi,
    command: &Command,
    kind: ChatKind,
    reply: &Value,
    stop: &StopSignal,
    triggered: Instant,
) {
    let seconds = parse_seconds(host.get_config(HELP_SECTION, AUTO_DELETE_KEY).as_deref());
    let Some(ids) = cleanup_message_ids(command, kind, reply, seconds) else {
        return;
    };
    let deadline = triggered + Duration::from_secs(seconds);
    if wait_or_stop(stop, deadline) {
        // 插件正在卸载：库马上就没了，不能再去发删除请求。
        return;
    }
    // 一条一条删：混在一起的话，删不动的那条（机器人没有删别人消息的权限）
    // 会把另一条也顶掉，而自己发的回复本来总是删得掉的。
    let simplify = Simplify::new(host);
    for id in ids {
        if let Err(error) = simplify.delete_message(command.chat_id, [id], true, DELETE_TIMEOUT_MS)
        {
            host.log(
                LogLevel::Warn,
                &format!("help 插件没删掉消息 {id}：{error}"),
            );
        }
    }
}

/// 到点要删哪些消息；`None` = 这条 `/help` 不删。
///
/// 先回复、后命令；两者是同一条消息（user 账户编辑原命令）时只留一个。
fn cleanup_message_ids(
    command: &Command,
    kind: ChatKind,
    reply: &Value,
    seconds: u64,
) -> Option<Vec<i64>> {
    if seconds == 0 || kind != ChatKind::Group {
        return None;
    }
    // `id == 0` 是「还没分配」（离线 / 回放合成的消息）；`ephemeral` 消息 API 不提供
    // 删除，两者都别拿去发请求。
    if command.ephemeral_message_id.is_some() || is_ephemeral(reply) {
        return None;
    }
    let mut ids = Vec::new();
    if let Some(id) = reply.get("id").and_then(Value::as_i64).filter(|id| *id > 0) {
        ids.push(id);
    }
    if command.message_id > 0 && !ids.contains(&command.message_id) {
        ids.push(command.message_id);
    }
    (!ids.is_empty()).then_some(ids)
}

/// 这条消息是不是 ephemeral（`ephemeral_message_id > 0`）。
fn is_ephemeral(message: &Value) -> bool {
    message
        .get("ephemeral_message_id")
        .and_then(Value::as_i64)
        .is_some_and(|id| id > 0)
}

/// 读 `auto_delete_seconds`：没配就一分钟，写坏了也退回一分钟（不让一句手抖的配置
/// 把帮助弄成永久的或秒删的）。
///
/// `get_config` 回的是 JSON，所以 `60` 与 `"60"` 都得认。
fn parse_seconds(raw: Option<&str>) -> u64 {
    match raw.map(serde_json::from_str::<Value>) {
        Some(Ok(Value::Number(number))) => number.as_u64().unwrap_or(DEFAULT_AUTO_DELETE_SECONDS),
        Some(Ok(Value::String(text))) => text.trim().parse().unwrap_or(DEFAULT_AUTO_DELETE_SECONDS),
        _ => DEFAULT_AUTO_DELETE_SECONDS,
    }
}

/// 等到 `deadline`，或在这之前被 `stop()` 叫醒。返回 `true` = 该停下来了。
///
/// 用`Condvar` 而不是 `sleep`：插件是动态库，卸载时必须能把线程立刻叫醒并 join，
/// 否则 `stop()` 会干等满一分钟。
fn wait_or_stop(stop: &StopSignal, deadline: Instant) -> bool {
    let (lock, cvar) = &**stop;
    let mut stopped = lock.lock().unwrap_or_else(|error| error.into_inner());
    loop {
        if *stopped {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let (guard, _) = cvar
            .wait_timeout(stopped, deadline - now)
            .unwrap_or_else(|error| error.into_inner());
        stopped = guard;
    }
}

/// 问宿主「这个人的全局角色」：纯内存，不碰 TDLib。
fn global_role(host: HostApi, user_id: Option<i64>) -> GlobalRole {
    let Some(user_id) = user_id else {
        return GlobalRole::User;
    };
    let input = json!({ "user_id": user_id });
    let Ok(raw) = host.call_service(HOST_COMMANDS, "role", &input.to_string()) else {
        return GlobalRole::User;
    };
    let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    value
        .get("global")
        .and_then(Value::as_str)
        .map(GlobalRole::parse)
        .unwrap_or(GlobalRole::User)
}

/// 会话类型：私聊看 id 符号，群 / 频道要问 `getChat`（两者 id 都是负的）。
fn chat_kind(host: HostApi, chat_id: i64) -> ChatKind {
    if chat_id > 0 {
        return ChatKind::Private;
    }
    // 会话类型 / 管理权的短缓存都在宿主（`fuyubot.host.cache`），这里不再存第二份：
    // 否则 help 自己的 60 秒会比宿主的 30 秒 TTL 更旧，权限判断反而更危险。
    Simplify::new(host)
        .chat(chat_id, LOOKUP_TIMEOUT_MS)
        .as_ref()
        .and_then(kind_of_chat)
        .unwrap_or(ChatKind::Group)
}

/// `getChat` 的 `type`：`chatTypePrivate` / `chatTypeBasicGroup` /
/// `chatTypeSupergroup`（再看 `is_channel`）。
fn kind_of_chat(chat: &Value) -> Option<ChatKind> {
    match chat.pointer("/type/@type")?.as_str()? {
        "chatTypePrivate" => Some(ChatKind::Private),
        "chatTypeBasicGroup" => Some(ChatKind::Group),
        "chatTypeSupergroup" => {
            let is_channel = chat
                .pointer("/type/is_channel")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(if is_channel {
                ChatKind::Channel
            } else {
                ChatKind::Group
            })
        }
        _ => None,
    }
}

/// 群管理权。查不到一律 `false`：不确定时说「没有」比说「有」安全。
///
/// `Simplify::chat_member` 走宿主缓存，`chat_member` 条目带 30 秒 TTL，
/// 所以这里不需要再套一层 help 自己的缓存。
fn is_chat_admin(host: HostApi, chat_id: i64, user_id: i64) -> bool {
    Simplify::new(host).is_chat_admin(chat_id, user_id, None, LOOKUP_TIMEOUT_MS)
}

/// 从宿主读整张命令表。读不到 / 形状不对就空表——`/help` 会回一句「没有可用命令」，
/// 而不是把插件搞崩。
fn list_entries(host: HostApi) -> Vec<Entry> {
    let Ok(raw) = host.call_service(HOST_COMMANDS, "list", "{}") else {
        return Vec::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<Value>>(&raw) else {
        return Vec::new();
    };
    items.iter().filter_map(entry_of).collect()
}

fn entry_of(value: &Value) -> Option<Entry> {
    let name = value.get("name")?.as_str()?.to_owned();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let plugin = value
        .get("plugin")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let role = Role::parse(value.get("role").and_then(Value::as_str).unwrap_or("user"))?;
    let scopes = value
        .get("scopes")?
        .as_array()?
        .iter()
        .filter_map(|scope| scope.as_str())
        .filter_map(parse_scope)
        .collect::<Vec<_>>();
    if scopes.is_empty() {
        return None;
    }
    let hidden = value
        .get("hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(Entry {
        name,
        description,
        plugin,
        role,
        scopes,
        hidden,
    })
}

fn parse_scope(raw: &str) -> Option<ChatKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "private" | "pm" | "dm" => Some(ChatKind::Private),
        "group" | "supergroup" => Some(ChatKind::Group),
        "channel" => Some(ChatKind::Channel),
        _ => None,
    }
}

/// 问宿主「插件名 → 展示名」。读不到（老宿主 / 没装插件目录）就空表，渲染退回短名。
///
/// 只读宿主报告，**不 dlopen**：名字只是用来排版，不值得为它加载任何东西。
fn plugin_display_names(host: HostApi) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let Ok(report) = serde_json::from_str::<Value>(&host.list_plugins()) else {
        return names;
    };
    let Some(plugins) = report.get("plugins").and_then(Value::as_array) else {
        return names;
    };
    for plugin in plugins {
        let Some(name) = plugin.get("name").and_then(Value::as_str) else {
            continue;
        };
        let display = plugin
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !display.is_empty() {
            names.insert(name.to_owned(), display.to_owned());
        }
    }
    names
}

/// 过滤 + 按插件分组渲染。组按插件名排序（稳定输出），「其它」永远在最后。
fn render_help(
    entries: &[Entry],
    display_names: &BTreeMap<String, String>,
    global: GlobalRole,
    kind: ChatKind,
    chat_admin: bool,
) -> String {
    let mut groups: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
    let mut unknown = Vec::new();
    for entry in entries {
        if !entry.visible(global, chat_admin, kind) {
            continue;
        }
        match entry.plugin.as_deref() {
            Some(plugin) => groups.entry(plugin).or_default().push(entry),
            None => unknown.push(entry),
        }
    }

    if groups.is_empty() && unknown.is_empty() {
        return "*可用命令*\n\n当前会话没有可用的命令。".to_owned();
    }

    let mut text = String::from("*可用命令*\n");
    for (plugin, commands) in groups {
        text.push('\n');
        text.push_str(&format!("*{}*\n", group_title(plugin, display_names)));
        for command in commands {
            push_command(&mut text, command);
        }
    }
    if !unknown.is_empty() {
        text.push_str("\n*其它*\n");
        for command in unknown {
            push_command(&mut text, command);
        }
    }
    text
}

/// 一行的格式：`/name — 说明`；没有说明就只写 `/name`（不留悬空的破折号）。
fn push_command(text: &mut String, command: &Entry) {
    if command.description.is_empty() {
        text.push_str(&format!("/{}\n", command.name));
    } else {
        text.push_str(&format!("/{} — {}\n", command.name, command.description));
    }
}

/// 组标题：展示名 + 短名（`启动问候（start）`）；没有展示名就只写短名。
///
/// 展示名与短名相同时不重复写两遍。
fn group_title(plugin: &str, display_names: &BTreeMap<String, String>) -> String {
    let short = plugin.rsplit('.').next().unwrap_or(plugin);
    match display_names.get(plugin) {
        Some(display) if display.as_str() != short => format!("{display}（{short}）"),
        _ => short.to_owned(),
    }
}

define_plugin!(HelpPlugin, "fuyubot.help");

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, role: Role, scopes: &[ChatKind], plugin: Option<&str>) -> Entry {
        Entry {
            name: name.to_owned(),
            description: "说明".to_owned(),
            plugin: plugin.map(str::to_owned),
            role,
            scopes: scopes.to_vec(),
            hidden: false,
        }
    }

    #[test]
    fn owner_sees_owner_commands_but_a_user_does_not() {
        let entries = vec![
            entry("start", Role::User, &[ChatKind::Private], None),
            entry("config", Role::Owner, &[ChatKind::Private], None),
        ];
        let names = BTreeMap::new();
        let as_user = render_help(&entries, &names, GlobalRole::User, ChatKind::Private, false);
        assert!(as_user.contains("/start"), "{as_user}");
        assert!(!as_user.contains("/config"), "{as_user}");

        let as_owner = render_help(
            &entries,
            &names,
            GlobalRole::Owner,
            ChatKind::Private,
            false,
        );
        assert!(as_owner.contains("/config"), "{as_owner}");
    }

    /// 私聊是主人的管理视图：角色是层级，`scopes` 不再挡命令。
    ///
    /// 主人的可见集合 = 普通命令 ∪ 管理员命令 ∪ 主人命令，哪怕某条命令只在群里 /
    /// 频道里用。`chat_admin` 是**会话角色**，私聊里没有会话管理员，所以照样不显示。
    #[test]
    fn owner_in_private_sees_every_role_regardless_of_scope() {
        let entries = vec![
            entry(
                "start",
                Role::User,
                &[ChatKind::Private, ChatKind::Group],
                Some("fuyubot.start"),
            ),
            entry(
                "post",
                Role::User,
                &[ChatKind::Channel],
                Some("fuyubot.post"),
            ),
            entry(
                "reload",
                Role::Admin,
                &[ChatKind::Group],
                Some("fuyubot.manage"),
            ),
            entry(
                "ban",
                Role::ChatAdmin,
                &[ChatKind::Group],
                Some("fuyubot.mod"),
            ),
            entry(
                "config",
                Role::Owner,
                &[ChatKind::Private],
                Some("fuyubot.manage"),
            ),
        ];
        let text = render_help(
            &entries,
            &BTreeMap::new(),
            GlobalRole::Owner,
            ChatKind::Private,
            false,
        );
        for name in ["/start", "/post", "/reload", "/config"] {
            assert!(text.contains(name), "主人私聊应看到 {name}：\n{text}");
        }
        assert!(
            !text.contains("/ban"),
            "chat_admin 是会话角色，私聊里谁都不是：\n{text}"
        );
    }

    /// 管理员看不见主人才能用的命令（私聊也一样），但看得见普通 + 管理员命令。
    #[test]
    fn admin_never_sees_owner_commands() {
        let entries = vec![
            entry("start", Role::User, &[ChatKind::Private], None),
            entry("reload", Role::Admin, &[ChatKind::Private], None),
            entry("config", Role::Owner, &[ChatKind::Private], None),
        ];
        let text = render_help(
            &entries,
            &BTreeMap::new(),
            GlobalRole::Admin,
            ChatKind::Private,
            false,
        );
        assert!(text.contains("/start"), "{text}");
        assert!(text.contains("/reload"), "{text}");
        assert!(!text.contains("/config"), "{text}");
    }

    /// 群里对主人也严格按 `scopes`：仅私聊的管理员命令不会漏进群。
    #[test]
    fn owner_in_group_still_follows_scopes() {
        let entries = vec![
            entry("config", Role::Owner, &[ChatKind::Private], None),
            entry("ban", Role::Admin, &[ChatKind::Private], None),
            entry(
                "start",
                Role::User,
                &[ChatKind::Private, ChatKind::Group],
                None,
            ),
        ];
        let text = render_help(
            &entries,
            &BTreeMap::new(),
            GlobalRole::Owner,
            ChatKind::Group,
            false,
        );
        assert!(text.contains("/start"), "{text}");
        assert!(!text.contains("/config"), "{text}");
        assert!(!text.contains("/ban"), "{text}");
    }

    /// 群管理员只在本群看到 `chat_admin` 命令；全局管理员不会因此多看见它们。
    #[test]
    fn chat_admin_commands_are_scoped_to_the_group() {
        let entries = vec![entry(
            "ban",
            Role::ChatAdmin,
            &[ChatKind::Group],
            Some("fuyubot.mod"),
        )];
        let names = BTreeMap::from([("fuyubot.mod".to_owned(), "管理".to_owned())]);
        let as_member = render_help(&entries, &names, GlobalRole::User, ChatKind::Group, false);
        assert!(!as_member.contains("/ban"), "{as_member}");
        let as_admin = render_help(&entries, &names, GlobalRole::User, ChatKind::Group, true);
        assert!(as_admin.contains("/ban"), "{as_admin}");
        let as_owner_private = render_help(
            &entries,
            &names,
            GlobalRole::Owner,
            ChatKind::Private,
            false,
        );
        assert!(!as_owner_private.contains("/ban"), "{as_owner_private}");
    }

    #[test]
    fn channel_only_commands_stay_in_channels() {
        let entries = vec![entry("post", Role::User, &[ChatKind::Channel], None)];
        let names = BTreeMap::new();
        let channel = render_help(&entries, &names, GlobalRole::User, ChatKind::Channel, true);
        assert!(channel.contains("/post"), "{channel}");
        let group = render_help(&entries, &names, GlobalRole::User, ChatKind::Group, false);
        assert!(!group.contains("/post"), "{group}");
    }

    #[test]
    fn hidden_commands_are_not_rendered() {
        let mut hidden = entry("secret", Role::User, &[ChatKind::Private], None);
        hidden.hidden = true;
        let text = render_help(
            &[hidden],
            &BTreeMap::new(),
            GlobalRole::Owner,
            ChatKind::Private,
            false,
        );
        assert!(!text.contains("/secret"), "{text}");
        assert!(text.contains("没有可用"), "{text}");
    }

    /// 群里的 `/help` 到点要删**两条**：回复 + 触发它那条命令。
    #[test]
    fn a_group_help_deletes_the_reply_and_the_command() {
        let command = command(7, 42);
        let reply = json!({ "@type": "message", "id": 99 });
        assert_eq!(
            cleanup_message_ids(&command, ChatKind::Group, &reply, 60),
            Some(vec![99, 42])
        );
    }

    /// 私聊不删：那里是主人翻着看的说明书，一分钟就没了等于没帮助。
    /// 频道也不删——频道里删命令等于删一条历史。
    #[test]
    fn private_and_channel_help_is_kept() {
        let command = command(7, 42);
        let reply = json!({ "id": 99 });
        for kind in [ChatKind::Private, ChatKind::Channel] {
            assert_eq!(cleanup_message_ids(&command, kind, &reply, 60), None);
        }
    }

    /// `0` = 关掉自删；没配时 `parse_seconds` 给一分钟，写坏了也退回一分钟。
    #[test]
    fn zero_and_broken_settings_disable_or_default_the_delay() {
        let command = command(7, 42);
        let reply = json!({ "id": 99 });
        assert_eq!(
            cleanup_message_ids(&command, ChatKind::Group, &reply, 0),
            None
        );

        assert_eq!(parse_seconds(None), DEFAULT_AUTO_DELETE_SECONDS);
        assert_eq!(parse_seconds(Some("30")), 30);
        assert_eq!(parse_seconds(Some("\"120\"")), 120);
        assert_eq!(parse_seconds(Some("\"abc\"")), DEFAULT_AUTO_DELETE_SECONDS);
        assert_eq!(parse_seconds(Some("")), DEFAULT_AUTO_DELETE_SECONDS);
    }

    /// user 账户触发时回复是**编辑**原命令，两者是同一条消息：只删一次。
    #[test]
    fn an_edited_command_is_only_deleted_once() {
        let command = command(7, 42);
        let reply = json!({ "@type": "message", "id": 42 });
        assert_eq!(
            cleanup_message_ids(&command, ChatKind::Group, &reply, 60),
            Some(vec![42])
        );
    }

    /// 没有消息 id 的（离线 / 回放合成的 `id = 0`）不能拿去发删除请求；
    /// ephemeral 消息也删不掉，那种命令整体跳过。
    #[test]
    fn messages_without_a_real_id_are_skipped() {
        let command = command(7, 42);
        assert_eq!(
            cleanup_message_ids(&command, ChatKind::Group, &json!({ "id": 0 }), 60),
            Some(vec![42])
        );
        assert_eq!(
            cleanup_message_ids(&command, ChatKind::Group, &Value::Null, 60),
            Some(vec![42])
        );

        let mut ephemeral = command.clone();
        ephemeral.ephemeral_message_id = Some(5);
        assert_eq!(
            cleanup_message_ids(&ephemeral, ChatKind::Group, &json!({ "id": 99 }), 60),
            None
        );
        assert_eq!(
            cleanup_message_ids(
                &command,
                ChatKind::Group,
                &json!({ "id": 99, "ephemeral_message_id": 5 }),
                60
            ),
            None
        );
    }

    fn command(chat_id: i64, message_id: i64) -> Command {
        Command {
            chat_id,
            message_id,
            ephemeral_message_id: None,
            sender_user_id: Some(1),
            name: "help".to_owned(),
            args: String::new(),
            addressed_to: None,
            text: "/help".to_owned(),
        }
    }

    #[test]
    fn parsing_a_host_entry_keeps_role_and_scopes() {
        let value = json!({
            "name": "ban",
            "description": "禁言",
            "plugin": "fuyubot.mod",
            "role": "chat_admin",
            "scopes": ["group"],
            "hidden": false
        });
        let entry = entry_of(&value).expect("合法条目");
        assert_eq!(entry.role, Role::ChatAdmin);
        assert_eq!(entry.scopes, vec![ChatKind::Group]);
        assert_eq!(entry.plugin.as_deref(), Some("fuyubot.mod"));
    }
}
