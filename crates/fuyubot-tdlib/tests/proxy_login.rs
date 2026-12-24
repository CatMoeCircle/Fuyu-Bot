//! 真 TDLib 的代理登录回归测试（默认 `#[ignore]`）。
//!
//! 曾经的 bug：在发 `setTdlibParameters` 之前同步等 `addProxy` / `getProxies` 的响应。
//! 真库里 TDLib 在参数设好之前**不会处理**这些请求，于是登录必报
//! 「设置代理失败：15s 内没等到代理请求的响应」。这条测试钉住修复后的顺序：
//! 代理请求先排队，授权状态机在登录循环里收它的响应。

use std::time::{Duration, Instant};

use fuyubot_tdlib::{
    AccountType, LoginError, Prompter, ProxyMode, ProxySettings, ProxyType, Routed, Session,
    TdClient, TdlibParameters,
};
use serde_json::{Value, json};

/// 一被问到凭据就停：只验到「代理已设置、登录流程正常往下走」，不需要真账号。
struct StopAtPrompt;

impl Prompter for StopAtPrompt {
    fn ask(&mut self, question: &str) -> Result<String, LoginError> {
        Err(LoginError::NoInput {
            question: question.to_string(),
        })
    }

    fn choose_login_method(&mut self) -> Result<fuyubot_tdlib::LoginMethod, LoginError> {
        Err(LoginError::NoInput {
            question: "登录方式".to_string(),
        })
    }

    fn notify(&mut self, _message: &str) {}
}

fn ask(client: &TdClient, request: Value, budget: Duration) -> Option<Value> {
    let id = client.send(request).ok()?;
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if let Some(Routed::Response(response)) = client.receive(Duration::from_millis(500)) {
            if response.id == id {
                return Some(response.payload);
            }
        }
    }
    None
}

fn temp_dir() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp/proxy-login")
        .join(std::process::id().to_string());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
#[ignore = "需要真实 TDLib（TDLIB_TDJSON_PATH 或 vendored）"]
fn session_login_applies_proxy_before_asking_for_credentials() {
    let dir = temp_dir();
    let mut parameters = TdlibParameters::new(&dir, 12345, "0123456789abcdef");
    parameters.device_model = "fuyubot-proxy-test".to_string();

    let mut session = Session::create(Some(1)).expect("建 TDLib 会话失败");
    let mode = ProxyMode::Proxy(ProxySettings {
        server: "127.0.0.1".to_string(),
        port: 7890,
        kind: ProxyType::Socks5 {
            username: String::new(),
            password: String::new(),
        },
    });
    let result = session.login(
        &parameters,
        AccountType::Bot,
        Duration::from_secs(20),
        &mut StopAtPrompt,
        &mut |_| {},
        Some(&mode),
    );

    // 走到了问 Bot Token 这一步 = setTdlibParameters 已被接受、代理响应也被正确消费，
    // 而不是卡在「设置代理失败」。
    match result {
        Err(fuyubot_tdlib::SessionError::Login(LoginError::NoInput { .. })) => {}
        other => panic!("应该在等凭据处停下，实际：{other:?}"),
    }

    // 直接问 TDLib：代理确实已添加并启用。
    let proxies = ask(
        session.client(),
        json!({ "@type": "getProxies" }),
        Duration::from_secs(5),
    )
    .expect("getProxies 没响应");
    let entry = proxies["proxies"]
        .as_array()
        .and_then(|list| list.iter().find(|entry| entry["proxy"]["port"] == 7890))
        .unwrap_or_else(|| panic!("TDLib 里没有刚配置的代理：{proxies}"));
    assert_eq!(entry["is_enabled"], json!(true));
    assert_eq!(entry["proxy"]["server"], json!("127.0.0.1"));
    assert_eq!(entry["proxy"]["type"]["@type"], json!("proxyTypeSocks5"));

    let _ = session.close(Duration::from_secs(3));
}
