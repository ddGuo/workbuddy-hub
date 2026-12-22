//! 备份账号的 refresh token 保活。
//!
//! 仅用于**非当前账号**：官方客户端会自己刷新当前账号，hub 若同时轮换它的 refresh
//! token，会把对方的 token 顶成 revoked 并导致掉登录（WorkDaddy issue #23 的教训）。
//! 当前账号只通过切换前保存实时登录文件 / 观察 auth 文件变化来同步最新令牌。

use crate::account_store::Account;
use crate::auth_crypto::{encrypt_field, AtRestKey};
use crate::oauth_login::norm_ms;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub const API_HOST: &str = "https://www.workbuddy.cn";

#[derive(Debug, Clone)]
pub struct RefreshedAuth {
    pub access_token: String,
    pub refresh_token: String,
    /// 毫秒
    pub expires_at: i64,
    /// 毫秒
    pub refresh_expires_at: i64,
    pub domain: String,
    pub last_refresh_time: i64,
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

fn message_of(v: &Value) -> String {
    for key in ["msg", "message", "error_description", "error"] {
        if let Some(s) = v.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return s.chars().take(180).collect();
        }
    }
    "未知错误".into()
}

fn host_only(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let rest = t.split_once("://").map(|(_, r)| r).unwrap_or(t);
    rest.split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// 解析 /v2/plugin/auth/token/refresh 的响应（兼容 camelCase / snake_case 和秒/毫秒）。
pub fn parse_refresh_response(
    old_auth: &Value,
    payload: &Value,
    now_ms: i64,
    fallback_domain: &str,
) -> Result<RefreshedAuth> {
    let code = match payload.get("code") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse::<i64>().ok(),
        _ => None,
    };
    if let Some(c) = code {
        if c != 0 && c != 200 {
            bail!("刷新令牌被拒绝：{}", message_of(payload));
        }
    }
    let data = payload.get("data").unwrap_or(payload);
    let access = token_str(data, "accessToken", "access_token");
    if access.is_empty() {
        bail!("刷新响应缺少 accessToken");
    }
    let refresh = {
        let next = token_str(data, "refreshToken", "refresh_token");
        if next.is_empty() {
            token_str(old_auth, "refreshToken", "refresh_token")
        } else {
            next
        }
    };
    if refresh.is_empty() {
        bail!("刷新响应及旧凭据里都没有 refreshToken");
    }
    let old_expires = norm_ms(old_auth.get("expiresAt").or_else(|| old_auth.get("expires_at")));
    let old_refresh_expires = norm_ms(
        old_auth
            .get("refreshExpiresAt")
            .or_else(|| old_auth.get("refresh_expires_at")),
    );
    let mut expires_at = norm_ms(data.get("expiresAt").or_else(|| data.get("expires_at")));
    if expires_at.is_none() {
        let secs = data
            .get("expiresIn")
            .or_else(|| data.get("expires_in"))
            .and_then(num_like)
            .unwrap_or(0.0);
        if secs > 0.0 {
            expires_at = Some(now_ms + (secs * 1000.0).round() as i64);
        }
    }
    let expires_at = expires_at.or(old_expires).unwrap_or(now_ms);
    let mut refresh_expires_at = norm_ms(
        data.get("refreshExpiresAt")
            .or_else(|| data.get("refresh_expires_at")),
    );
    if refresh_expires_at.is_none() {
        let secs = data
            .get("refreshExpiresIn")
            .or_else(|| data.get("refresh_expires_in"))
            .and_then(num_like)
            .unwrap_or(0.0);
        if secs > 0.0 {
            refresh_expires_at = Some(now_ms + (secs * 1000.0).round() as i64);
        }
    }
    let refresh_expires_at = refresh_expires_at
        .or(old_refresh_expires)
        .unwrap_or(expires_at);
    let old_domain = token_str(old_auth, "domain", "domain");
    let mut domain = host_only(&token_str(data, "domain", "domain"));
    if domain.is_empty() {
        domain = host_only(&old_domain);
    }
    if domain.is_empty() {
        domain = host_only(fallback_domain);
    }
    if domain.is_empty() {
        domain = "www.workbuddy.cn".into();
    }
    Ok(RefreshedAuth {
        access_token: access,
        refresh_token: refresh,
        expires_at,
        refresh_expires_at,
        domain,
        last_refresh_time: now_ms,
    })
}

