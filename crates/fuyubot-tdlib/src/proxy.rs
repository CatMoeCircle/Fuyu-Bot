//! TDLib 代理设置（`addProxy` / `disableProxy`）。
//!
//! 这里只放**纯数据与请求构造**：配置怎么读、什么时候生效由宿主决定；
//! 真正发给 TDLib 在 [`crate::Session::login`] 里完成（必须在授权前）。
//! 方法名与字段全部对着真 `td_api.tl` 核过（AGENTS 42/43）：
//! `addProxy(proxy, enable, comment)`、`proxy(server, port, type)`、
//! `proxyTypeSocks5(username, password)`、`proxyTypeHttp(username, password, http_only)`、
//! `proxyTypeMtproto(secret)`。

use serde_json::{Value, json};

use crate::client::RequestId;

/// 代理类型（对应 TDLib 的 `ProxyType`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyType {
    /// SOCKS5；用户名 / 密码可以为空。
    Socks5 { username: String, password: String },
    /// HTTP 代理；`http_only` = 只支持普通 HTTP 请求、不支持 HTTP CONNECT。
    Http {
        username: String,
        password: String,
        http_only: bool,
    },
    /// MTProto 代理；`secret` 是十六进制密钥。
    Mtproto { secret: String },
}

/// 一个可用的代理服务器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySettings {
    pub server: String,
    pub port: u16,
    pub kind: ProxyType,
}

impl ProxySettings {
    /// 拼 `addProxy`（`enable = true`：加完立即启用，TDLib 会自动停用上一个代理）。
    pub fn add_request(&self) -> Value {
        let proxy_type = match &self.kind {
            ProxyType::Socks5 { username, password } => json!({
                "@type": "proxyTypeSocks5",
                "username": username,
                "password": password,
            }),
            ProxyType::Http {
                username,
                password,
                http_only,
            } => json!({
                "@type": "proxyTypeHttp",
                "username": username,
                "password": password,
                "http_only": http_only,
            }),
            ProxyType::Mtproto { secret } => json!({
                "@type": "proxyTypeMtproto",
                "secret": secret,
            }),
        };
        json!({
            "@type": "addProxy",
            "proxy": {
                "@type": "proxy",
                "server": self.server,
                "port": self.port,
                "type": proxy_type,
            },
            "enable": true,
            "comment": "fuyubot",
        })
    }

    /// 拼 `disableProxy`（直连）。
    pub fn disable_request() -> Value {
        json!({ "@type": "disableProxy" })
    }
}

/// 配置解析出来的代理选择：直连，或走一个指定代理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyMode {
    /// 不使用代理（启动时会向 TDLib 发 `disableProxy`）。
    Direct,
    /// 使用指定代理（启动时发 `addProxy` + `enable = true`）。
    Proxy(ProxySettings),
}

/// 已经发给 TDLib、还没收到响应的代理请求。
///
/// ⚠️ TDLib 在收到 `setTdlibParameters` 之前**不会处理** `addProxy` / `disableProxy` /
/// `getProxies`（1.8.70 真库实测：这些请求会排队，直到参数设好才回响应）。所以登录时
/// 只能先把请求发出去，再由授权状态机在等待登录更新的同时收它的响应；
/// 在发 `setTdlibParameters` 之前原地等代理响应会一直等到超时。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingProxy {
    pub id: RequestId,
    /// `true` = 配置的代理必须加成功（`addProxy` 失败要报错）；
    /// `false` = 直连时的 `disableProxy`，失败不挡住启动。
    pub strict: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TdApiSchema;

    fn schema() -> &'static TdApiSchema {
        TdApiSchema::compiled()
    }

    #[test]
    fn every_proxy_request_passes_the_real_schema() {
        let schema = schema();
        let settings = [
            ProxySettings {
                server: "127.0.0.1".to_owned(),
                port: 1080,
                kind: ProxyType::Socks5 {
                    username: "user".to_owned(),
                    password: "pass".to_owned(),
                },
            },
            ProxySettings {
                server: "proxy.example.com".to_owned(),
                port: 8080,
                kind: ProxyType::Http {
                    username: String::new(),
                    password: String::new(),
                    http_only: true,
                },
            },
            ProxySettings {
                server: "mt.example.com".to_owned(),
                port: 443,
                kind: ProxyType::Mtproto {
                    secret: "0123456789abcdef0123456789abcdef".to_owned(),
                },
            },
        ];
        for settings in settings {
            let request = settings.add_request();
            schema
                .check_request("addProxy", &request)
                .unwrap_or_else(|error| panic!("addProxy 过不了真 schema：{error}"));
            assert_eq!(request["enable"], json!(true));
            assert_eq!(request["proxy"]["server"], json!(settings.server));
            assert_eq!(request["proxy"]["port"], json!(settings.port));
        }
        schema
            .check_request("disableProxy", &ProxySettings::disable_request())
            .unwrap();
    }

    #[test]
    fn socks5_and_http_keep_empty_credentials() {
        let socks = ProxySettings {
            server: "s".to_owned(),
            port: 1,
            kind: ProxyType::Socks5 {
                username: String::new(),
                password: String::new(),
            },
        }
        .add_request();
        assert_eq!(socks["proxy"]["type"]["@type"], json!("proxyTypeSocks5"));
        assert_eq!(socks["proxy"]["type"]["username"], json!(""));
        assert_eq!(socks["proxy"]["type"]["password"], json!(""));
        let http = ProxySettings {
            server: "h".to_owned(),
            port: 2,
            kind: ProxyType::Http {
                username: "u".to_owned(),
                password: "p".to_owned(),
                http_only: false,
            },
        }
        .add_request();
        assert_eq!(http["proxy"]["type"]["@type"], json!("proxyTypeHttp"));
        assert_eq!(http["proxy"]["type"]["http_only"], json!(false));
    }
}
