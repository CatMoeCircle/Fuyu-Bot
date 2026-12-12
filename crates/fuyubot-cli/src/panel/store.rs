//! TUI 插件商店：索引 / 搜索 / 详情 / 下载 / 校验 / 解压 / 安装 / 卸载。
//!
//! 边界（见[文档站](https://catmoecircle.github.io/FuyuBot-docs/docs/plugin/bundle/) §7 与约束 61）：索引、下载、zip 解压**只在这里**，
//! `fuyubot-loader` 与运行时永远不联网、不碰压缩包；安装落盘之后的目录布局仍由 bundle
//! 契约（`plugins/<id>/` 与 `plugins/scripts/<id>/`）说了算。
//!
//! 三件事保证面板不会被网络卡住：
//!
//! 1. 拉索引、下载 + 校验 + 解压各跑在**独立线程**里，结果经 `std::sync::mpsc` 回投
//!    （不用 tokio：面板是同步事件循环）；
//! 2. [`Store::tick`] 每帧只做轻活：排空通道、重扫已安装目录、推进版本明细队列；
//! 3. [`Store::render`] 只读状态，错误原文折行显示在底部状态区，PgUp/PgDn 可滚动。
//!
//! 状态机：索引 `Idle → Loading → Ready（或 Error 保留旧索引）`；安装
//! `Idle → Working（下载 % / 校验 / 解压）→ Done | Error`。同一时刻只允许一个安装任务
//! （`busy` 闸门），失败也不留半个包（`.staging/<id>/` 一定被清掉）。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use fuyubot_loader::abi::ABI_VERSION;
use fuyubot_loader::{BUNDLE_MANIFEST, BundleManifest, PluginKind, SCRIPTS_DIR, current_platform};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap};
use semver::Version;
use sha2::{Digest, Sha256};

/// 索引 JSON 的大小上限。schema 2 的轻索引一 KB 一条都不到；8MB 是给还留在
/// schema 1（全量条目）的旧索引留的余量，正常 sharded 索引远用不到。
const INDEX_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// 单个插件明细分片（schema 2）的大小上限：只有描述 + 版本表，1MB 足够。
const SHARD_MAX_BYTES: u64 = 1024 * 1024;
/// 单个插件包的大小上限（契约 §7）。
const PLUGIN_MAX_BYTES: u64 = 50 * 1024 * 1024;
/// 解压之后允许占用的总字节数（防 zip bomb）。
const EXTRACT_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// 单个包允许的文件数（目录条目不算）。
const EXTRACT_MAX_FILES: usize = 2000;
/// 旧索引（全量条目）的 schema。
const INDEX_SCHEMA_LEGACY: u32 = 1;
/// 分片索引（轻列表 + `plugins/<id>.json` 明细）的 schema。
const INDEX_SCHEMA_SHARDED: u32 = 2;
/// 装到一半的目录：装完 `fs::rename` 走，失败整个删掉。
const STAGING_DIR: &str = ".staging";
/// 换版本时旧包先挪到这里（`<plugin_dir>/.backup/<id>/`），回滚直接换回来。
/// 点开头：加载器与已安装扫描都会跳过它。
const BACKUP_DIR: &str = ".backup";
/// 索引与明细的本地缓存（`<plugin_dir>/.store/`）：点开头，扫描同样跳过。
const CACHE_DIR: &str = ".store";
/// 已安装目录的重扫间隔：安装 / 卸载之后会立刻扫，平时一秒一次够用。
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
/// 已安装插件版本明细的最大并发数。
const DETAIL_CONCURRENCY: usize = 4;
/// 连不上 / 解析不了 DNS 就别吊着：10 秒足够。
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 等响应头最多 30 秒（服务器接了连接却不回话）。
const HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// 读 body 的总预算：50MB 在 2Mbps 上约 200 秒，给 5 分钟，慢网也能下完。
const HTTP_BODY_TIMEOUT: Duration = Duration::from_secs(300);
/// 窄屏阈值：工作区宽度小于它就上下排（列表在上、详情在下），否则左右排。
const NARROW_WIDTH: u16 = 80;

// ── 对外类型 ───────────────────────────────────────────────────────

/// 按键被谁吃掉了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKey {
    /// 不归商店管：交回 `app.rs`（`q` 退出、`Tab` 换焦点这些）。
    Ignored,
    /// 商店处理了，别再往下传。
    Consumed,
    /// 商店要求关闭这一页（非输入态按 `Esc`）。
    Close,
}

pub struct Store {
    plugin_dir: PathBuf,
    /// 插件源列表。空 = 未配置；顺序决定同 id 插件的优先级。
    registry_urls: Vec<String>,
    /// 每个源各自的索引；合并展示时按 registry_urls 的顺序去重。
    source_indices: BTreeMap<String, Index>,

    // 索引
    index: Option<Index>,
    index_error: Option<String>,
    loading_index: bool,
    /// 某个源回 304 且本地无缓存时，只允许不带 ETag 重拉一次。
    index_retried_without_etag: BTreeSet<String>,
    /// 首帧自动拉一次索引（有 URL 才拉；r 手动刷新走同一个入口）。
    auto_loaded: bool,

    // 已安装（从磁盘扫描，不读索引）
    installed: Vec<Installed>,
    last_scan: Instant,
    scan_dirty: bool,

    // 明细分片（schema 2）与版本选择
    /// 本地缓存目录：plugin_dir/.store/（按源 URL 分目录）。
    cache_dir: PathBuf,
    /// 已拉下来的分片：id → 完整条目。schema 1 的条目本身就在 index 里，不进这里。
    details: BTreeMap<String, IndexPlugin>,
    /// 正在拉的分片 id；并发有上限，避免已安装很多时把网络打满。
    detail_loading: BTreeSet<String>,
    /// 等待拉取的明细；已安装插件会优先排队。
    detail_queue: VecDeque<String>,
    /// 索引换代后丢弃旧线程回投，避免把旧源的版本表挂到新条目上。
    detail_generation: u64,
    /// 分片拉取失败：id → 原文。选中时显示，不挡列表。
    detail_errors: BTreeMap<String, String>,
    /// 用户手动选的版本：id → version（v 打开选择器；不改索引）。
    chosen_versions: BTreeMap<String, String>,
    /// 版本选择器开着时的状态。
    version_picker: Option<VersionPicker>,
    /// i 打开的一键安装框：输入 id → 依赖计划 → 确认安装。
    install_dialog: Option<InstallDialog>,
    /// 算好的安装计划，正等人按 Enter 确认（依赖 / 硬依赖缺失时才会出现）。
    pending_install: Option<InstallPlan>,

    // 列表 / 详情 / 搜索
    query: String,
    /// Some = 正在输入过滤词（草稿与 query 同步，Esc 回滚到进入前的值）。
    search: Option<String>,
    query_before_search: Option<String>,
    /// 过滤之后的下标（指向 index.plugins）。
    filtered: Vec<usize>,
    /// 因本机跑不了被隐藏的插件数（ABI 太新 / 没有本平台包 / 全下架）。
    hidden_incompatible: usize,
    selected: usize,
    list_offset: usize,
    view_rows: usize,
    detail_scroll: u16,

    // 后台任务
    busy: bool,
    status: Status,
    /// 状态区里错误可见的行数（render 回填，PgUp/PgDn 靠它算滚动上限）。
    status_rows: u16,
    error_rows: u16,
    error_scroll: u16,

    tx: Sender<Event>,
    rx: Receiver<Event>,
}

impl Store {
    /// 建一个商店页（兼容旧的单源配置；仅测试使用）。
    #[cfg(test)]
    pub fn new(plugin_dir: PathBuf, registry_url: Option<String>) -> Self {
        Self::with_registries(plugin_dir, registry_url.into_iter().collect())
    }

    /// 建一个多源商店页。空列表 = 未配置；绝不自己编默认地址。
    pub fn with_registries(plugin_dir: PathBuf, registry_urls: Vec<String>) -> Self {
        let (tx, rx) = channel();
        let mut seen = BTreeSet::new();
        let registry_urls = registry_urls
            .into_iter()
            .map(|url| url.trim().to_owned())
            .filter(|url| !url.is_empty() && seen.insert(url.clone()))
            .collect();
        let cache_dir = plugin_dir.join(CACHE_DIR);
        let mut store = Self {
            cache_dir,
            plugin_dir,
            registry_urls,
            source_indices: BTreeMap::new(),
            index: None,
            index_error: None,
            loading_index: false,
            index_retried_without_etag: BTreeSet::new(),
            auto_loaded: false,
            installed: Vec::new(),
            last_scan: Instant::now(),
            scan_dirty: true,
            details: BTreeMap::new(),
            detail_loading: BTreeSet::new(),
            detail_queue: VecDeque::new(),
            detail_generation: 0,
            detail_errors: BTreeMap::new(),
            chosen_versions: BTreeMap::new(),
            version_picker: None,
            install_dialog: None,
            pending_install: None,
            query: String::new(),
            search: None,
            query_before_search: None,
            filtered: Vec::new(),
            hidden_incompatible: 0,
            selected: 0,
            list_offset: 0,
            view_rows: 10,
            detail_scroll: 0,
            busy: false,
            status: Status::Idle,
            status_rows: 0,
            error_rows: 0,
            error_scroll: 0,
            tx,
            rx,
        };
        store.rescan();
        store
    }

    /// 每帧调一次：排空后台线程消息、刷新已安装列表、推进版本明细队列。
    ///
    /// 首帧顺手拉一次索引（有源才拉）。这里绝不做网络 / 解压，只搬结果。
    pub fn tick(&mut self) {
        self.drain_events();
        if !self.auto_loaded {
            self.auto_loaded = true;
            if !self.registry_urls.is_empty() {
                self.load_index();
            }
        }
        if self.scan_dirty || self.last_scan.elapsed() >= SCAN_INTERVAL {
            self.rescan();
        }
        self.queue_installed_details();
        self.start_queued_details();
        // 选中项需要明细分片（schema 2）就插到队首，有缓存 / 已拉过时是空操作。
        self.ensure_selected_detail();
    }

    /// 页面拿到焦点时，所有按键先交给它。
    ///
    /// 非输入态按 `Esc` 返回 [`StoreKey::Close`]；输入态按 `Esc` 只退出输入（不关页）。
    /// 没处理的键返回 [`StoreKey::Ignored`]，`q` / `Tab` 这些仍归 `app.rs`。
    pub fn handle_key(&mut self, key: KeyEvent) -> StoreKey {
        if key.kind != KeyEventKind::Press {
            return StoreKey::Ignored;
        }
        // Ctrl+C 一律交给 app.rs 退出，不当输入字符。
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return StoreKey::Ignored;
        }
        if self.install_dialog.is_some() {
            return self.handle_install_key(key);
        }
        if self.search.is_some() {
            return self.handle_search_key(key);
        }
        if self.version_picker.is_some() {
            return self.handle_version_key(key);
        }
        match key.code {
            KeyCode::Esc => {
                // Esc 先撤掉待确认的计划，再关页：别让人按错一次就少装依赖。
                if self.pending_install.take().is_some() {
                    self.set_status(Status::Idle);
                    return StoreKey::Consumed;
                }
                StoreKey::Close
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                StoreKey::Consumed
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                StoreKey::Consumed
            }
            KeyCode::PageUp => {
                self.page_key(-1);
                StoreKey::Consumed
            }
            KeyCode::PageDown => {
                self.page_key(1);
                StoreKey::Consumed
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.select_nth(0);
                StoreKey::Consumed
            }
            KeyCode::End | KeyCode::Char('G') => {
                if !self.filtered.is_empty() {
                    self.select_nth(self.filtered.len() - 1);
                }
                StoreKey::Consumed
            }
            KeyCode::Enter => {
                // 有算好的计划（依赖 / 硬依赖缺失）就先走确认，否则直接装选中的。
                if self.pending_install.is_some() {
                    self.start_pending_install();
                } else {
                    self.start_install();
                }
                StoreKey::Consumed
            }
            KeyCode::Char('x') => {
                self.uninstall_selected();
                StoreKey::Consumed
            }
            KeyCode::Char('v') => {
                self.open_version_picker();
                StoreKey::Consumed
            }
            KeyCode::Char('i') => {
                self.open_install_dialog();
                StoreKey::Consumed
            }
            KeyCode::Char('b') => {
                self.rollback_selected();
                StoreKey::Consumed
            }
            KeyCode::Char('/') => {
                self.enter_search();
                StoreKey::Consumed
            }
            KeyCode::Char('r') => {
                self.refresh();
                StoreKey::Consumed
            }
            _ => StoreKey::Ignored,
        }
    }

    /// 画一帧。`area` 由 `app.rs` 传**工作区 inner 区**（已经去掉外框）：
    /// 这里自己画「左列表 + 右详情两个 bordered 块 + 底部状态区」。
    pub fn render(&mut self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let status_height = self.status_height(area);
        let [body, status_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(status_height)]).areas(area);
        let (list_area, detail_area) = if body.width >= NARROW_WIDTH {
            let [list_area, detail_area] =
                Layout::horizontal([Constraint::Percentage(42), Constraint::Min(24)]).areas(body);
            (list_area, detail_area)
        } else {
            // 窄屏（手机 / 小窗口）：上下排，列表略矮，详情优先。
            let [list_area, detail_area] =
                Layout::vertical([Constraint::Percentage(40), Constraint::Min(3)]).areas(body);
            (list_area, detail_area)
        };
        self.render_list(frame, list_area);
        self.render_detail(frame, detail_area);
        self.render_status(frame, status_area);
        // 版本选择器 / 一键安装框盖在最上面（盖住列表与详情，但让状态行露出来显示错误）。
        self.render_version_picker(frame, body);
        self.render_install_dialog(frame, body);
    }

    /// 底栏那句键提示（由 `app.rs` 放到它自己的底栏，或由本页状态区显示）。
    pub fn footer_hint(&self) -> String {
        if self.install_dialog.is_some() {
            return "输入插件 id（可写前缀，唯一就够）· Enter 装它和依赖 · Esc 取消".to_owned();
        }
        if self.search.is_some() {
            return "输入过滤词（id / 名称 / 简介）· Enter 确认 · Esc 取消".to_owned();
        }
        if self.version_picker.is_some() {
            return "↑↓ 选版本 · Enter 确定 · Esc 取消（红字的是本宿主装不了的）".to_owned();
        }
        if self.busy {
            return "安装中… 进度见上方状态行（不要关面板）".to_owned();
        }
        "↑↓ 选择 · Enter 安装 · i 按 id 安装 · v 选版本 · b 回滚 · x 卸载 · / 搜索 · r 刷新 · Esc 返回"
            .to_owned()
    }

    /// 页面标题，例如 插件商店 (12)；有过滤词时显示 插件商店 (3/12)。
    pub fn title(&self) -> String {
        if self.registry_urls.is_empty() {
            return "插件商店（未配置）".to_owned();
        }
        if self.loading_index && self.index.is_none() {
            return "插件商店（加载中…）".to_owned();
        }
        match &self.index {
            Some(_) if self.query.trim().is_empty() => {
                format!("插件商店 ({})", self.filtered.len())
            }
            Some(index) => format!(
                "插件商店 ({}/{})",
                self.filtered.len(),
                index.plugins.len().saturating_sub(self.hidden_incompatible)
            ),
            None if self.index_error.is_some() => "插件商店（加载失败）".to_owned(),
            None => "插件商店".to_owned(),
        }
    }
}

// ── 内部状态 ───────────────────────────────────────────────────────

/// 状态行：加载 / 安装进度 / 结果 / 错误。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// 什么都没发生。
    Idle,
    /// 正在拉索引。
    Loading,
    /// 安装进行中（下载 %、校验、解压）。
    Working(String),
    /// 最近一次成功（索引已更新 / 安装完成 / 已卸载）。
    Done(String),
    /// 最近一次失败。原文折行显示在状态区，PgUp/PgDn 可滚。
    Error(String),
}

#[derive(Debug)]
struct IndexFetch {
    url: String,
    result: Result<Option<Index>, String>,
}

#[derive(Debug)]
enum Event {
    /// 所有插件源的索引拉取结果。None = 服务器说 304，缓存仍然有效。
    Index(Vec<IndexFetch>),
    /// schema 2 明细分片结果。
    Detail {
        id: String,
        generation: u64,
        result: Result<IndexPlugin, String>,
    },
    /// 安装进度文本（给人看的一句话）。
    Progress(String),
    /// 安装结束：整条链的结果（哪个包成功、哪个失败、哪些没轮到）。
    Installed(InstallReport),
}

/// 装好的包。
#[derive(Debug, Clone)]
struct InstalledOutcome {
    id: String,
    name: String,
    version: String,
    kind: PluginKind,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct Installed {
    id: String,
    name: String,
    version: String,
    kind: PluginKind,
    path: PathBuf,
    /// 清单里声明的服务名：依赖解析靠它把服务名对到插件 id。
    provides: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionState {
    Upgrade,
    Downgrade,
    Switch,
    Checking,
    Unknown,
    Unlisted,
}

impl VersionState {
    fn label(self) -> &'static str {
        match self {
            Self::Upgrade => "[可升级]",
            Self::Downgrade => "[可降级]",
            Self::Switch => "[可换版本]",
            Self::Checking => "[版本检查中]",
            Self::Unknown => "[版本未知]",
            Self::Unlisted => "[已安装·未收录]",
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Upgrade => Color::Yellow,
            Self::Downgrade => Color::Magenta,
            Self::Switch => Color::Green,
            Self::Checking => Color::Yellow,
            Self::Unknown | Self::Unlisted => Color::DarkGray,
        }
    }
}

/// 一键安装框（按 i 打开）：只输 id，依赖由商店自己算。
#[derive(Debug, Clone)]
struct InstallDialog {
    input: String,
    cursor: usize,
}

impl InstallDialog {
    fn new(input: String) -> Self {
        let cursor = input.chars().count();
        Self { input, cursor }
    }

    /// 光标位置换算成字节偏移（输入框里全是 ASCII 的 id，但通用写法更稳）。
    fn cursor_byte(&self) -> usize {
        self.input
            .char_indices()
            .nth(self.cursor)
            .map_or(self.input.len(), |(index, _)| index)
    }

    fn insert(&mut self, character: char) {
        let at = self.cursor_byte();
        self.input.insert(at, character);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor -= 1;
        let at = self.cursor_byte();
        self.input.remove(at);
    }

    fn delete(&mut self) {
        if self.cursor >= self.input.chars().count() {
            return;
        }
        let at = self.cursor_byte();
        self.input.remove(at);
    }
}

/// 依赖计划里的一项：硬依赖（depends）缺了就跑不起来，软依赖（optional_depends）缺了只是少点东西。
#[derive(Debug, Clone, PartialEq, Eq)]
enum DepState {
    /// 服务已经由某个装好的插件提供；`by` 是那个插件的 id（不知道时为空串）。
    Provided { by: String },
    /// 缺了，但索引里找得到：可以自动装（`id` 是索引里的插件 id）。
    Installable { id: String, latest: String },
    /// 缺了，索引里也没有：只能说清楚让人自己去找。
    Unavailable { reason: String },
}

/// 「装这个要连带装什么」的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DepPlan {
    /// 索引里原本写的那个名字（服务名或插件 id）。
    name: String,
    hard: bool,
    state: DepState,
}

impl DepPlan {
    fn installable(&self) -> bool {
        matches!(self.state, DepState::Installable { .. })
    }

    fn auto_install_id(&self) -> Option<&str> {
        match &self.state {
            DepState::Installable { id, .. } => Some(id.as_str()),
            _ => None,
        }
    }
}

/// 计划里真正要下载 / 解压的一个包。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallJob {
    id: String,
    version: String,
    platform: String,
    url: String,
    sha256: String,
    /// 硬依赖 / 主插件 = true；软依赖 = false（失败只提醒，不中止链）。
    hard: bool,
}

impl InstallJob {
    fn label(&self) -> String {
        format!("{} {}（{}）", self.id, self.version, self.platform)
    }
}

/// 一次「一键安装」的计划：依赖在前、主插件在后。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallPlan {
    primary_id: String,
    primary_name: String,
    jobs: Vec<InstallJob>,
    deps: Vec<DepPlan>,
    /// 已经在目标版本上、这次不动的依赖。
    skipped: Vec<String>,
}

impl InstallPlan {
    fn new(primary: &IndexPlugin) -> Self {
        Self {
            primary_id: primary.id.clone(),
            primary_name: primary.name.clone(),
            jobs: Vec::new(),
            deps: Vec::new(),
            skipped: Vec::new(),
        }
    }

    /// 硬依赖里有找不到的：装出来的插件跑不起来，得先把这话说在最前面。
    fn missing_hard(&self) -> Vec<&DepPlan> {
        self.deps
            .iter()
            .filter(|dep| dep.hard && matches!(dep.state, DepState::Unavailable { .. }))
            .collect()
    }

    /// 会顺带装上 / 已经在的软依赖（装完之后提示人「这些是可选的」）。
    fn soft(&self) -> Vec<&DepPlan> {
        self.deps.iter().filter(|dep| !dep.hard).collect()
    }