/// 把刷新结果写回完整账号快照。令牌用当前客户端 at-rest 密钥重新封装。
pub fn apply_refresh_to_document(
    doc: &mut Value,
    refreshed: &RefreshedAuth,
    key: &AtRestKey,
) -> Result<()> {
    let auth = doc
        .get_mut("auth")
        .and_then(Value::as_object_mut)
        .context("账号存档缺少 auth 对象")?;
    let access_env = encrypt_field(&refreshed.access_token, key, None)?;
    let refresh_env = encrypt_field(&refreshed.refresh_token, key, None)?;
    auth.insert(
        "accessToken".into(),
        json!({ "$wbEncrypted": 1, "envelope": access_env }),
    );
    auth.insert(
        "refreshToken".into(),
        json!({ "$wbEncrypted": 1, "envelope": refresh_env }),
    );
    auth.insert("expiresAt".into(), json!(refreshed.expires_at));
    auth.insert("refreshExpiresAt".into(), json!(refreshed.refresh_expires_at));
    auth.insert(
        "expiresIn".into(),
        json!(((refreshed.expires_at - refreshed.last_refresh_time).max(0)) / 1000),
    );
    auth.insert(
        "refreshExpiresIn".into(),
        json!(((refreshed.refresh_expires_at - refreshed.last_refresh_time).max(0)) / 1000),
    );
    auth.insert("lastRefreshTime".into(), json!(refreshed.last_refresh_time));
    auth.insert("domain".into(), json!(refreshed.domain));
    Ok(())
}

