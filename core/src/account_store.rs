//! 账号库：复用 DSH 的 `~/.dsh/workbuddy-accounts/`，格式保持原样。
//!
//! 目录里混杂着 `.bak` / `.imported-*` / `baseline-*` 之类的副本文档，
//! 只有文件名是 `<uuid>.json` 的才是规范条目；同一 uid 出现多次时保留规范文件。
//!
//! 另外一个实测坑：不同存档的 `expiresAt` 单位不统一（有的秒，有的毫秒），
//! 直接按秒解析会把有效期算成五万多年，因此统一归一化后再对外暴露。

use crate::auth_crypto::{decrypt_field, is_encrypted, AtRestKey};
use crate::normalize_ts;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Account {
    pub uid: String,
    pub file: String,
    pub path: PathBuf,
    pub domain: String,
    pub expires_at: i64,
    pub refresh_expires_at: i64,
    pub doc: Value,
}

/// 对外展示用的脱敏视图，不含任何令牌。
#[derive(Debug, Serialize, Clone)]
pub struct AccountSummary {
    pub uid: String,
    pub short_uid: String,
    pub file: String,
    pub domain: String,
    /// 已归一化为秒级时间戳
    pub expires_at: i64,
    pub refresh_expires_at: i64,
    pub access_encrypted: bool,
    pub refresh_encrypted: bool,
}

impl Account {
    pub fn summary(&self) -> AccountSummary {
        let auth = self.doc.get("auth").cloned().unwrap_or(Value::Null);
        AccountSummary {
            uid: self.uid.clone(),
            short_uid: self.uid.chars().take(8).collect(),
            file: self.file.clone(),
            domain: self.domain.clone(),
            expires_at: self.expires_at,
            refresh_expires_at: self.refresh_expires_at,
            access_encrypted: auth
                .get("accessToken")
                .map(is_encrypted)
                .unwrap_or(false),
            refresh_encrypted: auth
                .get("refreshToken")
                .map(is_encrypted)
                .unwrap_or(false),
        }
    }

    /// 取 `auth.<field>` 的原始 JSON（可能是加密信封，也可能是明文）。
    pub fn auth_value(&self, field: &str) -> Result<&Value> {
        self.doc
            .get("auth")
            .and_then(|a| a.get(field))
            .with_context(|| format!("账号 {} 缺少 auth.{field}", self.file))
    }

    /// 取明文 accessToken；若字段是加密信封则用 at-rest 密钥解开。
    pub fn access_token(&self, key: &AtRestKey) -> Result<String> {
        read_token(self.auth_value("accessToken")?, key)
    }

    pub fn refresh_token(&self, key: &AtRestKey) -> Result<String> {
        read_token(self.auth_value("refreshToken")?, key)
    }

    /// 存档里的令牌是用哪套 at-rest 密钥封装的（明文存档返回 None）。
    ///
    /// 切号前用它判断「这份存档客户端还解不解得开」：keyId 和当前凭据文件
    /// 的不一致时，写进去只会让客户端要求重新登录。
    pub fn key_id(&self) -> Option<String> {
        let value = self.doc.get("auth")?.get("accessToken")?;
        crate::auth_crypto::field_key_id(value)
    }

    /// 取这对明文令牌。
    ///
    /// 顺序很重要：
    /// 1. **能用密钥解密时，永远以账号存档为准**，解密成功就顺手把副本刷新成
    ///    最新值。存档是客户端每次登录/刷新令牌时写入的，是最新真相；hub 的
    ///    副本只是无密钥时的后备缓存。
    /// 2. 密钥不可用（5.12+ 不再提供）时，才退回 hub 的加密副本；
    ///    副本的刷新令牌也已过期则视为不可用，报错提示重新登录。
    ///
    /// 旧实现无条件优先副本且从不刷新：客户端刷新令牌后副本仍是旧值，
    /// 导致签到/积分/资料/导出拿旧 access token 得 401，界面错误显示
    /// 「登录态已失效」，切号预检也可能把账号误拦下来。
    pub fn tokens(&self, key: Option<&AtRestKey>) -> Result<(String, String)> {
        if let Some(key) = key {
            match self.tokens_from_archive(key) {
                Ok(pair) => return Ok(pair),
                Err(e) => {
                    // 存档解不开/损坏时退回副本；没有可用副本则把真实原因带出去。
                    return self.tokens_from_vault_only(Some(key)).map_err(|_| e);
                }
            }
        }
        self.tokens_from_vault_only(key)
    }

