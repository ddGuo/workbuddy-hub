//! 主动探测：用账号自己的凭据，拿指定模型发一次最小请求，判断是否被限流。
//!
//! 相比翻会话日志，这条路径更直接：服务端当场返回 429 / 额度文案，
//! 不需要等客户端把错误写进 jsonl。代价是会产生一次真实请求（max_tokens = 1），
//! 所以只在需要时调用，不做后台高频轮询。

use crate::checkin::Credentials;
use crate::rate_limit;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeResult {
    pub model: String,
    pub limited: bool,
    pub http_status: u16,
    pub message: String,
    pub reset_at: Option<i64>,
}

/// 发一次最小对话请求。`model` 用客户端里的模型 id（如 `deepseek-v4.1-flash`）。
pub fn probe(c: &Credentials, model: &str) -> Result<ProbeResult> {
    let domain = if c.domain.trim().is_empty() {
        "www.workbuddy.cn"
    } else {
        c.domain.trim()
    };
    let url = format!("https://{domain}/v2/chat/completions");
    let headers = crate::http::account_headers(c.token, c.uid, domain);
    let body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": "hi" }],
        "max_tokens": 1,
        "stream": true
    })
    .to_string();

    let (code, text) = crate::http::send_raw("POST", &url, &headers, Some(&body))?;
    let message = extract_message(&text);
    let classified = rate_limit::classify(&message);
    let reset_at = classified.as_ref().and_then(|(_, r)| *r);
    // 只有 HTTP 429 或服务端明确返回限流/额度类错误原文才算「限流」。
    // 旧实现 `code == 429 || kind.is_some()` 会让 401/403/5xx 但正文含「额度」
    // 等词的响应被当成限流；同时非 429 又完全正常时前端只提示「当前可用」，
    // 401 也会被说成可用。把判断抽成纯函数便于测试。
    let limited = is_limited_response(code, classified.is_some());

    Ok(ProbeResult {
        model: model.to_string(),
        limited,
        http_status: code,
        message,
        reset_at,
    })
}

/// HTTP 状态码 + 正文分类是否构成「当前被限流」。
///
/// 429 一律是限流；其它状态码只有在服务端正文明确是限流/额度文案时才归类为限流
/// （HTTP 401 是登录态失效，即使正文含「额度」也不能当限流）。
pub fn is_limited_response(code: u16, text_classified: bool) -> bool {
    code == 429 || (code != 401 && text_classified)
}

/// 从 JSON 或 SSE 文本里取出可读的错误信息。
fn extract_message(text: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let Some(s) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .or_else(|| v.get("msg"))
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
        {
            return s.to_string();
        }
    }
    text.lines()
        .find(|l| l.contains("429") || l.contains("频率") || l.contains("额度"))
        .unwrap_or_else(|| text.lines().next().unwrap_or(""))
        .trim()
        .chars()
        .take(300)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_429_or_402_with_limit_text_is_limited() {
        assert!(is_limited_response(429, false));
        assert!(is_limited_response(402, true));
        assert!(is_limited_response(200, true), "200 但正文明确是限流文案也算");
        assert!(!is_limited_response(401, false), "401 是登录失效不是限流");
        assert!(!is_limited_response(401, true), "401 即使正文提到额度也不是限流");
        assert!(is_limited_response(403, true), "403 且正文明确是额度限制才算");
        assert!(!is_limited_response(403, false));
        assert!(!is_limited_response(200, false));
    }

    #[test]
    fn extracts_error_message_from_json_and_sse() {
        let j = r#"{"error":{"message":"429 rate limited"}}"#;
        assert_eq!(extract_message(j), "429 rate limited");
        let sse = "data: {\"error\":{\"message\":\"额度不足\"}}";
        assert!(extract_message(sse).contains("额度不足"));
    }
}
