/*
 * fuyubot_jni.h —— libfuyubotjni.so 的 C 接口（JNI 之外的「逃生门」）。
 *
 * 正常用法是 JNI：APK 里 `System.loadLibrary("fuyubotjni")`，然后调
 * `com.catmoecircle.fuyubot.runtime.Native` 上的 native 方法（清单见下）。本头文件给的是
 * **同一份实现**导出的 C 符号，不想用 Java 就自己写 20 行 JNI（`RegisterNatives`
 * 或 `dlsym`）接上来。
 *
 * 两条铁律：
 *   1. 这些函数都**立即返回**（start 只负责起线程）；真正跑起来 / 失败看 `last_error()` 与日志。
 *      唯一的例外是 `fuyubot_td_request`：它按调用方给的预算等 TDLib 的响应。
 *   2. `last_error()` 与五个返回 JSON 的函数返回的都是**线程局部**缓冲，下次在**同一线程**
 *      调用本库前有效，不能存、不能跨线程传、不能 free。
 *
 * 线程：`start` / `stop` / `is_running` / `answer` / `plugins` / `plugin_info` /
 * `auth_state` / `connection_state` / `td_request` / `last_error` / `config_init`
 * 可从任意线程调用；
 * `stop` 最多等 8 秒（内部走优雅收摊），超时返回 FUYUBOT_TIMEOUT。
 * `td_request` **阻塞**到响应回来或超时——从专门的工作线程调，别在 UI 线程上调。
 *
 * options JSON（`start` 的参数，UTF-8、NUL 结尾）：
 *
 *   {
 *     "root":       "/data/user/0/com.example.bot/files",   // 必填、绝对路径、app 私有目录
 *     "data_dir":   "data",                                 // 可选：覆盖 [telegram].data_dir
 *     "plugin_dir": "plugins",                              // 可选：覆盖 [plugins].dir
 *     "log_level":  "info",                                 // 可选：覆盖 [plugins].log_level
 *     "bot_token":  "123456:ABC…",                          // 可选；凭据，不落盘（约束 41）
 *     "lib_dir":    "/data/app/…/lib/arm64"                 // 可选；tdjson 目录，覆盖 [tdlib].path
 *   }
 *
 * **配置本身在 `<root>/fuyubot.toml`**（与 CLI 同一份 schema、同一个模板，也同一套解析）：
 * `[telegram].api_id / api_hash / account_type`、`[command]`、`[tdlib]`、`[plugin.*]`
 * 全从那里读，不再由壳传。那三个覆盖字段只影响这次运行（不写回文件）。
 *
 * 没有 `fuyubot.toml`、或 `[telegram].api_id / api_hash` 没填 → `start` 直接返回
 * `FUYUBOT_ARG`，`last_error()` 里写明缺哪个。先用 `fuyubot_config_init`
 * （Java: `nativeInitConfig`）写一份，JSON 形状：
 *
 *   {"root": "/data/…/files", "api_id": 12345, "api_hash": "…",
 *    "account_type": "bot", "data_dir": "data", "plugin_dir": "plugins",
 *    "log_level": "info", "tdlib_log_verbosity": 1, "tdlib_path": "",
 *    "proxy": {"type": "socks5", "server": "127.0.0.1", "port": 1080,
 *              "username": "u", "password": "p"},
 *    "overwrite": false}
 *
 * 文件不存在 → 按模板渲染一份；已存在 → 只改给了的键（保留注释、顺序、其它段）；
 * `overwrite = true` 才整份重写（**会丢注释与 `[plugin.*]`**）。字段都可省：
 * 省了就是「不动那个键」。
 *
 * 日志写到 <root>/logs/fuyubot.log（会自动追加、自动建目录）。
 *
 * **运行期调日志级别**（不需要新增 JNI 方法）：往 <root>/.fuyubot/log-level 写一行级别名
 * （error / warn / info / debug / trace，大小写不敏感），库内每 500ms 看一次，变了立刻生效。
 * 文件不存在 = 不改；内容写错 = 保持当前级别并留一条 warn。删掉文件**不会**回退——
 * 要回退就写回 info，或下次 start 用 options 的 log_level。
 * 级别只管**插件日志**（get_config 那条 VTable log 的门槛）；宿主与 TDLib 的日志不受它控制。
 *
 * 插件配置：`<root>/fuyubot.toml` 只是**可选**的用户配置层——存在时只读回 `[plugin.*]`
 * 一段（其它段不参与解析，`telegram`/`plugins` 仍以这份 options JSON 为准）。
 * 插件 `set_config` 写的是 `<root>/plugin-config/<插件名>.toml`（段级、原子替换），
 * 启动时自动读回。三层优先级：options 的 `plugin_config` > fuyubot.toml > plugin-config > 包默认。
 */
