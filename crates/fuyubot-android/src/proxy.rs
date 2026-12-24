//! JNI 的代理设置接口：读 / 写 `<root>/fuyubot.toml` 的 `[proxy]` 段。
//!
//! 与 `[telegram]` / `[tdlib]` 一样，配置只落在同一份 `fuyubot.toml` 里；
//! 这里不持有运行期状态，也不要求运行时在跑。改完在下次 `start`（或重启）生效。
//!
//! 返回 / 接受的 JSON 都不回显凭据：`password` / `secret` 只报告 `has_*`；
//! `set` 里省略的字段 = 不动那个键（所以 `{"root":"…","type":"none"}` 就是关闭代理）。

use std::path::Path;

use fuyubot_app::config::{CONFIG_FILE, Proxy, load_config, write_proxy_values};
use serde::Deserialize;

/// `set_proxy` 的失败分类：参数错（壳应弹回重填）vs 写盘失败。
#[derive(Debug)]
pub enum ProxySetError {
    Arg(String),
    Internal(String),
}

impl ProxySetError {
    pub fn message(self) -> String {
        match self {
            Self::Arg(message) | Self::Internal(message) => message,
        }
    }

    pub fn is_arg(&self) -> bool {
        matches!(self, Self::Arg(_))
    }
}

#[derive(Debug, Deserialize)]
struct ProxySetRequest {
    root: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    port: Option<i64>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    http_only: Option<bool>,
    #[serde(default)]
    secret: Option<String>,
}

fn non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

/// 读 `<root>/fuyubot.toml` 的 `[proxy]`（没有文件 = 默认值，不报错）。
///
/// 返回 JSON：`type` / `server` / `port` / `username` / `http_only` /
/// `has_password` / `has_secret` / `valid` / `error`（校验失败时的原因，否则 `null`）。
pub fn get_proxy_json(root: &str) -> Result<String, String> {
    if !Path::new(root).is_absolute() {
        return Err(format!(
            "root 必须是绝对路径（Android 上 cwd 是 `/`），收到 {root:?}"
        ));
    }
    let path = Path::new(root).join(CONFIG_FILE);
    let config = load_config(&path)?;
    let proxy = &config.proxy;
    let validation_error = proxy.validate().err();
    Ok(serde_json::json!({
        "type": proxy.kind(),
        "server": proxy.server.as_deref().unwrap_or("").trim(),
        "port": proxy.port.unwrap_or(0),
        "username": proxy.username.as_deref().unwrap_or(""),
        "http_only": proxy.http_only.unwrap_or(false),
        "has_password": non_empty(proxy.password.as_deref()),
        "has_secret": non_empty(proxy.secret.as_deref()),
        "valid": validation_error.is_none(),
        "error": validation_error,
    })
    .to_string())
}

