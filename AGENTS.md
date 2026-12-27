# AGENTS.md — fuyubot

> ⚠️ **2026-12-28：脚本插件已取消，`FuyuBot-Script` 仓库已归档，不再支持。**
> 本文中涉及 FuyuBot-Script、脚本插件（`plugins/scripts/`、Python / JS / TS 脚本）的条目
> 属于历史记录，不再作为当前行为依据；插件统一用 Rust / C / C++ / Go 写动态库。
> 当前公开文档见 [FuyuBot-Docs](https://catmoecircle.github.io/FuyuBot-docs/)。

## 这是什么

基于 TDLib 的 Telegram bot / user 框架：**一个宿主进程 + N 个动态库插件**。
插件是 cdylib（`.dll` / `.so` / `.dylib`），只认四个导出符号与一张 `HostApiVTable`（ABI 版本 6）。
TDLib 在**运行时**动态加载（`fuyubot-tdlib::loader`），`td_api.tl` 在**编译期**转成 Rust 类型与可校验元数据。

四个仓库（本仓只放运行时）：

| 仓库 | 放什么 |
| --- | --- |
| **Fuyu-Bot**（本仓） | 运行时全部 + `fuyubot-abi` + `fuyubot-tdlib-sys`（后两个发 crates.io） |
| FuyuBot-Script | 一个脚本插件宿主 `fuyubot-script`（Python + JS/TS 同一个 dll）+ 两个薄 SDK（PyPI / npm）。没有 CLI、没有示例 |
| FuyuBot-Docs | 文档站（<https://catmoecircle.github.io/FuyuBot-Docs/>，源在 `content/docs/**`） |
| [FuyuBot-for-Android](https://github.com/CatMoeCircle/FuyuBot-for-Android) | Android 图形客户端（fuyuTD，Kotlin + Compose）。**不含内核**：APK 由本仓 `release-bot.yml` 编出来 |

跨仓依赖只有一条、单向：FuyuBot-Script 通过 crates.io 依赖本仓的 `fuyubot-abi`。
**crates.io 上本仓发 `fuyubot-abi` 与 `fuyubot-tdlib-sys` 两个包**；SDK 时代的其余 crate 已删除（仓库内移除 + crates.io yank）。

## 结构

| crate | 一句话 |
| --- | --- |
| `fuyubot-cli` | 二进制 `fuyubot`：`init` / `run` / `status` / `stop` / `config` / `plugin`（clap） |
| `fuyubot-core` | Cordis 内核：`Context`（按**名字**寻址的服务表）/ `Effect` / `Plugin`（含 `inject`）/ `PluginManager`（Fiber 生命周期与依赖跟踪）。不认识 Telegram |
| `fuyubot-abi` | C ABI：`HostApiVTable`（2 个 u32 + `host_ctx` + 27 个函数指针）、`PluginHandle`、`define_plugin!`、cbindgen 头文件 |
| `fuyubot-tdlib-sys` | 绑定层：`td_api.tl` → 类型 + 元数据 + FFI 声明（无 tokio / 无网络） |
| `fuyubot-tdlib` | `loader`（四级定位）+ `client`（`td_receive` 循环、`ReceiveLoop`）+ `authorize`（授权状态机）+ `session`（建客户端 / 登录 / `getMe` / 关会话） |
| `fuyubot-event` / `service` / `tool` / `middleware` | 四个机制 crate，只依赖 `core`，彼此不依赖 |
| `fuyubot-loader` | 唯一宿主层：VTable 桥、更新管线、插件加载、注册回滚 |
| `fuyubot-app` | 宿主编排层：把「内核 → 宿主 → 接 TDLib → 装插件 → 登录 → 分发 → 收摊」写在一处；交互全走 `AppHost` trait。CLI 与 Android JNI 共用 |
| `fuyubot-android` | Android 的 JNI 运行时（`cdylib`，`libfuyubotjni.so`）：只交付 `.so`，不出 APK / UI；保活归 APK 作者 |
| `fuyubot-simplify` | TDLib 便捷封装（发消息 / 编辑 / Markdown → entities / 命令解析）；`ops` 模块是它的 JSON 操作表，宿主 ABI v5 的 `simplify_invoke*` 就跑它 |
| `plugins/` · `examples/` · `tests/` | 按角色分目录：`plugins/` = 三个内置插件（`/start`、`/help`、`/plugins`）；`examples/fuyubot-plugin-demo` = 最小示例（也是加载器夹具）；`tests/` = ABI / 清单 / 作用域夹具（`badabi`、`manifest-fixture`、`scope-fixture`） |

数据流：插件的 `on/invoke/emit/middleware` → `HostApiVTable` → `HostRuntime`（事件总线 / 服务 / 工具 / 管线 / TdClient）
→ 更新走六阶段 + 双通道（`"update"` 与具体 `@type`），响应按 `@request_id` 回到发起插件。
细节都在文档站的[架构页](https://catmoecircle.github.io/FuyuBot-docs/docs/dev/architecture/)。

## 构建

`td_api.tl` 是**必需输入**：`TDLIB_TD_API_TL` → **包内 `vendor/<tdlib-version>/td_api.tl`**（随 crate 发布，crates.io 下游与 docs.rs 靠它，不联网）→ 缓存（`<缓存根>/<版本>/td_api.tl`）→ 从 Releases 下载。
缓存根顺序：`FUYUBOT_TDLIB_VENDORED_CACHE` → `$CARGO_HOME/fuyubot-tdlib-vendored` → 项目本地 `.tdlib-cache/`。
仓里的 `.cargo/config.toml` 已经把缓存指向仓内 `.tdlib-cache`（`relative = true`），本地直接敲命令即可。

```powershell
cargo build --workspace --offline     # 0 退出、0 warning
cargo test  --workspace --offline     # 341 passed / 0 failed / 12 ignored
cargo tree  --workspace --offline     # 无环
cargo fmt --all --check               # 0 diff

cargo bot                             # = fuyubot run（当前目录）
cargo dev                             # 开发跑 = cargo bot + 完整日志（--log-level trace + --trace-updates）
cargo package-bot                     # release：fuyubot.exe + 三个内置插件（tdjson 由 build.rs 放到 exe 同级）
```

## 改动后怎么验证

除默认自检外，按改动面补跑：

```powershell
# 真库（真 tdjson + 真 schema）：改 ffi 符号/arity、loader、tl_schema/tl_codegen、登录授权后必跑
$env:TDLIB_TDJSON_PATH = "F:\Rust\FuyuBot\.tdlib-cache\1.8.72\windows-x86_64"
cargo test -p fuyubot-tdlib --test integration --offline -- --ignored
cargo test -p fuyubot-tdlib --test sibling_dependencies --offline -- --ignored   # 必须单独跑（独占进程）

# vendored 分支（缓存命中就不联网）
cargo test  -p fuyubot-tdlib --features vendored --offline
cargo build -p fuyubot-cli   --features vendored --offline

# CLI 全流程（不需要账号）
target\debug\fuyubot.exe init --dir <项目> --name demo --api-id 1
target\debug\fuyubot.exe run --replay examples\replay\new_message.json --plugin-dir <项目>\plugins

# 文档站（改 content/docs 后）
cd F:\Rust\FuyuBot-Docs
$env:NEXT_PUBLIC_BASE_PATH='/FuyuBot-docs'; $env:NEXT_PUBLIC_SITE_URL='https://catmoecircle.github.io/FuyuBot-docs'
pnpm build        # push main 自动构建发布到 gh-pages（pages.yml）
```

真实账号登录（要真凭据，凭据只走环境变量或交互输入）：

```powershell
Remove-Item -Recurse -Force target\tdlib-login-test
$env:TG_API_ID="…"; $env:TG_API_HASH="…"; $env:TG_BOT_TOKEN="…"
cargo test -p fuyubot-tdlib --test integration --offline -- --ignored real_bot_login --nocapture
```

## 硬约束（编号是跨文件引用锚，保持不变）

1. **Rust 1.99 stable + Edition 2024**，不许 nightly feature。
2. **依赖方向**：`core` 不依赖 `tdlib`；`abi` 不依赖 `core`；`sys` 不依赖任何 fuyu crate；`tdlib` 依赖并重导出 `sys`；`loader` 是唯一同时依赖四机制 + `tdlib` + `abi` + `core` 的 crate。
3. **依赖版本只写在根 `Cargo.toml` 的 `[workspace.dependencies]`**，成员用 `x.workspace = true`。
4. **profile 只写在根 `Cargo.toml`**（`[profile.debug]` 靠 `inherits = "dev"`）。
5. **每个 crate 都要有 `README.md`**，一句话职责。
6. JSON Schema 只用 `fuyubot-tool`；动态库加载只用 `fuyubot-loader`；`cbindgen` 只是 `abi` 的 build-dependency。
7. **tdjson 运行时加载**：禁止 `#[link(name = ...)]`，符号一律走 `ffi::TdApi` + `loader::resolve_symbols`。
8. **加载优先级不要重排**：`TDLIB_TDJSON_PATH` → vendored → exe 同级目录 → Linux 带版本系统库 → 裸库名。
9. `tar`/`flate2`/`sha2` 只服务 vendored；`ureq` 是常开 build-dependency；**运行时依赖图里不许出现它们**（`cargo tree -p fuyubot-tdlib -e normal` 只有 sys / libloading / serde_json / thiserror / tokio）。
   ⚠️ 2026 起例外只有一处：`fuyubot-cli` 的 **TUI 商店**（`panel/store.rs`）可以依赖
   `ureq` / `sha2` / `zip`——它们是 CLI 的依赖，不在 `fuyubot-tdlib` 的 normal 树里，不算违反本条。
10. **`Context` 只暴露 `&self`**：注册走 `provide` 并**持有** `Effect`，不加 `&mut` 接口。
    ⚠️ **2026 P1 起它有了作用域链**：`Context::new()` 永远造**根**（68 个调用点都靠这个），
    子作用域必须显式 `child()`。查找**沿父链**走（自己这层 → 父 → …），注册**只写自己那层**；
    `isolate(name)` 把某个名字从当前作用域及以下的父链查找里摘掉。
    两个刻意的区分：`names()` 报的是「**能看见**什么」（含父级、去掉被隔离的），
    `len()` / `is_empty()` 报的是「**这一层**存了几个」。
    ✅ **2026 起 dylib 插件有各自的作用域**：`HostRuntime` 在 `begin_plugin` 时给每个 owner 建一份
    `ctx.child()`（存 `plugin_contexts`）；插件的 `provide_service` 落自己那层、要跨插件共享得用
    `provide_service_shared` 显式写根、`get_service` 从自己那层沿父链查，`rollback_owner` 连 child
    一起丢弃。⚠️ 但 `PluginManager` 传给**内置 Rust 插件** `apply` 的仍是共享的根（它们本来就是宿主
    的一部分，不是外部插件）；`isolate` 仍然只服务测试替身与宿主自己的代码。
11. **`Effect` 是 `#[must_use]`**：`let _ =` 会立刻回滚；要么存起来，要么显式 drop / rollback。
12. **四个机制 crate 只依赖 `core`，彼此不许依赖**；组合由宿主层做。
13. **与 Context 集成 = `install(ctx)` + 扩展 trait**；服务缺失时报错要带「该怎么 install」。
14. **扩展 trait 不许与 `Context` 固有方法重名**：命名服务叫 `provide_named` / `resolve`
    —— ⚠️ **2026 Cordis 化之后反过来了**：`Context` 自己有了 `provide_named` / `resolve`
    这两个固有方法（服务表现在按名字寻址），所以 `fuyubot-service` 的扩展 trait
    改叫 **`provide_service` / `get_service`**。规矩本身没变：固有方法永远优先。
    ⚠️ **P1 又占了四个名字**：`child` / `isolate` / `is_isolated` / `has_parent`。
    起新扩展方法前先 `grep` 一下 `crates/fuyubot-core/src/context.rs` 的 `pub fn`。
15. **VTable 每个函数首参是 `host: *mut c_void`，每个函数指针字段都是 `Option<...>`**。
16. **跨 ABI 字符串谁分配谁释放**：宿主不 free 插件的指针；宿主返回的是线程局部缓冲，下次调用前有效。
17. **新的宿主桥一律放 `fuyubot-loader`**。
18. 新增公开 ABI 类型要同步 `crates/fuyubot-abi/build.rs` 的 `export.include`，并真的编译一次 C 头文件。
19. **scope 是「额外定向」**：`emit` 发所有人，`emit_scoped` 发「全局 + 该归属」。
20. **更新发两条通道**：具体 `@type` 与兜底 `"update"`。
21. **过滤器里的 `event_type` 只选通道**，不参与负载匹配。
22. **插件与中间件回调必须 `C-unwind`**；`define_plugin!` 自己也要包 `catch_unwind`。
23. **一个 crate 只能展开一次 `define_plugin!`**（四个符号名是 ABI 定死的）。
24. **`td_api.tl` 的函数/构造器只认 `---functions---` / `---types---` 标记**，不做首字母启发式。
25. **`td_api.tl` 是必需输入**，拿不到就构建失败；顺序是 `TDLIB_TD_API_TL` → **包内 `vendor/<tdlib-version>/td_api.tl`** → 缓存 → 下载，缓存根顺序见上文。升 `tdlib-version` 时记得一起加 `vendor/<新版本>/`，否则下游又变回「要联网」。
26. **转换只在编译期**：`td_api.json` + `td_api_generated.rs` 来自同一份 `tl_schema` 实现。
27. **转换失败 = 构建失败**（读不了 / 解析不了 / 没分区标记都 panic）。
28. 生成器规则：类字段 `Option<Box<T>>`、认不出的类型降级 `serde_json::Value`、类 enum 变体字段不写 `pub`、函数 struct 字段写 `pub`。
29. **tdjson 只用 per-client 那套符号**；`TdExecuteFn` 是两参数；往 `TdApi` 加字段要同步 `size_of` 断言。
    **加载之后不卸载**：`TdClient::drop` 只发 `destroy`，`Library` 故意 `forget` 到进程结束——
    TDLib 在第一次 `create` 时就起了自己的 manager / scheduler 线程、活到进程结束，
    `dlclose` 之后它们再跑一步就是访问违例（Android 上表现为「stop 之后整个 App 崩」，2026 定位）。
30. **加载动态库走 `loader::open_library`**（Windows `LOAD_WITH_ALTERED_SEARCH_PATH`），它先查库自己所在目录；插件加载也走它。
31. **`attach_tdlib` 先、`spawn_dispatch` 后**；停止位必须显式持有并 `stop()` + `join().await`
    （正常收摊的唯一正路）。`ReceiveLoop` 的 `Drop` 只做**兜底置位**：把手在错误路径 / panic 里被丢掉时，
    那个 `spawn_blocking` 任务最迟 1s 后自己退出——否则 `tokio::runtime::Runtime::drop` 会**无限期**
    等它，进程卡死在退出那一刻（2026 实测）。别把 `Drop` 当收摊：它不会 join、也不刷盘。
32. **公开 ABI 类型不许用 `macro_rules!` 生成**（cbindgen 不展开宏）。
33. cbindgen 的 `after_includes` 只放宏与注释；用到 ABI 类型的代码放 `config.trailer`。
34. **`Option<fn>` 的签名要内联写**，不能走类型别名（会退化成不完整结构体）。
35. **`fuyubot_plugin.h` 是产物**，权威副本是 `fuyubot_abi::PLUGIN_HEADER`，别签进仓库。
36. **脚本插件四条硬约定**：`plugin_start` 等 `ready`、事件带订阅号、stdio 钉 UTF-8、起不来就报错。
37. **薄 SDK 的协议实现只有一份**：Python / JS 都走 `fuyubot-sdk-native`，语言侧只做「回调 ↔ C 函数指针」的转换；`script_plugin!` 已删（脚本不再各自带 cdylib）。
38. **`run --replay` 不接 TDLib**：回放必须离线可跑。
39. CLI 的模板只有一份来源（`include_str!`），不许复制第二份。
40. **`clap` 只允许出现在 CLI crate 里**，库 crate 不许依赖它。
41. **Bot Token / 手机号 / 两步验证密码一律不落盘**：只走 `TG_BOT_TOKEN` 或交互输入。
    `api_id` / `api_hash` 是**例外**：它们**每次冷启动**都要随 `setTdlibParameters` 发出去
    （session 有效也一样），不记住就得每次手输——`run` 交互问过之后**明文写回**
    `fuyubot.toml` 的 `[telegram]` 段（`api_hash` 不进 `Config` 树，插件 `get_config` 读不到；
    插件写配置只动 `plugin-config/`，**用户配置文件运行时永不重写**，所以不必也不许再补回凭据）。
    写回只发生在「这次真问过」时。
42. **TDLib 字段路径先问真库**（如 `file.id`；`user` 没有 `is_bot` / `username`）。
43. **TDLib 方法名 ≠ Bot API**：发送一律 `sendMessage` + `input_message_content`；参数名以 `td_api.tl` 为准，并留一条 `check_request` 测试。
44. **插件导出表只静态读、绝不 dlopen**：ABI 版本只能由 `plugin_init` 返回的 handle 在运行时判定（静态检查工具已随 SDK 仓删除）。
45. **改文本用编辑器工具**，不要用 shell 读写源码（PowerShell 会把 UTF-8 当 cp936，毁中文并吞换行）。
46. **发布资产契约**：tag `TDLib-v<版本>`、资产名 `TDLib-<os>-<arch>`（cargo 口径）、内容 `.tar.gz`；加平台要同时改 `ASSETS` 与 CI matrix。
47. **实例状态是 `.fuyubot/` 三个文件**：`lock`（只用于独占）、`status`（启动后发布）、`stop`（优雅停止请求）；另有可选的 `log-level`（运行期调插件日志级别的控制文件，新实例拿锁时清掉）。**不要合并**。
48. **构建期把 tdjson 放到可执行文件同级**（`build.rs` 的 staging），改任一侧要同步 `loader::tests`。
49. **发行形态是「下载即用」**：`fuyubot-<版本>-<OS>-<平台>.zip`（`<OS>` = windows / linux / macos，
    `<平台>` = x86_64 / aarch64），**解压出来就是本体**（zip 里不再套一层目录），
    内容是 exe + tdjson + `plugins/`；内置插件**不单独打包**，中间 tar.gz 只留在 Actions artifacts。
    内置插件也走分发格式 v1：发布包与项目的 `plugins/` 里都是 `plugins/<id>/plugin.json` + `bin/*`，
    不再有平铺 dll（老项目里的平铺产物由 `init` / `run` 就地迁成包）。
50. **Go 的 c-shared 插件不能卸载**：识别 `Go buildinf` 魔数并故意不卸载；同进程重复加载不可靠。
51. **发布顺序**：本仓发 `fuyubot-abi` / `fuyubot-tdlib-sys` →
    FuyuBot-Script 发各平台 dll 资产（不进 crates.io）。不要把 patch 写进下游的 `Cargo.toml`。
52. **插件配置段是 `[plugin.<插件名>]`**（ABI v4）：插件名点分 → TOML 嵌套表，宿主把插件名当**点路径**在 `plugin` 表里下钻（`fuyubot.manage` → `plugin.fuyubot.manage`）。`get_config(section, key)` 的 `section` 按**配置文件里的段名**寻址（`parse_section`）：`plugin.fuyubot.music`、`[plugin.fuyubot.music]`、裸插件名、顶层 `[bot]` 都认；**空串 = 自己那段**（走 `executor_name`，与 `set_config` 同一个默认）。`set_config(key, value)` **没有 section 参数**，只写**执行者**自己那段（靠 `owner_names` 映射判定，插件无法伪造）。要写别人的段走 `set_config_section(section, key, value)`（v6 尾部追加）：目标显式、**只接受 `plugin.*`**（顶层归用户，写了会被拒）、规则相同、宿主记一行「谁改了谁」。
    **配置是三层叠出来的**（后者只填前者的缺失键）：包默认（`plugin.json` 的 `config`，`fuyubot-loader` 在 `DylibPlugin::new` 里合并）< 运行时落盘（`<root>/plugin-config/<插件名>.toml`）< 用户配置（`fuyubot.toml` 的 `[plugin.<名>]`，**最高**）。
    **`set_config` 只写自己那一个文件**：段级、原子替换（同目录 `.toml.tmp` → `rename`）、只落这次改的键；`fuyubot.toml` **运行时永不重写**（注释与 `api_hash` 不会被卷走，`persist_toml` 已删除）。用户配置里钉住的键**拒绝写**（返回错误），不许「写完下次启动被静默盖回去」；没有配置文件（`config_path = None`）时同样报错，不许静默只写内存。写盘失败要还原内存。
    脚本插件侧同步入口是 `plugin_config()` / `pluginConfig()`（中间插件在 spawn 前把自己的段塞进 `config` 的 `plugin_config` 键）。
53. **依赖声明以 `plugin_manifest` 为准**：`DylibPlugin::inject()` / `soft_inject()` 先读 manifest（probe 阶段 `read_manifest` 拿到，`plugin_free_string` 归还），为空才退回 `[plugin.<名>].inject` / `.soft_inject`。别把配置当唯一来源——那会让「换台机器忘了抄」变成静默的加载顺序错误。
54. **`reconcile` 不许在 `apply` 期间递归推进**：`apply` 里注册服务会同步触发服务变更钩子；若钩子就地递归，提供者还在 `Activating`（`start` 没跑完）依赖方就被激活，软依赖「基础设施先起来」直接作废、硬依赖也会提前放人。钩子只置 `Progress::needed` 并返回，由外层 `reconcile_loop` 接着推进（`Progress::running` 是闸门，`RunningGuard` 保证 panic 也不焊死）。
55. **新增插件导出符号要两处同步**：`fuyubot-abi` 的 `SYM_*` 常量、`build.rs` 的 `TRAILER`（手写声明）。约束 18 只管**类型**（`export.include`），不管函数声明——ABI v4 的 `plugin_manifest` / `fuyubot_abi_version` / `plugin_free_handle` 就漏在头文件外过一轮，C 作者据此**根本不知道要写**。`TRAILER` 里用到 ABI 类型的声明必须留在 trailer（`after_includes` 在所有类型定义之前，放那儿 `-fsyntax-only` 直接报错，约束 33）。
56. **`plugin_manifest` 的 `version` 取 `env!("CARGO_PKG_VERSION")`**（宏在调用点展开，所以是**插件 crate** 的版本，不是 abi 的）：它是真值，不是 `"0.0.0"` 占位。所有字符串过 `quote()` 转义（`"` / `\` / `< 0x20` → `\u00XX`），非 ASCII 原样写 UTF-8。宿主侧 `declared()` 的优先级是「manifest 该侧非空 → 用它，否则回退 `[plugin.<名>].inject`」，**覆盖而非合并、且逐侧判定**——所以插件一旦声明 `inject`，配置里那份就静默失效。
57. **`plugin_free_handle` 的签名永久冻结**：`void plugin_free_handle(PluginHandle)` 只接 handle 本身、**不碰 VTable**，宿主正是在「版本对不上、VTable 一律不可信」那一刻调它（`probe` 与 `load_with_config` 两条路径都必须调，否则 `init` 里分配的状态就漏了）。所以它不能加参数、不能改语义——改了等于让老宿主在未来的插件上乱调。没导出它的 v3 插件只能像以前一样把状态留在那儿，`load` 照样返回 `AbiMismatch`。

58. **simplify 下沉成 op JSON 分发，不是一个方法一个函数指针**（ABI v5）：
    宿主侧实现在 `fuyubot-simplify::ops`，`HostRuntime::run_simplify` 调它——与 Rust 插件用的是
    **同一个** `Simplify`，不存在第二套行为。加操作 = 往 `SYNC_OPS` / `ASYNC_OPS` 与 `dispatch`
    里加一项，**不动 ABI**。异步 op 只能走 `simplify_invoke`（宿主起工作线程跑，结果照 `@request_id`
    回投）；同步 op（`parse_text_entities` / `rich_from_markdown` / `list_ops`）走
    `simplify_invoke_result`，回调里安全，传异步 op 返回 `code:"async_op"`。
    ⚠️ op 工作线程的归属是**宿主自己**（`owner = 0`），它顺手发出的 TDLib 请求的中间响应只到
    全局订阅者——插件只该收到最后那一条 `simplifyResult`。

59. **插件分发格式 v1（bundle）**：一个插件 = `plugins/<id>/`（脚本插件仍在
    `plugins/scripts/<id>/`），根上的 `plugin.json` 是**权威静态元数据**；契约见文档站
    [插件分发格式 v1](https://catmoecircle.github.io/FuyuBot-docs/docs/plugin/bundle/)。
    `plugin_entries` 只扫一层：bundle 按 id 在前、旧形态
    平铺 dll 按文件名在后；`.disabled/` / `<id>.disable` 一律不当候选。
    加载器必须能**不 dlopen** 就拿到 `id/version/kind/entry/depends`（`probe_bundle`），
    真正 `dlopen` 只发生在 `DylibPlugin::apply`；`plugin_files` 只服务旧形态，
    新代码不要再用它扫插件目录。bundle 的 `plugin_init` 名字与清单 id 不一致要拒绝加载。
    **内置插件（`fuyubot.start` / `.help` / `.manage`）也走这套**：它们的身份只写在
    `plugins/builtins.json`（Rust 的 `install_builtins` 与发布脚本
    `.github/scripts/builtin-bundles.sh` 读同一份），别在代码或脚本里再写第二张表。
60. **Go 的 c-shared 没有 `plugin.json` 就拒绝**：`PluginLoader::probe` 在读文件魔数阶段
    直接返回 `GoRequiresManifest`，**不 dlopen**——它一旦映射就永远不能卸载，必须在
    映射前就知道依赖。唯一例外是 `probe_for_migration`（`plugin migrate` 用，进程即将退出），
    调用方必须提示「本次迁移进程会永久映射」。bundle 里的 Go 允许，但
    `App::load_plugins` 必须把它排在队列最后；同进程别放多个会装信号处理器的 Go 插件。
61. **商店边界**：`fuyubot-loader` / 运行时**永不**下载、解压、读索引——这些只在 CLI 的
    TUI 商店层（`crates/fuyubot-cli/src/panel/store.rs`），且**不单独建 crate**（用户 2026
    拍板：完整功能只集成在 TUI）。其它宿主（APK 等）自己做商店，只复用 bundle 契约。
    `plugin install` 的 CLI 只装本地目录/包，不认 zip。
    **索引 schema 2**（2026）：主文件是轻列表（`id/name/summary/tags/latest/detail`），
    版本表 / 每平台资产在 `plugins/<id>.json` 按需拉；`versions` 按版本号**升序**。
    选版本必须先筛 `yanked=false`、`abi ≤ ABI_VERSION`、`select_asset` 有包，再取最新——
    低版本宿主回退到旧版本，不许「选最新再拒绝」。列表只显示本机可安装的插件：
    轻条目用索引摘要 `platform_min_abi`（平台 → 可用版本最低 ABI，0 = 未声明），
    分片到了就按真实版本表重算；没有摘要的老索引宁多勿漏。索引缓存 / ETag 在
    `<plugin_dir>/.store/`，换版本的旧包在 `<plugin_dir>/.backup/`（都是点目录，扫描跳过）；
    换版本前实例必须已停（Windows 锁 DLL）。
    **按 id 一键安装 + 依赖自动下载**（2026，同在 `store.rs`）：`i` 输入 id（精确 / 唯一前缀 /
    唯一名称），商店用 `depends` / `optional_depends` 算出一份**依赖在前**的安装计划再动手。
    依赖名既可以是插件 id，也可以是**服务名**——靠索引的 `provides` 字段与已装包的
    `plugin.json.provides` 反查是谁提供；两者都没有就如实报「找不到」，不许瞎猜。
    硬依赖缺失时**先摆计划让人确认**（Enter 装 / Esc 撤），不静默带着缺陷装；软依赖缺了
    只提醒，自动装失败也不挡主插件。计划的任一步失败即中止后面的包（`aborted` 里列清楚）。
    新版本检查也只在面板：`crates/fuyubot-cli/src/panel/update.rs` 用 `ureq` 问一次
    `GET https://api.github.com/repos/<owner>/<repo>/releases/latest`，比 `CARGO_PKG_VERSION`
    大才提示，**不下载、不替换 exe**；开关是 `[update].enabled` / `FUYUBOT_UPDATE_CHECK=0`。

62. **APK 在 `release-bot.yml` 的 `build-apk` job 里编，壳不在本仓**：
    壳是 [FuyuBot-for-Android](https://github.com/CatMoeCircle/FuyuBot-for-Android)（Kotlin + Compose），
    按 `main` 取；内核是同一 tag 的 `build-android` job 编出的 JNI 包。⚠️ **JNI 包只作为
    Actions artifact 喂给 APK job，不再作为 Release 资产发布**（Release 只挂 `.apk`）。
    契约有五条，改之前先看 `.github/scripts/build-android-apk.sh`：
    - **配置只从 `<root>/fuyubot.toml` 读**（与 CLI 同一份 schema / 模板 / 解析，实现在
      `fuyubot-app` 的 `config` 模块）。`start` 的 options 只留 `root`（必填）+ `bot_token`
      （凭据不落盘）+ `lib_dir`（设备路径）+ `data_dir` / `plugin_dir` / `log_level` 三个覆盖。
      api_id / api_hash 缺了就是 `FUYUBOT_ARG`，别恢复「壳自己传配置」那条路。
      首启由壳调 `fuyubot_config_init`（Java `nativeInitConfig`）生成文件，已存在时它是
      文本级更新（保留注释），`overwrite = true` 才整份重写。
    - **运行期调日志不用加 JNI 方法**：壳写 `<root>/.fuyubot/log-level`（一行级别名），
      `run` 每 500ms 轮询，与 CLI 同一个控制文件协议。订阅者**不许再挂级别过滤**——
      `tracing_subscriber::fmt()` 默认上限是 `INFO`，会把 `debug` / `trace` 在格式化前丢掉。
    - **指定目录是 `app/src/main/assets/fuyubot-kernel/`**（不是 `jniLibs/`）。它被上游
      `.gitignore` 排除，缺了也照样编得出 APK——只是装到设备上首次启动报「资产中缺少内核目录」。
      所以判据只能是「APK 里真有 `assets/fuyubot-kernel/lib*.so`」，不能只看 `assembleRelease` 绿了。
    - **版本要注入进去**：上游 `CURRENT_KERNEL_VERSION`（`KernelManager` 拿它决定要不要重装内核，
      相等就跳过）、`versionCode` / `versionName` 与 `CURRENT_PLUGIN_ABI`（壳按它挑插件版本，
      取本仓 `fuyubot_abi::ABI_VERSION`）都得按本仓的 tag / ABI 改写。漏改的症状是
      「APK 更新了但还在跑旧内核」/「装到内核加载不了的插件」，且**不会报错**。
    - **资产名是 `fuyubot-<版本>-<abi>.apk`**（例 `fuyubot-v0.1.3-arm64-v8a.apk`）。两个 ABI 的 `.so`
      文件名完全相同，**不能装进同一个 APK**，所以必须分开发、文件名里带 abi。
      不加 `-android-` 段不撞名：可执行文件那批是 `fuyubot-<版本>-android-<平台>.zip`，
      JNI 包不进 Release。⚠️ publish 的下载表因此要**按扩展名分派**标签，
      只按基名匹配的话 `.apk` 与 `.zip` 的 `-x86_64` 会串味。
    签名走 `apksigner`（不用 AGP 的 injected signing——那要四个 `-P` 属性齐全，缺一个就**静默不签**）。
    keystore 从 Secrets 还原，四个都要在：`ANDROID_KEYSTORE_BASE64` / `ANDROID_KEYSTORE_PASSWORD` /
    `ANDROID_KEY_ALIAS` / `ANDROID_KEY_PASSWORD`。**同一个 keystore 不能换**，换了老用户装不上新 APK。

63. **服务调用经过宿主（ABI v6）**：`HostApi::call_service` 走 VTable 尾部的 `call_service` 桥，
    不再由插件自己取 vtable 直调。宿主在调用期间压一张**调用者栈**（值取自调用方那份
    `PluginHost.owner`，与线程无关），`current_plugin` 优先读它、其次才退回线程作用域栈——
    所以插件在自己的线程上调服务也认得出调用方，且无法自报。`set_config` 按**执行者栈**
    （服务调用期间是提供方，其余时候是线程作用域栈）判定「谁的段」，两张栈别混。v5 → v6 的迁移说明在文档站
    [ABI v5 → v6 迁移](https://catmoecircle.github.io/FuyuBot-docs/docs/plugin/abi-v6/)。
    同一次 v6 里还尾部追加了三个入口（**不跳版本号**、靠 `size` 协商）：`last_error`（`call_service`
    失败原因，插件侧已自动拼进错误）、`list_services`（看得见的服务清单：名字 / 版本 / 方法 / 提供方）、
    `set_config_section`（跨插件写配置）。服务表里存的不再只是 vtable，还带**提供方 owner**：
    调用期间压一层「执行者」，所以服务方法里的 `set_config` 落提供方自己的段（约束 52）。

64. **命令回复统一走宿主**：插件回复命令用 `Command::reply_then`（Rust）/ `fuyubot.host.command`
    service（其它语言），**不要自己拼 `sendMessage`**。入参与 `SendMessageParams` 相同
    （`text` / `media` / `reply_markup` / `link_preview` / `topic_id` / `timeout_ms`），
    `reply_to_message_id` 由宿主覆盖成命令消息。宿主决定：bot 账户 / user 账户**白名单用户**
    触发 → `sendMessage` + `reply_to`；user 账户**自己**触发 → 编辑原命令消息（文本
    `editMessageText`、富媒体 `editMessageMedia`）。成功返回 TDLib 的最终 `Message`，失败返回
    `{"@type":"error",…}`；`reply` **阻塞**，命令回调里必须用 `reply_then`（句柄在 `stop()`
    里 join）。命令消息带 `ephemeral_message_id > 0`、当前账号是 bot（`getMe` 的
    `userTypeBot`，不用配置兜底）、且**不是私聊**（群/频道 chat_id 为负）时，回复改走
    `sendEphemeralMessage` + `inputMessageReplyToEphemeralMessage`，`receiver_user_id` =
    命令发送者；任一条件不满足就退回普通消息/编辑，**不尝试 ephemeral**（退回普通消息时
    也不 `reply_to` 那条 ephemeral 命令）。被拦下的命令只从
    `updateNewMessage` 通道消失，`update` 通用通道照发。`[command].prefix` 是**数组**：
    不写按账号默认（bot `/`、user `.`），写了就**整套替换**（bot 不再自动保留 `/`）；
    user 账户下 `/` 即使写进数组也始终不生效。非 `/` 命令头放行后归一化成 `/`。
    **user 账户默认白名单模式**（只认自己 + `whitelist`）；`[command].whitelist_only = false`
    可关，但模板 / 文档的注释必须写明「⚠️ 不建议关闭」——关掉后任何人都能触发插件。
    bot 账户的 `whitelist` 规则不受 `whitelist_only` 影响。

65. **命令能力表在宿主，`/help` 只读它**：插件在 `start()` 里经
    `fuyubot.host.commands` 的 `register` 登记 `{name, description?, role?, scopes?, hidden?}`，
    **不要**再把命令塞进 help 插件自己的注册表。旧名字 `fuyubot.help.commands` 由宿主保留为
    别名（一个版本），指向同一张表。归属由 ABI v6 的调用者栈判定，同名命令跨插件覆盖会被拒绝；
    插件卸载 / 加载失败按 owner 回滚，脚本作用域按 scope 回滚。
    `role` 是 `user`（默认）/ `chat_admin` / `admin` / `owner`，`scopes` 默认
    `private + group`（`admin` / `owner` 默认**只有 private**，要群里用必须显式写）。宿主闸门在分发前能判的（`owner` / `admin`、缓存里已有的 chat kind / chat_member）直接拦；
    `chat_admin` 与频道细分优先读**对象缓存**（`Chat.type` / `ChatMember.status`，成员 30 秒 TTL），
    缓存没有的才放行给命令处理器或 `/help` 的回复线程再判——**不许在接收循环上等 TDLib**。
    `[roles].owners` / `.admins` 是全局角色，群里的 Telegram 管理员是**会话角色**，两者不许混。
    `owners` 为空时 user 账户自己默认是主人；一旦配置了 `owners` 就按表来（自己不在表里
    就不再是主人，可以换成别人）。主人 / 全局管理员**不受 `[command].whitelist` 或
    `whitelist_only` 影响**，始终能触发。隐藏只影响 `/help` 渲染，不是授权。
    **`/help` 的可见性是「角色层级 × 会话」**：`owner` ⊃ `admin` ⊃ `user`（主人看得见
    管理员和普通命令，管理员看不见主人才能用的命令），`chat_admin` 单独按本会话管理员判、
    不继承全局角色。**私聊是主人的管理视图**：全局主人在私聊里不受 `scopes` 限制，
    看得见全部未隐藏的 `user` / `admin` / `owner` 命令（`chat_admin` 除外——私聊里没有
    会话管理员）；群 / 频道对所有人（含主人）严格按 `scopes`。

66. **TDLib 对象缓存在宿主**：`HostRuntime` 缓存 `chat` / `user` / `basic_group` /
    `supergroup` / `chat_member` / `community` / `community_full_info` 的**全量 JSON**，
    每种类型默认 100 条，按 LRU 淘汰（`[cache].capacity` 是每种类型的上限，不是总数）。
    管线在**中间件之前**把原始 `update*` 刷进缓存：`updateNewChat`、`updateChat*`、
    `updateUser` / `updateUserStatus`、`updateBasicGroup`、`updateSupergroup`、
    `updateCommunity` / `updateCommunityFullInfo`、`updateChatMember`、`updateChatFolders`。
    `updateChatMember` 的成员对象字段是 `new_chat_member`（老版本 `member`）；
    `updateChatReplyMarkup` 要落成 `reply_markup_message_id`；
    `updateChatAddedToList` / `RemovedFromList` 维护 `chat_lists` 与 `positions`。
    `chat_member` 带 30 秒 TTL（权限判断），其余不设 TTL；`updateConnectionState`
    决定离线未命中时是否直接返回。**chat list 是独立索引，不参加 `[cache].capacity`**：
    条目只存 `chat_id / order / is_pinned / title / type`，chat 对象被 LRU 淘汰后条目仍在
    （`chats_in_list` 只返回精简条目，**不夹带完整 Chat**；完整对象走 `getChat` /
    `Simplify::chat`，它必须返回完整 `positions` / `chat_lists`）。**分组要显式适配**：
    `list_groups` 返回 main / archive / 各 `chatListFolder`（folder 标题取
    `updateChatFolders` 的 `chatFolderInfo.name.text.text`，带 `count` 与可直接传给
    `list_chats` 的 `list`）；folder 被删掉时旧索引要一起清掉。`Simplify` 经
    `fuyubot.host.cache` 的 `get/put/list_chats/list_groups/chat_folders` 做缓存优先，
    **不要逐资源探测**，也**不要在缓存锁里**碰 TDLib。


67. **关键词回复统一走宿主**：插件在 `start()` 里经 `fuyubot.host.keywords` 的 `register` 登记
    `{keyword, match?, case_sensitive?, description?, role?, scopes?, hidden?, priority?}`
    （`match` = `exact`（默认）/ `contains` / `prefix` / `suffix` / `glob`，`*` 任意串、`?` 单字符；
    默认**不区分大小写**，Unicode 折叠）。宿主在管线里**统一匹配**，命中后发一条 `keyword` 事件，
    负载 = **原始 `updateNewMessage` 原样 + `keyword` 字段**（命中的条目 JSON），
    并且只发给**登记它的那个插件**（`emit_scoped`）。回复用 `fuyubot.host.keyword` 的 `reply`
    （Rust 侧 `Keyword::reply_then`）——**与命令回复是同一个实现**（`HostRuntime::trigger_reply`）：
    bot 账户 / user 账户里白名单用户触发 → `sendMessage` + `reply_to`；user 账户**自己**发的
    触发消息 → 编辑原消息（文本 `editMessageText`、富媒体 `editMessageMedia`）；ephemeral 规则同命令。
    `role` / `scopes` 默认值与 `[command].whitelist` / `whitelist_only` / `[roles]` 规则**全部复用命令那套**。
    同一条关键词（`match` + 关键词 + 大小写规则 拼出的 id）只允许原 owner 更新，别的 owner 登记被拒。
    **关键词从不挡消息**：命中的消息照样走完中间件与两条通道，只是额外多一条定向事件；
    **命令消息不参与关键词匹配**（只有 `Gate::Pass` 才匹配）。宿主自己发出的回复按
    `(chat_id, text)` 记指纹，出站更新不再触发——否则 user 账户的自动回复会自己触发自己。
    **机器人发的消息不触发关键词**：发送者在缓存里是 `userTypeBot` 就直接跳过
    （缓存里没有就按不是 bot 放行，不许因为不知道就吞触发）——两个 bot 互相命中对方的输出
    会无限自激。白名单不能把它放回来。
    触发上下文与命令共用 `TriggerMeta`（`crates/fuyubot-loader/src/trigger.rs`），所以「编辑还是发新消息」
    只有一处判定。

68. **内联消息（inline mode）由宿主派发、聚合后才发**：插件经 `fuyubot.host.inline` 的
    `register` 登记 `{id?, description?, pattern?, match?, case_sensitive?}`（`pattern` 缺省 =
    认领全部查询）。宿主把 `updateNewInlineQuery` 按 `pattern` 派给认领的插件（事件
    `inlineQuery`，负载 = 原始更新 + `handler` / `handlers`；同一归属只派一条事件），
    **等所有被派到的归属都回答**（同一个归属
    登记多个处理器也只算一票）才把各家的结果**合并成一条** `answerInlineQuery` 发出去；
    到 `[inline].timeout_ms`（默认 1500ms、上限 10000ms）还没齐，就按
    `[inline].partial_on_timeout`（默认 true）决定「发已到的部分」还是「整条作废」。
    **不能先答先赢**：TDLib 一次查询只认一条回答，先到先发等于把慢插件的结果丢掉。
    合并规则：结果按**派发顺序**拼（每条记住自己的归属）、`cache_time` 取最小、
    `next_offset` 取第一个非空（多插件各自翻页**不会**合并，宿主会告警）、`is_personal`
    任一为真、`button` 取第一个非空。`answer` 返回 `{"ok":true,"sent":true}`（已发出）
    或 `{"ok":true,"pending":true,"remaining":n,"waiting_for":[…]}`（还在等别人）；
    **窗口关闭后的回答返回明确错误**（不静默丢）——插件要么提前答，要么调大 `timeout_ms`。
    聚合窗口最多 64 条、同一条查询号重新派发会替换旧窗口；插件卸载时宿主把它的票摘掉并**立刻收摊**。
    `updateNewChosenInlineResult`（事件 `inlineChosenResult`）按 `result_id`、
    `updateNewInlineCallbackQuery`（事件 `inlineCallbackQuery`）按 `inline_message_id`
    路由回**回答它的插件**；查不到归属（插件重启过、旧内联消息）就**全局**发，不吞事件。
    每条结果必须有非空字符串 `id`（选中 / 按钮回调的路由键）；结果 id 跨插件重复会告警
    （只派给最新的那个）。编辑已发出的内联消息走 `edit`（按负载形状选
    `editInlineMessageText` / `editInlineMessageMedia` / `editInlineMessageReplyMarkup`）。
    内联模式只有 **bot** 能用（BotFather 里要开 `is_inline`），user 账户收不到
    `updateNewInlineQuery`。路由表（`result_id` / `inline_message_id` → 归属）在
    `InlineState`，FIFO 上限 256、**不持久**；插件卸载按 owner 清空。

69. **群里的 `/help` 会自删**：从**触发那一刻**算起，`auto_delete_seconds`
    （`[plugin.fuyubot.help]`，默认 60，`0` = 关）秒后把**这条回复和触发它的命令**
    一起删掉（`deleteMessages(revoke = true)`）。删除**一条一条发**：混在一起的请求里
    删不动的那条（机器人没有删别人消息的权限）会把另一条顶掉。只对**群 / 超级群**生效——
    私聊是主人翻着看的说明书、频道里删命令等于删一条历史，两者都不删；ephemeral 消息
    API 不提供删除，`id == 0`（离线 / 回放合成）也不能拿去发请求，整体跳过。
    user 账户自己触发时回复是**编辑**原命令，两者是同一条消息，只删一次。
    等待在回复线程里跑，**`stop()` 必须先置位信号再 join**（`Condvar`）：否则卸载会干等
    满一分钟才返回，而插件是动态库，卸载之后线程还在跑库里的代码就是 UB。

## 文档

公开文档只在**文档站**（`FuyuBot-Docs/content/docs/**`）；改 ABI / CLI / 行为时同步那边。