#ifndef FUYUBOT_JNI_H
#define FUYUBOT_JNI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* 运行时 ABI 版本：**运行时判定**，别在编译期假设。
 *
 * 1 → 六个生命周期/问答方法 + 插件列表、插件详情、两个 TDLib 状态查询
 *     （`nativeAuthState()` / `nativeConnectionState()`）、TDLib JSON 请求、
 *     本线程最后一次错误，共十二个 native 方法；
 *     另有 **`nativeInitConfig`**（v1 内追加的可选方法，写/改 fuyubot.toml）；
 *     **`nativeGetProxy` / `nativeSetProxy`**（v1 内尾部追加的可选方法，读 / 写 `[proxy]`）。
 *     旧 Java 类里没有它只会让这一个绑不上，其余照常（逐个注册）。
 *
 * 本库从未发布过，所以首个版本就是 1：十二个方法 + 可选的 `nativeInitConfig` /
 * `nativeGetProxy` / `nativeSetProxy`，都是同一个 v1 契约，没有历史 v2。
 */
#define FUYUBOT_JNI_ABI 1

/* 返回码。 */
#define FUYUBOT_OK 0        /* 成功 / 已经达成 */
#define FUYUBOT_ARG 1       /* 参数错：JSON 非法、缺字段、root 不是绝对路径… */
#define FUYUBOT_BUSY 2      /* 已经在跑（start 幂等） */
#define FUYUBOT_TIMEOUT 3   /* stop 等收摊超时 */
#define FUYUBOT_PANIC 4     /* 本库内部 panic（已兜住，进程还在） */
#define FUYUBOT_INTERNAL 5  /* 内部错：TDLib 未就绪、登录失败…，细节看 last_error() */

int32_t fuyubot_abi_version(void);

/* 建 / 改 <root>/fuyubot.toml（与 CLI 的 `fuyubot init` 同一份模板与 schema）。
 * 不要求运行时在跑，也不影响正在跑的实例；start 之前调一次即可。
 * 参数错（JSON 非法 / root 不是绝对路径 / 级别名写错）= FUYUBOT_ARG；
 * 写盘失败 = FUYUBOT_INTERNAL。细节都在 last_error()。失败原因见文件头的 JSON 说明。 */
int32_t fuyubot_config_init(const char *json);

/* ---- 代理设置（[proxy] 段，Telegram / TDLib 连接） ------------------
 *
 * 代理配置与其它配置一样只落在 `<root>/fuyubot.toml` 的 `[proxy]` 段；
 * 这两个接口不要求运行时在跑，改完在下次 `fuyubot_start` / 重启后生效。
 *
 * 支持的 type：
 *   "none"   直连（默认）
 *   "socks5" server / port，可选 username / password
 *   "http"   server / port，可选 username / password / http_only
 *   "mtproto" server / port / secret（十六进制密钥）
 *
 * fuyubot_get_proxy(root) 返回 <root>/fuyubot.toml 的当前 [proxy]（没有文件 =
 * 默认值，不报错）：
 *
 *   {"type":"socks5","server":"127.0.0.1","port":1080,"username":"u",
 *    "http_only":false,"has_password":true,"has_secret":false,
 *    "valid":true,"error":null}
 *
 * 凭据不回显：password / secret 只给 has_password / has_secret。
 * valid=false 时 error 是校验失败的原因。root 不是绝对路径 / 配置不合法 =
 * NULL，原因看 last_error()。返回线程局部缓冲。
 *
 * fuyubot_set_proxy(json) 写 [proxy]：省略的字段 = 不动那个键，
 * `{"root":"…","type":"none"}` 即关闭代理。JSON 形状：
 *
 *   {"root":"/data/…/files","type":"socks5","server":"127.0.0.1","port":1080,
 *    "username":"u","password":"p","http_only":false,"secret":""}
 *
 * 按「文件里现有配置 + 本次补丁」校验：写错 = FUYUBOT_ARG（文件不动），
 * 写盘失败 = FUYUBOT_INTERNAL，成功 = FUYUBOT_OK。
 */