/// 把 JSON 里的 `[proxy]` 字段写进 `<root>/fuyubot.toml`；省略的字段不动。
pub fn set_proxy_json(json: &str) -> Result<(), ProxySetError> {
    let request: ProxySetRequest = serde_json::from_str(json)
        .map_err(|error| ProxySetError::Arg(format!("set_proxy JSON 解析失败：{error}")))?;
    if !Path::new(&request.root).is_absolute() {
        return Err(ProxySetError::Arg(format!(
            "set_proxy 的 root 必须是绝对路径（Android 上 cwd 是 `/`），收到 {:?}",
            request.root
        )));
    }
    let path = Path::new(&request.root).join(CONFIG_FILE);
    if !path.is_file() {
        return Err(ProxySetError::Arg(format!(
            "缺配置文件 {}：先调 fuyubot_config_init 写一份",
            path.display()
        )));
    }
    let patch = Proxy {
        kind: request.kind,
        server: request.server,
        port: request.port,
        username: request.username,
        password: request.password,
        http_only: request.http_only,
        secret: request.secret,
    };
    let current = load_config(&path).map_err(ProxySetError::Arg)?;
    current
        .proxy
        .merged(&patch)
        .validate()
        .map_err(ProxySetError::Arg)?;
    write_proxy_values(&path, &patch).map_err(ProxySetError::Internal)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str) -> String {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp/fuyubot-android-proxy")
            .join(name)
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    fn init(root: &str) {
        let path = Path::new(root).join(CONFIG_FILE);
        std::fs::write(&path, fuyubot_app::config::render_template("demo", 1)).unwrap();
    }

    #[test]
    fn set_then_get_round_trips_and_hides_password() {
        let root = root("roundtrip");
        init(&root);
        let before: serde_json::Value =
            serde_json::from_str(&get_proxy_json(&root).unwrap()).unwrap();
        assert_eq!(before["type"], "none");
        assert_eq!(before["valid"], true);

        set_proxy_json(&format!(
            r#"{{"root":{},"type":"socks5","server":"127.0.0.1","port":1080,"username":"u","password":"p"}}"#,
            serde_json::to_string(&root).unwrap()
        ))
        .unwrap();
        let after: serde_json::Value =
            serde_json::from_str(&get_proxy_json(&root).unwrap()).unwrap();
        assert_eq!(after["type"], "socks5");
        assert_eq!(after["server"], "127.0.0.1");
        assert_eq!(after["port"], 1080);
        assert_eq!(after["username"], "u");
        assert_eq!(after["has_password"], true);
        assert_eq!(after["valid"], true);
        assert!(after.get("password").is_none(), "密码不能回显：{after}");

        // 省略的字段不动；只把类型改回 none = 关闭代理。
        set_proxy_json(&format!(
            r#"{{"root":{},"type":"none"}}"#,
            serde_json::to_string(&root).unwrap()
        ))
        .unwrap();
        let off: serde_json::Value = serde_json::from_str(&get_proxy_json(&root).unwrap()).unwrap();
        assert_eq!(off["type"], "none");
        assert_eq!(off["server"], "127.0.0.1");
        assert_eq!(off["has_password"], true);
        assert_eq!(off["valid"], true);
    }

    #[test]
    fn invalid_proxy_is_an_arg_error_and_does_not_touch_the_file() {
        let root = root("invalid");
        init(&root);
        let path = Path::new(&root).join(CONFIG_FILE);
        let original = std::fs::read_to_string(&path).unwrap();
        let error = set_proxy_json(&format!(
            r#"{{"root":{},"type":"socks5","server":"","port":1080}}"#,
            serde_json::to_string(&root).unwrap()
        ))
        .unwrap_err();
        assert!(error.is_arg(), "{error:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let error = set_proxy_json(r#"{"root":"relative","type":"none"}"#).unwrap_err();
        assert!(error.is_arg(), "{error:?}");
        let error = set_proxy_json(r#"{"root":"C:/data/user/0/x","type":"nope"}"#).unwrap_err();
        assert!(error.is_arg(), "{error:?}");
    }

    #[test]
    fn mtproto_secret_must_be_hex() {
        let root = root("mtproto");
        init(&root);
        let error = set_proxy_json(&format!(
            r#"{{"root":{},"type":"mtproto","server":"mt.example.com","port":443,"secret":"xyz"}}"#,
            serde_json::to_string(&root).unwrap()
        ))
        .unwrap_err();
        assert!(error.is_arg(), "{error:?}");
        set_proxy_json(&format!(
            r#"{{"root":{},"type":"mtproto","server":"mt.example.com","port":443,"secret":"0123456789abcdef0123456789abcdef"}}"#,
            serde_json::to_string(&root).unwrap()
        ))
        .unwrap();
        let config = load_config(&Path::new(&root).join(CONFIG_FILE)).unwrap();
        assert!(matches!(
            config.proxy.mode().unwrap(),
            fuyubot_tdlib::ProxyMode::Proxy(fuyubot_tdlib::ProxySettings {
                kind: fuyubot_tdlib::ProxyType::Mtproto { .. },
                ..
            })
        ));
    }
}