    /// 状态行那一句：装哪几个、缺什么。
    fn summary(&self) -> String {
        let jobs = self
            .jobs
            .iter()
            .map(InstallJob::label)
            .collect::<Vec<_>>()
            .join(" → ");
        let mut text = if self.jobs.is_empty() {
            format!("{} 不需要再装什么", self.primary_name)
        } else {
            format!("将安装 {jobs}（依赖在前）")
        };
        let hard_missing = self.missing_hard();
        if !hard_missing.is_empty() {
            text.push_str("｜硬依赖缺失：");
            text.push_str(
                &hard_missing
                    .iter()
                    .map(|dep| dep.name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            text.push_str("（装上也跑不起来）");
        }
        let soft_missing: Vec<&DepPlan> = self
            .soft()
            .into_iter()
            .filter(|dep| matches!(dep.state, DepState::Unavailable { .. }))
            .collect();
        if !soft_missing.is_empty() {
            text.push_str("｜软依赖可选：");
            text.push_str(
                &soft_missing
                    .iter()
                    .map(|dep| dep.name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        text.push_str("｜Enter 安装 · Esc 取消");
        text
    }
}

/// 一个包装完的结果（成功 / 失败的理由都留着，好一起报给用户）。
#[derive(Debug, Clone)]
struct JobOutcome {
    id: String,
    version: String,
    /// 这个包是不是别人的依赖（而不是用户点名要装的那个）。
    dependency: bool,
    /// 是不是硬依赖（失败要中止整条链）。
    hard: bool,
    result: Result<InstalledOutcome, String>,
}

impl JobOutcome {
    fn kind_is_script(&self) -> bool {
        self.result.as_ref().is_ok_and(|done| done.kind.is_script())
    }
}

/// 整条安装链的结果。
#[derive(Debug, Clone)]
struct InstallReport {
    primary_id: String,
    outcomes: Vec<JobOutcome>,
    deps: Vec<DepPlan>,
    /// 因为前面的包失败而没再装的（保持顺序，别假装装了）。
    aborted: Vec<String>,
}

/// 版本选择器：`v` 打开，列出版本（含不可用的，标原因），Enter 选定，Esc 关掉。
#[derive(Debug, Clone)]
struct VersionPicker {
    plugin_id: String,
    /// 光标：指向 `plugin.versions` 的下标（含 yanked，保留审计痕迹好让人看懂）。
    cursor: usize,
}

// ── 索引（契约 §7）─────────────────────────────────────────────────

/// 商城索引。只写商店真正用得到的字段，其余未知字段由 serde 忽略。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(crate) struct Index {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub plugins: Vec<IndexPlugin>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(crate) struct IndexPlugin {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 最新版本号（可能缺省或指向一个 yanked 版本）。
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub versions: Vec<IndexVersion>,
    /// schema 2：明细分片路径（相对索引地址，或完整 https URL）。
    /// 空 = 明细就在本条目里（schema 1，或分片文件本身）。
    #[serde(default)]
    pub detail: String,
    /// schema 2 摘要（只在轻索引里）：平台 → 该平台可用版本的 ABI 下界。
    #[serde(default)]
    pub platform_min_abi: BTreeMap<String, u32>,
    /// 合并多源时记下来源，分片 URL 必须相对自己的索引解析。
    #[serde(skip)]
    pub source_url: Option<String>,
    /// 已安装但当前所有源都没有收录：只展示本地清单，不能从商店安装。
    #[serde(skip)]
    pub installed_only: bool,
}

/// schema 2 的明细分片：`{"schema":2,"plugin":{…}}`。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(crate) struct Shard {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub plugin: IndexPlugin,
}

/// 一个版本。`versions` 的顺序按索引原样（我们从后往前找最新的可用版本）。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(crate) struct IndexVersion {
    #[serde(default)]
    pub version: String,
    /// 宿主 API 兼容范围（只展示，不解析）。
    #[serde(default)]
    pub api: String,
    /// 需要的 ABI；大于宿主的 [`ABI_VERSION`] 就不让装。
    #[serde(default)]
    pub abi: Option<u32>,
    /// 硬依赖：这些插件不在，装上也跑不起来（商店只展示，不强制）。
    #[serde(default)]
    pub depends: Vec<String>,
    /// 软依赖：有就用、没有也能跑（缺了会提醒，也尝试自动装）。
    #[serde(default)]
    pub optional_depends: Vec<String>,
    /// 本版本提供的服务名：一键安装解析依赖时用它把「服务名」对到「插件 id」。
    /// 老索引没有这个字段（空表）：那时只能按 id 匹配。
    #[serde(default)]
    pub provides: Vec<String>,
    /// 下架的版本不参与选择。
    #[serde(default)]
    pub yanked: bool,
    /// 平台 → 资产。
    #[serde(default)]
    pub assets: BTreeMap<String, Asset>,
}

/// 一个可下载的包。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub(crate) struct Asset {
    #[serde(default)]
    pub url: String,
    /// 必填；大小写不敏感。
    #[serde(default)]
    pub sha256: String,
    /// 可选，只用于显示 / 预检。
    #[serde(default)]
    pub size: Option<u64>,
}

// ── 按键 ───────────────────────────────────────────────────────────

impl Store {
    /// 输入态：所有可打印字符都算过滤词（`q` 也是普通字符）。
    fn handle_search_key(&mut self, key: KeyEvent) -> StoreKey {
        let mut draft = self.search.clone().unwrap_or_default();
        match key.code {
            // Esc 只退出输入态，页面不关；过滤词回滚到进入输入前的值。
            KeyCode::Esc => {
                self.search = None;
                if let Some(previous) = self.query_before_search.take() {
                    self.query = previous;
                }
                self.refresh_filtered();
            }
            // Enter 确认当前草稿（留在 `query` 里，继续过滤）。
            KeyCode::Enter => {
                self.search = None;
                self.query_before_search = None;
                self.query = std::mem::take(&mut draft);
                self.refresh_filtered();
                self.set_status(Status::Done(format!(
                    "过滤 \"{}\"：{} 个插件（Esc 清空要按 / 再 Enter）",
                    self.query,
                    self.filtered.len()
                )));
            }
            KeyCode::Backspace => {
                draft.pop();
                self.search = Some(draft.clone());
                self.query = draft;
                self.refresh_filtered();
            }
            KeyCode::Char(character) => {
                draft.push(character);
                self.search = Some(draft.clone());
                self.query = draft;
                self.refresh_filtered();
            }
            // 方向键 / 翻页在输入态不办事，但草稿要留着。
            _ => self.search = Some(draft),
        }
        StoreKey::Consumed
    }

    /// 进入输入态：草稿从当前过滤词接着编，Esc 可以回滚到它。
    fn enter_search(&mut self) {
        self.query_before_search = Some(self.query.clone());
        self.search = Some(self.query.clone());
    }

    fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let last = self.filtered.len() as isize - 1;
        let next = self.selected as isize + delta;
        self.selected = next.clamp(0, last) as usize;
        self.detail_scroll = 0;
    }

    fn select_nth(&mut self, row: usize) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = row.min(self.filtered.len() - 1);
        self.detail_scroll = 0;
    }

    /// PgUp/PgDn：错误文本溢出时先滚它，否则整页翻列表。
    fn page_key(&mut self, direction: isize) {
        if self.error_overflow() {
            let rows = self.status_rows.max(1) as isize;
            self.scroll_error(-direction * rows);
            return;
        }
        let rows = self.view_rows.max(1) as isize;
        self.move_selection(direction * rows);
    }

    fn scroll_error(&mut self, delta: isize) {
        let max = self.error_rows.saturating_sub(self.status_rows) as isize;
        let next = self.error_scroll as isize + delta;
        self.error_scroll = next.clamp(0, max) as u16;
    }
}

// ── 安装 / 卸载 ────────────────────────────────────────────────────

impl Store {
    /// 把各源索引合并成一份展示索引；同 id 由配置顺序里第一个源胜出。
    fn rebuild_index(&mut self, announce: bool) {
        let mut plugins = Vec::new();
        let mut seen = BTreeSet::new();
        for url in &self.registry_urls {
            let Some(index) = self.source_indices.get(url) else {
                continue;
            };
            for plugin in &index.plugins {
                if !seen.insert(plugin.id.clone()) {
                    continue;
                }
                let mut plugin = plugin.clone();
                plugin.source_url = Some(url.clone());
                plugins.push(plugin);
            }
        }
        let count = plugins.len();
        self.detail_generation = self.detail_generation.wrapping_add(1);
        self.details.clear();
        self.detail_errors.clear();
        self.detail_loading.clear();
        self.detail_queue.clear();
        self.version_picker = None;
        self.index = Some(Index {
            schema: INDEX_SCHEMA_SHARDED,
            plugins,
        });
        self.refresh_filtered();
        self.queue_installed_details();
        if announce {
            self.set_status(Status::Done(format!(
                "索引已更新：{count} 个插件（/ 搜索，Enter 安装，v 选版本，x 卸载）"
            )));
        }
    }

    /// 已安装条目只要仍是 schema 2 轻条目，就全部排进版本检查队列。
    fn queue_installed_details(&mut self) {
        let needed: Vec<String> = self
            .installed
            .iter()
            .filter_map(|installed| {
                let plugin = self
                    .index
                    .as_ref()?
                    .plugins
                    .iter()
                    .find(|plugin| plugin.id == installed.id)?;
                (plugin.versions.is_empty()
                    && !plugin.detail.trim().is_empty()
                    && !plugin.installed_only)
                    .then(|| plugin.id.clone())
            })
            .collect();
        self.detail_queue
            .retain(|id| needed.iter().any(|needed| needed == id));
        for id in needed {
            if !self.details.contains_key(&id)
                && !self.detail_errors.contains_key(&id)
                && !self.detail_loading.contains(&id)
                && !self.detail_queue.contains(&id)
            {
                self.detail_queue.push_back(id);
            }
        }
    }

    fn enqueue_detail(&mut self, id: &str, priority: bool) {
        let Some(plugin) = self
            .index
            .as_ref()
            .and_then(|index| index.plugins.iter().find(|plugin| plugin.id == id))
        else {
            return;
        };
        if !plugin.versions.is_empty()
            || plugin.detail.trim().is_empty()
            || self.details.contains_key(id)
            || self.detail_errors.contains_key(id)
            || self.detail_loading.contains(id)
        {
            return;
        }
        if priority {
            self.detail_queue.retain(|queued| queued != id);
            self.detail_queue.push_front(id.to_owned());
        } else if !self.detail_queue.iter().any(|queued| queued == id) {
            self.detail_queue.push_back(id.to_owned());
        }
    }

    fn start_queued_details(&mut self) {
        while self.detail_loading.len() < DETAIL_CONCURRENCY {
            let Some(id) = self.detail_queue.pop_front() else {
                break;
            };
            if self.details.contains_key(&id)
                || self.detail_errors.contains_key(&id)
                || self.detail_loading.contains(&id)
            {
                continue;
            }
            self.start_detail(&id);
        }
    }

    fn start_detail(&mut self, id: &str) {
        let Some(plugin) = self
            .index
            .as_ref()
            .and_then(|index| index.plugins.iter().find(|plugin| plugin.id == id))
            .cloned()
        else {
            return;
        };
        if !plugin.versions.is_empty() || plugin.detail.trim().is_empty() {
            return;
        }
        let index_url = plugin
            .source_url
            .clone()
            .or_else(|| self.registry_urls.first().cloned());
        let Some(index_url) = index_url else {
            self.detail_errors
                .insert(id.to_owned(), "插件源地址缺失".to_owned());
            return;
        };
        let url = match resolve_detail_url(&index_url, plugin.detail.trim()) {
            Ok(url) => url,
            Err(error) => {
                self.detail_errors.insert(id.to_owned(), error);
                return;
            }
        };
        let generation = self.detail_generation;
        self.detail_loading.insert(id.to_owned());
        let tx = self.tx.clone();
        let id = id.to_owned();
        let thread_id = id.clone();
        let spawned = thread::Builder::new()
            .name("fuyubot-store-detail".to_owned())
            .spawn(move || {
                let result = fetch_detail(&url, &thread_id);
                let _ = tx.send(Event::Detail {
                    id: thread_id,
                    generation,
                    result,
                });
            });
        if let Err(error) = spawned {
            self.detail_loading.remove(&id);
            self.fail(format!("起不了明细线程：{error}（重启面板再试）"));
        }
    }

    /// 304 且本地没缓存：只对这些源不带 ETag 重拉一次。
    fn retry_indices(&mut self, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        self.loading_index = true;
        self.set_status(Status::Loading);
        let tx = self.tx.clone();
        let cache_dir = self.cache_dir.clone();
        let spawned = thread::Builder::new()
            .name("fuyubot-store-index-retry".to_owned())
            .spawn(move || {
                let results = urls
                    .into_iter()
                    .map(|url| {
                        clear_cache(&cache_dir, &url);
                        IndexFetch {
                            result: fetch_index(&url, None, &cache_dir),
                            url,
                        }
                    })
                    .collect();
                let _ = tx.send(Event::Index(results));
            });
        if let Err(error) = spawned {
            self.loading_index = false;
            self.fail(format!("起不了索引重试线程：{error}（重启面板再试）"));
        }
    }

    fn installed_state(&self, plugin: &IndexPlugin) -> Option<VersionState> {
        let installed = self.installed(&plugin.id)?;
        if plugin.installed_only {
            return Some(VersionState::Unlisted);
        }
        let full = self.full_plugin(plugin);
        if full.versions.is_empty() {
            return Some(
                if !full.detail.trim().is_empty() && !self.detail_errors.contains_key(&plugin.id) {
                    VersionState::Checking
                } else {
                    VersionState::Unknown
                },
            );
        }
        let target = self.target_version(&full, ABI_VERSION).ok()?;
        Some(
            match compare_versions(&installed.version, &target.version)? {
                std::cmp::Ordering::Less => VersionState::Upgrade,
                std::cmp::Ordering::Greater => VersionState::Downgrade,
                std::cmp::Ordering::Equal => VersionState::Switch,
            },
        )
    }

    /// 重新拉索引 + 重扫已安装目录，并重新检查已安装插件版本。
    fn refresh(&mut self) {
        self.rescan();
        // 用户主动按 r：允许每个源再走一次「304 → 清缓存重拉」。
        self.index_retried_without_etag.clear();
        self.detail_generation = self.detail_generation.wrapping_add(1);
        self.details.clear();
        self.detail_errors.clear();
        self.detail_loading.clear();
        self.detail_queue.clear();
        self.queue_installed_details();
        self.load_index();
    }

    /// 起后台线程拉所有源；同一时刻只允许一个索引任务。
    ///
    /// 先读各源自缓存让列表立刻可用，再带各自的 If-None-Match 去校验。
    fn load_index(&mut self) {
        if self.registry_urls.is_empty() {
            self.fail(
                "商店未配置：在 fuyubot.toml 写 [plugins].registry_urls（旧 registry_url 仍兼容），再按 r 重试",
            );
            return;
        }
        if self.loading_index {
            return;
        }
        self.loading_index = true;
        self.index_error = None;
        self.set_status(Status::Loading);
        let mut cached_any = false;
        for url in self.registry_urls.clone() {
            if let Some(index) = read_cached_index(&self.cache_dir, &url) {
                self.source_indices
                    .insert(url.clone(), index_with_source(index, &url));
                cached_any = true;
            }
        }
        if cached_any {
            self.rebuild_index(false);
        }
        let urls = self.registry_urls.clone();
        let tx = self.tx.clone();
        let cache_dir = self.cache_dir.clone();
        let spawned = thread::Builder::new()
            .name("fuyubot-store-index".to_owned())
            .spawn(move || {
                let results = urls
                    .into_iter()
                    .map(|url| IndexFetch {
                        result: fetch_index(
                            &url,
                            read_cache_etag(&cache_dir, &url).as_deref(),
                            &cache_dir,
                        ),
                        url,
                    })
                    .collect();
                let _ = tx.send(Event::Index(results));
            });
        if let Err(error) = spawned {
            self.loading_index = false;
            self.fail(format!("起不了索引线程：{error}（重启面板再试）"));
        }
    }

    /// Enter：按索引装当前选中的插件。
    fn start_install(&mut self) {
        if self.busy {
            self.set_status(Status::Working("安装进行中：等这一次结束再操作".to_owned()));
            return;
        }
        if self.registry_urls.is_empty() {
            self.fail(
                "商店未配置：在 fuyubot.toml 写 [plugins].registry_urls（旧 registry_url 仍兼容），再按 r 重试",
            );
            return;
        }
        let Some(light) = self.selected_plugin().cloned() else {
            self.fail("先选一个插件：列表是空的就按 r 重新加载索引，或用 / 改过滤词");
            return;
        };
        if light.installed_only {
            self.fail(format!("{} 已安装，但当前插件源未收录", light.name));
            return;
        }
        self.submit_install(&light.id, false);
    }

    /// v：把版本选择器开在当前选中插件上（光标落在“将安装”的那个版本）。
    fn open_version_picker(&mut self) {
        let Some(plugin) = self.selected_full_plugin() else {
            self.fail("先选一个插件：列表是空的就按 r 重新加载索引");
            return;
        };
        if plugin.versions.is_empty() {
            if plugin.detail.trim().is_empty() {
                self.fail(format!(
                    "{} 的索引条目没有版本信息：找上架方修",
                    plugin.name
                ));
                return;
            }
            self.ensure_selected_detail();
            self.set_status(Status::Working(format!(
                "正在读取 {} 的版本列表…（拉完再按 v）",
                plugin.name
            )));
            return;
        }
        let cursor = self
            .chosen_versions
            .get(&plugin.id)
            .and_then(|chosen| {
                plugin
                    .versions
                    .iter()
                    .position(|version| &version.version == chosen)
            })
            .or_else(|| {
                self.target_version(&plugin, ABI_VERSION)
                    .ok()
                    .and_then(|target| {
                        plugin
                            .versions
                            .iter()
                            .position(|version| version.version == target.version)
                    })
            })
            .unwrap_or(0);
        self.version_picker = Some(VersionPicker {
            plugin_id: plugin.id,
            cursor,
        });
    }

    /// 版本选择器打开时的按键：jk/↑↓ 移动，Enter 选定，Esc 关掉。
    fn handle_version_key(&mut self, key: KeyEvent) -> StoreKey {
        let Some(picker) = self.version_picker.clone() else {
            return StoreKey::Ignored;
        };
        let Some(plugin) = self.selected_full_plugin() else {
            self.version_picker = None;
            return StoreKey::Consumed;
        };
        if plugin.id != picker.plugin_id {
            self.version_picker = None;
            return StoreKey::Consumed;
        }
        let last = plugin.versions.len().saturating_sub(1);
        let cursor = picker.cursor.min(last);
        match key.code {
            KeyCode::Esc => self.version_picker = None,
            KeyCode::Up | KeyCode::Char('k') => {
                self.version_picker = Some(VersionPicker {
                    plugin_id: picker.plugin_id,
                    cursor: cursor.saturating_sub(1),
                });
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.version_picker = Some(VersionPicker {
                    plugin_id: picker.plugin_id,
                    cursor: (cursor + 1).min(last),
                });
            }
            KeyCode::Enter => {
                let Some(version) = plugin.versions.get(cursor) else {
                    self.version_picker = None;
                    return StoreKey::Consumed;
                };
                // 装不了的版本可以看见、可以选中，但不许悄悄装——把原因顶到状态行。
                if let Some(reason) = version_blocker(version, ABI_VERSION) {
                    self.fail(format!(
                        "{} {} 装不了：{reason}",
                        plugin.name, version.version
                    ));
                    return StoreKey::Consumed;
                }
                self.chosen_versions
                    .insert(plugin.id.clone(), version.version.clone());
                self.version_picker = None;
                self.set_status(Status::Done(format!(
                    "已选 {} {}：Enter 安装（换版本后要重启实例）",
                    plugin.name, version.version
                )));
            }
            _ => {}
        }
        StoreKey::Consumed
    }

    /// b：把最近一次换版本时留下的 `.backup/` 换回来（只保留一步历史）。
    fn rollback_selected(&mut self) {
        if self.busy {
            self.fail("安装进行中：等它结束再回滚");
            return;
        }
        let Some(plugin) = self.selected_plugin().cloned() else {
            self.fail("先选一个插件：列表是空的就按 r 重新加载索引");
            return;
        };
        let Some(installed) = self.installed(&plugin.id).cloned() else {
            self.fail(format!("{} 没有安装，没什么可回滚的", plugin.name));
            return;
        };
        let backup = backup_path(&self.plugin_dir, &installed.path);
        if !backup.is_dir() {
            self.fail(format!(
                "{} 没有上一版本可回滚：只有换过版本才会在 {} 留备份",
                plugin.name,
                backup.display()
            ));
            return;
        }
        let trash = self
            .plugin_dir
            .join(STAGING_DIR)
            .join(format!("rollback-{}", plugin.id));
        cleanup(&trash);
        if let Some(parent) = trash.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                self.fail(format!("建 {} 失败：{error}", parent.display()));
                return;
            }
        }
        if let Err(error) = std::fs::rename(&installed.path, &trash) {
            self.fail(format!(
                "把当前版本挪开失败：{error}\
                 （实例还在跑、DLL 被占用：Esc 回插件页按 x 停实例；商店页的 x 是卸载）"
            ));
            return;
        }
        if let Err(error) = std::fs::rename(&backup, &installed.path) {
            let restored = std::fs::rename(&trash, &installed.path).is_ok();
            self.fail(format!(
                "把备份换回来失败：{error}{}",
                if restored {
                    "（当前版本已还原）"
                } else {
                    "（当前版本也没还原，两个目录都在，别手动删）"
                }
            ));
            return;
        }
        cleanup(&trash);
        self.scan_dirty = true;
        self.rescan();
        let version = self
            .installed(&plugin.id)
            .map_or_else(|| "?".to_owned(), |item| item.version.clone());
        self.set_status(Status::Done(format!(
            "已回滚 {} 到 {}：重启实例后生效",
            plugin.name, version
        )));
    }

    /// x：删掉已安装的目录（原生 `plugins/<id>/`，脚本 `plugins/scripts/<id>/`）。
    fn uninstall_selected(&mut self) {
        if self.busy {
            self.fail("安装进行中：等它结束再卸载");
            return;
        }
        let Some(plugin) = self.selected_plugin().cloned() else {
            self.fail("先选一个插件：列表是空的就按 r 重新加载索引");
            return;
        };
        let Some(installed) = self.installed(&plugin.id).cloned() else {
            self.fail(format!(
                "{} 没有安装，没什么可卸的：按 Enter 安装",
                plugin.name
            ));
            return;
        };
        // 只删插件目录下的东西：索引是外部数据，不能让 id 把删除引到别处。
        if !installed.path.starts_with(&self.plugin_dir) || installed.path == self.plugin_dir {
            self.fail(format!(
                "拒绝卸载 {}：目标 {} 不在插件目录里（索引数据异常，别手动改它）",
                plugin.name,
                installed.path.display()
            ));
            return;
        }
        match std::fs::remove_dir_all(&installed.path) {
            Ok(()) => {
                self.rescan();
                self.set_status(Status::Done(format!(
                    "已卸载 {} {}：运行中的实例需要重启才会少掉它",
                    plugin.name, installed.version
                )));
            }
            Err(error) => self.fail(format!(
                "卸载 {} 失败：{error}（可能被占用：先停掉实例再试）",
                plugin.name
            )),
        }
    }
}