/// 刷新一个**非当前**备份账号的令牌，加密写回账号存档并更新 hub 令牌副本。
///
/// 调用方负责保证它不是当前账号，并在切号前等待本函数所在批次结束。
pub fn refresh_account(account: &Account, key: &AtRestKey, now_ms: i64) -> Result<RefreshedAuth> {
    let original = std::fs::read_to_string(&account.path)
        .with_context(|| format!("读取账号存档失败：{}", account.path.display()))?;
    let (access, refresh) = account.tokens(Some(key))?;
    let domain = host_only(&account.domain);
    let domain = if domain.is_empty() {
        "www.workbuddy.cn".to_string()
    } else {
        domain
    };
    let headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {access}")),
        ("X-Refresh-Token".to_string(), refresh),
        ("X-Domain".to_string(), domain),
        ("X-Auth-Refresh-Source".to_string(), "plugin".to_string()),
    ];
    let url = format!("{API_HOST}/v2/plugin/auth/token/refresh");
    let (_, payload) = crate::http::send("POST", &url, &headers, Some("{}"))?;
    let old_auth = account.doc.get("auth").cloned().unwrap_or(Value::Null);
    let refreshed = parse_refresh_response(&old_auth, &payload, now_ms, API_HOST)?;
    // 刷新期间存档被重新登录/切换改写过：不要用本轮旧结果覆盖新凭据。
    let now_text = std::fs::read_to_string(&account.path).unwrap_or_default();
    if now_text != original {
        bail!("账号 {} 的存档在刷新期间被改写，已放弃保存本次刷新结果", &account.uid[..account.uid.len().min(8)]);
    }
    let mut doc = account.doc.clone();
    apply_refresh_to_document(&mut doc, &refreshed, key)?;
    crate::fs_atomic::write_atomic(&account.path, serde_json::to_string_pretty(&doc)?.as_bytes())?;
    let vault_token = crate::vault::VaultToken {
        uid: account.uid.clone(),
        domain: refreshed.domain.clone(),
        expires_at: refreshed.expires_at / 1000,
        refresh_expires_at: refreshed.refresh_expires_at / 1000,
        access_token: refreshed.access_token.clone(),
        refresh_token: refreshed.refresh_token.clone(),
        saved_at: crate::now_secs(),
    };
    let _ = crate::vault::merge_fresher(&vault_token);
    Ok(refreshed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_refresh_rotation_with_expires_in() {
        let now = 1_700_000_000_000_i64;
        let old = json!({ "accessToken": "old-a", "refreshToken": "old-r", "domain": "www.workbuddy.cn", "expiresAt": now - 1000 });
        let payload = json!({
            "code": 0,
            "data": {
                "accessToken": "new-a",
                "refreshToken": "new-r",
                "expiresIn": 3600,
                "refreshExpiresIn": 86400
            }
        });
        let r = parse_refresh_response(&old, &payload, now, API_HOST).unwrap();
        assert_eq!(r.access_token, "new-a");
        assert_eq!(r.refresh_token, "new-r");
        assert_eq!(r.expires_at, now + 3_600_000);
        assert_eq!(r.refresh_expires_at, now + 86_400_000);
        assert_eq!(r.domain, "www.workbuddy.cn");
        assert_eq!(r.last_refresh_time, now);
    }

    #[test]
    fn parses_snake_case_and_falls_back_to_old_refresh_token() {
        let now = 1_700_000_000_000_i64;
        let old = json!({ "accessToken": "old-a", "refreshToken": "old-r", "refreshExpiresAt": now + 5 });
        let payload = json!({
            "code": 0,
            "data": { "access_token": "new-a", "refresh_expires_at": now + 999999 }
        });
        let r = parse_refresh_response(&old, &payload, now, API_HOST).unwrap();
        assert_eq!(r.access_token, "new-a");
        assert_eq!(r.refresh_token, "old-r");
        assert_eq!(r.refresh_expires_at, now + 999999);
    }

    #[test]
    fn refuses_rejected_refresh_and_keeps_old_tokens() {
        let old = json!({ "accessToken": "old-a", "refreshToken": "old-r" });
        let payload = json!({ "code": 12153, "msg": "invalid_grant" });
        let err = parse_refresh_response(&old, &payload, 1, API_HOST)
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid_grant"), "{err}");
    }

    #[test]
    fn applies_refreshed_tokens_to_document_with_envelopes() {
        let key = AtRestKey::from_secret("unit-test-key");
        let now = 1_700_000_000_000_i64;
        let mut doc = json!({ "account": { "uid": "u1" }, "auth": { "accessToken": "old-a", "refreshToken": "old-r", "domain": "www.workbuddy.cn" } });
        let r = RefreshedAuth {
            access_token: "new-a".into(),
            refresh_token: "new-r".into(),
            expires_at: now + 3_600_000,
            refresh_expires_at: now + 86_400_000,
            domain: "www.workbuddy.cn".into(),
            last_refresh_time: now,
        };
        apply_refresh_to_document(&mut doc, &r, &key).unwrap();
        assert_eq!(doc["auth"]["accessToken"]["$wbEncrypted"].as_i64(), Some(1));
        assert_eq!(doc["auth"]["expiresAt"], now + 3_600_000);
        assert_eq!(doc["auth"]["lastRefreshTime"], now);
    }

    #[test]
    fn refreshed_doc_roundtrips_through_encryption() {
        let key = AtRestKey::from_secret("unit-test-key");
        let now = 1_700_000_000_000_i64;
        let mut doc = json!({ "account": { "uid": "u1" }, "auth": { "accessToken": "old-a", "refreshToken": "old-r" } });
        apply_refresh_to_document(
            &mut doc,
            &RefreshedAuth {
                access_token: "new-a".into(),
                refresh_token: "new-r".into(),
                expires_at: now,
                refresh_expires_at: now,
                domain: "www.workbuddy.cn".into(),
                last_refresh_time: now,
            },
            &key,
        )
        .unwrap();
        assert_eq!(
            crate::auth_crypto::decrypt_field(doc["auth"]["accessToken"]["envelope"].as_str().unwrap(), &key).unwrap(),
            "new-a"
        );
    }

}
