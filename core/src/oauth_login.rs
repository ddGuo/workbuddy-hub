//! 无感登录新账号（OAuth state 轮询）。
//!
//! 复用 WorkBuddy 官方网页授权流程，不经过客户端的「登录其他账号」：
//!   POST /v2/plugin/auth/state -> 浏览器授权 -> GET /v2/plugin/auth/token ->
//!   GET /v2/plugin/login/account -> GET /v2/plugin/accounts
//! 全程不改 WorkBuddy 当前的登录文件，也不调用 /v2/plugin/auth/logout，
//! 所以不会撤销当前账号或其它已保存账号的 refresh token。
//!
//! 接口流程参考 WorkDaddy（AGPL-3.0）的公开实现，本文件为独立实现。

use crate::auth_crypto::{encrypt_field, AtRestKey};
use crate::profile::Profile;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// WorkBuddy 国内版开放接口host。
pub const API_HOST: &str = "https://www.workbuddy.cn";
const PLATFORM: &str = "workbuddy";

#[derive(Debug, Clone)]
pub struct OAuthStart {
    pub state: String,
    pub auth_url: String,
}

#[derive(Debug, Clone)]
pub struct OAuthCompletion {
    pub token: Value,
    pub account: Value,
    pub snapshot: Option<Vec<Value>>,
}

pub enum OAuthPoll {
    Pending,
    Ready(Box<OAuthCompletion>),
    Failed(String),
}

fn accept_headers() -> Vec<(String, String)> {
    vec![
        ("Accept".into(), "application/json".into()),
        ("Content-Type".into(), "application/json".into()),
    ]
}

fn json_call(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> Result<(u16, Value)> {
    let (status, text) = crate::http::send_raw_timeout(method, url, headers, body, 20)?;
    let value = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
        json!({ "_raw": text.chars().take(300).collect::<String>() })
    });
    Ok((status, value))
}

fn code_of(v: &Value) -> Option<i64> {
    match v.get("code")? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn ok_code(v: &Value) -> bool {
    matches!(code_of(v), None | Some(0) | Some(200))
}

fn api_message(v: &Value) -> String {
    for key in ["msg", "message", "error_description", "error"] {
        if let Some(s) = v.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return s.chars().take(180).collect();
        }
    }
    "未知错误".into()
}

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn token_str(data: &Value, camel: &str, snake: &str) -> String {
    data.get(camel)
        .or_else(|| data.get(snake))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn num_like(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 秒/毫秒/字符串 → 毫秒。
pub fn norm_ms(v: Option<&Value>) -> Option<i64> {
    let raw = num_like(v?)?;
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let ms = if raw < 10_000_000_000.0 { raw * 1000.0 } else { raw };
    Some(ms.round() as i64)
}

fn host_only(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let rest = t.split_once("://").map(|(_, r)| r).unwrap_or(t);
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    host.trim().to_ascii_lowercase()
}

/// 第一步：申请 state 和浏览器授权链接。
pub fn request_state() -> Result<OAuthStart> {
    let url = format!("{API_HOST}/v2/plugin/auth/state?platform={PLATFORM}");
    let (status, v) = json_call("POST", &url, &accept_headers(), Some("{}"))?;
    if status >= 400 || !ok_code(&v) {
        bail!("申请登录授权失败：{}", api_message(&v));
    }
    let data = v.get("data").cloned().unwrap_or(Value::Null);
    let state = data.get("state").and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    if state.is_empty() {
        bail!("登录授权响应缺少 state");
    }
    let auth_url = ["authUrl", "auth_url", "url"]
        .iter()
        .find_map(|k| data.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "{API_HOST}/login/started?platform={PLATFORM}&state={}",
                pct_encode(&state)
            )
        });
    Ok(OAuthStart { state, auth_url })
}