/// 把一条安装链的结果说成一句人话：成功（`true`）/ 失败（`false`）与正文。
///
/// 规则：全部成功 = Done；有失败 = 其余（包括没轮到的）也要交代清楚，
/// 硬依赖失败时直接说「主插件没装成」，不让人误以为只坏了一个可选件。
fn report_summary(report: &InstallReport) -> Option<(bool, String)> {
    if report.outcomes.is_empty() && report.aborted.is_empty() {
        return None;
    }
    let mut installed: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for outcome in &report.outcomes {
        match &outcome.result {
            Ok(done) => installed.push(format!(
                "{} {}{}",
                done.name,
                done.version,
                if outcome.kind_is_script() {
                    "（脚本）"
                } else {
                    ""
                }
            )),
            Err(error) => failures.push(format!(
                "{} {}{}{}：{error}",
                outcome.id,
                outcome.version,
                if outcome.dependency {
                    "（依赖）"
                } else {
                    ""
                },
                if outcome.hard {
                    ""
                } else {
                    "（软依赖，可不管）"
                }
            )),
        }
    }
    if failures.is_empty() && report.aborted.is_empty() {
        let paths: Vec<String> = report
            .outcomes
            .iter()
            .filter_map(|outcome| outcome.result.as_ref().ok())
            .map(|done| format!("{} {}", done.id, done.path.display()))
            .collect();
        let mut text = format!(
            "已安装 {}：重启回插件页按 s 生效（{}）",
            installed.join("、"),
            paths.join("；")
        );
        let soft: Vec<&DepPlan> = report
            .deps
            .iter()
            .filter(|dep| !dep.hard && dep.installable())
            .collect();
        if !soft.is_empty() {
            text.push_str("｜顺带装了软依赖：");
            text.push_str(
                &soft
                    .iter()
                    .map(|dep| {
                        dep.auto_install_id()
                            .map_or_else(|| dep.name.clone(), |id| format!("{}→{id}", dep.name))
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        return Some((true, text));
    }
    let mut text = String::from("安装链中断：");
    if !failures.is_empty() {
        text.push_str(&failures.join("；"));
    }
    if !report.aborted.is_empty() {
        text.push_str(&format!(
            "；因为前面失败，这些没装：{}",
            report.aborted.join(", ")
        ));
    }
    if !installed.is_empty() {
        text.push_str(&format!("（已完成的：{}）", installed.join(", ")));
    }
    let hard_missing: Vec<&DepPlan> = report
        .deps
        .iter()
        .filter(|dep| dep.hard && matches!(dep.state, DepState::Unavailable { .. }))
        .collect();
    if !hard_missing.is_empty() {
        text.push_str(&format!(
            "｜硬依赖没找到：{}（装上也跑不起来）",
            hard_missing
                .iter()
                .map(|dep| dep.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Some((false, text))
}

/// 后台线程里跑的整条链：按计划顺序下载 → 校验 → 解压 → 落盘。
///
/// 硬依赖（顺序在前）失败就中止后面所有包；软依赖失败只记下来，不挡主插件。
fn run_install_plan(
    tx: &Sender<Event>,
    primary_id: &str,
    jobs: &[InstallJob],
    deps: &[DepPlan],
    plugin_dir: &Path,
) -> InstallReport {
    let mut report = InstallReport {
        primary_id: primary_id.to_owned(),
        outcomes: Vec::new(),
        deps: deps.to_vec(),
        aborted: Vec::new(),
    };
    let mut stopped = false;
    for (index, job) in jobs.iter().enumerate() {
        if stopped {
            report.aborted.push(job.label());
            continue;
        }
        let result = run_install(tx, job, plugin_dir);
        let hard = job.hard;
        let failed = result.is_err();
        report.outcomes.push(JobOutcome {
            id: job.id.clone(),
            version: job.version.clone(),
            dependency: index > 0,
            hard,
            result,
        });
        if failed && hard {
            stopped = true;
        }
    }
    report
}

/// 单个包：下载 → 校验 → 解压 → 落盘。
fn run_install(
    tx: &Sender<Event>,
    job: &InstallJob,
    plugin_dir: &Path,
) -> Result<InstalledOutcome, String> {
    let label = job.label();
    send_progress(tx, format!("下载 {label}…"));
    let bytes = download(tx, &label, &job.url, PLUGIN_MAX_BYTES)?;
    send_progress(
        tx,
        format!(
            "下载完成（{}），校验 sha256…",
            human_bytes(bytes.len() as u64)
        ),
    );
    verify_sha256(&bytes, &job.sha256)?;
    send_progress(tx, "校验通过，解压到 .staging…".to_owned());
    let path = install_from_bytes(&bytes, &job.id, &job.version, plugin_dir)?;
    let manifest = BundleManifest::load(&path).ok();
    let kind = manifest
        .as_ref()
        .map_or(PluginKind::Native, |manifest| manifest.kind);
    let name = manifest.as_ref().map_or_else(
        || job.id.clone(),
        |manifest| {
            if manifest.name.is_empty() {
                job.id.clone()
            } else {
                manifest.name.clone()
            }
        },
    );
    Ok(InstalledOutcome {
        id: job.id.clone(),
        name,
        version: job.version.clone(),
        kind,
        path,
    })
}

// ── 一键安装（按 id）与依赖解析 ────────────────────────────────────

impl Store {
    /// i：打开一键安装框，默认带上当前选中插件的 id（手敲 id 也行）。
    fn open_install_dialog(&mut self) {
        if self.busy {
            self.set_status(Status::Working("安装进行中：等这一次结束再操作".to_owned()));
            return;
        }
        if self.registry_urls.is_empty() {
            self.fail(
                "商店未配置：在 fuyubot.toml 写 [plugins].registry_urls（旧 registry_url 仍兼容），再按 r 重试",
            );
            return;
        }
        if self.index.is_none() {
            self.load_index();
            self.fail("索引还没加载好：等它拉完（或按 r）再按 i");
            return;
        }
        let prefill = self
            .selected_plugin()
            .filter(|plugin| !plugin.installed_only)
            .map(|plugin| plugin.id.clone())
            .unwrap_or_default();
        self.install_dialog = Some(InstallDialog::new(prefill));
        self.set_status(Status::Working(
            "按 id 安装：输入插件 id（可写前缀，唯一就够），Enter 算依赖，Esc 取消".to_owned(),
        ));
    }

    /// 一键安装框开着时的按键：编辑 id、Enter 提交、Esc 关掉。
    fn handle_install_key(&mut self, key: KeyEvent) -> StoreKey {
        let mut submit = false;
        {
            let Some(dialog) = self.install_dialog.as_mut() else {
                return StoreKey::Ignored;
            };
            match key.code {
                KeyCode::Esc => {
                    self.install_dialog = None;
                    self.set_status(Status::Idle);
                    return StoreKey::Consumed;
                }
                KeyCode::Enter => submit = true,
                KeyCode::Backspace => dialog.backspace(),
                KeyCode::Delete => dialog.delete(),
                KeyCode::Left => dialog.cursor = dialog.cursor.saturating_sub(1),
                KeyCode::Right => {
                    dialog.cursor = (dialog.cursor + 1).min(dialog.input.chars().count());
                }
                KeyCode::Home => dialog.cursor = 0,
                KeyCode::End => dialog.cursor = dialog.input.chars().count(),
                KeyCode::Char(character) if !character.is_control() => dialog.insert(character),
                _ => {}
            }
        }
        if submit {
            let input = self
                .install_dialog
                .as_ref()
                .map(|dialog| dialog.input.clone())
                .unwrap_or_default();
            self.install_dialog = None;
            self.submit_install(&input, false);
        }
        StoreKey::Consumed
    }

    /// 按名字找索引里的条目：精确 id → id 前缀（唯一）→ 名称包含（唯一）。
    fn find_plugin(&self, query: &str) -> Result<IndexPlugin, String> {
        let query = query.trim();
        if query.is_empty() {
            return Err("先写一个插件 id（列表里选中一项再按 i 会帮你填好）".to_owned());
        }
        let Some(index) = self.index.as_ref() else {
            return Err("索引还没加载好：等它拉完（或按 r）再试".to_owned());
        };
        if let Some(plugin) = index
            .plugins
            .iter()
            .find(|plugin| !plugin.installed_only && plugin.id == query)
        {
            return Ok(self.full_plugin(plugin));
        }
        let lower = query.to_ascii_lowercase();
        let prefix: Vec<&IndexPlugin> = index
            .plugins
            .iter()
            .filter(|plugin| {
                !plugin.installed_only && plugin.id.to_ascii_lowercase().starts_with(&lower)
            })
            .collect();
        if prefix.len() == 1 {
            return Ok(self.full_plugin(prefix[0]));
        }
        if prefix.len() > 1 {
            let names = prefix
                .iter()
                .take(6)
                .map(|plugin| plugin.id.clone())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "{query} 能对上多个插件：{names}——写全 id（或按 / 搜索后 Enter）"
            ));
        }
        let by_name: Vec<&IndexPlugin> = index
            .plugins
            .iter()
            .filter(|plugin| {
                !plugin.installed_only && plugin.name.to_ascii_lowercase().contains(&lower)
            })
            .collect();
        if by_name.len() == 1 {
            return Ok(self.full_plugin(by_name[0]));
        }
        if by_name.len() > 1 {
            return Err(format!(
                "{query} 对上 {} 个名称相近的插件：写全 id（按 / 搜索看 id）",
                by_name.len()
            ));
        }
        Err(format!(
            "索引里没有 {query}：按 / 搜索确认 id，或按 r 重拉索引"
        ))
    }

    /// 某个服务名是哪个插件提供的：已装包的 manifest 优先，其次已拉下来的分片。
    fn provider_of(&self, name: &str) -> Option<String> {
        // 依赖名本身就是插件 id（已装）时直接认。
        if self.installed.iter().any(|item| item.id == name) {
            return Some(name.to_owned());
        }
        if let Some(installed) = self
            .installed
            .iter()
            .find(|item| item.provides.iter().any(|service| service == name))
        {
            return Some(installed.id.clone());
        }
        // 明细分片里有就认分片，否则看轻索引自带的版本表（schema 1 条目）。
        self.details
            .values()
            .find(|plugin| {
                plugin
                    .versions
                    .iter()
                    .any(|version| version.provides.iter().any(|service| service == name))
            })
            .map(|plugin| plugin.id.clone())
            .or_else(|| {
                self.index.as_ref().and_then(|index| {
                    index
                        .plugins
                        .iter()
                        .find(|plugin| {
                            plugin.versions.iter().any(|version| {
                                version.provides.iter().any(|service| service == name)
                            })
                        })
                        .map(|plugin| plugin.id.clone())
                })
            })
    }

    /// 一个依赖名对应的索引条目：id 直接命中，或「提供这个服务的插件」。
    fn resolve_dependency(&self, name: &str) -> Result<IndexPlugin, String> {
        let Some(index) = self.index.as_ref() else {
            return Err("索引还没加载好".to_owned());
        };
        if let Some(plugin) = index.plugins.iter().find(|plugin| plugin.id == name) {
            return Ok(self.full_plugin(plugin));
        }
        if let Some(id) = self.provider_of(name) {
            if let Some(plugin) = index.plugins.iter().find(|plugin| plugin.id == id) {
                return Ok(self.full_plugin(plugin));
            }
            return Err(format!("{name} 由已安装的 {id} 提供，但索引里没有它"));
        }
        Err(format!(
            "索引里没有提供 {name} 的插件（按 / 搜名字确认，或让作者在 plugin.json 里声明 provides）"
        ))
    }

    /// 把「装这个」翻译成「按顺序装这些」：依赖在前、被依赖的在后，已装过的跳过。
    fn build_install_plan(&self, primary: &IndexPlugin) -> Result<InstallPlan, String> {
        let mut plan = InstallPlan::new(primary);
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        self.visit_for_plan(primary, true, &mut plan, &mut seen)?;
        if plan.jobs.is_empty() {
            return Err(format!("{} 已经装好了：换版本按 v，卸载按 x", primary.name));
        }
        Ok(plan)
    }

    /// 深度优先后序：先把依赖推进 jobs，再推自己。
    fn visit_for_plan(
        &self,
        plugin: &IndexPlugin,
        hard: bool,
        plan: &mut InstallPlan,
        seen: &mut std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        if !seen.insert(plugin.id.clone()) {
            return Ok(());
        }
        if plugin.versions.is_empty() && !plugin.detail.trim().is_empty() {
            return Err(format!(
                "{} 的版本信息还没拉下来：按 r 刷新索引后再试（明细在 {}）",
                plugin.name, plugin.detail
            ));
        }
        let version = self.target_version(plugin, ABI_VERSION)?.clone();
        // 依赖先走：硬依赖失败就整条装不了；软依赖失败只提醒。
        for (hard, names) in [
            (true, version.depends.clone()),
            (false, version.optional_depends.clone()),
        ] {
            for name in names {
                match self.resolve_dependency(&name) {
                    Ok(dependency) => {
                        let installed = self.installed(&dependency.id).is_some();
                        plan.deps.push(DepPlan {
                            name: name.clone(),
                            hard,
                            state: if installed {
                                DepState::Provided {
                                    by: dependency.id.clone(),
                                }
                            } else {
                                DepState::Installable {
                                    id: dependency.id.clone(),
                                    latest: dependency
                                        .latest
                                        .clone()
                                        .unwrap_or_else(|| "?".to_owned()),
                                }
                            },
                        });
                        // 软依赖装不上不影响主插件：失败由安装报告里标成「软失败」。
                        let _ = self.visit_for_plan(&dependency, hard, plan, seen);
                    }
                    Err(reason) => plan.deps.push(DepPlan {
                        name: name.clone(),
                        hard,
                        state: DepState::Unavailable { reason },
                    }),
                }
            }
        }
        match self.installed(&plugin.id) {
            Some(installed) if installed.version == version.version => {
                if plugin.id != plan.primary_id {
                    plan.skipped.push(plugin.id.clone());
                }
            }
            _ => {
                let job = self.resolve_job(plugin, &version, hard)?;
                plan.jobs.push(job);
            }
        }
        Ok(())
    }

    /// 一个版本装得了吗（yanked / ABI / 平台 / https / sha256）——装不了就返回原因。
    fn resolve_job(
        &self,
        plugin: &IndexPlugin,
        version: &IndexVersion,
        hard: bool,
    ) -> Result<InstallJob, String> {
        if let Some(reason) = version_blocker(version, ABI_VERSION) {
            return Err(format!(
                "{} {} 装不了：{reason}",
                plugin.name, version.version
            ));
        }
        let Some((platform, asset)) = select_asset(version) else {
            return Err(format!(
                "{} {} 没有当前平台（{}）的安装包，也没有 any 回退",
                plugin.name,
                version.version,
                current_platform()
            ));
        };
        if !is_https(&asset.url) {
            return Err(format!(
                "{} {} 的下载地址不是 https（{:?}）：拒绝明文下载",
                plugin.name, version.version, asset.url
            ));
        }
        let sha256 = asset.sha256.trim().to_owned();
        if sha256.is_empty() {
            return Err(format!(
                "{} {} 的索引条目没有 sha256：没有校验值就不装",
                plugin.name, version.version
            ));
        }
        check_id(&plugin.id)?;
        Ok(InstallJob {
            id: plugin.id.clone(),
            version: version.version.clone(),
            platform: platform.to_owned(),
            url: asset.url.clone(),
            sha256,
            hard,
        })
    }

    /// 算依赖并决定下一步：没有要连带装的就直接开始，有就把计划摆出来等人确认。
    fn submit_install(&mut self, query: &str, preview_only: bool) {
        if self.busy {
            self.set_status(Status::Working("安装进行中：等这一次结束再操作".to_owned()));
            return;
        }
        if self.registry_urls.is_empty() {
            self.fail(
                "商店未配置：在 fuyubot.toml 写 [plugins].registry_urls（旧 registry_url 仍兼容），再按 r 重试",
            );
            return;
        }
        let plugin = match self.find_plugin(query) {
            Ok(plugin) => plugin,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        if plugin.versions.is_empty() && !plugin.detail.trim().is_empty() {
            let id = plugin.id.clone();
            self.request_detail(&id);
            self.set_status(Status::Working(format!(
                "正在读取 {} 的版本信息…（拉完再按一次 Enter / i）",
                plugin.name
            )));
            return;
        }
        let plan = match self.build_install_plan(&plugin) {
            Ok(plan) => plan,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        let needs_confirm = plan.jobs.len() > 1 || !plan.missing_hard().is_empty();
        if preview_only || needs_confirm {
            let summary = plan.summary();
            self.set_status(Status::Working(summary));
            self.pending_install = Some(plan);
            return;
        }
        self.start_install_plan(plan);
    }

    /// Enter（有 pending 计划时）：把计划里的包按顺序装下去。
    fn start_pending_install(&mut self) {
        let Some(plan) = self.pending_install.take() else {
            return;
        };
        self.start_install_plan(plan);
    }

    /// 起安装线程：按计划顺序装，依赖在前；任何一个失败即中止后面。
    fn start_install_plan(&mut self, plan: InstallPlan) {
        let labels = plan
            .jobs
            .iter()
            .map(InstallJob::label)
            .collect::<Vec<_>>()
            .join(" → ");
        self.busy = true;
        self.pending_install = None;
        self.set_status(Status::Working(format!(
            "开始安装 {labels}（{} 个包）…",
            plan.jobs.len()
        )));
        let tx = self.tx.clone();
        let plugin_dir = self.plugin_dir.clone();
        let jobs = plan.jobs.clone();
        let deps = plan.deps.clone();
        let primary = plan.primary_id.clone();
        let spawned = thread::Builder::new()
            .name("fuyubot-store-install".to_owned())
            .spawn(move || {
                let report = run_install_plan(&tx, &primary, &jobs, &deps, &plugin_dir);
                let _ = tx.send(Event::Installed(report));
            });
        if let Err(error) = spawned {
            self.busy = false;
            self.fail(format!("起不了安装线程：{error}（重启面板再试）"));
        }
    }

    /// 拉某个插件的明细分片（一键安装解析依赖前要用到版本表）。
    fn request_detail(&mut self, id: &str) {
        self.enqueue_detail(id, false);
        self.start_queued_details();
    }
}

// ── 纯函数（可单测）───────────────────────────────────────────────

/// 一个版本为什么装不了；`None` = 能装。
///
/// **ABI 检查属于「选择」而不是「安装」**：宿主 ABI 6 遇到只支持 ABI 7 的最新版，
/// 要回退到仍支持 6 的旧版本，而不是先选最新再在安装前拒绝（那会让低版本宿主
/// 永远看到「需要更新的宿主」，明明索引里就有能跑的旧版本）。
fn version_blocker(version: &IndexVersion, host_abi: u32) -> Option<String> {
    if version.yanked {
        return Some("已下架".to_owned());
    }
    if let Some(abi) = version.abi {
        if abi > host_abi {
            return Some(format!("需要 ABI {abi}，本宿主是 {host_abi}"));
        }
    }
    if select_asset(version).is_none() {
        return Some(format!(
            "没有 {} 的包（也没有 any 回退）",
            current_platform()
        ));
    }
    None
}

/// 选版本：优先 `latest`，但它必须**装得了**（未 yanked / ABI 够 / 有本平台包）；
/// 否则按索引顺序往回找最新的可用版本。`versions` 的顺序约定为版本号升序。
fn select_version(plugin: &IndexPlugin, host_abi: u32) -> Result<&IndexVersion, String> {
    if plugin.versions.is_empty() {
        return Err(format!(
            "{} 的条目里没有版本信息（明细还没拉下来，或索引条目坏了）：按 r 重试",
            plugin.name
        ));
    }
    let latest = plugin
        .latest
        .as_deref()
        .map(str::trim)
        .filter(|latest| !latest.is_empty());
    if let Some(latest) = latest {
        if let Some(version) = plugin.versions.iter().find(|version| {
            version.version == latest && version_blocker(version, host_abi).is_none()
        }) {
            return Ok(version);
        }
    }
    if let Some(version) = plugin
        .versions
        .iter()
        .rev()
        .find(|version| version_blocker(version, host_abi).is_none())
    {
        return Ok(version);
    }
    Err(unavailable_reason(plugin, host_abi))
}

/// 一个可用版本都没有时，把原因说到能让人行动（升级宿主 / 换平台 / 等新版本）。
fn unavailable_reason(plugin: &IndexPlugin, host_abi: u32) -> String {
    if plugin.versions.iter().all(|version| version.yanked) {
        return format!(
            "{} 没有未下架的版本（yanked 的不能装）：等上架方发布新版本",
            plugin.name
        );
    }
    let newest_abi = plugin
        .versions
        .iter()
        .filter(|version| !version.yanked)
        .filter_map(|version| version.abi)
        .filter(|abi| *abi > host_abi)
        .min();
    if let Some(abi) = newest_abi {
        return format!(
            "{} 的可用版本都要求 ABI ≥ {abi}，本宿主是 {host_abi}：升级 fuyubot 后再装，或等作者发兼容版本",
            plugin.name
        );
    }
    format!(
        "{} 没有 {}（或 any）的安装包：让作者补这个平台的包",
        plugin.name,
        current_platform()
    )
}

/// 选资产：`current_platform()` 精确匹配 → `any` 回退；都没有 = 这个平台装不了。
pub(crate) fn select_asset(version: &IndexVersion) -> Option<(&str, &Asset)> {
    let platform = current_platform();
    if let Some((key, asset)) = version.assets.get_key_value(platform) {
        return Some((key.as_str(), asset));
    }
    version
        .assets
        .get_key_value("any")
        .map(|(key, asset)| (key.as_str(), asset))
}

/// 校验 sha256（大小写不敏感；索引里空着 = 拒绝安装）。
pub(crate) fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let expected = expected_hex.trim();
    if expected.is_empty() {
        return Err("索引里没有 sha256：没有校验值就不装（找上架方补上）".to_owned());
    }
    if expected.len() != 64
        || !expected
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err(format!(
            "索引里的 sha256 {expected:?} 不是 64 位十六进制：口径不对，找上架方核对"
        ));
    }
    let actual = hex_lower(&Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!(
            "sha256 不匹配：索引写 {expected}，实际下载到 {actual}\
             （文件被篡改或下载不完整；按 r 重试，仍不对就找上架方）"
        ))
    }
}

/// 从内存里的 zip 装一个包，返回落盘目录。
///
/// 流程与安全检查（契约 §7 / 任务书）：
/// 1. 解开到 `plugin_dir/.staging/<id>/`（`extract_zip` 里防 zip-slip / 符号链接 / zip bomb）；
/// 2. 用 [`BundleManifest`] 再校验一次 `id` / `version` / `entry`；
/// 3. 目标 = `plugin_dir/<id>/`（native）或 `plugin_dir/scripts/<id>/`（python / js）；
/// 4. 目标已存在（升级 / 降级 / 换版本）→ 旧目录先挪到 `.backup/`，**失败可还原**；
/// 5. `fs::rename(staging, dest)`；成功 / 失败都清掉 staging。
pub(crate) fn install_from_bytes(
    bytes: &[u8],
    expected_id: &str,
    expected_version: &str,
    plugin_dir: &Path,
) -> Result<PathBuf, String> {
    check_id(expected_id)?;
    if expected_version.trim().is_empty() {
        return Err("索引里没有版本号：拒绝安装（索引条目坏了，找上架方）".to_owned());
    }
    let staging = plugin_dir.join(STAGING_DIR).join(expected_id);
    // 上一趟的残留先清掉：不清会让解压和后面的 rename 撞在半个包上。
    cleanup(&staging);

    let outcome = (|| -> Result<PathBuf, String> {
        std::fs::create_dir_all(&staging).map_err(|error| {
            format!(
                "建暂存目录 {} 失败：{error}（检查插件目录权限）",
                staging.display()
            )
        })?;
        extract_zip(bytes, &staging)?;

        let manifest = BundleManifest::load(&staging).map_err(|error| {
            format!("包里的 plugin.json 不合法：{error}（这不是你的问题，找上架方）")
        })?;
        if manifest.id != expected_id {
            return Err(format!(
                "包的 id 是 {:?}，索引写的是 {expected_id:?}：拒绝安装（上架方把包配错了）",
                manifest.id
            ));
        }
        if manifest.version != expected_version {
            return Err(format!(
                "包的版本是 {:?}，索引写的是 {expected_version:?}：拒绝安装（上架方把包配错了）",
                manifest.version
            ));
        }
        // 入口必须存在、且在包内（symlink 也带不出去）；顺带再核一次平台。
        manifest.validate(&staging).map_err(|error| {
            format!("包里的入口 / 平台不可用：{error}（包不完整或不是给这个平台的，找上架方重发）")
        })?;

        let dest = if manifest.kind.is_script() {
            plugin_dir.join(SCRIPTS_DIR).join(expected_id)
        } else {
            plugin_dir.join(expected_id)
        };
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!("建 {} 失败：{error}（检查插件目录权限）", parent.display())
            })?;
        }
        if dest.exists() {
            // 换版本：旧包留一份到 `.backup/`（只留最近一次，够回滚一步）。
            let backup = backup_path(plugin_dir, &dest);
            cleanup(&backup);
            if let Some(parent) = backup.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("建备份目录 {} 失败：{error}", parent.display()))?;
            }
            std::fs::rename(&dest, &backup).map_err(|error| {
                format!(
                    "把旧版本挪到 {} 失败：{error}\
                     （实例还在跑、DLL 被占用：Esc 回插件页按 x 停实例；商店页的 x 是卸载）",
                    backup.display()
                )
            })?;
            if let Err(error) = std::fs::rename(&staging, &dest) {
                // 新包没到位：旧版本放回去，别留下一个空插件目录。
                let restored = std::fs::rename(&backup, &dest).is_ok();
                return Err(format!(
                    "把新版本挪到 {} 失败：{error}{}",
                    dest.display(),
                    if restored {
                        "（旧版本已还原）"
                    } else {
                        "（旧版本还原也失败了，备份还在 .backup/ 里，别手动删）"
                    }
                ));
            }
        } else {
            std::fs::rename(&staging, &dest).map_err(|error| {
                format!(
                    "把包挪到 {} 失败：{error}（被杀软 / 占用挡住了；关掉占用再试）",
                    dest.display()
                )
            })?;
        }
        Ok(dest)
    })();

    // 成功时 staging 已经被 rename 走；失败时把半成品清掉，别让下次误用。
    cleanup(&staging);
    outcome
}

