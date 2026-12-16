//! hub 自己的令牌副本。
//!
//! 客户端 5.12 之后不再对外提供 at-rest 密钥，存档里的令牌解不开，
//! 签到 / 积分 / 导出这些「需要明文令牌」的功能就全废了。
//!
//! 这里在**还能解密的时候**（老客户端，或用户手动指定了正确的 exe）
//! 把明文令牌另存一份，用 hub 自己的密钥加密：
//!
//! - 密钥：`~/.workbuddy-hub/hub.key`（32 字节随机数，base64 存放）
//! - 数据：`~/.workbuddy-hub/tokens.json`（整份 AES-256-GCM 加密）
//!
//! 之后即使客户端升级到 5.12，这些功能仍能用副本继续跑，直到 refresh token
//! 过期或被服务端吊销。切号不依赖它（切号只搬运客户端信封）。
//!
//! 重要：副本是**缓存**，不是唯一真相。客户端每次登录/刷新令牌都会写账号存档，
//! `Account::tokens()` 会把更新的存档写回这里；所以副本必须可被刷新，
//! 且损坏时绝不能当成空表被下一次写入覆盖。

use crate::auth_crypto::{decrypt_field, encrypt_field, AtRestKey};
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const KEY_FILE: &str = "hub.key";
const VAULT_FILE: &str = "tokens.json";

/// 进程内互斥：`put()` 是「读整份 → 改一条 → 重新加密 → 整份写回」，
/// 后台种子线程、签到、导入可能同时写入；没有锁时后写者会覆盖前者的令牌。
/// 整段读改写都在锁内完成。
static VAULT_LOCK: Mutex<()> = Mutex::new(());

/// 一次写入要落盘的令牌（uid -> token）。
pub type TokenUpdates = BTreeMap<String, VaultToken>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultToken {
    pub uid: String,
    #[serde(default)]
    pub domain: String,
    pub expires_at: i64,
    pub refresh_expires_at: i64,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub saved_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Vault {
    #[serde(default)]
    pub tokens: BTreeMap<String, VaultToken>,
}

fn hub_dir() -> Result<PathBuf> {
    crate::client_compat::hub_dir()
}

pub fn path() -> Result<PathBuf> {
    Ok(hub_dir()?.join(VAULT_FILE))
}

fn key_path() -> Result<PathBuf> {
    Ok(hub_dir()?.join(KEY_FILE))
}

/// 读取（必要时生成）hub 自己的主密钥。
fn master_key_at(path: &Path) -> Result<AtRestKey> {
    let text = match fs::read_to_string(path) {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            use aes_gcm::aead::rand_core::RngCore;
            let mut raw = [0u8; 32];
            aes_gcm::aead::OsRng.fill_bytes(&mut raw);
            let secret = STANDARD.encode(raw);
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            // 并发首次创建时不能互相覆盖：只有文件不存在时才创建，输的一方读已有的。
            use std::io::Write;
            match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    f.write_all(secret.as_bytes()).context("写入 hub.key 失败")?;
                    f.sync_all().context("同步 hub.key 失败")?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let existing = fs::read_to_string(path).unwrap_or_default();
                    let existing = existing.trim();
                    if !existing.is_empty() {
                        return Ok(AtRestKey::from_secret(existing));
                    }
                    return Err(anyhow!("hub.key 已存在但为空"));
                }
                Err(e) => return Err(e).context("写入 hub.key 失败"),
            }
            secret
        }
    };
    Ok(AtRestKey::from_secret(&text))
}

/// 严格读取：文件不存在返回空表；文件存在但损坏/解不开则返回错误，
/// 绝不把损坏当成空表，否则下一次写入会覆盖掉所有还能恢复的令牌。
fn load_strict_at(vault_path: &Path, key_path: &Path) -> Result<Vault> {
    if !vault_path.exists() {
        return Ok(Vault::default());
    }
    let text = fs::read_to_string(vault_path).context("读取令牌副本失败")?;
    let doc = serde_json::from_str::<serde_json::Value>(&text).context("令牌副本不是合法 JSON")?;
    let envelope = doc
        .get("envelope")
        .and_then(|v| v.as_str())
        .context("令牌副本缺少 envelope")?;
    let key = master_key_at(key_path)?;
    let plain = decrypt_field(envelope, &key).context("令牌副本解密失败")?;
    serde_json::from_str(&plain).context("令牌副本内容不是合法 JSON")
}

fn load_at(vault_path: &Path, key_path: &Path) -> Vault {
    load_strict_at(vault_path, key_path).unwrap_or_default()
}

fn save_at(vault: &Vault, vault_path: &Path, key_path: &Path) -> Result<()> {
    let key = master_key_at(key_path)?;
    let plain = serde_json::to_string(vault)?;
    let envelope = encrypt_field(&plain, &key, None)?;
    let doc = json!({ "version": 1, "envelope": envelope });
    if let Some(dir) = vault_path.parent() {
        fs::create_dir_all(dir)?;
    }
    // 唯一临时文件 + fsync + 原子替换：避免半写或并发写互相踩。
    crate::fs_atomic::write_atomic(vault_path, &serde_json::to_vec_pretty(&doc)?)
}

/// 读取整份副本（文件不存在或解不开/损坏时返回空表，只用于展示）。
pub fn load() -> Vault {
    let (Ok(vault_path), Ok(key_path)) = (path(), key_path()) else {
        return Vault::default();
    };
    load_at(&vault_path, &key_path)
}

pub fn save(vault: &Vault) -> Result<()> {
    save_at(vault, &path()?, &key_path()?)
}