    fn tokens_from_archive(&self, key: &AtRestKey) -> Result<(String, String)> {
        let access = self.access_token(key)?;
        let refresh = self.refresh_token(key)?;
        let fresh = crate::vault::VaultToken {
            uid: self.uid.clone(),
            domain: self.domain.clone(),
            expires_at: self.expires_at,
            refresh_expires_at: self.refresh_expires_at,
            access_token: access.clone(),
            refresh_token: refresh.clone(),
            saved_at: crate::now_secs(),
        };
        let _ = crate::vault::merge_fresher(&fresh);
        Ok((access, refresh))
    }

    fn tokens_from_vault_only(&self, key: Option<&AtRestKey>) -> Result<(String, String)> {
        match crate::vault::get(&self.uid) {
            Some(t) if crate::vault::usable(&t, crate::now_secs()) => {
                return Ok((t.access_token, t.refresh_token));
            }
            Some(_) => bail!(
                "账号 {} 的令牌副本已过期，客户端密钥当前不可用；请重新登录该账号，或在客户端可读密钥时再试",
                &self.uid[..self.uid.len().min(8)]
            ),
            None => {
                let hint = if key.is_some() {
                    "账号存档里的令牌无法解密，且没有可用的令牌副本"
                } else {
                    "账号没有令牌副本，客户端也没提供密钥：请重新登录该账号，或在能读密钥的环境用一次签到/积分"
                };
                bail!("账号 {}：{hint}", &self.uid[..self.uid.len().min(8)])
            }
        }
    }

    /// 账号存档里的令牌是不是比 hub 当前保存的副本更新。
    pub fn archive_newer_than_vault(&self) -> bool {
        match crate::vault::get(&self.uid) {
            Some(t) => self.expires_at > t.expires_at || self.refresh_expires_at > t.refresh_expires_at,
            None => true,
        }
    }

    /// 把账号存档的最新令牌写入 hub 副本（仅在有密钥且能解密时）。
    pub fn sync_vault(&self, key: &AtRestKey) -> Result<bool> {
        let access = self.access_token(key)?;
        let refresh = self.refresh_token(key)?;
        let fresh = crate::vault::VaultToken {
            uid: self.uid.clone(),
            domain: self.domain.clone(),
            expires_at: self.expires_at,
            refresh_expires_at: self.refresh_expires_at,
            access_token: access,
            refresh_token: refresh,
            saved_at: crate::now_secs(),
        };
        crate::vault::merge_fresher(&fresh)
    }

    /// 只要 access token 的便捷版本。
    pub fn access_token_any(&self, key: Option<&AtRestKey>) -> Result<String> {
        self.tokens(key).map(|(a, _)| a)
    }
}