/// 某个已安装目录对应的备份路径：`<plugin_dir>/.backup/<相对路径>`。
///
/// 脚本插件是 `.backup/scripts/<id>`，原生是 `.backup/<id>`——保持镜像结构，
/// 回滚时不用再猜 kind。
fn backup_path(plugin_dir: &Path, dest: &Path) -> PathBuf {
    let relative = dest.strip_prefix(plugin_dir).unwrap_or(Path::new(""));
    plugin_dir.join(BACKUP_DIR).join(relative)
}

/// 把 zip 解开到 `dest`，只接受「安全的名字 + 普通文件 / 目录」。
///
/// 安全规则（契约 §7）：
/// - `enclosed_name()`：拒绝绝对路径与能跑出目标目录的 `..`（zip-slip）；
/// - `unix_mode()` 的文件类型位只允许普通文件 / 目录，符号链接与 FIFO 之类一律拒绝；
/// - 路径段拒绝 Windows 保留名 / 尾点 / 尾空格 / `:`（ADS），条目名做大小写折叠查重；
/// - 文件数 ≤ 2000、解压后总大小 ≤ 200MB（边写边数，不信任头里写的大小）。
pub(crate) fn extract_zip(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("插件包不是合法的 zip：{error}（重新下载；仍然坏就找上架方）"))?;
    // 粗筛：条目（含目录）太多就根本不进循环；真正的「文件数」在下面按文件数。
    if archive.len() > EXTRACT_MAX_FILES * 2 {
        return Err(format!(
            "插件包里有 {} 个条目，超过上限：拒绝解压（找上架方精简包内容）",
            archive.len()
        ));
    }
    std::fs::create_dir_all(dest)
        .map_err(|error| format!("建暂存目录 {} 失败：{error}", dest.display()))?;

    let mut total: u64 = 0;
    let mut files = 0usize;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| {
            format!("读插件包第 {index} 个条目失败：{error}（包损坏，重新下载）")
        })?;
        // zip 9 起 `name()` 返回 `Result<Cow<str>>`：名字不是合法 UTF-8 时直接拒绝，
        // 而不是退回有损转换——名字本身参与下面的路径校验与错误提示。
        let name = entry
            .name()
            .map(|name| name.into_owned())
            .map_err(|error| {
                format!("读插件包第 {index} 个条目的名字失败：{error}（不是合法 UTF-8，拒绝解压）")
            })?;
        // zip 9 起 `enclosed_name()` 自己会挡掉更多东西（Windows 上的保留设备名、尾点 /
        // 尾空格、`:` 数据流，以及 zip-slip），一律返回 `None`。为了保住「为什么被拒」的
        // 具体原因（也为了 Linux 与 Windows 上的提示一致），这里按同一套规则重判原始名字。
        let Some(relative) = entry.enclosed_name() else {
            let raw = Path::new(&name);
            let slash = name.replace('\\', "/");
            let escapes = slash.starts_with('/')
                || raw
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir));
            if escapes {
                return Err(format!(
                    "插件包里的条目 {name:?} 是绝对路径或含 `..`（zip-slip），拒绝解压"
                ));
            }
            if let Err(reason) = validate_entry_path(raw) {
                return Err(format!("插件包里的条目 {name:?} {reason}，拒绝解压"));
            }
            return Err(format!(
                "插件包里的条目 {name:?} 不是安全的相对路径，拒绝解压"
            ));
        };
        if relative.as_os_str().is_empty() {
            continue;
        }
        // Windows 文件系统大小写不敏感：`bin/x.dll` 与 `BIN/X.DLL` 解压后是同一个文件，
        // 后一个会静默覆盖前一个。不同分隔符写法也归一化后再比。
        let key = relative.to_string_lossy().replace('\\', "/").to_lowercase();
        if !seen.insert(key) {
            return Err(format!(
                "插件包里的条目 {name:?} 与前面的条目只差大小写 / 分隔符：\
                 Windows 上会互相覆盖，拒绝解压"
            ));
        }
        validate_entry_path(&relative)
            .map_err(|reason| format!("插件包里的条目 {name:?} {reason}，拒绝解压"))?;
        // 文件类型位：0（没写 unix mode）与 0o100000（普通文件）放行，目录单独处理，
        // 其余（0o120000 符号链接、FIFO、设备节点…）一律拒绝。
        let is_dir = entry.is_dir();
        let file_type = entry.unix_mode().unwrap_or(0) & 0o170000;
        if !is_dir && file_type != 0 && file_type != 0o100000 {
            return Err(format!(
                "插件包里的条目 {name:?} 是符号链接或特殊文件，拒绝解压"
            ));
        }
        let path = dest.join(&relative);
        if !path.starts_with(dest) {
            // `enclosed_name` 已经挡住了，这里是冗余防线：真的走到这说明实现被改坏了。
            return Err(format!(
                "插件包里的条目 {name:?} 解析后跑到目标目录之外，拒绝解压"
            ));
        }
        if is_dir {
            std::fs::create_dir_all(&path)
                .map_err(|error| format!("建目录 {} 失败：{error}", path.display()))?;
            continue;
        }
        files += 1;
        if files > EXTRACT_MAX_FILES {
            return Err(format!(
                "插件包里的文件超过 {EXTRACT_MAX_FILES} 个：拒绝解压（找上架方精简包内容）"
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("建目录 {} 失败：{error}", parent.display()))?;
        }
        let mut out = std::fs::File::create(&path)
            .map_err(|error| format!("写 {} 失败：{error}", path.display()))?;
        copy_entry(&mut entry, &mut out, &mut total, &name)?;
    }
    Ok(())
}

/// 逐段校验解压路径：拒绝 Windows 保留名、尾点 / 尾空格、`:`（NTFS 数据流）。
///
/// 这些名字在 Linux 上能建出来、到 Windows 上会失败或静默改名；插件包要跨平台，
/// 所以统一在解压前拒绝，别让「同一份包在作者机器上好好的」变成用户侧故障。
fn validate_entry_path(relative: &Path) -> Result<(), &'static str> {
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            return Err("含非普通路径段");
        };
        let text = part.to_string_lossy();
        if text.ends_with('.') || text.ends_with(' ') {
            return Err("的路径段以点或空格结尾（Windows 会静默改名）");
        }
        if text.contains(':') {
            return Err("的路径段含 `:`（盘符 / NTFS 数据流）");
        }
        let stem = text.split('.').next().unwrap_or_default();
        if is_windows_reserved_name(stem) {
            return Err("是 Windows 保留设备名");
        }
    }
    Ok(())
}

/// `CON` / `NUL` / `COM1..9` / `LPT1..9`（大小写不敏感，`CON.txt` 同样非法）。
fn is_windows_reserved_name(segment: &str) -> bool {
    let upper = segment.trim().to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && bytes[3].is_ascii_digit()
        && bytes[3] != b'0'
}

// ── 网络 ───────────────────────────────────────────────────────────

/// 拉索引（后台线程入口）：≤ 8MB，解析后用 [`parse_index`] 校验 schema。
///
/// 带 `If-None-Match` 时服务器可能回 304——那不是错误，返回 `Ok(None)` 表示缓存仍有效。
fn fetch_index(url: &str, etag: Option<&str>, cache_dir: &Path) -> Result<Option<Index>, String> {
    if !is_https(url) {
        return Err(format!(
            "索引地址 {url:?} 不是 https：拒绝明文拉取（改成 https，或按 r 重试）"
        ));
    }
    let mut request = http_agent().get(url);
    if let Some(etag) = etag {
        request = request.header("If-None-Match", etag);
    }
    let mut response = match request.call() {
        Ok(response) => response,
        Err(error) => return Err(http_error("索引地址", url, error)),
    };
    // ⚠️ 304 是**正常响应**，不会变成 `Error::StatusCode`：ureq 3 只把 4xx / 5xx 当错误
    // （`run.rs`：`is_client_error() || is_server_error()`），304 带着空 body 走 Ok 分支。
    // 所以必须**先看状态码再读 body**——否则空 body 掉进 `parse_index`，报成
    // 「索引不是合法 JSON：EOF while parsing a value at line 1 column 0」（2026 实测）。
    let status = response.status().as_u16();
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .body_mut()
        .with_config()
        .limit(INDEX_MAX_BYTES)
        .read_to_vec()
        .map_err(|error| {
            format!(
                "读索引内容失败：{error}（上限 {}，索引太大或连接断了；按 r 重试）",
                human_bytes(INDEX_MAX_BYTES)
            )
        })?;
    let Some(bytes) = payload_or_not_modified(status, bytes, "索引地址", url)? else {
        return Ok(None);
    };
    let index = parse_index(&bytes)?;
    write_cache(cache_dir, url, &bytes, etag.as_deref());
    Ok(Some(index))
}

/// HTTP 304 的数值（`http::StatusCode::NOT_MODIFIED`，这里不引 http 依赖）。
const HTTP_NOT_MODIFIED: u16 = 304;

/// 把「响应体」翻成可解析的内容，或者一个说人话的错误。
///
/// 三种情况都必须分开：
/// - **304**：`If-None-Match` 命中了，缓存仍有效，返回 `Ok(None)`；
/// - **非 2xx**（3xx 漏过来的、或者关掉 `http_status_as_error` 时）：报状态码，别拿去当 JSON；
/// - **0 字节**：服务器 / CDN 这次没给内容。绝不能交给 `serde_json`——它只会吐出
///   `EOF while parsing a value at line 1 column 0`，既不像错误也不指出下一步
///   （2026 用户报的就是这条）。
fn payload_or_not_modified(
    status: u16,
    bytes: Vec<u8>,
    what: &str,
    url: &str,
) -> Result<Option<Vec<u8>>, String> {
    if status == HTTP_NOT_MODIFIED {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        return Err(format!(
            "{what} {url} 返回 HTTP {status}（不是 2xx / 304：地址错了 / 被重定向到登录页 / 服务端故障；按 r 重试或找上架方）"
        ));
    }
    if bytes.is_empty() {
        return Err(format!(
            "{what} {url} 返回了 0 字节（HTTP {status}）：服务器 / CDN 这次没给内容（空文件、被代理截断或缓存还没生成）；按 r 重试，反复这样就要找上架方"
        ));
    }
    Ok(Some(bytes))
}

/// 解析索引 JSON 并确认 schema 是本宿主认识的（1 = 全量，2 = 轻列表 + 分片）。
fn parse_index(bytes: &[u8]) -> Result<Index, String> {
    // 空输入走到 serde 只会得到「EOF while parsing a value at line 1 column 0」，
    // 看不出是「服务器没给内容」；在入口就说清楚（`payload_or_not_modified` 是主防线）。
    if bytes.is_empty() {
        return Err(
            "索引是空的（0 字节，不是 JSON）：服务器 / CDN 这次没给内容；按 r 重试".to_owned(),
        );
    }
    let index: Index = serde_json::from_slice(bytes)
        .map_err(|error| format!("索引不是合法 JSON：{error}（对照文档站「插件商店」的字段表）"))?;
    if index.schema != INDEX_SCHEMA_LEGACY && index.schema != INDEX_SCHEMA_SHARDED {
        return Err(format!(
            "索引的 schema 是 {}，本宿主只认 {INDEX_SCHEMA_LEGACY} / {INDEX_SCHEMA_SHARDED}：\
             升级宿主，或换一份兼容的索引",
            index.schema
        ));
    }
    Ok(index)
}

/// 给索引条目打上来源标记；明细 URL 后续要相对这个地址解析。
fn index_with_source(mut index: Index, url: &str) -> Index {
    for plugin in &mut index.plugins {
        plugin.source_url = Some(url.to_owned());
    }
    index
}

/// 只比较能解析的语义版本；完全相等的非语义版本仍视为同版。
fn compare_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    let left = left.trim();
    let right = right.trim();
    if left == right {
        return Some(std::cmp::Ordering::Equal);
    }
    let parse =
        |raw: &str| Version::parse(raw.trim().trim_start_matches(|ch| ch == 'v' || ch == 'V')).ok();
    match (parse(left), parse(right)) {
        (Some(left), Some(right)) => Some(left.cmp(&right)),
        _ => None,
    }
}

/// 拉一个插件明细分片（schema 2）：`{"schema":2,"plugin":{…}}`。
///
/// `expected_id` 必须和分片里的 id 一致：分片是外部数据，不能让它把「另一个插件」
/// 的版本表挂到当前条目上。
fn fetch_detail(url: &str, expected_id: &str) -> Result<IndexPlugin, String> {
    let bytes = fetch_bytes(url, SHARD_MAX_BYTES, "插件明细")?;
    let shard: Shard = serde_json::from_slice(&bytes).map_err(|error| {
        format!("插件明细不是合法 JSON：{error}（上架方的分片坏了，找他们重发）")
    })?;
    if shard.schema != INDEX_SCHEMA_SHARDED {
        return Err(format!(
            "插件明细的 schema 是 {}，本宿主只认 {INDEX_SCHEMA_SHARDED}：升级宿主",
            shard.schema
        ));
    }
    if shard.plugin.id != expected_id {
        return Err(format!(
            "插件明细的 id 是 {:?}，索引写的是 {expected_id:?}：上架方把分片配错了",
            shard.plugin.id
        ));
    }
    Ok(shard.plugin)
}

/// 明细分片地址：完整 https URL 原样用；绝对路径接索引的 origin；其余按索引目录拼。
fn resolve_detail_url(index_url: &str, detail: &str) -> Result<String, String> {
    let detail = detail.trim();
    if detail.is_empty() {
        return Err("索引条目没写明细地址（schema 2 的 detail）".to_owned());
    }
    if detail.to_ascii_lowercase().starts_with("https://") {
        return Ok(detail.to_owned());
    }
    if detail.contains("://") || detail.starts_with("//") {
        return Err(format!("明细地址只允许 https 或相对路径：{detail:?}"));
    }
    if detail.split('/').any(|part| part == "..") {
        return Err(format!("明细地址不许带 `..`：{detail:?}"));
    }
    if !is_https(index_url) {
        return Err(format!("索引地址不是 https：{index_url:?}"));
    }
    let base = index_url.trim();
    let origin_end = base.find("://").map_or(0, |position| position + 3);
    if detail.starts_with('/') {
        let origin_end = base[origin_end..]
            .find('/')
            .map_or(base.len(), |offset| origin_end + offset);
        return Ok(format!("{}{}", &base[..origin_end], detail));
    }
    let directory_end = base.rfind('/').filter(|position| *position >= origin_end);
    match directory_end {
        Some(end) => Ok(format!("{}/{}", &base[..end], detail)),
        None => Ok(format!("{base}/{detail}")),
    }
}

/// 读一个受限大小的文本响应（索引 / 明细分片共用）。
fn fetch_bytes(url: &str, limit: u64, label: &str) -> Result<Vec<u8>, String> {
    if !is_https(url) {
        return Err(format!("{label}地址 {url:?} 不是 https：拒绝明文拉取"));
    }
    let mut response = http_agent()
        .get(url)
        .call()
        .map_err(|error| http_error(label, url, error))?;
    let status = response.status().as_u16();
    let bytes = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|error| {
            format!(
                "读{label}失败：{error}（上限 {}，内容太大或连接断了）",
                human_bytes(limit)
            )
        })?;
    match payload_or_not_modified(status, bytes, label, url)? {
        Some(bytes) => Ok(bytes),
        // 这两个请求都不带 If-None-Match，正常不会有 304。
        None => Err(format!(
            "{label} {url} 返回 304（未修改）但本地没有它的缓存：按 r 重试"
        )),
    }
}

// ── 本地缓存（索引 + ETag）────────────────────────────────────────

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CacheMeta {
    url: String,
    #[serde(default)]
    etag: Option<String>,
}

fn cache_paths(cache_dir: &Path, url: &str) -> (PathBuf, PathBuf) {
    let key = hex_lower(&Sha256::digest(url.as_bytes()));
    let source_dir = cache_dir.join(key);
    (
        source_dir.join("index.json"),
        source_dir.join("index.meta.json"),
    )
}

/// 读缓存里的索引；没有 / 坏了 / 属于别的商城就当没有（缓存永远不是权威）。
fn read_cached_index(cache_dir: &Path, url: &str) -> Option<Index> {
    let (body, meta) = cache_paths(cache_dir, url);
    let meta: CacheMeta = serde_json::from_slice(&std::fs::read(meta).ok()?).ok()?;
    if meta.url != url {
        return None;
    }
    let bytes = std::fs::read(body).ok()?;
    parse_index(&bytes).ok()
}

/// 读缓存里的 ETag；URL 对不上（换过商城）就不复用，免得拿别家的校验值。
fn read_cache_etag(cache_dir: &Path, url: &str) -> Option<String> {
    let (body, meta) = cache_paths(cache_dir, url);
    if !body.is_file() {
        return None;
    }
    let bytes = std::fs::read(meta).ok()?;
    let meta: CacheMeta = serde_json::from_slice(&bytes).ok()?;
    if meta.url != url {
        return None;
    }
    meta.etag.filter(|etag| !etag.trim().is_empty())
}