const char *fuyubot_get_proxy(const char *root);
int32_t fuyubot_set_proxy(const char *json);

/* 起运行时；立即返回。成功 = FUYUBOT_OK（不代表已登录，看日志 / onState）。 */
int32_t fuyubot_start(const char *options_json);

/* 优雅停车：停接收循环 → 卸插件 → 关 TDLib 会话（刷盘）。上限 8 秒。
 * 超时返回 FUYUBOT_TIMEOUT，并**把卡住的那一步写进 last_error()**：
 *   "stop 等收摊超时（8s）：worker 线程还在跑（kernel 停在这一步：TDLib 关会话（等数据库刷盘））……"
 * 同样的阶段名也会经 onState(STOPPING, …) 逐段推给 Java，App 可以边收边显示。 */
int32_t fuyubot_stop(void);

/* 线程起来且还没收摊 = 1。 */
int32_t fuyubot_is_running(void);

/* 回答一次提问（登录验证码 / 两步密码 / 手机号）。id 来自 Java 回调 onAsk。
 * text 传 NULL = 取消。没有这个 id 在等 = FUYUBOT_ARG。 */
int32_t fuyubot_answer(int32_t id, const char *text);

/* 最后一次错误的文字说明；没有错就是空串。见文件头的线程局部约定。 */
const char *fuyubot_last_error(void);

/* ---- 运行时查询 -------------------------------------------------- */

/*
 * 当前插件列表 + 计数（JSON）：
 *
 *   {
 *     "count": 2,            // 交给内核的插件数（= plugins 数组长度）
 *     "scanned": 3,          // 目录里扫到的候选数（= count + skipped）
 *     "active": 1,           // 五个状态计数，加起来恒等于 count
 *     "pending": 0,
 *     "activating": 0,
 *     "failed": 1,
 *     "unknown": 0,
 *     "skipped": 1,          // 没进内核的候选数（探测失败 / 位置不对的脚本）
 *     "plugins": [
 *       {
 *         "name": "fuyubot.start",           // 插件名（点分；plugin_init 报的）
 *         "version": "0.1.2",                // 插件 manifest 的版本；未写版本时为空串
 *         "abi_version": 5,                  // 插件编进去的 ABI 版本
 *         "state": "active",                 // active / pending / activating / failed / unknown
 *         "inject": ["fuyubot.host.td"],     // 硬依赖
 *         "soft_inject": [],                 // 软依赖
 *         "path": "/data/…/plugins/lib….so", // 插件文件（绝对路径）
 *         "file": "lib….so",                 // 文件名
 *         "missing": ["…"],                  // 仅 state = pending：还缺哪些能力
 *         "reason": "…"                      // 仅 state = failed：apply 报的错
 *       }
 *     ],
 *     "skipped_plugins": [                 // 连内核都没进的候选，附原因
 *       {"path": "/data/…/plugins/libbroken.so", "reason": "打开动态库失败 …"}
 *     ]
 *   }
 *
 * 运行时没起来 = 同一份形状的空表（count/scanned/… 全是 0，两个数组是 []），
 * 不是 NULL、也不是错误。
 * **可用时机**：插件装好就有（登录**之前**）——登录窗口弹出时就能查。
 * 返回线程局部缓冲：下次同线程调本库前有效。
 */
const char *fuyubot_plugins(void);

/*
 * 单个插件的信息（JSON，形状就是上面 plugins 数组里的一项）。
 * 没这个插件 / 运行时没起来 = NULL（**不设** last_error：找不到不是错）。
 * 返回线程局部缓冲。
 */
const char *fuyubot_plugin_info(const char *name);