/// 第二步：轮询一次登录结果。令牌端点返回非 0/200 → 仍待授权；
/// 账号端点 code=12151 → 仍是待授权。
pub fn poll_once(state: &str) -> Result<OAuthPoll> {
    let token_url = format!(
        "{API_HOST}/v2/plugin/auth/token?state={}",
        pct_encode(state)
    );
    let (_, token_resp) = json_call("GET", &token_url, &accept_headers(), None)?;
    if !ok_code(&token_resp) {
        return Ok(OAuthPoll::Pending);
    }
    let token = token_resp.get("data").cloned().unwrap_or(Value::Null);
    let access = token_str(&token, "accessToken", "access_token");
    if access.is_empty() {
        return Ok(OAuthPoll::Pending);
    }
    let domain = token_str(&token, "domain", "domain");
    let mut headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {access}")),
        ("X-No-User-Id".to_string(), "true".to_string()),
        ("X-No-Enterprise-Id".to_string(), "true".to_string()),
        ("X-No-Department-Info".to_string(), "true".to_string()),
    ];
    if !domain.is_empty() {
        headers.push(("X-Domain".to_string(), domain.clone()));
    }
    let account_url = format!(
        "{API_HOST}/v2/plugin/login/account?state={}",
        pct_encode(state)
    );
    let (_, acc_resp) = json_call("GET", &account_url, &headers, None)?;
    if code_of(&acc_resp) == Some(12151) {
        return Ok(OAuthPoll::Pending);
    }
    if !ok_code(&acc_resp) {
        return Ok(OAuthPoll::Failed(format!(
            "获取账号信息失败：{}",
            api_message(&acc_resp)
        )));
    }
    let account = acc_resp.get("data").cloned().unwrap_or(Value::Null);
    let uid = account.get("uid").and_then(Value::as_str).unwrap_or("").trim();
    if uid.is_empty() {
        return Ok(OAuthPoll::Failed("登录响应里没有账号 uid".into()));
    }

    // accounts 快照只是增强信息；失败不阻止登录成功。
    let mut snapshot: Option<Vec<Value>> = None;
    let mut snap_headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {access}")),
        ("X-No-Department-Info".to_string(), "true".to_string()),
    ];
    if !domain.is_empty() {
        snap_headers.push(("X-Domain".to_string(), domain.clone()));
    }
    if let Ok((_, snap_resp)) = json_call(
        "GET",
        &format!("{API_HOST}/v2/plugin/accounts"),
        &snap_headers,
        None,
    ) {
        if let Some(list) = snap_resp
            .get("data")
            .and_then(|d| d.get("accounts"))
            .and_then(Value::as_array)
        {
            if !list.is_empty() {
                snapshot = Some(list.clone());
            }
        }
    }
    Ok(OAuthPoll::Ready(Box::new(OAuthCompletion {
        token,
        account,
        snapshot,
    })))
}