/// 清掉某个源的本地索引缓存（缓存坏了、或 304 无缓存重试前用）。
fn clear_cache(cache_dir: &Path, url: &str) {
    let (body, meta) = cache_paths(cache_dir, url);
    let _ = std::fs::remove_file(body);
    let _ = std::fs::remove_file(meta);
}

/// 原始字节落盘（写 .tmp 再 rename，别让半截文件被下次启动当成索引）。
fn write_cache(cache_dir: &Path, url: &str, body: &[u8], etag: Option<&str>) {
    let (body_path, meta_path) = cache_paths(cache_dir, url);
    let Some(source_dir) = body_path.parent() else {
        return;
    };
    if std::fs::create_dir_all(source_dir).is_err() {
        return;
    }
    let tmp = source_dir.join("index.json.tmp");
    if std::fs::write(&tmp, body).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, &body_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    let meta = CacheMeta {
        url: url.to_owned(),
        etag: etag.map(str::to_owned),
    };
    if let Ok(text) = serde_json::to_vec(&meta) {
        let tmp = source_dir.join("index.meta.json.tmp");
        if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &meta_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 下载插件包（≤ `limit`），边下边报进度。
fn download(tx: &Sender<Event>, label: &str, url: &str, limit: u64) -> Result<Vec<u8>, String> {
    if !is_https(url) {
        return Err(format!(
            "下载地址不是 https：{url}（拒绝明文下载，找上架方换成 https）"
        ));
    }
    let mut response = http_agent()
        .get(url)
        .call()
        .map_err(|error| http_error("下载地址", url, error))?;
    let total = response.body().content_length();
    if let Some(total) = total {
        if total > limit {
            return Err(format!(
                "插件包 {}，超过 {} 上限：拒绝下载（找上架方精简）",
                human_bytes(total),
                human_bytes(limit)
            ));
        }
    }
    let mut reader = response.body_mut().with_config().limit(limit).reader();
    let mut bytes: Vec<u8> = Vec::with_capacity(total.unwrap_or(0).min(limit) as usize);
    let mut buffer = [0u8; 64 * 1024];
    let mut shown_percent = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("下载中断：{error}（网络不稳；按 r 重试）"))?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() as u64 > limit {
            return Err(format!(
                "插件包超过 {} 上限：已中止下载（找上架方精简）",
                human_bytes(limit)
            ));
        }
        if let Some(total) = total.filter(|total| *total > 0) {
            let percent = (bytes.len() as u64 * 100 / total).min(100);
            if percent >= shown_percent + 5 || percent == 100 {
                shown_percent = percent;
                send_progress(
                    tx,
                    format!(
                        "下载 {label}：{} / {}（{percent}%）",
                        human_bytes(bytes.len() as u64),
                        human_bytes(total)
                    ),
                );
            }
        }
    }
    if let Some(total) = total {
        if bytes.len() as u64 != total {
            return Err(format!(
                "下载不完整：拿到 {} / {} 字节（按 r 重试）",
                bytes.len(),
                total
            ));
        }
    }
    Ok(bytes)
}

/// 统一的 HTTP 错误文案：状态码与网络问题分开说，都给出下一步。
fn http_error(what: &str, url: &str, error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => format!(
            "{what} {url} 返回 HTTP {code}（地址错了 / 需要登录 / 服务端故障；按 r 重试或找上架方）"
        ),
        other => {
            format!("连不上{what} {url}：{other}（检查网络 / 代理 / 系统时间，稍后按 r 重试）")
        }
    }
}

/// 带超时的 agent：**不用**整体超时，否则慢网上下 50MB 会被一刀切掉；
/// 连接 / 响应头 / body 分段计时，既有上限又不至于把正常的慢下载判死。
fn http_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_resolve(Some(HTTP_CONNECT_TIMEOUT))
            .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
            .timeout_recv_response(Some(HTTP_HEADER_TIMEOUT))
            .timeout_recv_body(Some(HTTP_BODY_TIMEOUT))
            .build(),
    )
}

fn send_progress(tx: &Sender<Event>, text: String) {
    let _ = tx.send(Event::Progress(text));
}

// ── 通道 / 已安装扫描 ─────────────────────────────────────────────

impl Store {
    fn drain_events(&mut self) {
        // 先收干净再处理：处理里会 `&mut self`，直接借用 `self.rx` 会和它打架。
        let events: Vec<Event> = std::iter::from_fn(|| self.rx.try_recv().ok()).collect();
        for event in events {
            self.handle_event(event);
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Index(results) => {
                self.loading_index = false;
                let mut updated = 0usize;
                let mut unchanged = 0usize;
                let mut errors = Vec::new();
                let mut retries = Vec::new();
                for IndexFetch { url, result } in results {
                    match result {
                        Ok(Some(index)) => {
                            self.index_retried_without_etag.remove(&url);
                            self.source_indices
                                .insert(url.clone(), index_with_source(index, &url));
                            updated += 1;
                        }
                        Ok(None) if self.source_indices.contains_key(&url) => unchanged += 1,
                        Ok(None) if self.index_retried_without_etag.contains(&url) => {
                            errors.push(format!(
                                "{url}: 服务器回了 304 但本地没有可用缓存（不带 ETag 重拉仍如此）"
                            ));
                        }
                        Ok(None) => {
                            self.index_retried_without_etag.insert(url.clone());
                            retries.push(url);
                        }
                        Err(error) => errors.push(format!("{url}: {error}")),
                    }
                }
                if updated > 0 || self.index.is_none() {
                    self.rebuild_index(false);
                }
                if !retries.is_empty() {
                    self.retry_indices(retries);
                    return;
                }
                if errors.is_empty() {
                    self.index_error = None;
                    if updated > 0 {
                        self.set_status(Status::Done(format!(
                            "索引已更新：{updated} 个源（/ 搜索，Enter 安装，v 选版本，x 卸载）"
                        )));
                    } else {
                        self.set_status(Status::Done(
                            "索引已是最新（304，用的是本地缓存）".to_owned(),
                        ));
                    }
                } else if self.source_indices.is_empty() {
                    let text = errors.join("\n");
                    self.index_error = Some(text.clone());
                    self.fail(text);
                } else {
                    self.index_error = None;
                    self.set_status(Status::Done(format!(
                        "索引更新完成；{} 个源失败，继续使用已有数据：{}",
                        errors.len(),
                        errors.join("；")
                    )));
                }
                let _ = unchanged;
            }
            Event::Detail {
                id,
                generation,
                result,
            } => {
                if generation != self.detail_generation {
                    return;
                }
                self.detail_loading.remove(&id);
                match result {
                    Ok(mut plugin) => {
                        if let Some(light) = self
                            .index
                            .as_ref()
                            .and_then(|index| index.plugins.iter().find(|light| light.id == id))
                        {
                            plugin.source_url = light.source_url.clone();
                        }
                        self.detail_errors.remove(&id);
                        self.details.insert(id, plugin);
                        self.refresh_filtered();
                        self.queue_installed_details();
                    }
                    Err(error) => {
                        self.detail_errors.insert(id, error);
                    }
                }
            }
            Event::Progress(text) => self.set_status(Status::Working(text)),
            Event::Installed(report) => {
                self.busy = false;
                self.scan_dirty = true;
                self.rescan();
                self.select_by_id(&report.primary_id);
                match report_summary(&report) {
                    Some((true, text)) => self.set_status(Status::Done(text)),
                    Some((false, text)) => self.fail(text),
                    None => self.set_status(Status::Idle),
                }
            }
        }
    }

    /// 重扫已安装目录（只读文件系统，不联网、不 dlopen）。
    fn rescan(&mut self) {
        self.installed = scan_installed(&self.plugin_dir);
        self.last_scan = Instant::now();
        self.scan_dirty = false;
        self.refresh_filtered();
        self.queue_installed_details();
    }

    fn installed(&self, id: &str) -> Option<&Installed> {
        self.installed.iter().find(|item| item.id == id)
    }

    /// 安装完成后把列表选到刚装的那个插件上。
    fn select_by_id(&mut self, id: &str) {
        let Some(index) = self.index.as_ref() else {
            return;
        };
        let Some(position) = index.plugins.iter().position(|plugin| plugin.id == id) else {
            return;
        };
        if let Some(row) = self
            .filtered
            .iter()
            .position(|candidate| *candidate == position)
        {
            self.selected = row;
            self.detail_scroll = 0;
        }
    }

    fn selected_plugin(&self) -> Option<&IndexPlugin> {
        let index = self.index.as_ref()?;
        let position = *self.filtered.get(self.selected)?;
        index.plugins.get(position)
    }

    /// 列表条目可能是 schema 2 的轻条目：已拉下来的分片优先，否则退回轻条目本身。
    fn full_plugin(&self, plugin: &IndexPlugin) -> IndexPlugin {
        if !plugin.versions.is_empty() || plugin.detail.trim().is_empty() {
            return plugin.clone();
        }
        let mut full = self
            .details
            .get(&plugin.id)
            .cloned()
            .unwrap_or_else(|| plugin.clone());
        if full.source_url.is_none() {
            full.source_url = plugin.source_url.clone();
        }
        full
    }

    fn selected_full_plugin(&self) -> Option<IndexPlugin> {
        self.selected_plugin()
            .map(|plugin| self.full_plugin(plugin))
    }

    /// 本机能不能跑这个插件；已安装条目不因商店兼容性被隐藏。
    fn usable_here(&self, plugin: &IndexPlugin) -> bool {
        if plugin.installed_only || self.installed(&plugin.id).is_some() {
            return true;
        }
        match self.details.get(&plugin.id) {
            Some(full) => plugin_usable_here(full, ABI_VERSION),
            None => plugin_usable_here(plugin, ABI_VERSION),
        }
    }

    /// 选中的条目要版本数据但分片还没下来：插到队首。
    fn ensure_selected_detail(&mut self) {
        let Some(plugin) = self.selected_plugin() else {
            return;
        };
        let id = plugin.id.clone();
        self.enqueue_detail(&id, true);
        self.start_queued_details();
    }

    /// 最终要装的版本：用户 `v` 选过的优先，否则按 ABI / 平台 / yanked 自动选。
    fn target_version<'a>(
        &self,
        plugin: &'a IndexPlugin,
        host_abi: u32,
    ) -> Result<&'a IndexVersion, String> {
        if let Some(chosen) = self.chosen_versions.get(&plugin.id) {
            if let Some(version) = plugin
                .versions
                .iter()
                .find(|version| &version.version == chosen)
            {
                if let Some(reason) = version_blocker(version, host_abi) {
                    return Err(format!(
                        "{} {} 装不了：{reason}（按 v 换一个版本）",
                        plugin.name, version.version
                    ));
                }
                return Ok(version);
            }
            // 选过的版本在新索引里没了：静默回退到自动选择，别卡住。
        }
        select_version(plugin, host_abi)
    }

    /// 重算过滤结果，并把所有已安装插件（包括未收录的）置顶。
    fn refresh_filtered(&mut self) {
        let selected_id = self.selected_plugin().map(|plugin| plugin.id.clone());
        let query = self.query.trim().to_ascii_lowercase();
        let installed_ids: BTreeSet<String> = self
            .installed
            .iter()
            .map(|installed| installed.id.clone())
            .collect();

        if self.index.is_none() && !self.installed.is_empty() {
            self.index = Some(Index::default());
        }
        if let Some(index) = self.index.as_mut() {
            // 上一次为本地包合成的条目先删掉，避免重扫时越加越多。
            index.plugins.retain(|plugin| !plugin.installed_only);
            let mut existing: BTreeSet<String> = index
                .plugins
                .iter()
                .map(|plugin| plugin.id.clone())
                .collect();
            for installed in &self.installed {
                if !existing.insert(installed.id.clone()) {
                    continue;
                }
                index.plugins.push(IndexPlugin {
                    id: installed.id.clone(),
                    name: if installed.name.trim().is_empty() {
                        installed.id.clone()
                    } else {
                        installed.name.clone()
                    },
                    summary: "已安装（当前插件源未收录）".to_owned(),
                    installed_only: true,
                    ..IndexPlugin::default()
                });
            }
            index.plugins.sort_by(|left, right| {
                let left_installed = installed_ids.contains(&left.id);
                let right_installed = installed_ids.contains(&right.id);
                right_installed.cmp(&left_installed)
            });
        }

        let mut filtered = Vec::new();
        let mut hidden_incompatible = 0usize;
        if let Some(index) = &self.index {
            for (position, plugin) in index.plugins.iter().enumerate() {
                // 已安装插件永远可见：哪怕商店没有兼容版本，也不能从列表里消失。
                if !installed_ids.contains(&plugin.id)
                    && !plugin.installed_only
                    && !self.usable_here(plugin)
                {
                    hidden_incompatible += 1;
                    continue;
                }
                if plugin_matches(plugin, &query) {
                    filtered.push(position);
                }
            }
        }
        self.filtered = filtered;
        self.hidden_incompatible = hidden_incompatible;
        if let Some(id) = selected_id {
            if let Some(index) = &self.index {
                if let Some(position) = self.filtered.iter().copied().position(|position| {
                    index
                        .plugins
                        .get(position)
                        .is_some_and(|plugin| plugin.id == id)
                }) {
                    self.selected = position;
                }
            }
        }
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
        self.detail_scroll = 0;
    }

    fn set_status(&mut self, status: Status) {
        if matches!(status, Status::Error(_)) {
            self.error_scroll = 0;
        }
        self.status = status;
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.set_status(Status::Error(text.into()));
    }

    /// 状态区里要不要画错误正文（错误 / 索引错误都走同一块）。
    fn error_text(&self) -> Option<String> {
        match &self.status {
            Status::Error(text) => Some(text.clone()),
            _ => self.index_error.clone(),
        }
    }

    fn error_overflow(&self) -> bool {
        self.error_text().is_some() && self.error_rows > self.status_rows
    }

    fn status_line(&self) -> (String, Color) {
        if !self.busy
            && !matches!(self.status, Status::Error(_))
            && (!self.detail_queue.is_empty() || !self.detail_loading.is_empty())
        {
            return (
                format!(
                    "… 正在检查插件版本（剩余 {} 项）",
                    self.detail_queue.len() + self.detail_loading.len()
                ),
                Color::Yellow,
            );
        }
        match &self.status {
            Status::Error(text) => (format!("✕ {}", first_line(text)), Color::Red),
            Status::Working(text) => (format!("… {}", first_line(text)), Color::Yellow),
            Status::Loading => ("… 正在加载商店索引".to_owned(), Color::Yellow),
            Status::Done(text) => (format!("✓ {}", first_line(text)), Color::Green),
            Status::Idle => {
                if self.index_error.is_some() {
                    (
                        "✕ 商店索引加载失败（错误原文见下 · r 重试）".to_owned(),
                        Color::Red,
                    )
                } else if self.registry_urls.is_empty() {
                    (
                        "商店未配置：在 fuyubot.toml 写 [plugins].registry_urls（旧 registry_url 仍兼容）"
                            .to_owned(),
                        Color::Yellow,
                    )
                } else if self.loading_index {
                    ("… 正在加载商店索引".to_owned(), Color::Yellow)
                } else {
                    ("就绪：↑↓ 选择 · Enter 安装".to_owned(), Color::DarkGray)
                }
            }
        }
    }

    /// 状态区多高：平时两行（状态 + 键提示），有错误时给正文留几行。
    fn status_height(&self, area: Rect) -> u16 {
        let wanted = if self.error_text().is_some() {
            (area.height / 3).clamp(4, 10)
        } else {
            2
        };
        let max = area.height.saturating_sub(2).max(1);
        wanted.min(max)
    }

    fn empty_list_message(&self) -> &'static str {
        if self.loading_index {
            "正在加载索引…"
        } else if self.registry_urls.is_empty() {
            "商店未配置：在 fuyubot.toml 的 [plugins] 里写 registry_urls（旧 registry_url 仍兼容），再按 r"
        } else if self.index.is_none() {
            "索引还没加载成功：按 r 重试（错误原文在下面）"
        } else if self.query.trim().is_empty() && self.hidden_incompatible > 0 {
            "当前系统（ABI / 平台）没有能装的插件：不兼容的条目已隐藏，升级 fuyubot 或换平台后再来"
        } else if self.query.trim().is_empty() {
            "索引里一个插件都没有——按 r 重新拉一次"
        } else {
            "没有匹配的插件：Esc 退出搜索后改过滤词"
        }
    }
}

/// 扫已安装的包：`plugin_dir/<id>/plugin.json` 与 `plugin_dir/scripts/<id>/plugin.json`。
///
/// 只下一层、跳过 `.` 开头的目录与 `*.disable`（契约 §2）。读不出来的清单直接跳过：
/// 商店页只列「能玩的」，坏包留给 `plugin list` 报错。
fn scan_installed(plugin_dir: &Path) -> Vec<Installed> {
    let mut out = Vec::new();
    collect_installed(plugin_dir, &mut out);
    collect_installed(&plugin_dir.join(SCRIPTS_DIR), &mut out);
    out.sort_by(|left, right| left.id.cmp(&right.id));
    out
}

fn collect_installed(dir: &Path, out: &mut Vec<Installed>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') || name.ends_with(".disable") {
            continue;
        }
        if !path.join(BUNDLE_MANIFEST).is_file() {
            continue;
        }
        let Ok(manifest) = BundleManifest::load(&path) else {
            continue;
        };
        out.push(Installed {
            id: manifest.id,
            name: manifest.name,
            version: manifest.version,
            kind: manifest.kind,
            path,
            provides: manifest.provides,
        });
    }
}

/// 过滤：id / name / summary 任一命中（大小写不敏感）。
fn plugin_matches(plugin: &IndexPlugin, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let contains = |haystack: &str| haystack.to_ascii_lowercase().contains(query);
    contains(&plugin.id) || contains(&plugin.name) || contains(&plugin.summary)
}

/// 本机（当前 ABI + 当前平台）有没有可安装的版本。
///
/// - 自带版本表（schema 1 / 已拉下来的分片）：逐版本精确判断；
/// - 轻条目：用索引里的 `platform_min_abi` 摘要（平台 → 可用版本的 ABI 下界）；
/// - 两者都没有（老索引）：不知道就别藏，宁可多显示一个。
fn plugin_usable_here(plugin: &IndexPlugin, host_abi: u32) -> bool {
    if !plugin.versions.is_empty() {
        return plugin
            .versions
            .iter()
            .any(|version| version_blocker(version, host_abi).is_none());
    }
    if plugin.platform_min_abi.is_empty() {
        return true;
    }
    let platform = current_platform();
    let Some(min_abi) = plugin
        .platform_min_abi
        .get(platform)
        .or_else(|| plugin.platform_min_abi.get("any"))
    else {
        return false;
    };
    // 0 = 该版本没写 abi：交给 plugin_init 判定，商店不拦。
    *min_abi == 0 || *min_abi <= host_abi
}

// ── 绘制 ───────────────────────────────────────────────────────────