/*
 * 当前 TDLib **授权状态**（登录走到哪一步）的 JSON：
 *
 *   {"known":true,"state":"authorizationStateReady","ready":true,"needs_re_login":false}
 *
 * - `state`：TDLib 的构造器名（`authorizationStateWaitCode` / `authorizationStateReady` …），
 *   原样转述，不翻译；认不出的新状态也照实给名字。
 * - `ready`：是不是 `authorizationStateReady`。
 * - `needs_re_login`：是不是「要用户再出一次凭据」（手机号 / 验证码 / 两步密码 / 扫码确认）。
 *   登录窗口里它本来就是 `true`（正常步骤）；**已经 ready 之后**又变 `true` 才是被下线 / 封禁。
 * - `known`：有没有收到过授权状态。运行时没起来 / 还没收到 = `false`，此时 `state` 是 **null**，
 *   其余字段都是 `false`（同一份形状，不是 NULL、也不是错误）。
 *
 * 登录窗口里的状态也查得到：`log_in_with` 把 `updateAuthorizationState` 自己消费掉了，
 * 本库在它调 `Prompter::auth_state` 时就把状态记下来（不必等登录完成）。
 * 返回线程局部缓冲。
 */
const char *fuyubot_auth_state(void);

/*
 * 当前 TDLib **连接状态**（到 Telegram 的链路）的 JSON：
 *
 *   {"known":true,"state":"connectionStateReady","ready":true}
 *
 * - `state`：`connectionStateWaitingForNetwork` / `connectionStateConnectingToProxy` /
 *   `connectionStateConnecting` / `connectionStateUpdating` / `connectionStateReady`。
 * - `ready`：是不是 `connectionStateReady`。`connectionStateUpdating`（连上了、正在同步）
 *   不算 ready——别拿它当「可以发请求」的依据。
 * - `known`：有没有收到过 `updateConnectionState`。没收到过 = `false`，`state` 是 null。
 *
 * TDLib **没有** `getConnectionState` 这样的方法，本库在启动时（登录之前）就订阅了更新，
 * 所以登录窗口里连不上 / 正在连也能如实反映。返回线程局部缓冲。
 */
const char *fuyubot_connection_state(void);

/*
 * 发一条**原始 td_api JSON** 并等它自己的响应，返回响应 JSON（原样，
 * `{"@type":"error",…}` 也算响应，不是 NULL）。
 *
 *   const char *r = fuyubot_td_request("{\"@type\":\"getMe\"}", 30000);
 *
 * - timeout_ms <= 0 → 默认 30 秒；上限 600 秒（再长只钳住，不报错）。
 * - **阻塞**：从工作线程调。
 * - ⚠️ 别在 `onAsk` / `onState` 回调里调它：那些回调跑在**工作线程**上，
 *   等响应等于自己等自己。本库会认出这条线程并立刻返回 NULL（last_error 说明原因）。
 * - 失败（运行时没起来 / 请求非法 / 超时 / 发不出去）= NULL，细节看 last_error()。
 * - 返回线程局部缓冲。
 */
const char *fuyubot_td_request(const char *request_json, int32_t timeout_ms);