/// 把客户端当前登录的账号写进 hub 自己的账号库。
///
/// 数据源是客户端的凭据文件：客户端登录一个账号，这里就存一份；令牌刷新后
/// 再次登录会用新值覆盖。内容没变时不落盘，调用方可以安全地反复调用。
pub fn save_current(auth_path: &Path, dir: &Path) -> Result<Option<String>> {
    let text = fs::read_to_string(auth_path)
        .with_context(|| format!("读取凭据文件失败：{}", auth_path.display()))?;
    let doc: Value = serde_json::from_str(&text).context("凭据文件不是合法 JSON")?;

    let uid = doc
        .get("account")
        .and_then(|a| a.get("uid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("凭据文件里没有账号 uid"))?
        .to_string();

    let auth = match doc.get("auth") {
        Some(v) if v.is_object() => v,
        _ => bail!("凭据文件里没有 auth 字段"),
    };
    // 客户端登出后可能留下空的 auth；这种不能覆盖掉账号库里有效的令牌
    let has_token = |key: &str| {
        auth.get(key)
            .map(|v| {
                v.is_object()
                    || v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false)
            })
            .unwrap_or(false)
    };
    if !has_token("accessToken") || !has_token("refreshToken") {
        return Ok(None);
    }

    fs::create_dir_all(dir)
        .with_context(|| format!("创建账号库目录失败：{}", dir.display()))?;
    let target = dir.join(format!("{uid}.json"));
    clear_deleted(dir, &uid);

    // 完整保留客户端登录文档，不再只挑 5 个 auth 字段：
    // - 原生账号的昵称/手机号字段；Tokens/Scope/SessionState 等后续客户端可能依赖的字段；
    // - accounts / allAccounts 快照；
    // - 刷新令牌后客户端写入的 lastRefreshTime 等元数据。
    // 账号存档本来就是同一份凭据的本机副本（原样保留明文字段或 $wbEncrypted 信封），
    // 读取时仍由 read_token 统一处理，不在这里解密。
    let out = doc;

    if let Ok(old) = fs::read_to_string(&target) {
        if serde_json::from_str::<Value>(&old).map(|v| v == out).unwrap_or(false) {
            return Ok(None);
        }
    }

    let body = serde_json::to_string_pretty(&out)?;
    let tmp = target.with_extension("json.tmp");
    fs::write(&tmp, body).with_context(|| format!("写入临时存档失败：{}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        // 并发写入时另一个调用可能已经写好，不算失败
        if target.exists() {
            return Ok(None);
        }
        return Err(e).with_context(|| format!("写入账号存档失败：{}", target.display()));
    }
    Ok(Some(uid))
}

/// 写入一份完整的账号登录快照（用于 OAuth 无感登录 / 凭据刷新等直接拿到 auth 文档的场景）。
/// 会用 uid 作为规范文件名，并清掉「已删除」标记。
pub fn save_snapshot(dir: &Path, uid: &str, doc: &Value) -> Result<()> {
    let uid = uid.trim();
    if uid.is_empty() {
        bail!("账号 uid 为空，无法写入存档");
    }
    let got = doc
        .get("account")
        .and_then(|a| a.get("uid"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if got != uid {
        bail!("凭据文档 account.uid（{got}）与目标 uid（{uid}）不一致");
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("创建账号库目录失败：{}", dir.display()))?;
    clear_deleted(dir, uid);
    let target = dir.join(format!("{uid}.json"));
    let body = serde_json::to_vec_pretty(doc)?;
    crate::fs_atomic::write_atomic(&target, &body)
        .with_context(|| format!("写入账号存档失败：{}", target.display()))?;
    Ok(())
}

/// 把旧版 DSH 账号库（`~/.dsh/workbuddy-accounts`）里**不存在于** hub 账号库的存档
/// 拷过来。hub 自己的存档不覆盖 —— 它的令牌更新。
///
/// 一次性兼容：目录不存在时返回 0，调用方可以无条件调用。
/// 被用户删除过的账号。重新登录会清除标记，之后旧账号库可以再次导入。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeletedAccounts {
    #[serde(default)]
    pub uids: Vec<String>,
}

fn deleted_path(dir: &Path) -> PathBuf {
    dir.parent().unwrap_or(dir).join("deleted.json")
}

pub fn deleted_uids(dir: &Path) -> Vec<String> {
    fs::read_to_string(deleted_path(dir))
        .ok()
        .and_then(|t| serde_json::from_str::<DeletedAccounts>(&t).ok())
        .map(|d| d.uids)
        .unwrap_or_default()
}

fn save_deleted(dir: &Path, list: &DeletedAccounts) -> Result<()> {
    let path = deleted_path(dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(list)?)?;
    Ok(())
}

/// 删除账号存档，并记下墓碑，避免旧账号库的导入把它带回来。
pub fn delete_account(dir: &Path, uid: &str) -> Result<bool> {
    let target = dir.join(format!("{uid}.json"));
    let removed = if target.is_file() {
        fs::remove_file(&target)?;
        true
    } else {
        false
    };

    let mut list = DeletedAccounts {
        uids: deleted_uids(dir),
    };
    if !list.uids.iter().any(|u| u == uid) {
        list.uids.push(uid.to_string());
        save_deleted(dir, &list)?;
    }
    Ok(removed)
}

fn clear_deleted(dir: &Path, uid: &str) {
    let mut list = DeletedAccounts {
        uids: deleted_uids(dir),
    };
    if list.uids.iter().any(|u| u == uid) {
        list.uids.retain(|u| u != uid);
        let _ = save_deleted(dir, &list);
    }
}

pub fn import_from_dsh(dsh_dir: &Path, dir: &Path) -> Result<usize> {
    if !dsh_dir.is_dir() {
        return Ok(0);
    }
    let mut imported = 0usize;
    let deleted = deleted_uids(dir);
    for entry in fs::read_dir(dsh_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_canonical(name) || !path.is_file() {
            continue;
        }
        let target = dir.join(name);
        if target.exists() {
            continue;
        }
        let stem = name.strip_suffix(".json").unwrap_or(name);
        if deleted.iter().any(|u| u == stem) {
            continue;
        }
        fs::create_dir_all(dir)
            .with_context(|| format!("创建账号库目录失败：{}", dir.display()))?;
        fs::copy(&path, &target)
            .with_context(|| format!("导入存档失败：{}", path.display()))?;
        imported += 1;
    }
    Ok(imported)
}

fn read_token(value: &Value, key: &AtRestKey) -> Result<String> {
    if let Some(s) = value.as_str() {
        return Ok(s.to_string());
    }
    if is_encrypted(value) {
        let envelope = value
            .get("envelope")
            .and_then(|v| v.as_str())
            .context("加密字段缺少 envelope")?;
        return decrypt_field(envelope, key);
    }
    bail!("字段既不是字符串也不是可识别的加密信封")
}

/// 文件名是否是规范条目：`<uuid>.json`
fn is_canonical(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    if stem.len() != 36 {
        return false;
    }
    let groups: Vec<&str> = stem.split('-').collect();
    if groups.len() != 5 {
        return false;
    }
    let lens = [8, 4, 4, 4, 12];
    groups
        .iter()
        .zip(lens.iter())
        .all(|(g, &l)| g.len() == l && g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// 读取整个账号库，按 uid 去重。
pub fn load(dir: &Path) -> Result<Vec<Account>> {
    // 新机器上还没跑过导入，目录本来就不存在：这是「空库」不是错误
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut by_uid: std::collections::BTreeMap<String, Account> = Default::default();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = match path.file_name().and_then(|s| s.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        if !is_canonical(&name) {
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let doc: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(uid) = doc
            .get("account")
            .and_then(|a| a.get("uid"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let uid = uid.to_string();

        let auth = doc.get("auth").cloned().unwrap_or(Value::Null);
        let expires_at = normalize_ts(auth.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(0));
        let refresh_expires_at = normalize_ts(
            auth.get("refreshExpiresAt")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
        );
        let domain = auth
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let account = Account {
            uid: uid.clone(),
            file: name,
            path,
            domain,
            expires_at,
            refresh_expires_at,
            doc,
        };

        // 规范文件名优先；已存在时不覆盖
        match by_uid.get(&uid) {
            Some(existing) if existing.file == format!("{uid}.json") => {}
            _ => {
                by_uid.insert(uid, account);
            }
        }
    }

    Ok(by_uid.into_values().collect())
}

/// 供测试与诊断：列出被跳过的非规范文件。
pub fn skipped_files(dir: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_canonical(&name) {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn accepts_uuid_json() {
        assert!(is_canonical("697af213-6a63-4edb-ad9c-1ff588ee434d.json"));
    }

    #[test]
    fn missing_dir_loads_empty() {
        let dir = std::env::temp_dir().join("hub-missing-account-dir-for-test");
        let _ = fs::remove_dir_all(&dir);
        assert!(load(&dir).unwrap().is_empty());
    }

    #[test]
    fn saves_current_account_and_updates_changed_tokens() {
        let root = std::env::temp_dir().join(format!("hub-import-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let auth = root.join("workbuddy-desktop.info");
        fs::write(
            &auth,
            serde_json::json!({
                "account": { "uid": "abc-123" },
                "auth": {
                    "accessToken": { "$wbEncrypted": 1, "envelope": "e1" },
                    "refreshToken": "rt",
                    "expiresAt": 123,
                    "refreshExpiresAt": 456,
                    "domain": "www.workbuddy.cn"
                }
            })
            .to_string(),
        )
        .unwrap();

        let dir = root.join("accounts");
        assert_eq!(save_current(&auth, &dir).unwrap().as_deref(), Some("abc-123"));

        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("abc-123.json")).unwrap()).unwrap();
        assert_eq!(saved["account"]["uid"], "abc-123");
        assert_eq!(saved["auth"]["refreshToken"], "rt");
        assert_eq!(saved["auth"]["domain"], "www.workbuddy.cn");
        assert!(saved["auth"]["accessToken"].get("envelope").is_some());

        // 第二次不覆盖
        assert!(save_current(&auth, &dir).unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keeps_full_client_snapshot_fields_and_clears_deleted_marker() {
        let root = std::env::temp_dir().join(format!("hub-full-snapshot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let auth = root.join("workbuddy-desktop.info");
        fs::write(
            &auth,
            serde_json::json!({
                "account": { "uid": "abc-123", "nickname": "n", "displayName": "n" },
                "auth": { "accessToken": "a", "refreshToken": "r", "scope": "openid offline_access", "lastRefreshTime": 99 },
                "allAccounts": [{ "uid": "abc-123", "nickname": "n" }],
                "schemaVersion": 7
            })
            .to_string(),
        )
        .unwrap();
        let dir = root.join("accounts");
        assert_eq!(save_current(&auth, &dir).unwrap().as_deref(), Some("abc-123"));
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("abc-123.json")).unwrap()).unwrap();
        assert_eq!(saved["account"]["displayName"], "n");
        assert_eq!(saved["auth"]["scope"], "openid offline_access");
        assert_eq!(saved["auth"]["lastRefreshTime"], 99);
        assert_eq!(saved["allAccounts"][0]["uid"], "abc-123");
        assert_eq!(saved["schemaVersion"], 7);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn imports_missing_dsh_archives_only() {
        let root = std::env::temp_dir().join(format!("hub-dsh-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dsh = root.join("dsh");
        let hub = root.join("accounts");
        fs::create_dir_all(&dsh).unwrap();

        let a = dsh.join("11111111-1111-1111-1111-111111111111.json");
        fs::write(&a, r#"{"account":{"uid":"11111111-1111-1111-1111-111111111111"}}"#).unwrap();
        fs::write(
            dsh.join("22222222-2222-2222-2222-222222222222.json.bak"),
            "noise",
        )
        .unwrap();

        assert_eq!(import_from_dsh(&dsh, &hub).unwrap(), 1);
        assert!(hub.join("11111111-1111-1111-1111-111111111111.json").exists());
        assert!(!hub.join("22222222-2222-2222-2222-222222222222.json.bak").exists());

        // hub 里已有的不覆盖
        let mine = hub.join("11111111-1111-1111-1111-111111111111.json");
        fs::write(&mine, "hub-own").unwrap();
        assert_eq!(import_from_dsh(&dsh, &hub).unwrap(), 0);
        assert_eq!(fs::read_to_string(&mine).unwrap(), "hub-own");

        // 目录不存在时静默返回 0
        assert_eq!(import_from_dsh(&root.join("nope"), &hub).unwrap(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_copies() {
        assert!(!is_canonical("697af213-6a63-4edb-ad9c-1ff588ee434d.json.bak"));
        assert!(!is_canonical("baseline-A-697af213.json"));
        assert!(!is_canonical("697af213-6a63-4edb-ad9c-1ff588ee434d.json.imported-1792468402525"));
    }
}
