//! TRACE 日志的脱敏与有界格式化。
//!
//! 详细日志会带请求 / 更新 / 服务调用的完整 JSON；凭据字段在这里统一遮掉，
//! 避免调用方在不同桥接点各写一套、后来者漏掉一个。

use serde_json::{Value, json};

/// 单条 JSON 最多写到 64 KiB。超长更新 / 消息仍保留前缀与总字节数，
/// 避免一条素材 / 长文本把日志文件顶爆。
const MAX_JSON_BYTES: usize = 64 * 1024;
const REDACTED: &str = "<redacted>";

/// 把 JSON 复制一份、递归遮掉凭据，再转成单行文本。
pub(crate) fn json(value: &Value) -> String {
    let mut safe = value.clone();
    redact(&mut safe);
    bounded(safe.to_string())
}

/// ABI 的输入本来就是 JSON 字符串；非法 JSON 按纯文本处理，不让诊断日志影响调用。
pub(crate) fn text(raw: &str) -> String {
    if raw.trim().is_empty() {
        return "null".to_owned();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => json(&value),
        Err(_) => format!("<non-JSON text omitted: {} bytes>", raw.len()),
    }
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            let object_type = fields
                .get("@type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            for (key, value) in fields.iter_mut() {
                if sensitive_key(key, object_type.as_deref()) {
                    *value = json!(REDACTED);
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact(item);
            }
        }
        Value::String(text) => *text = redact_embedded(text),
        _ => {}
    }
}

fn sensitive_key(key: &str, object_type: Option<&str>) -> bool {
    let normalized: String = key
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if normalized == "code" {
        return matches!(
            object_type,
            Some("checkAuthenticationCode" | "checkAuthenticationEmailCode")
        );
    }
    matches!(
        normalized.as_str(),
        "apihash"
            | "bottoken"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "authenticationtoken"
            | "authenticationtokens"
            | "credential"
            | "credentials"
            | "phonenumber"
            | "phone"
            | "emailaddress"
            | "recoveryemailaddress"
            | "password"
            | "newpassword"
            | "currentpassword"
            | "recoverypassword"
            | "authenticationcode"
            | "emailcode"
            | "secret"
            | "clientsecret"
            | "databasekey"
            | "databaseencryptionkey"
            | "encryptionkey"
            | "authkey"
            | "sessionkey"
            | "sessionid"
            | "tonproof"
            | "loginlink"
            | "qrlink"
    )
}

fn redact_embedded(text: &str) -> String {
    let mut safe = redact_bot_tokens(text);
    for marker in [
        "tg://login?token=",
        "token=",
        "api_hash=",
        "apihash=",
        "phone_number=",
        "password=",
        "password=",
        "secret=",
    ] {
        safe = redact_after(&safe, marker);
    }
    safe
}

fn redact_after(text: &str, marker: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find(marker) {
        let start = cursor + relative;
        let value_start = start + marker.len();
        out.push_str(&text[cursor..value_start]);
        let mut end = value_start;
        while end < text.len() {
            let ch = text[end..].chars().next().unwrap_or('\0');
            if ch.is_whitespace() || matches!(ch, '&' | '"' | '\'' | ',' | ';' | ')') {
                break;
            }
            end += ch.len_utf8();
        }
        out.push_str(REDACTED);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn redact_bot_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor].is_ascii_digit() {
            let mut colon = cursor;
            while colon < bytes.len() && bytes[colon].is_ascii_digit() {
                colon += 1;
            }
            if colon >= cursor + 5
                && colon < bytes.len()
                && bytes[colon] == b':'
                && colon + 21 <= bytes.len()
            {
                let mut end = colon + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
                {
                    end += 1;
                }
                if end >= colon + 21 {
                    out.push_str("<redacted-bot-token>");
                    cursor = end;
                    continue;
                }
            }
        }
        let ch = text[cursor..].chars().next().unwrap_or('\0');
        out.push(ch);
        cursor += ch.len_utf8();
    }
    out
}

fn bounded(mut text: String) -> String {
    if text.len() <= MAX_JSON_BYTES {
        return text;
    }
    let total = text.len();
    let mut end = MAX_JSON_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(&format!("… [truncated: {total} bytes]"));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_redacted_recursively_and_case_insensitively() {
        let value = json!({
            "@type": "checkAuthenticationPassword",
            "password": "top-secret",
            "nested": [
                { "api_hash": "also-secret", "chat_id": 42 },
                { "BOT-TOKEN": "123:secret", "text": "visible" }
            ],
            "safe": { "token_count": 3 },
            "auth": { "@type": "checkAuthenticationCode", "code": "123456" },
            "error": { "@type": "error", "code": 429 }
        });
        let text = json(&value);
        assert!(!text.contains("top-secret"), "{text}");
        assert!(!text.contains("also-secret"), "{text}");
        assert!(!text.contains("123:secret"), "{text}");
        assert!(!text.contains("123456"), "{text}");
        assert!(text.contains("\"code\":429"), "{text}");
        assert!(text.contains("\"chat_id\":42"), "{text}");
        assert!(text.contains("visible"), "{text}");
        assert!(text.contains("\"token_count\":3"), "{text}");
    }

    #[test]
    fn empty_optional_text_is_null() {
        assert_eq!(text(""), "null");
        assert_eq!(text("   "), "null");
    }

    #[test]
    fn non_json_text_is_omitted_instead_of_echoed() {
        let raw = "token=top-secret & phone_number=+8613800138000";
        let text = text(raw);
        assert!(text.contains("non-JSON text omitted"));
        assert!(!text.contains("top-secret"), "{text}");
        assert!(!text.contains("13800138000"), "{text}");
    }

    #[test]
    fn embedded_login_links_bot_tokens_and_assignments_are_redacted() {
        let value = json!({
            "link": "tg://login?token=login-secret",
            "text": "bot 123456789:abcdefghijklmnopqrstuvwxyz",
            "note": "token=assignment-secret&keep=visible"
        });
        let text = json(&value);
        assert!(!text.contains("login-secret"), "{text}");
        assert!(!text.contains("abcdefghijklmnopqrstuvwxyz"), "{text}");
        assert!(!text.contains("assignment-secret"), "{text}");
        assert!(text.contains("keep=visible"), "{text}");
    }

    #[test]
    fn ordinary_json_is_not_truncated() {
        let value = json!({ "@type": "getMe", "request_id": 7 });
        assert_eq!(json(&value), value.to_string());
    }

    #[test]
    fn redaction_accepts_empty_objects_and_arrays() {
        let mut value = json!({});
        redact(&mut value);
        assert_eq!(value, json!({}));
    }
}