/*
 * ---- JNI 契约 ----
 *
 * 绑定在**运行期**做：`JNI_OnLoad` 里用 `RegisterNatives` 把十五个方法绑到
 * `com.catmoecircle.fuyubot.runtime.Native`（默认值）。构建时给
 * `FUYUBOT_JNI_CLASS=com/你的/包/Native` 就能换包名——**必须是 `/` 分隔的内部名**，
 * 且换完不用改任何函数名（导出符号里根本没有 `Java_...`）。
 * 类名 / 方法名 / 签名必须照下面写：写错同样在第一次调用时报 `UnsatisfiedLinkError`。
 * 绑定是**逐个方法注册**的：某个方法在类里缺失只会让那一个绑不上（`JNI_OnLoad` 日志里
 * 列出名字），其它方法照常可用。
 *
 * public final class Native {
 *     public Native(Callback cb)               // 构造里先 loadLibrary("tdjson")，再 loadLibrary("fuyubotjni")
 *     public native int  nativeVersion();      // == FUYUBOT_JNI_ABI
 *     public native int  nativeRegister(Object cb);   // 注意参数类型是 Object，不是 Callback
 *     public native int  nativeStart(String optionsJson);
 *     public native int  nativeStop();
 *     public native boolean nativeIsRunning();
 *     public native int  nativeAnswer(int id, String text);   // text = null 表示取消
 *
 *     // ---- 运行时查询 ----
 *     public native String nativePlugins();                 // 插件列表 JSON；没起来 = 空表
 *     public native String nativePluginInfo(String name);   // 单个插件；没有 = null
 *     public native String nativeAuthState();               // 授权状态 JSON；没起来 = known:false
 *     public native String nativeConnectionState();         // 连接状态 JSON；没起来 = known:false
 *     public native String nativeTdRequest(String requestJson, long timeoutMs); // 阻塞
 *     public native String nativeLastError();               // 本线程最后一次错误
 *     // ---- 代理设置（可选，尾部追加；旧类没有只影响这两个方法） ----
 *     public native String nativeGetProxy(String root);     // [proxy] JSON，不回显凭据
 *     public native int    nativeSetProxy(String json);     // 写 [proxy]，省略字段不动
 * }
 *
 * `nativeRegister` 在 JNI 层是 `(Ljava/lang/Object;)I`：回调只按**方法名 + 签名**调
 * （onState / onAsk / onQr / onPlugins），不认具体接口——所以 `Callback` 放哪个包都行，
 * Kotlin 里把参数声明成 `Any` 即可：
 *
 * public interface Callback {
 *     void onState(int state, String detail);   // 0 STARTING 1 READY 2 STOPPING 3 STOPPED 4 ERROR
 *     void onAsk(int id, int kind, String prompt);  // 回答走 Native.nativeAnswer(id, text)
 *     void onQr(String link);                       // 只展示，不需要回答
 *     void onPlugins(String reportJson);            // 可选：插件清单 + 计数 + 跳过原因
 * }
 *
 * `onPlugins` 是**可选**回调：装完插件、登录**之前**调一次，参数就是 `fuyubot_plugins()`
 * 那份 JSON（见上）；不需要时不必在 `Callback` 里声明。任何时候也都可以用
 * `nativePlugins()` 主动拉取。
 *
 * kind 取值：0 bot token / 1 手机号 / 2 验证码 / 3 两步密码 / 4 登录方式（回 "phone" 或 "qr"）/
 * 5 其它（把 prompt 原样显示给用户即可）。prompt 一律是给人看的中文整句。
 *
 * `nativeTdRequest` **阻塞**（按 timeoutMs 等 TDLib 响应，建议 `Dispatchers.IO`）；
 * `nativePlugins` / `nativeAuthState` / `nativeConnectionState` 都只是一次 JSON 序列化，
 * 可以在任意线程（包括主线程）调。它们返回 null / 空时，用 `nativeLastError()`
 * 看原因——注意它是**线程局部**的：要在同一个线程上紧接着读。
 * ⚠️ `onState` / `onAsk` 回调都在**工作线程**上：在回调里同步调 `nativeTdRequest`
 * 等于让收响应的人等自己，会立刻拿到 null（`nativeLastError()` 里写明原因）；
 * 两个状态查询没有这个限制（读的是内存里的快照，不发 TDLib 请求）。
 *
 * 两个状态查询的**时机**：授权状态从登录窗口弹出那一刻起就有（`log_in_with` 消费掉
 * `updateAuthorizationState`，本库通过 `Prompter::auth_state` 钩子记下来）；连接状态从
 * `start` 起就在记（订阅早于登录）。`known:false` 只表示「这条更新还没来过」，
 * 不是错误——`start` 刚返回时两个状态都可能是 `known:false`，过一会儿再看。
 *
 * R8 / ProGuard：**必须 keep 这个类**——绑定是运行期按名字做的，混淆后类名/方法名一变
 * 就绑不上（要到第一次调用才报 UnsatisfiedLinkError）：
 *   -keep class com.catmoecircle.fuyubot.runtime.Native { *; }
 *
 * 回调发生在**工作线程**（不是 Java 主线程）：Java 侧弹窗 / 通知请自行切线程；
 * 回调里别做长时间阻塞的事（会拖住登录状态机）。
 */

#ifdef __cplusplus
}
#endif

#endif /* FUYUBOT_JNI_H */