fn merge_account(item: &Value, account: &Value) -> Value {
    let mut out = item.as_object().cloned().unwrap_or_default();
    if let Some(extra) = account.as_object() {
        for (k, v) in extra {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

/// 拼出官方客户端兼容的登录文档：{ account, auth, accounts, allAccounts }。
pub fn build_auth_document(
    token: &Value,
    account: &Value,
    snapshot: Option<&[Value]>,
    current: Option<&Value>,
    now_ms: i64,
) -> Value {
    let mut account_obj = account.as_object().cloned().unwrap_or_default();
    let uid = account_obj
        .get("uid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let nickname = account_obj
        .get("nickname")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let phone = account_obj
        .get("phoneNumber")
        .or_else(|| account_obj.get("phone"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    account_obj.insert("uid".into(), json!(uid));
    account_obj.insert("nickname".into(), json!(nickname));
    if phone.is_empty() {
        account_obj.remove("phoneNumber");
    } else {
        account_obj.insert("phoneNumber".into(), json!(phone));
    }
    account_obj.insert(
        "type".into(),
        json!(account_obj.get("type").and_then(Value::as_str).unwrap_or("personal")),
    );
    account_obj.insert("lastLogin".into(), json!(true));
    account_obj.insert("pluginEnabled".into(), json!(true));
    // WorkBuddy 5.13.2 的 agent harness 要求 displayName 是 string | null；
    // 登录接口通常只给 nickname，这里补上 displayName。
    let display = account_obj
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| (!nickname.trim().is_empty()).then(|| nickname.trim().to_string()))
        .or_else(|| (!phone.trim().is_empty()).then(|| phone.trim().to_string()))
        .unwrap_or_else(|| uid.chars().take(8).collect());
    account_obj.insert("displayName".into(), json!(display));
    let account_value = Value::Object(account_obj);

    let access = token_str(token, "accessToken", "access_token");
    let refresh = token_str(token, "refreshToken", "refresh_token");
    let mut expires_at = norm_ms(token.get("expiresAt").or_else(|| token.get("expires_at")));
    if expires_at.is_none() {
        let secs = token
            .get("expiresIn")
            .or_else(|| token.get("expires_in"))
            .and_then(num_like)
            .unwrap_or(0.0);
        if secs > 0.0 {
            expires_at = Some(now_ms + (secs * 1000.0).round() as i64);
        }
    }
    let mut refresh_expires_at = norm_ms(
        token
            .get("refreshExpiresAt")
            .or_else(|| token.get("refresh_expires_at")),
    );
    if refresh_expires_at.is_none() {
        let secs = token
            .get("refreshExpiresIn")
            .or_else(|| token.get("refresh_expires_in"))
            .and_then(num_like)
            .unwrap_or(0.0);
        if secs > 0.0 {
            refresh_expires_at = Some(now_ms + (secs * 1000.0).round() as i64);
        }
    }
    if refresh_expires_at.is_none() {
        refresh_expires_at = expires_at;
    }
    let mut domain = host_only(&token_str(token, "domain", "domain"));
    if domain.is_empty() {
        domain = "www.workbuddy.cn".into();
    }
    let mut auth = token.as_object().cloned().unwrap_or_default();
    auth.insert("accessToken".into(), json!(access));
    auth.insert("refreshToken".into(), json!(refresh));
    auth.insert(
        "tokenType".into(),
        json!(token
            .get("tokenType")
            .or_else(|| token.get("token_type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Bearer")),
    );
    auth.insert("domain".into(), json!(domain));
    auth.insert("lastRefreshTime".into(), json!(now_ms));
    auth.insert(
        "notBeforePolicy".into(),
        token
            .get("notBeforePolicy")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    auth.insert(
        "scope".into(),
        json!(token
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("openid profile offline_access email")),
    );
    auth.insert(
        "sessionState".into(),
        json!(token.get("sessionState").and_then(Value::as_str).unwrap_or("")),
    );
    if let Some(ms) = expires_at {
        auth.insert("expiresAt".into(), json!(ms));
        auth.insert("expiresIn".into(), json!(((ms - now_ms).max(0)) / 1000));
    }
    if let Some(ms) = refresh_expires_at {
        auth.insert("refreshExpiresAt".into(), json!(ms));
        auth.insert("refreshExpiresIn".into(), json!(((ms - now_ms).max(0)) / 1000));
    }
    let auth_value = Value::Object(auth);

    let mut all: Vec<Value> = snapshot
        .map(|s| s.to_vec())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            current.and_then(|c| {
                c.get("allAccounts")
                    .or_else(|| c.get("accounts"))
                    .and_then(Value::as_array)
                    .cloned()
            })
        })
        .unwrap_or_default();
    let mut merged: Vec<Value> = Vec::with_capacity(all.len() + 1);
    let mut matched = false;
    for item in all.drain(..) {
        if item.get("uid").and_then(Value::as_str) == Some(uid.as_str()) {
            merged.push(merge_account(&item, &account_value));
            matched = true;
        } else {
            merged.push(item);
        }
    }
    if !matched {
        merged.push(account_value.clone());
    }
    let enabled: Vec<Value> = merged
        .iter()
        .filter(|item| item.get("pluginEnabled").and_then(Value::as_bool) != Some(false))
        .cloned()
        .collect();
    let accounts = if enabled.is_empty() { merged.clone() } else { enabled };
    json!({
        "account": account_value,
        "auth": auth_value,
        "accounts": accounts,
        "allAccounts": merged
    })
}

/// 把 OAuth 拿到的明文令牌用当前客户端的 at-rest 密钥重新封装，写入账号存档后
/// 就能被 hub 的切号引擎原样搬回客户端。
pub fn encrypt_auth_document(doc: &mut Value, key: &AtRestKey) -> Result<()> {
    let auth = doc
        .get_mut("auth")
        .and_then(Value::as_object_mut)
        .context("登录文档缺少 auth 对象")?;
    let access = auth
        .get("accessToken")
        .and_then(Value::as_str)
        .context("登录文档缺少明文 accessToken")?
        .to_string();
    let refresh = auth
        .get("refreshToken")
        .and_then(Value::as_str)
        .context("登录文档缺少明文 refreshToken")?
        .to_string();
    let access_env = encrypt_field(&access, key, None)?;
    let refresh_env = encrypt_field(&refresh, key, None)?;
    auth.insert(
        "accessToken".into(),
        json!({ "$wbEncrypted": 1, "envelope": access_env }),
    );
    auth.insert(
        "refreshToken".into(),
        json!({ "$wbEncrypted": 1, "envelope": refresh_env }),
    );
    Ok(())
}

/// 用 /login/account 的返回更新 hub 本地资料（脱敏手机号 + 昵称）。
pub fn profile_from_account(account: &Value, now_secs: i64) -> Option<Profile> {
    let uid = account.get("uid").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if uid.is_empty() {
        return None;
    }
    let text = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| account.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let phone_raw = text(&["phoneNumber", "phone_number", "phone"]);
    let phone = crate::profile::mask_phone(&phone_raw);
    if phone.is_empty() && phone_raw.chars().any(|c| c.is_ascii_digit()) {
        // 已经是脱敏格式等情况也原样保存
    }
    let nickname = text(&["nickname"]);
    let email = text(&["email"]);
    let uin = account
        .get("uin")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0);
    let account_type = text(&["type", "accountType", "account_type"]);
    Some(Profile {
        uid: uid.to_string(),
        nickname,
        phone: if phone.is_empty() { phone_raw } else { phone },
        email,
        uin,
        account_type,
        fetched_at: now_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_document_with_all_fields_and_display_name() {
        let now = 1_700_000_000_000_i64;
        let token = json!({
            "accessToken": "access",
            "refreshToken": "refresh",
            "expiresIn": 3600,
            "refreshExpiresIn": 86400,
            "domain": "www.workbuddy.cn",
            "scope": "openid"
        });
        let account = json!({
            "uid": "u-new",
            "nickname": "新号",
            "phoneNumber": "17712345678",
            "type": "personal"
        });
        let snapshot = vec![
            json!({ "uid": "u-old", "nickname": "旧号", "pluginEnabled": true }),
            json!({ "uid": "u-new", "nickname": "旧昵称", "pluginEnabled": true }),
        ];
        let doc = build_auth_document(&token, &account, Some(&snapshot), None, now);
        assert_eq!(doc["account"]["uid"], "u-new");
        assert_eq!(doc["account"]["displayName"], "新号");
        assert_eq!(doc["auth"]["accessToken"], "access");
        assert_eq!(doc["auth"]["refreshToken"], "refresh");
        assert_eq!(doc["auth"]["expiresAt"], now + 3600 * 1000);
        assert_eq!(doc["auth"]["refreshExpiresAt"], now + 86400 * 1000);
        assert_eq!(doc["auth"]["domain"], "www.workbuddy.cn");
        assert_eq!(doc["auth"]["lastRefreshTime"], now);
        let uids: Vec<&str> = doc["allAccounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["uid"].as_str().unwrap())
            .collect();
        assert_eq!(uids, vec!["u-old", "u-new"]);
        assert_eq!(doc["allAccounts"][1]["nickname"], "新号");
        assert_eq!(doc["accounts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn encrypts_oauth_tokens_into_client_envelopes() {
        let key = AtRestKey::from_secret("unit-test-key");
        let now = 1_700_000_000_000_i64;
        let token = json!({ "accessToken": "a", "refreshToken": "r", "expiresIn": 60 });
        let account = json!({ "uid": "u1", "nickname": "n" });
        let mut doc = build_auth_document(&token, &account, None, None, now);
        encrypt_auth_document(&mut doc, &key).unwrap();
        assert!(doc["auth"]["accessToken"]["$wbEncrypted"].as_i64() == Some(1));
        assert!(doc["auth"]["refreshToken"]["envelope"].as_str().is_some());
        assert_eq!(doc["account"]["displayName"], "n");
    }

    #[test]
    fn profile_from_account_masks_phone() {
        let account = json!({ "uid": "u1", "nickname": "昵称", "phoneNumber": "17712345678", "type": "personal" });
        let p = profile_from_account(&account, 123).unwrap();
        assert_eq!(p.uid, "u1");
        assert_eq!(p.phone, "177****5678");
        assert_eq!(p.account_type, "personal");
        assert_eq!(p.fetched_at, 123);
    }

    #[test]
    #[ignore = "live network smoke test"]
    fn live_oauth_state_endpoint_returns_state_and_https_url() {
        let started = request_state().expect("auth/state should respond");
        assert!(!started.state.is_empty());
        assert!(
            started.auth_url.starts_with("https://www.workbuddy.cn/"),
            "unexpected auth url origin"
        );
        // 未在浏览器授权前，token 端点应保持 pending，而不是报错。
        let polled = poll_once(&started.state).expect("token poll should respond");
        assert!(matches!(polled, OAuthPoll::Pending), "unexpected poll state");
    }
}