impl Store {
    fn render_list(&mut self, frame: &mut Frame, area: Rect) {
        let title = match (&self.search, self.query.is_empty()) {
            (Some(draft), _) => format!(" 搜索 /{draft}▏ "),
            (None, false) => format!(" 过滤 \"{}\" · {} ", self.query, self.filtered.len()),
            (None, true) if self.hidden_incompatible > 0 => format!(
                " 索引 · {}（隐藏 {} 个不兼容） ",
                self.filtered.len(),
                self.hidden_incompatible
            ),
            (None, true) => format!(" 索引 · {} ", self.filtered.len()),
        };
        let block = Block::bordered()
            .title(Line::from(Span::styled(
                title,
                Style::new().add_modifier(Modifier::BOLD),
            )))
            .border_style(Style::new().fg(Color::Cyan));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.view_rows = inner.height.max(1) as usize;

        if self.filtered.is_empty() {
            let message = self.empty_list_message();
            frame.render_widget(
                Paragraph::new(message)
                    .wrap(Wrap { trim: false })
                    .style(Style::new().fg(Color::DarkGray)),
                inner,
            );
            return;
        }
        let Some(index) = self.index.as_ref() else {
            return;
        };
        let items: Vec<ListItem> = self
            .filtered
            .iter()
            .filter_map(|position| index.plugins.get(*position))
            .map(|plugin| self.list_item(plugin))
            .collect();
        let mut state = ListState::default()
            .with_selected(Some(self.selected))
            .with_offset(self.list_offset);
        let list = List::new(items)
            .highlight_style(Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD))
            .highlight_symbol("▸ ")
            .block(Block::new().padding(Padding::new(1, 0, 0, 0)));
        frame.render_stateful_widget(list, inner, &mut state);
        self.list_offset = state.offset();
    }

    fn list_item(&self, plugin: &IndexPlugin) -> ListItem<'static> {
        let latest = plugin
            .latest
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .unwrap_or("—");
        let full = self.full_plugin(plugin);
        let target = self.target_version(&full, ABI_VERSION).ok();
        let mut spans = vec![Span::styled(
            plugin.name.clone(),
            Style::new().add_modifier(Modifier::BOLD),
        )];
        match target {
            Some(version) if version.version != latest => {
                spans.push(Span::styled(
                    format!("  {}", version.version),
                    Style::new().fg(Color::Yellow),
                ));
                spans.push(Span::styled(
                    format!("  兼容版（最新 {latest}）"),
                    Style::new().fg(Color::DarkGray),
                ));
            }
            _ => spans.push(Span::styled(
                format!("  {latest}"),
                Style::new().fg(Color::DarkGray),
            )),
        }
        if let Some(installed) = self.installed(&plugin.id) {
            spans.push(Span::styled(
                format!("  已装 {}", installed.version),
                Style::new().fg(Color::DarkGray),
            ));
        }
        if let Some(state) = self.installed_state(plugin) {
            spans.push(Span::styled(
                format!("  {}", state.label()),
                Style::new().fg(state.color()).add_modifier(Modifier::BOLD),
            ));
        }
        ListItem::new(Line::from(spans))
    }

    fn render_detail(&mut self, frame: &mut Frame, area: Rect) {
        let title = match self.selected_plugin() {
            Some(plugin) => format!(" 详情 · {} ", plugin.name),
            None => " 详情 ".to_owned(),
        };
        let block = Block::bordered()
            .title(Line::from(Span::styled(
                title,
                Style::new().fg(Color::Gray),
            )))
            .border_style(Style::new().fg(Color::DarkGray));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let Some(light) = self.selected_plugin().cloned() else {
            frame.render_widget(
                Paragraph::new("（左列表里选一个插件看详情）")
                    .style(Style::new().fg(Color::DarkGray)),
                inner,
            );
            return;
        };
        let plugin = self.full_plugin(&light);
        let lines = self.detail_lines(&plugin);
        // `Paragraph::line_count` 在 ratatui 里是 unstable API（下游拿不到），自己数折行。
        let rows = wrapped_rows(&lines, inner.width);
        let max = rows.saturating_sub(inner.height as usize) as u16;
        self.detail_scroll = self.detail_scroll.min(max);
        let paragraph = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((self.detail_scroll, 0));
        frame.render_widget(paragraph, inner);
    }

    /// 版本选择器：盖在列表 / 详情上，状态行留在外面显示「这个版本装不了」的原因。
    fn render_version_picker(&self, frame: &mut Frame, area: Rect) {
        let Some(picker) = self.version_picker.as_ref() else {
            return;
        };
        let Some(plugin) = self.selected_full_plugin() else {
            return;
        };
        if plugin.versions.is_empty() {
            return;
        }
        let installed = self.installed(&plugin.id).map(|item| item.version.clone());
        let chosen = self.chosen_versions.get(&plugin.id).cloned();
        let items: Vec<ListItem> = plugin
            .versions
            .iter()
            .map(|version| {
                let mut spans = vec![Span::styled(
                    version.version.clone(),
                    Style::new().add_modifier(Modifier::BOLD),
                )];
                if installed.as_deref() == Some(version.version.as_str()) {
                    spans.push(Span::styled("  [已安装]", Style::new().fg(Color::Green)));
                }
                if chosen.as_deref() == Some(version.version.as_str()) {
                    spans.push(Span::styled("  ●", Style::new().fg(Color::Cyan)));
                }
                match version_blocker(version, ABI_VERSION) {
                    Some(reason) => spans.push(Span::styled(
                        format!("  {reason}"),
                        Style::new().fg(Color::Red),
                    )),
                    None => {
                        if let Some(abi) = version.abi {
                            spans.push(Span::styled(
                                format!("  ABI {abi}"),
                                Style::new().fg(Color::DarkGray),
                            ));
                        }
                    }
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let width = area
            .width
            .saturating_sub(4)
            .clamp(20, 72)
            .min(area.width.max(1));
        let height = (plugin.versions.len() as u16 + 2)
            .min(14)
            .min(area.height.max(3));
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::bordered()
            .title(Line::from(Span::styled(
                " 选择版本 · Enter 确定 · Esc 取消 ",
                Style::new().fg(Color::Cyan),
            )))
            .border_style(Style::new().fg(Color::Cyan));
        let list = List::new(items)
            .block(block)
            .highlight_style(Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD))
            .highlight_symbol("▸ ");
        let mut state = ListState::default().with_selected(Some(picker.cursor));
        frame.render_stateful_widget(list, popup, &mut state);
    }

    /// 依赖行的统一渲染（详情页与安装计划共用同一套判断）。
    fn push_dependency_lines(&self, lines: &mut Vec<Line<'static>>, names: &[String], hard: bool) {
        let label = if hard { "硬依赖" } else { "软依赖" };
        if names.is_empty() {
            if hard {
                lines.push(kv("硬依赖", "无".to_owned()));
            }
            return;
        }
        for name in names {
            let (text, color) = match self.resolve_dependency(name) {
                Ok(dependency) => {
                    if self.installed(&dependency.id).is_some() {
                        (format!("{name}（已装：{}）", dependency.id), Color::Green)
                    } else {
                        (
                            format!(
                                "{name}（未装 → 自动装 {}）",
                                dependency
                                    .latest
                                    .clone()
                                    .unwrap_or_else(|| dependency.id.clone())
                            ),
                            Color::Yellow,
                        )
                    }
                }
                Err(reason) => (
                    format!("{name}（{reason}）"),
                    if hard { Color::Red } else { Color::DarkGray },
                ),
            };
            lines.push(kv_styled(label, text, color));
        }
    }
    /// 一键安装框：一行输入 + 依赖计划预览（依赖 / 硬依赖缺失都摆在这里）。
    fn render_install_dialog(&self, frame: &mut Frame, area: Rect) {
        let Some(dialog) = self.install_dialog.as_ref() else {
            return;
        };
        let width = area
            .width
            .saturating_sub(4)
            .clamp(30, 78)
            .min(area.width.max(1));
        let height = 7u16.min(area.height.max(3));
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::bordered()
            .title(Line::from(Span::styled(
                " 按 id 安装 · Enter 安装 · Esc 取消 ",
                Style::new().fg(Color::Cyan),
            )))
            .border_style(Style::new().fg(Color::Cyan));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        // 光标按字符位置画（输入框里允许写非 ASCII 的说明，别让光标错位）。
        let before: String = dialog.input.chars().take(dialog.cursor).collect();
        let after: String = dialog.input.chars().skip(dialog.cursor).collect();
        let [input_row, hint_row, plan_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(inner);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("id  ", Style::new().fg(Color::DarkGray)),
                Span::raw(before),
                Span::styled("▏", Style::new().fg(Color::Cyan)),
                Span::raw(after),
            ])),
            input_row,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "硬依赖缺了跑不起来，软依赖缺了只是少点东西；两者都会尝试自动装。",
                Style::new().fg(Color::DarkGray),
            )))
            .wrap(Wrap { trim: false }),
            hint_row,
        );
        let mut lines: Vec<Line<'static>> = Vec::new();
        if let Some(plan) = self.pending_install.as_ref() {
            lines.push(section("将按顺序安装"));
            for job in &plan.jobs {
                lines.push(kv(
                    if job.hard { "包" } else { "可选包" },
                    format!("{} {}（{}）", job.id, job.version, job.platform),
                ));
            }
            for dep in &plan.deps {
                let (label, note, color) = match &dep.state {
                    DepState::Provided { by } => (
                        if dep.hard { "已装" } else { "已装(软)" },
                        if by.is_empty() {
                            dep.name.clone()
                        } else {
                            format!("{} ← {by}", dep.name)
                        },
                        Color::Green,
                    ),
                    DepState::Installable { id, latest } => (
                        if dep.hard {
                            "自动装"
                        } else {
                            "自动装(软)"
                        },
                        format!("{} → {id} {latest}", dep.name),
                        Color::Yellow,
                    ),
                    DepState::Unavailable { reason } => (
                        if dep.hard { "缺失!" } else { "可选缺" },
                        format!("{}：{reason}", dep.name),
                        if dep.hard {
                            Color::Red
                        } else {
                            Color::DarkGray
                        },
                    ),
                };
                lines.push(kv_styled(label, note, color));
            }
        } else {
            lines.push(kv(
                "提示",
                "Enter 后先算依赖：要连带装别的会先列出来让你确认".to_owned(),
            ));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), plan_area);
    }
    fn detail_lines(&self, plugin: &IndexPlugin) -> Vec<Line<'static>> {
        let mut lines = vec![
            Line::from(Span::styled(
                plugin.name.clone(),
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                plugin.id.clone(),
                Style::new().fg(Color::DarkGray),
            )),
            Line::from(""),
        ];

        if plugin.installed_only {
            let installed = self.installed(&plugin.id).expect("本地条目必有已安装清单");
            lines.push(kv(
                "已安装",
                format!("{}（{}）", installed.version, installed.kind.as_str()),
            ));
            lines.push(kv("商店来源", "当前插件源未收录".to_owned()));
            lines.push(kv("操作", "x 卸载；Enter 不可用".to_owned()));
            return lines;
        }

        let target = self.target_version(plugin, ABI_VERSION).ok();
        let latest = plugin
            .latest
            .as_deref()
            .map(str::trim)
            .filter(|latest| !latest.is_empty())
            .unwrap_or("—");
        lines.push(kv("最新版本", latest.to_owned()));
        if let Some(installed) = self.installed(&plugin.id) {
            lines.push(kv(
                "已安装",
                format!("{}（{}）", installed.version, installed.kind.as_str()),
            ));
        }
        if let Some(state) = self.installed_state(plugin) {
            lines.push(kv_styled(
                "版本状态",
                state.label().to_owned(),
                state.color(),
            ));
        }
        if !plugin.versions.is_empty() {
            if let Some(target) = target {
                lines.push(kv(
                    "将安装",
                    format!("{}（本宿主 ABI {ABI_VERSION}）", target.version),
                ));
                let abi = match target.abi {
                    Some(abi) if abi > ABI_VERSION => kv_styled(
                        "ABI",
                        format!("{abi}（需要更新的宿主：本宿主 {ABI_VERSION}）"),
                        Color::Red,
                    ),
                    Some(abi) => kv("ABI", format!("{abi}（宿主 {ABI_VERSION}）")),
                    None => kv("ABI", "—（清单没写，装完以 plugin_init 为准）".to_owned()),
                };
                lines.push(abi);
                if !target.api.is_empty() {
                    lines.push(kv("宿主 API", target.api.clone()));
                }
                match select_asset(target) {
                    Some((platform, asset)) => {
                        let size = match asset.size {
                            Some(size) if size > PLUGIN_MAX_BYTES => format!(
                                "{}，超过 {} 上限：装不了",
                                human_bytes(size),
                                human_bytes(PLUGIN_MAX_BYTES)
                            ),
                            Some(size) => human_bytes(size),
                            None => "大小未知".to_owned(),
                        };
                        lines.push(kv("平台", format!("{platform} · {size}")));
                    }
                    None => lines.push(kv_styled(
                        "平台",
                        format!("没有 {} 的包，也没有 any 回退", current_platform()),
                        Color::Red,
                    )),
                }
                // 依赖按「已装 / 能自动装 / 找不到」分色：一键安装会按同一份判断去装。
                self.push_dependency_lines(&mut lines, &target.depends, true);
                self.push_dependency_lines(&mut lines, &target.optional_depends, false);
            } else if let Err(error) = self.target_version(plugin, ABI_VERSION) {
                lines.push(kv_styled("版本", error, Color::Red));
            }
        }

        if plugin.versions.is_empty() && !plugin.detail.trim().is_empty() {
            // schema 2：版本表在分片里，还没下来 / 拉失败。
            let hint = match self.detail_errors.get(&plugin.id) {
                Some(error) => format!("读取失败：{error}（r 重试）"),
                None => "正在读取版本信息…".to_owned(),
            };
            lines.push(kv_styled("版本", hint, Color::Yellow));
        } else if !plugin.versions.is_empty() {
            let chosen = self.chosen_versions.get(&plugin.id);
            let versions = plugin
                .versions
                .iter()
                .map(|version| {
                    let mut suffix = String::new();
                    if version.yanked {
                        suffix.push_str("（已下架）");
                    } else if let Some(reason) = version_blocker(version, ABI_VERSION) {
                        suffix.push_str(&format!("（{reason}）"));
                    }
                    if chosen.is_some_and(|chosen| chosen == &version.version) {
                        format!("● {}{suffix}", version.version)
                    } else {
                        format!("{}{suffix}", version.version)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(kv("版本", versions));
            if let (Some(installed), Some(target)) = (self.installed(&plugin.id), target) {
                if matches!(
                    self.installed_state(plugin),
                    Some(VersionState::Upgrade | VersionState::Downgrade)
                ) {
                    lines.push(kv("操作", {
                        let action = match self.installed_state(plugin) {
                            Some(VersionState::Upgrade) => "升级",
                            Some(VersionState::Downgrade) => "降级",
                            _ => unreachable!("条件已限定为升级或降级"),
                        };
                        format!(
                            "Enter 从 {} {action} 到 {}；v 选版本；b 回滚",
                            installed.version, target.version
                        )
                    }));
                } else if backup_path(&self.plugin_dir, &installed.path).is_dir() {
                    lines.push(kv(
                        "操作",
                        "已是目标版本；v 可换版本；b 可回滚到上一版本".to_owned(),
                    ));
                }
            }
        }
        if !plugin.tags.is_empty() {
            lines.push(kv("标签", plugin.tags.join(", ")));
        }
        lines.push(kv(
            "许可证",
            if plugin.license.is_empty() {
                "—".to_owned()
            } else {
                plugin.license.clone()
            },
        ));
        if !plugin.repo.is_empty() {
            lines.push(kv("仓库", plugin.repo.clone()));
        }
        if !plugin.homepage.is_empty() {
            lines.push(kv("主页", plugin.homepage.clone()));
        }
        if !plugin.summary.is_empty() {
            lines.push(Line::from(""));
            lines.push(section("简介"));
            lines.push(Line::from(plugin.summary.clone()));
        }
        if !plugin.description.is_empty() {
            lines.push(Line::from(""));
            lines.push(section("描述"));
            for line in plugin.description.lines() {
                lines.push(Line::from(line.to_owned()));
            }
        }
        lines
    }

    fn render_status(&mut self, frame: &mut Frame, area: Rect) {
        if area.height == 0 {
            return;
        }
        let [status_row, error_area, hint_row] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);

        let (text, color) = self.status_line();
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, Style::new().fg(color)))),
            status_row,
        );

        self.status_rows = error_area.height;
        if let Some(error) = self.error_text() {
            self.error_rows = wrapped_text_rows(&error, error_area.width);
            let max = self.error_rows.saturating_sub(error_area.height);
            self.error_scroll = self.error_scroll.min(max);
            frame.render_widget(
                Paragraph::new(error)
                    .wrap(Wrap { trim: false })
                    .style(Style::new().fg(Color::Red))
                    .scroll((self.error_scroll, 0)),
                error_area,
            );
        }

        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                self.footer_hint(),
                Style::new().fg(Color::DarkGray),
            ))),
            hint_row,
        );
    }
}

fn kv(key: &str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key}  "), Style::new().fg(Color::DarkGray)),
        Span::raw(value),
    ])
}

fn kv_styled(key: &str, value: String, color: Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key}  "), Style::new().fg(Color::DarkGray)),
        Span::styled(value, Style::new().fg(color)),
    ])
}

fn section(title: &str) -> Line<'static> {
    Line::from(Span::styled(
        title.to_owned(),
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
    ))
}

/// 一组 [`Line`] 在给定宽度下折行后的行数（只用于滚动上限，不必精确到像素）。
fn wrapped_rows(lines: &[Line<'_>], width: u16) -> usize {
    let width = usize::from(width.max(1));
    lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(width))
        .sum()
}

/// 一段纯文本折行后的行数（错误原文用；语义与 [`wrapped_rows`] 一致）。
fn wrapped_text_rows(text: &str, width: u16) -> u16 {
    let width = usize::from(width.max(1));
    let rows: usize = text
        .lines()
        .map(|line| {
            unicode_width::UnicodeWidthStr::width(line)
                .max(1)
                .div_ceil(width)
        })
        .sum();
    u16::try_from(rows).unwrap_or(u16::MAX)
}

// ── 小工具 ─────────────────────────────────────────────────────────

/// 下载 / 校验用：字节数换成人读的大小。
fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn is_https(url: &str) -> bool {
    url.trim().to_ascii_lowercase().starts_with("https://")
}

/// 错误正文只取第一行放到单行的状态行里（完整原文在下面的错误区）。
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

/// 插件 id 的语法校验：与 `fuyubot-loader` 的 bundle 契约保持一致。
///
/// 索引是**外部数据**，`id` 会被拼进 `.staging/<id>/` 与 `plugins/<id>/`，
/// 所以在任何路径操作之前先挡掉 `/`、`\`、`..`、开头的 `.` 这些写法。
fn check_id(id: &str) -> Result<(), String> {
    let bad = || {
        format!(
            "商店给的插件 id {id:?} 不合法（只允许 [A-Za-z0-9._-] 且不能以 . 开头）：\
             这不是你的问题，找上架方修索引"
        )
    };
    if id.is_empty() || id.len() > 128 || id.starts_with('.') {
        return Err(bad());
    }
    let mut chars = id.chars();
    let first = chars.next().unwrap_or_default();
    if !first.is_ascii_alphanumeric() {
        return Err(bad());
    }
    if !id
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
    {
        return Err(bad());
    }
    Ok(())
}

/// 把一个 zip 条目拷到文件里，同时累计解压后的总大小（不信头里写的 size）。
fn copy_entry(
    entry: &mut impl Read,
    out: &mut impl Write,
    total: &mut u64,
    name: &str,
) -> Result<(), String> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = entry
            .read(&mut buffer)
            .map_err(|error| format!("读插件包条目 {name:?} 失败：{error}（包损坏，重新下载）"))?;
        if read == 0 {
            return Ok(());
        }
        *total = total.saturating_add(read as u64);
        if *total > EXTRACT_MAX_BYTES {
            return Err(format!(
                "解压后总大小超过 {} 上限：拒绝解压（zip bomb 或包太大，找上架方）",
                human_bytes(EXTRACT_MAX_BYTES)
            ));
        }
        out.write_all(&buffer[..read])
            .map_err(|error| format!("写 {name:?} 失败：{error}（磁盘满 / 没权限）"))?;
    }
}