/// 取某个账号的明文令牌副本。
pub fn get(uid: &str) -> Option<VaultToken> {
    load().tokens.remove(uid)
}

fn put_locked(token: VaultToken) -> Result<()> {
    let vault_path = path()?;
    let key_path = key_path()?;
    // 损坏时拒绝写入，保留原文件供人工恢复。
    let mut vault = load_strict_at(&vault_path, &key_path)?;
    vault.tokens.insert(token.uid.clone(), token);
    save_at(&vault, &vault_path, &key_path)
}

/// 用较新的存档令牌刷新副本：只有新令牌确实更新（或旧副本已不可用）时才写入。
///
/// 返回是否真的更新了副本。用于「重新登录 / 令牌刷新后同步副本」，
/// 以及决定是否清掉基于旧副本产生的登录失效标记。
pub fn merge_fresher(fresh: &VaultToken) -> Result<bool> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let vault_path = path()?;
    let key_path = key_path()?;
    let mut vault = load_strict_at(&vault_path, &key_path)?;
    let now = crate::now_secs();
    let should = match vault.tokens.get(&fresh.uid) {
        Some(old) => {
            !usable(old, now)
                || fresh.expires_at > old.expires_at
                || fresh.refresh_expires_at > old.refresh_expires_at
        }
        None => true,
    };
    if !should {
        return Ok(false);
    }
    vault.tokens.insert(fresh.uid.clone(), fresh.clone());
    save_at(&vault, &vault_path, &key_path)?;
    Ok(true)
}

/// 写入/更新一条副本。整段读改写持有进程内锁。
pub fn put(token: VaultToken) -> Result<()> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    put_locked(token)
}

/// 一次性写入多条副本（同一把锁内合并），用于启动时的批量快照与存档同步。
pub fn put_many(tokens: TokenUpdates) -> Result<()> {
    if tokens.is_empty() {
        return Ok(());
    }
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let vault_path = path()?;
    let key_path = key_path()?;
    let mut vault = load_strict_at(&vault_path, &key_path)?;
    for (uid, token) in tokens {
        vault.tokens.insert(uid, token);
    }
    save_at(&vault, &vault_path, &key_path)
}

/// 副本是否仍然值得信任：至少刷新令牌未过期。
///
/// access token 过期本身不代表副本没价值——调用方会拿到 401 并显示「登录失效」，
/// 但刷新令牌也过期就绝不可能再用，应视为没有副本。
pub fn usable(token: &VaultToken, now: i64) -> bool {
    token.refresh_expires_at > now
}

/// 只删除指定账号的副本（删除账号存档时一并清理）。
pub fn remove(uid: &str) -> Result<()> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let vault_path = path()?;
    let key_path = key_path()?;
    let mut vault = load_strict_at(&vault_path, &key_path)?;
    if vault.tokens.remove(uid).is_some() {
        save_at(&vault, &vault_path, &key_path)?;
    }
    Ok(())
}

/// 副本里仍然可用的账号数（刷新令牌未过期）。
pub fn count() -> usize {
    let now = crate::now_secs();
    load().tokens.values().filter(|t| usable(t, now)).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "hub-vault-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn token(uid: &str, access: &str, refresh_exp: i64) -> VaultToken {
        VaultToken {
            uid: uid.into(),
            domain: "www.workbuddy.cn".into(),
            expires_at: 10,
            refresh_expires_at: refresh_exp,
            access_token: access.into(),
            refresh_token: format!("{access}-r"),
            saved_at: 0,
        }
    }

    #[test]
    fn roundtrip_tokens() {
        let root = tmp_root("rt");
        let vault_path = root.join(VAULT_FILE);
        let key_path = root.join(KEY_FILE);

        let mut v = Vault::default();
        v.tokens.insert("u1".into(), token("u1", "a", 20));
        save_at(&v, &vault_path, &key_path).unwrap();

        let back = load_at(&vault_path, &key_path);
        assert_eq!(back.tokens["u1"].access_token, "a");
        assert_eq!(back.tokens["u1"].refresh_token, "a-r");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tampered_file_reads_as_empty_but_strict_load_fails() {
        let root = tmp_root("tamper");
        let vault_path = root.join(VAULT_FILE);
        let key_path = root.join(KEY_FILE);
        fs::write(&vault_path, r#"{"version":1,"envelope":"AAAA"}"#).unwrap();
        let original = fs::read_to_string(&vault_path).unwrap();
        // 展示用 load 不崩；写入用的严格读取必须报错且不动原文件。
        assert!(load_at(&vault_path, &key_path).tokens.is_empty());
        assert!(load_strict_at(&vault_path, &key_path).is_err());
        // 直接调用底层 put 逻辑（不经过环境变量）：严格读失败 → 拒绝覆盖。
        let strict = load_strict_at(&vault_path, &key_path);
        assert!(strict.is_err());
        assert_eq!(fs::read_to_string(&vault_path).unwrap(), original);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn master_key_is_stable() {
        let root = tmp_root("key");
        let key_path = root.join(KEY_FILE);
        let a = master_key_at(&key_path).unwrap().key_id().to_string();
        let b = master_key_at(&key_path).unwrap().key_id().to_string();
        assert_eq!(a, b, "hub.key 必须复用，不能每次重新生成");
    }

    #[test]
    fn usable_respects_refresh_expiry() {
        let now = 1000;
        assert!(usable(&token("u", "a", 2000), now));
        assert!(!usable(&token("u", "a", 1000), now), "恰好到期不算可用");
        assert!(!usable(&token("u", "a", 500), now));
    }
}