/// 删掉一个路径（文件或目录）；不存在当成功。符号链接按链接本身删，不跟进去。
fn cleanup(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

// ── 测试 ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试临时目录：仓库约定放 `target/test-tmp`（不用系统 TEMP）。
    fn temp(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp/fuyubot-store")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建测试临时目录失败");
        dir
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// 造一个 zip（Stored，不依赖 flate2 后端）。
    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buffer);
            for (name, contents) in entries {
                let options = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored);
                writer.start_file(*name, options).expect("写 zip 条目失败");
                writer.write_all(contents).expect("写 zip 内容失败");
            }
            writer.finish().expect("收尾 zip 失败");
        }
        buffer.into_inner()
    }

    /// 一个最小可装的包：`plugin.json` + 入口文件。
    fn plugin_zip(id: &str, version: &str, kind: &str, entry: &str, entry_bytes: &[u8]) -> Vec<u8> {
        let manifest = format!(
            r#"{{"schema":1,"id":"{id}","name":"Demo","version":"{version}","kind":"{kind}","entry":"{entry}"}}"#
        );
        zip_bytes(&[(BUNDLE_MANIFEST, manifest.as_bytes()), (entry, entry_bytes)])
    }

    /// 一段索引 JSON：两个平台资产，一个 any 回退，一个 yanked 版本。
    const INDEX_JSON: &str = r#"
    {
      "schema": 1,
      "plugins": [{
        "id": "com.example.weather",
        "name": "Weather",
        "summary": "一句话天气",
        "description": "长描述\n第二行",
        "repo": "https://github.com/owner/repo",
        "license": "MIT",
        "homepage": "https://example.com",
        "tags": ["weather"],
        "latest": "1.2.0",
        "versions": [
          {
            "version": "1.0.0",
            "api": ">=1.0",
            "abi": 5,
            "depends": ["fuyubot.help.commands"],
            "optional_depends": ["alice.ffmpeg"],
            "yanked": true,
            "assets": {"windows-x86_64": {"url": "https://example.com/old.zip", "sha256": "aa", "size": 10}}
          },
          {
            "version": "1.2.0",
            "api": ">=1.0, <2.0",
            "abi": 5,
            "depends": [],
            "yanked": false,
            "assets": {
              "windows-x86_64": {"url": "https://example.com/new.zip", "sha256": "BB", "size": 1234},
              "any": {"url": "https://example.com/any.zip", "sha256": "cc", "size": 42}
            }
          }
        ]
      }]
    }
    "#;

    #[test]
    fn index_json_parses_with_defaults() {
        let index = parse_index(INDEX_JSON.as_bytes()).expect("示例索引该解析成功");
        assert_eq!(index.schema, INDEX_SCHEMA_LEGACY);
        assert_eq!(index.plugins.len(), 1);
        let plugin = &index.plugins[0];
        assert_eq!(plugin.id, "com.example.weather");
        assert_eq!(plugin.latest.as_deref(), Some("1.2.0"));
        assert_eq!(plugin.tags, ["weather"]);
        assert_eq!(plugin.versions.len(), 2);
        assert!(plugin.versions[0].yanked);
        assert_eq!(plugin.versions[1].abi, Some(5));
        assert_eq!(plugin.versions[1].depends, Vec::<String>::new());
        // 软依赖缺省为空；写了就原样读出（只展示，不参与选版本）。
        assert_eq!(plugin.versions[0].optional_depends, ["alice.ffmpeg"]);
        assert!(plugin.versions[1].optional_depends.is_empty());
        // 缺省字段全靠 serde(default) 兜住：空索引也能解析。
        let empty = parse_index(br#"{"schema":1}"#).expect("空索引该解析成功");
        assert!(empty.plugins.is_empty());
        let bare = parse_index(br#"{"schema":1,"plugins":[{"id":"x"}]}"#).unwrap();
        assert_eq!(bare.plugins[0].name, "");
        assert!(bare.plugins[0].versions.is_empty());
        assert!(bare.plugins[0].latest.is_none());
    }

    #[test]
    fn an_unknown_index_schema_is_reported() {
        // schema 2（轻索引 + 分片）现在是合法输入。
        let sharded = parse_index(br#"{"schema":2,"plugins":[]}"#).expect("schema 2 该被接受");
        assert_eq!(sharded.schema, INDEX_SCHEMA_SHARDED);
        let error = parse_index(br#"{"schema":3,"plugins":[]}"#).expect_err("schema=3 该被拒绝");
        assert!(error.contains("schema"), "{error}");
        let error = parse_index(b"{ not json").expect_err("坏 JSON 该被拒绝");
        assert!(error.contains("JSON"), "{error}");
    }

    #[test]
    fn a_304_is_not_an_empty_index() {
        // 回归：ureq 3 把 304 当**正常响应**返回（body 为空），旧代码却只在
        // `Err(ureq::Error::StatusCode(304))` 上认 304——那条分支永远走不到，空 body 于是
        // 掉进 serde_json，界面报「索引不是合法 JSON：EOF while parsing a value at line 1
        // column 0」（2026 用户报障）。
        let url = "https://example.com/index.json";
        assert!(
            payload_or_not_modified(HTTP_NOT_MODIFIED, Vec::new(), "索引地址", url)
                .expect("304 不是错误")
                .is_none(),
            "304 必须表示「缓存仍有效」"
        );

        let fresh = payload_or_not_modified(200, INDEX_JSON.as_bytes().to_vec(), "索引地址", url)
            .expect("200 + 正文该放行")
            .expect("200 必须带回正文");
        assert_eq!(
            parse_index(&fresh).expect("正文该解析成功").schema,
            INDEX_SCHEMA_LEGACY
        );

        // 0 字节：要指出「服务器没给内容」，不许甩 JSON 语法错。
        let error =
            payload_or_not_modified(200, Vec::new(), "索引地址", url).expect_err("空正文该被拒绝");
        assert!(error.contains("0 字节"), "{error}");
        assert!(!error.contains("JSON"), "{error}");
        // 直接喂空字节给 parse_index 也不会再冒出 EOF 文案。
        let error = parse_index(b"").expect_err("空索引该被拒绝");
        assert!(error.contains("0 字节"), "{error}");

        // 3xx 其它状态：先报状态码，别把重定向页当索引。
        let error = payload_or_not_modified(302, b"<html>".to_vec(), "索引地址", url)
            .expect_err("302 该被拒绝");
        assert!(error.contains("302"), "{error}");
        assert!(!error.contains("JSON"), "{error}");
    }

    #[test]
    fn a_second_304_without_a_cache_stops_instead_of_looping() {
        // 304 现在真的会走到 `Ok(None)`（以前那条分支是死代码）。没有缓存时清缓存重拉一次是对的，
        // 但服务器若对**不带** If-None-Match 的请求也回 304，重拉就成了死循环（每轮还起一个线程）。
        let mut store = Store::new(
            temp("retry304"),
            Some("https://example.com/index.json".to_owned()),
        );
        store
            .index_retried_without_etag
            .insert("https://example.com/index.json".to_owned());
        store.handle_event(Event::Index(vec![IndexFetch {
            url: "https://example.com/index.json".to_owned(),
            result: Ok(None),
        }]));
        assert!(!store.loading_index, "不该再起线程重拉");
        let error = store.error_text().expect("第二次 304 该报错");
        assert!(error.contains("304"), "{error}");
        assert!(
            store
                .index_retried_without_etag
                .contains("https://example.com/index.json"),
            "本次加载保持已重试标记；按 r 会清空后重新允许一次"
        );
    }

    #[test]
    fn a_sharded_index_keeps_the_light_entry_until_the_detail_arrives() {
        let index = parse_index(
            r#"{"schema":2,"plugins":[{
                "id":"com.example.weather","name":"Weather","summary":"天气",
                "latest":"1.2.0","detail":"plugins/com.example.weather.json"
            }]}"#
                .as_bytes(),
        )
        .expect("schema 2 条目该解析成功");
        let plugin = &index.plugins[0];
        assert!(plugin.versions.is_empty());
        assert_eq!(plugin.detail, "plugins/com.example.weather.json");
        assert_eq!(plugin.latest.as_deref(), Some("1.2.0"));

        let shard: Shard = serde_json::from_str(
            r#"{"schema":2,"plugin":{
                "id":"com.example.weather","name":"Weather","latest":"1.2.0",
                "versions":[{"version":"1.2.0","abi":6,"assets":{
                    "any":{"url":"https://example.com/w.zip","sha256":"aa","size":1}}}]}}"#,
        )
        .expect("分片该解析成功");
        assert_eq!(shard.plugin.versions.len(), 1);
        assert_eq!(shard.plugin.versions[0].abi, Some(6));
    }

    /// 本地缓存：写进去能读回来；换过 URL 时 ETag 不复用（免得拿别家的校验值）。
    #[test]
    fn the_index_cache_round_trips_and_ignores_a_different_url() {
        let root = temp("cache");
        let cache = root.join(CACHE_DIR);
        let url = "https://example.com/index.json";
        write_cache(&cache, url, INDEX_JSON.as_bytes(), Some("\"v1\""));

        let index = read_cached_index(&cache, url).expect("缓存该能读回来");
        assert_eq!(index.plugins.len(), 1);
        assert!(
            read_cached_index(&cache, "https://other.example/index.json").is_none(),
            "换过商城就不能用别家的缓存"
        );
        assert_eq!(
            read_cache_etag(&cache, url).as_deref(),
            Some("\"v1\""),
            "同一个 URL 该带 ETag 去校验"
        );
        assert!(
            read_cache_etag(&cache, "https://other.example/index.json").is_none(),
            "换过商城就不能复用旧 ETag"
        );
        // 没有 body 时也不该把 ETag 交出去（否则 304 会拿到空列表）。
        let (body, _) = cache_paths(&cache, url);
        std::fs::remove_file(body).unwrap();
        assert!(read_cache_etag(&cache, url).is_none());
        assert!(read_cached_index(&cache, url).is_none());
    }

    #[test]
    fn detail_urls_resolve_against_the_index_location() {
        assert_eq!(
            resolve_detail_url("https://host.example/store/index.json", "plugins/x.json").unwrap(),
            "https://host.example/store/plugins/x.json"
        );
        assert_eq!(
            resolve_detail_url("https://host.example/index.json", "/plugins/x.json").unwrap(),
            "https://host.example/plugins/x.json"
        );
        assert_eq!(
            resolve_detail_url(
                "https://host.example/store/index.json",
                "https://cdn.example/x.json"
            )
            .unwrap(),
            "https://cdn.example/x.json"
        );
        // 明文 / 跳出目录 / 空地址都拒绝。
        assert!(resolve_detail_url("https://host/index.json", "http://evil/x.json").is_err());
        assert!(resolve_detail_url("https://host/index.json", "../x.json").is_err());
        assert!(resolve_detail_url("https://host/index.json", "  ").is_err());
    }

    #[test]
    fn select_asset_prefers_the_host_platform() {
        let index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        let version = &index.plugins[0].versions[1];
        let (platform, asset) = select_asset(version).expect("应该有当前平台的包");
        if current_platform() == "windows-x86_64" {
            assert_eq!(platform, "windows-x86_64");
            assert_eq!(asset.url, "https://example.com/new.zip");
        } else {
            // 其它平台上精确匹配不到，应该回退到 any。
            assert_eq!(platform, "any");
        }
    }

    #[test]
    fn select_asset_falls_back_to_any() {
        let version: IndexVersion = serde_json::from_str(
            r#"{"version":"1.0.0","assets":{
                "plan9-mips":{"url":"https://example.com/p.zip","sha256":"aa"},
                "any":{"url":"https://example.com/any.zip","sha256":"bb"}}}"#,
        )
        .unwrap();
        let (platform, asset) = select_asset(&version).expect("any 该兜底");
        assert_eq!(platform, "any");
        assert_eq!(asset.url, "https://example.com/any.zip");
    }

    #[test]
    fn select_asset_is_none_without_a_matching_platform() {
        let version: IndexVersion = serde_json::from_str(
            r#"{"version":"1.0.0","assets":{"plan9-mips":{"url":"https://example.com/p.zip","sha256":"aa"}}}"#,
        )
        .unwrap();
        assert!(select_asset(&version).is_none());
    }

    #[test]
    fn select_version_skips_yanked_versions() {
        let index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        let plugin = &index.plugins[0];
        let version = select_version(plugin, ABI_VERSION).expect("1.2.0 没下架，该选它");
        assert_eq!(version.version, "1.2.0");

        // latest 指向一个 yanked 版本：跳过它，按顺序往回找可用的。
        let mut plugin = plugin.clone();
        plugin.latest = Some("1.0.0".to_owned());
        let version = select_version(&plugin, ABI_VERSION).expect("该跳过 yanked 找到 1.2.0");
        assert_eq!(version.version, "1.2.0");

        // latest 缺省也一样往回找。
        plugin.latest = None;
        assert_eq!(
            select_version(&plugin, ABI_VERSION).unwrap().version,
            "1.2.0"
        );

        // 全被 yanked：明确报错，不装。
        for version in &mut plugin.versions {
            version.yanked = true;
        }
        let error = select_version(&plugin, ABI_VERSION).expect_err("全 yanked 该报错");
        assert!(error.contains("yanked"), "{error}");
    }

    /// 低版本宿主 + 已升 ABI 的新插件：必须回退到还支持本宿主 ABI 的最新小版本，
    /// 而不是选最新再在安装前拒绝。
    #[test]
    fn select_version_falls_back_to_the_newest_abi_compatible_version() {
        let mut plugin = parse_index(INDEX_JSON.as_bytes()).unwrap().plugins[0].clone();
        let mut newest = plugin.versions[1].clone();
        newest.version = "1.4.0".to_owned();
        newest.abi = Some(ABI_VERSION + 1);
        plugin.versions.push(newest.clone());
        plugin.latest = Some("1.4.0".to_owned());

        // 索引顺序是版本号升序（契约），所以 1.2.0 是「最新的兼容版本」。
        let version = select_version(&plugin, ABI_VERSION).expect("该回退到 1.2.0");
        assert_eq!(version.version, "1.2.0");

        // 只有更新的 ABI 才装得了：报错要能让人知道该升级宿主。
        let mut only_new = plugin.clone();
        only_new
            .versions
            .retain(|version| version.abi > Some(ABI_VERSION));
        let error = select_version(&only_new, ABI_VERSION).expect_err("全要求新 ABI 该报错");
        assert!(error.contains("ABI"), "{error}");
        assert!(error.contains(&(ABI_VERSION + 1).to_string()), "{error}");
    }

    #[test]
    fn plugin_usable_here_checks_abi_and_platform() {
        let index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        let mut plugin = index.plugins[0].clone(); // abi 5，windows + any
        assert!(plugin_usable_here(&plugin, ABI_VERSION));
        assert!(
            !plugin_usable_here(&plugin, 4),
            "宿主 ABI 4 装不了需要 ABI 5 的版本"
        );

        // 只剩一个别的平台的包：本机没有可用版本。
        plugin.versions[1].assets.clear();
        plugin.versions[1]
            .assets
            .insert("plan9-mips".to_owned(), Asset::default());
        assert!(!plugin_usable_here(&plugin, ABI_VERSION));
    }

    #[test]
    fn plugin_usable_here_uses_the_light_index_summary() {
        let mut plugin = IndexPlugin::default();
        assert!(plugin_usable_here(&plugin, 1), "没有摘要就不藏");

        plugin.platform_min_abi.insert("any".to_owned(), 5);
        assert!(plugin_usable_here(&plugin, 5));
        assert!(!plugin_usable_here(&plugin, 4));

        // 摘要里只有别的平台：本机装不了。
        plugin.platform_min_abi.clear();
        plugin.platform_min_abi.insert("plan9-mips".to_owned(), 1);
        assert!(!plugin_usable_here(&plugin, 99));

        // 0 = 版本没写 ABI：不拦，交给 plugin_init。
        plugin
            .platform_min_abi
            .insert(current_platform().to_owned(), 0);
        assert!(plugin_usable_here(&plugin, 1));
    }

    #[test]
    fn the_list_only_shows_plugins_this_host_can_run() {
        let mut store = Store::new(
            temp("filter-host").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        let mut index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        let mut too_new = index.plugins[0].clone();
        too_new.id = "com.example.too_new".to_owned();
        too_new.name = "TooNew".to_owned();
        too_new.latest = Some("2.0.0".to_owned());
        too_new.versions.clear(); // 轻条目（schema 2）
        too_new.detail = "plugins/com.example.too_new.json".to_owned();
        too_new
            .platform_min_abi
            .insert("any".to_owned(), ABI_VERSION + 1);
        index.plugins.push(too_new);

        store.index = Some(index);
        store.refresh_filtered();
        assert_eq!(store.filtered.len(), 1, "只该留下本机能跑的那个");
        assert_eq!(store.hidden_incompatible, 1);
        assert_eq!(store.title(), "插件商店 (1)");

        // 分片到了、确认装不了：列表自己纠正，不留下错误条目。
        edge_store_with_bad_detail(&mut store);
        assert_eq!(store.filtered.len(), 0);
        assert_eq!(store.hidden_incompatible, 2);
    }

    /// 给上面那个测试塞一份「真实版本表里全是高 ABI」的分片，模拟详情晚到。
    fn edge_store_with_bad_detail(store: &mut Store) {
        let mut detail = IndexPlugin::default();
        detail.id = "com.example.weather".to_owned();
        detail.name = "Weather".to_owned();
        detail.versions.push(IndexVersion {
            version: "9.9.9".to_owned(),
            abi: Some(ABI_VERSION + 1),
            assets: BTreeMap::new(),
            ..IndexVersion::default()
        });
        store.details.insert(detail.id.clone(), detail);
        store.refresh_filtered();
    }

    #[test]
    fn select_version_skips_versions_without_a_package_for_this_platform() {
        let mut plugin = parse_index(INDEX_JSON.as_bytes()).unwrap().plugins[0].clone();
        // 最新版只有别的平台的包；旧版本有 `any`，应该回退。
        plugin.versions[1].assets.clear();
        plugin.versions[1]
            .assets
            .insert("plan9-mips".to_owned(), Asset::default());
        plugin.versions[0].yanked = false;
        plugin.versions[0].assets.clear();
        plugin.versions[0]
            .assets
            .insert("any".to_owned(), Asset::default());
        let version = select_version(&plugin, ABI_VERSION).expect("该回退到有 any 的版本");
        assert_eq!(version.version, "1.0.0");
    }

    #[test]
    fn verify_sha256_is_case_insensitive() {
        let bytes = b"abc";
        let lower = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        verify_sha256(bytes, lower).expect("小写该通过");
        verify_sha256(bytes, &lower.to_ascii_uppercase()).expect("大写也该通过");
        // 前后空白不算数。
        verify_sha256(bytes, &format!("  {lower}  ")).expect("空白该被忽略");
    }

    #[test]
    fn verify_sha256_rejects_mismatch_and_missing_value() {
        let mismatch = verify_sha256(b"abc", "00").expect_err("长度不对该被拒绝");
        assert!(mismatch.contains("sha256"), "{mismatch}");
        let mismatch = verify_sha256(
            b"abc",
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect_err("内容不匹配该被拒绝");
        assert!(mismatch.contains("不匹配"), "{mismatch}");
        let missing = verify_sha256(b"abc", "   ").expect_err("空 sha256 该被拒绝");
        assert!(missing.contains("sha256"), "{missing}");
    }

    #[test]
    fn extract_zip_rejects_zip_slip() {
        let root = temp("zip-slip");
        let bytes = zip_bytes(&[("../evil.txt", b"pwned")]);
        let dest = root.join("out");
        let error = extract_zip(&bytes, &dest).expect_err("zip-slip 必须被拒绝");
        assert!(
            error.contains("zip-slip") || error.contains(".."),
            "{error}"
        );
        assert!(!root.join("evil.txt").exists(), "不许在目标目录之外落文件");
        assert!(!dest.join("..").join("evil.txt").exists());
    }

    #[test]
    fn extract_zip_writes_regular_entries() {
        let root = temp("extract-ok");
        let bytes = zip_bytes(&[
            ("plugin.json", br#"{"schema":1}"#),
            ("bin/x.dll", b"fake dll"),
        ]);
        let dest = root.join("out");
        extract_zip(&bytes, &dest).expect("正常包该解开");
        assert_eq!(
            std::fs::read(dest.join("bin").join("x.dll")).unwrap(),
            b"fake dll"
        );
    }

    #[test]
    fn extract_zip_rejects_case_collisions_and_reserved_names() {
        let root = temp("zip-collision");
        let bytes = zip_bytes(&[("bin/x.dll", b"a"), ("BIN/X.DLL", b"b")]);
        let error = extract_zip(&bytes, &root.join("out")).expect_err("大小写折叠冲突该被拒绝");
        assert!(error.contains("大小写"), "{error}");

        let bytes = zip_bytes(&[("CON", b"x")]);
        let error = extract_zip(&bytes, &root.join("out2")).expect_err("保留名该被拒绝");
        assert!(error.contains("保留"), "{error}");

        let bytes = zip_bytes(&[("bin/x.dll.", b"x")]);
        let error = extract_zip(&bytes, &root.join("out3")).expect_err("尾点该被拒绝");
        assert!(error.contains("结尾"), "{error}");
    }

    #[test]
    fn install_from_bytes_lands_a_native_bundle() {
        let root = temp("install-native");
        let plugins = root.join("plugins");
        let bytes = plugin_zip(
            "com.example.demo",
            "1.2.0",
            "native",
            "bin/x.dll",
            b"fake dll bytes",
        );

        let dest = install_from_bytes(&bytes, "com.example.demo", "1.2.0", &plugins)
            .expect("本地安装该成功");
        assert_eq!(dest, plugins.join("com.example.demo"));
        assert_eq!(
            std::fs::read(dest.join("bin").join("x.dll")).unwrap(),
            b"fake dll bytes",
            "入口内容要原样落盘"
        );
        let manifest = BundleManifest::load(&dest).expect("装完该能读回 plugin.json");
        assert_eq!(manifest.id, "com.example.demo");
        assert_eq!(manifest.kind, PluginKind::Native);
        // staging 必须清理干净（成功时 rename 走了，目录不该还在）。
        assert!(!plugins.join(STAGING_DIR).join("com.example.demo").exists());
    }

    #[test]
    fn install_from_bytes_puts_scripts_under_scripts_dir() {
        let root = temp("install-script");
        let plugins = root.join("plugins");
        let bytes = plugin_zip(
            "com.example.py",
            "0.1.0",
            "python",
            "main.py",
            b"print('hi')",
        );
        let dest = install_from_bytes(&bytes, "com.example.py", "0.1.0", &plugins)
            .expect("脚本包该装成功");
        assert_eq!(dest, plugins.join(SCRIPTS_DIR).join("com.example.py"));
        assert_eq!(std::fs::read(dest.join("main.py")).unwrap(), b"print('hi')");
    }

    #[test]
    fn install_from_bytes_replaces_an_existing_target_and_keeps_a_backup() {
        let root = temp("install-replace");
        let plugins = root.join("plugins");
        let first = plugin_zip("com.example.demo", "1.0.0", "native", "bin/x.dll", b"one");
        install_from_bytes(&first, "com.example.demo", "1.0.0", &plugins).expect("第一次该成功");

        let second = plugin_zip("com.example.demo", "1.1.0", "native", "bin/x.dll", b"two");
        let dest = install_from_bytes(&second, "com.example.demo", "1.1.0", &plugins)
            .expect("换版本该成功（旧包进 .backup）");
        assert_eq!(dest, plugins.join("com.example.demo"));
        assert_eq!(
            std::fs::read(dest.join("bin").join("x.dll")).unwrap(),
            b"two"
        );
        let backup = plugins.join(BACKUP_DIR).join("com.example.demo");
        assert!(backup.is_dir(), "旧版本该留在 {backup:?} 里");
        assert_eq!(
            std::fs::read(backup.join("bin").join("x.dll")).unwrap(),
            b"one"
        );
        assert!(
            !plugins.join(STAGING_DIR).join("com.example.demo").exists(),
            "成功也要清掉 staging"
        );
        // `.backup/` 点开头：已安装列表只该看见当前版本。
        assert_eq!(scan_installed(&plugins).len(), 1);
    }

    #[test]
    fn backup_path_mirrors_the_bundle_layout() {
        let plugins = Path::new("plugins");
        assert_eq!(
            backup_path(plugins, &plugins.join("com.example.native")),
            plugins.join(BACKUP_DIR).join("com.example.native")
        );
        assert_eq!(
            backup_path(
                plugins,
                &plugins.join(SCRIPTS_DIR).join("com.example.script")
            ),
            plugins
                .join(BACKUP_DIR)
                .join(SCRIPTS_DIR)
                .join("com.example.script")
        );
    }

    #[test]
    fn install_from_bytes_checks_id_and_version() {
        let root = temp("install-mismatch");
        let plugins = root.join("plugins");
        let bytes = plugin_zip("com.example.real", "1.0.0", "native", "bin/x.dll", b"x");

        let error = install_from_bytes(&bytes, "com.example.other", "1.0.0", &plugins)
            .expect_err("id 不一致该被拒绝");
        assert!(error.contains("id"), "{error}");
        assert!(!plugins.join("com.example.other").exists());
        assert!(!plugins.join(STAGING_DIR).join("com.example.other").exists());

        let error = install_from_bytes(&bytes, "com.example.real", "2.0.0", &plugins)
            .expect_err("版本不一致该被拒绝");
        assert!(error.contains("版本"), "{error}");
        assert!(!plugins.join("com.example.real").exists());
    }

    #[test]
    fn install_from_bytes_rejects_an_unsafe_id_and_a_missing_entry() {
        let root = temp("install-bad");
        let plugins = root.join("plugins");
        let error = install_from_bytes(b"whatever", "../escape", "1.0.0", &plugins)
            .expect_err("id 带 .. 必须被拒绝");
        assert!(error.contains("id"), "{error}");
        assert!(!root.join("escape").exists());

        // plugin.json 说 entry 是 bin/x.dll，但包里没有这个文件。
        let manifest = r#"{"schema":1,"id":"com.example.broken","name":"B","version":"1.0.0","kind":"native","entry":"bin/x.dll"}"#;
        let bytes = zip_bytes(&[(BUNDLE_MANIFEST, manifest.as_bytes())]);
        let error = install_from_bytes(&bytes, "com.example.broken", "1.0.0", &plugins)
            .expect_err("缺入口该被拒绝");
        assert!(error.contains("入口"), "{error}");
        assert!(!plugins.join("com.example.broken").exists());
    }

    #[test]
    fn search_matches_id_name_and_summary() {
        let plugin = IndexPlugin {
            id: "com.example.weather".to_owned(),
            name: "天气".to_owned(),
            summary: "一句话天气".to_owned(),
            ..IndexPlugin::default()
        };
        assert!(plugin_matches(&plugin, ""), "空过滤词匹配所有");
        assert!(plugin_matches(&plugin, "weather"));
        assert!(plugin_matches(&plugin, "com.example"));
        assert!(plugin_matches(&plugin, "天气"));
        assert!(!plugin_matches(&plugin, "calendar"));
    }

    #[test]
    fn esc_in_search_mode_only_leaves_the_input_state() {
        let mut store = Store::new(temp("keys").join("plugins"), None);
        assert_eq!(
            store.handle_key(key(KeyCode::Char('/'))),
            StoreKey::Consumed
        );
        // 输入态下 q 是普通字符，不是「退出」。
        assert_eq!(
            store.handle_key(key(KeyCode::Char('q'))),
            StoreKey::Consumed
        );
        assert_eq!(store.search.as_deref(), Some("q"));
        // Esc 只退出输入态（并把过滤词回滚成进入前的值）。
        assert_eq!(store.handle_key(key(KeyCode::Esc)), StoreKey::Consumed);
        assert_eq!(store.search, None);
        assert_eq!(store.query, "");
        // 非输入态再按 Esc 才关页。
        assert_eq!(store.handle_key(key(KeyCode::Esc)), StoreKey::Close);
    }

    #[test]
    fn enter_search_confirms_the_filter() {
        let mut store = Store::new(
            temp("keys-confirm").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        store.index = Some(parse_index(INDEX_JSON.as_bytes()).unwrap());
        store.refresh_filtered();
        store.handle_key(key(KeyCode::Char('/')));
        for character in "weather".chars() {
            store.handle_key(key(KeyCode::Char(character)));
        }
        store.handle_key(key(KeyCode::Enter));
        assert_eq!(store.query, "weather");
        assert_eq!(store.filtered.len(), 1);
        assert_eq!(store.title(), "插件商店 (1/1)");
    }

    #[test]
    fn installing_without_a_registry_says_where_to_configure_it() {
        let mut store = Store::new(temp("unconfigured").join("plugins"), None);
        store.start_install();
        match store.status {
            Status::Error(ref text) => assert!(text.contains("registry_url"), "{text}"),
            ref other => panic!("该报未配置，实际 {other:?}"),
        }
        assert_eq!(store.title(), "插件商店（未配置）");
        assert!(store.footer_hint().contains("Enter 安装"));
    }

    #[test]
    fn an_incompatible_picked_version_fails_before_downloading() {
        let mut store = Store::new(
            temp("precheck").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        let mut index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        // 1.0.0 修复成可用（任意平台），1.2.0 抬到宿主之上：
        // 条目本身还在列表里（有旧版本可装），但用户硬选 1.2.0 要当场拒绝。
        index.plugins[0].versions[0].yanked = false;
        index.plugins[0].versions[0]
            .assets
            .insert("any".to_owned(), Asset::default());
        index.plugins[0].versions[1].abi = Some(ABI_VERSION + 1);
        store.index = Some(index);
        store.refresh_filtered();
        assert_eq!(store.filtered.len(), 1, "有兼容旧版本的条目仍该显示");

        store
            .chosen_versions
            .insert("com.example.weather".to_owned(), "1.2.0".to_owned());
        store.start_install();
        match store.status {
            Status::Error(ref text) => assert!(text.contains("ABI"), "{text}"),
            ref other => panic!("该报 ABI 不兼容，实际 {other:?}"),
        }
        assert!(!store.busy, "没起下载线程就不该 busy");
    }

    #[test]
    fn scanning_finds_native_and_script_bundles() {
        let plugins = temp("scan").join("plugins");
        let native = plugins.join("com.example.native");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(
            native.join(BUNDLE_MANIFEST),
            r#"{"schema":1,"id":"com.example.native","name":"N","version":"1.0.0","kind":"native","entry":"bin/n.dll"}"#,
        )
        .unwrap();
        let script = plugins.join(SCRIPTS_DIR).join("com.example.script");
        std::fs::create_dir_all(&script).unwrap();
        std::fs::write(
            script.join(BUNDLE_MANIFEST),
            r#"{"schema":1,"id":"com.example.script","name":"S","version":"0.1.0","kind":"js","entry":"index.js"}"#,
        )
        .unwrap();
        // 隐藏目录与没有清单的目录不该进已安装列表。
        std::fs::create_dir_all(plugins.join(".staging").join("half")).unwrap();
        std::fs::write(
            plugins.join(".staging").join("half").join(BUNDLE_MANIFEST),
            r#"{"schema":1,"id":"half","name":"H","version":"1.0.0","kind":"native","entry":"x.dll"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(plugins.join("no-manifest")).unwrap();

        let found = scan_installed(&plugins);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].id, "com.example.native");
        assert_eq!(found[0].kind, PluginKind::Native);
        assert_eq!(found[1].id, "com.example.script");
        assert_eq!(found[1].kind, PluginKind::Js);
    }

    /// 版本选择器：默认停在「将安装」的版本；装不了的版本可以看见但不能选定。
    #[test]
    fn version_picker_selects_an_older_compatible_version() {
        let mut store = Store::new(
            temp("picker").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        let mut index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        let mut newest = index.plugins[0].versions[1].clone();
        newest.version = "1.4.0".to_owned();
        newest.abi = Some(ABI_VERSION + 1);
        index.plugins[0].versions.push(newest);
        index.plugins[0].latest = Some("1.4.0".to_owned());
        store.index = Some(index);
        store.refresh_filtered();

        store.handle_key(key(KeyCode::Char('v')));
        assert!(store.version_picker.is_some(), "v 该打开版本选择器");
        assert_eq!(
            store.version_picker.as_ref().unwrap().cursor,
            1,
            "光标该落在自动选中的 1.2.0（ABI 兼容的最新版）"
        );

        // 移到需要新 ABI 的 1.4.0：Enter 不选定，选择器留着并给出原因。
        store.handle_key(key(KeyCode::Down));
        store.handle_key(key(KeyCode::Enter));
        assert!(store.version_picker.is_some());
        assert!(
            matches!(store.status, Status::Error(_)),
            "{:?}",
            store.status
        );
        assert!(store.chosen_versions.is_empty());

        // 回到 1.2.0 选定。
        store.handle_key(key(KeyCode::Up));
        store.handle_key(key(KeyCode::Enter));
        assert!(store.version_picker.is_none());
        assert_eq!(
            store
                .chosen_versions
                .get("com.example.weather")
                .map(String::as_str),
            Some("1.2.0")
        );
    }

    #[test]
    fn rollback_swaps_the_backup_back() {
        let root = temp("rollback");
        let plugins = root.join("plugins");
        let first = plugin_zip("com.example.demo", "1.0.0", "native", "bin/x.dll", b"one");
        install_from_bytes(&first, "com.example.demo", "1.0.0", &plugins).unwrap();
        let second = plugin_zip("com.example.demo", "1.1.0", "native", "bin/x.dll", b"two");
        install_from_bytes(&second, "com.example.demo", "1.1.0", &plugins).unwrap();

        let mut store = Store::new(
            plugins.clone(),
            Some("https://example.com/index.json".to_owned()),
        );
        let mut index = parse_index(INDEX_JSON.as_bytes()).unwrap();
        index.plugins[0].id = "com.example.demo".to_owned();
        store.index = Some(index);
        store.refresh_filtered();
        store.rescan();

        store.rollback_selected();
        assert!(
            matches!(store.status, Status::Done(_)),
            "回滚该成功：{:?}",
            store.status
        );
        let manifest = BundleManifest::load(&plugins.join("com.example.demo")).unwrap();
        assert_eq!(manifest.version, "1.0.0");
        assert!(
            !plugins.join(BACKUP_DIR).join("com.example.demo").exists(),
            "备份被换回来之后不该还留着"
        );
    }

    /// 造一份带依赖关系的索引：`app.alpha` 硬依赖 `lib.base`（由 `lib.base.pack` 提供），
    /// 软依赖 `media.ffmpeg`；两个资产都用 any，任何平台都能选。
    fn dependency_index() -> Index {
        parse_index(
            r#"{"schema":1,"plugins":[
                {"id":"app.alpha","name":"Alpha","latest":"1.0.0","versions":[{
                    "version":"1.0.0","abi":0,"depends":["lib.base"],
                    "optional_depends":["media.ffmpeg"],"provides":["alpha.api"],
                    "assets":{"any":{"url":"https://example.com/a.zip","sha256":"aa","size":1}}}]},
                {"id":"lib.base.pack","name":"基础库","latest":"2.0.0","versions":[{
                    "version":"2.0.0","abi":0,"provides":["lib.base"],
                    "assets":{"any":{"url":"https://example.com/b.zip","sha256":"bb","size":1}}}]},
                {"id":"media.ffmpeg","name":"FFmpeg","latest":"0.5.0","versions":[{
                    "version":"0.5.0","abi":0,
                    "assets":{"any":{"url":"https://example.com/c.zip","sha256":"cc","size":1}}}]},
                {"id":"media.audio","name":"Audio","latest":"0.1.0","versions":[{
                    "version":"0.1.0","abi":0,
                    "assets":{"any":{"url":"https://example.com/d.zip","sha256":"dd","size":1}}}]}
            ]}"#
            .as_bytes(),
        )
        .expect("依赖索引该解析成功")
    }

    #[test]
    fn the_index_accepts_a_provides_field_and_defaults_it_to_empty() {
        let index = dependency_index();
        let alpha = index
            .plugins
            .iter()
            .find(|plugin| plugin.id == "app.alpha")
            .unwrap();
        assert_eq!(alpha.versions[0].provides, ["alpha.api"]);
        let ffmpeg = index
            .plugins
            .iter()
            .find(|plugin| plugin.id == "media.ffmpeg")
            .unwrap();
        assert!(
            ffmpeg.versions[0].provides.is_empty(),
            "没写 provides 时是空表"
        );
    }

    /// 一键安装：硬依赖在前、主插件在后，软依赖也一起排上。
    #[test]
    fn the_install_plan_puts_dependencies_first() {
        let mut store = Store::new(
            temp("plan-order").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        store.index = Some(dependency_index());
        store.refresh_filtered();
        let plugin = store.find_plugin("app.alpha").expect("该按 id 找到");
        let plan = store.build_install_plan(&plugin).expect("该算出计划");
        let order: Vec<&str> = plan.jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(
            order,
            ["lib.base.pack", "media.ffmpeg", "app.alpha"],
            "依赖在前"
        );
        // 服务名 lib.base 被解析成提供它的 lib.base.pack。
        let hard = plan.deps.iter().find(|dep| dep.hard).expect("该有硬依赖行");
        assert_eq!(hard.name, "lib.base");
        assert!(hard.installable(), "索引里有，能自动装");
        assert_eq!(hard.auto_install_id(), Some("lib.base.pack"));
    }

    /// 已装的依赖不再排进计划；全装好了就直说。
    #[test]
    fn an_already_installed_dependency_is_skipped() {
        let root = temp("plan-skip");
        let plugins = root.join("plugins");
        let dep = plugins.join("lib.base.pack");
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::write(
            dep.join(BUNDLE_MANIFEST),
            r#"{"schema":1,"id":"lib.base.pack","name":"基础库","version":"2.0.0","kind":"native","entry":"x.dll","provides":["lib.base"]}"#,
        )
        .unwrap();
        let mut store = Store::new(plugins, Some("https://example.com/index.json".to_owned()));
        store.index = Some(dependency_index());
        store.refresh_filtered();
        store.rescan();
        let plugin = store.find_plugin("app.alpha").unwrap();
        let plan = store.build_install_plan(&plugin).unwrap();
        assert!(
            !plan.jobs.iter().any(|job| job.id == "lib.base.pack"),
            "已装的硬依赖不该再下一遍"
        );
        assert!(plan.skipped.contains(&"lib.base.pack".to_owned()));
        let hard = plan.deps.iter().find(|dep| dep.hard).unwrap();
        assert!(
            matches!(hard.state, DepState::Provided { .. }),
            "该认成已提供"
        );
    }

    /// 硬依赖在索引里找不到：计划照样给出来，但把「装上也跑不起来」写清楚。
    #[test]
    fn a_missing_hard_dependency_is_reported_and_forces_a_confirmation() {
        let mut store = Store::new(
            temp("plan-missing").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        let index = parse_index(
            br#"{"schema":1,"plugins":[{"id":"app.beta","name":"Beta","latest":"1.0.0",
                "versions":[{"version":"1.0.0","abi":0,"depends":["nope.service"],
                "assets":{"any":{"url":"https://example.com/b.zip","sha256":"bb","size":1}}}]}]}"#,
        )
        .unwrap();
        store.index = Some(index);
        store.refresh_filtered();
        store.submit_install("app.beta", false);
        assert!(
            store.pending_install.is_some(),
            "有硬依赖缺失时要先给出计划让人确认，而不是直接装"
        );
        let plan = store.pending_install.as_ref().unwrap();
        assert_eq!(plan.missing_hard().len(), 1);
        let summary = plan.summary();
        assert!(summary.contains("硬依赖缺失"), "{summary}");
        assert!(summary.contains("nope.service"), "{summary}");
    }

    /// 按 id 一键安装：精确 id、唯一前缀、唯一名称都能找到；对不上就报清楚。
    #[test]
    fn find_plugin_accepts_a_unique_prefix_or_name() {
        let mut store = Store::new(
            temp("plan-find").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        store.index = Some(dependency_index());
        assert_eq!(store.find_plugin("app.alpha").unwrap().id, "app.alpha");
        assert_eq!(store.find_plugin(" app.al ").unwrap().id, "app.alpha");
        assert_eq!(store.find_plugin("FFmpeg").unwrap().id, "media.ffmpeg");
        assert!(
            store
                .find_plugin("")
                .expect_err("空输入该报错")
                .contains("id")
        );
        assert!(
            store
                .find_plugin("media")
                .expect_err("前缀对上多个时要报错")
                .contains("多个")
        );
        // 唯一前缀照样能装（lib.base.pack 是索引里唯一以 lib 开头的）。
        assert_eq!(store.find_plugin("lib").unwrap().id, "lib.base.pack");
        assert!(store.find_plugin("nothing").is_err());
    }

    /// 一键安装框：i 打开、输入 id、Enter 提交、Esc 关掉。
    #[test]
    fn the_install_dialog_edits_and_submits() {
        let mut store = Store::new(
            temp("plan-dialog").join("plugins"),
            Some("https://example.com/index.json".to_owned()),
        );
        store.index = Some(dependency_index());
        store.refresh_filtered();
        assert_eq!(
            store.handle_key(key(KeyCode::Char('i'))),
            StoreKey::Consumed
        );
        let count = store
            .install_dialog
            .as_ref()
            .expect("i 该打开安装框")
            .input
            .chars()
            .count();
        // 清空再逐字输入 media.ffmpeg，Enter 提交。
        for _ in 0..count {
            store.handle_key(key(KeyCode::Backspace));
        }
        for character in "media.ffmpeg".chars() {
            store.handle_key(key(KeyCode::Char(character)));
        }
        store.handle_key(key(KeyCode::Enter));
        assert!(store.install_dialog.is_none(), "提交后该收起输入框");
        assert!(
            store.pending_install.is_none(),
            "不需要确认的单装不该停在确认态"
        );
    }

    #[test]
    fn multiple_sources_merge_in_priority_order_and_keep_detail_base() {
        let first = "https://first.example/index.json";
        let second = "https://second.example/index.json";
        let mut store = Store::with_registries(
            temp("multi-source").join("plugins"),
            vec![first.to_owned(), second.to_owned()],
        );
        let plugin = |id: &str, latest: &str| IndexPlugin {
            id: id.to_owned(),
            name: id.to_owned(),
            latest: Some(latest.to_owned()),
            ..IndexPlugin::default()
        };
        store.source_indices.insert(
            first.to_owned(),
            index_with_source(
                Index {
                    plugins: vec![plugin("dup", "1.0.0"), plugin("first.only", "1.0.0")],
                    ..Index::default()
                },
                first,
            ),
        );
        store.source_indices.insert(
            second.to_owned(),
            index_with_source(
                Index {
                    plugins: vec![plugin("dup", "9.0.0"), plugin("second.only", "1.0.0")],
                    ..Index::default()
                },
                second,
            ),
        );

        store.rebuild_index(false);

        let index = store.index.as_ref().unwrap();
        assert_eq!(index.plugins.len(), 3, "同 id 只能出现一次");
        let dup = index
            .plugins
            .iter()
            .find(|plugin| plugin.id == "dup")
            .unwrap();
        assert_eq!(dup.latest.as_deref(), Some("1.0.0"), "第一个源优先");
        assert_eq!(
            dup.source_url.as_deref(),
            Some(first),
            "分片必须相对自己的源"
        );
    }

    #[test]
    fn multiple_source_caches_do_not_overwrite_each_other() {
        let cache = temp("multi-cache").join(CACHE_DIR);
        let first = "https://first.example/index.json";
        let second = "https://second.example/index.json";
        write_cache(&cache, first, INDEX_JSON.as_bytes(), Some("\"first\""));
        write_cache(&cache, second, INDEX_JSON.as_bytes(), Some("\"second\""));

        assert_eq!(read_cached_index(&cache, first).unwrap().plugins.len(), 1);
        assert_eq!(read_cached_index(&cache, second).unwrap().plugins.len(), 1);
        assert_eq!(read_cache_etag(&cache, first).as_deref(), Some("\"first\""));
        assert_eq!(
            read_cache_etag(&cache, second).as_deref(),
            Some("\"second\"")
        );
    }

    #[test]
    fn installed_plugins_are_first_and_unlisted_entries_stay_visible() {
        let mut store = Store::with_registries(
            temp("installed-first").join("plugins"),
            vec!["https://example.com/index.json".to_owned()],
        );
        store.installed = vec![
            Installed {
                id: "z.local".to_owned(),
                name: "Zeta".to_owned(),
                version: "3.0.0".to_owned(),
                kind: PluginKind::Native,
                path: PathBuf::new(),
                provides: Vec::new(),
            },
            Installed {
                id: "a.installed".to_owned(),
                name: "Alpha".to_owned(),
                version: "1.0.0".to_owned(),
                kind: PluginKind::Native,
                path: PathBuf::new(),
                provides: Vec::new(),
            },
        ];
        store.index = Some(Index {
            plugins: vec![
                IndexPlugin {
                    id: "a.installed".to_owned(),
                    name: "Alpha".to_owned(),
                    latest: Some("9.0.0".to_owned()),
                    versions: vec![IndexVersion {
                        version: "9.0.0".to_owned(),
                        abi: Some(ABI_VERSION + 1),
                        assets: BTreeMap::from([("any".to_owned(), Asset::default())]),
                        ..IndexVersion::default()
                    }],
                    ..IndexPlugin::default()
                },
                IndexPlugin {
                    id: "shop.available".to_owned(),
                    name: "Available".to_owned(),
                    ..IndexPlugin::default()
                },
            ],
            ..Index::default()
        });

        store.refresh_filtered();

        let ids: Vec<&str> = store
            .filtered
            .iter()
            .map(|position| store.index.as_ref().unwrap().plugins[*position].id.as_str())
            .collect();
        assert_eq!(ids, ["a.installed", "z.local", "shop.available"]);
        assert!(
            store.find_plugin("z.local").is_err(),
            "未收录的本地包不能安装"
        );
    }

    #[test]
    fn installed_version_states_distinguish_upgrade_downgrade_and_switch() {
        let mut store = Store::with_registries(
            temp("version-states").join("plugins"),
            vec!["https://example.com/index.json".to_owned()],
        );
        let version = |version: &str| IndexVersion {
            version: version.to_owned(),
            abi: Some(0),
            assets: BTreeMap::from([("any".to_owned(), Asset::default())]),
            ..IndexVersion::default()
        };
        let plugin = IndexPlugin {
            id: "demo".to_owned(),
            name: "Demo".to_owned(),
            latest: Some("2.0.0".to_owned()),
            versions: vec![version("1.0.0"), version("2.0.0")],
            ..IndexPlugin::default()
        };
        store.index = Some(Index {
            plugins: vec![plugin.clone()],
            ..Index::default()
        });

        for (installed, expected) in [
            ("1.0.0", VersionState::Upgrade),
            ("2.0.0", VersionState::Switch),
            ("3.0.0", VersionState::Downgrade),
        ] {
            store.installed = vec![Installed {
                id: plugin.id.clone(),
                name: plugin.name.clone(),
                version: installed.to_owned(),
                kind: PluginKind::Native,
                path: PathBuf::new(),
                provides: Vec::new(),
            }];
            assert_eq!(
                store.installed_state(&plugin),
                Some(expected),
                "{installed}"
            );
        }
    }

    #[test]
    fn installed_sharded_plugins_are_all_queued_for_version_checks() {
        let mut store = Store::with_registries(
            temp("queue-installed").join("plugins"),
            vec!["https://example.com/index.json".to_owned()],
        );
        store.installed = ["shard.a", "shard.b", "inline.c"]
            .into_iter()
            .map(|id| Installed {
                id: id.to_owned(),
                name: id.to_owned(),
                version: "1.0.0".to_owned(),
                kind: PluginKind::Native,
                path: PathBuf::new(),
                provides: Vec::new(),
            })
            .collect();
        let light = |id: &str| IndexPlugin {
            id: id.to_owned(),
            name: id.to_owned(),
            detail: format!("plugins/{id}.json"),
            ..IndexPlugin::default()
        };
        store.index = Some(Index {
            plugins: vec![
                light("shard.a"),
                light("shard.b"),
                IndexPlugin {
                    id: "inline.c".to_owned(),
                    name: "Inline".to_owned(),
                    versions: vec![IndexVersion {
                        version: "1.0.0".to_owned(),
                        assets: BTreeMap::from([("any".to_owned(), Asset::default())]),
                        ..IndexVersion::default()
                    }],
                    ..IndexPlugin::default()
                },
            ],
            ..Index::default()
        });

        store.queue_installed_details();

        assert_eq!(store.detail_queue.len(), 2);
        assert!(store.detail_queue.contains(&"shard.a".to_owned()));
        assert!(store.detail_queue.contains(&"shard.b".to_owned()));
    }
}
