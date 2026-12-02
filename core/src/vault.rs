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

use crate::auth_crypto::{decrypt_field, encrypt_field, AtRestKey};
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const KEY_FILE: &str = "hub.key";
const VAULT_FILE: &str = "tokens.json";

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
            fs::write(path, &secret).context("写入 hub.key 失败")?;
            secret
        }
    };
    Ok(AtRestKey::from_secret(&text))
}

fn load_at(vault_path: &Path, key_path: &Path) -> Vault {
    let Ok(text) = fs::read_to_string(vault_path) else {
        return Vault::default();
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vault::default();
    };
    let Some(envelope) = doc.get("envelope").and_then(|v| v.as_str()) else {
        return Vault::default();
    };
    let Ok(key) = master_key_at(key_path) else {
        return Vault::default();
    };
    let Ok(plain) = decrypt_field(envelope, &key) else {
        return Vault::default();
    };
    serde_json::from_str(&plain).unwrap_or_default()
}

fn save_at(vault: &Vault, vault_path: &Path, key_path: &Path) -> Result<()> {
    let key = master_key_at(key_path)?;
    let plain = serde_json::to_string(vault)?;
    let envelope = encrypt_field(&plain, &key, None)?;
    let doc = json!({ "version": 1, "envelope": envelope });
    if let Some(dir) = vault_path.parent() {
        fs::create_dir_all(dir)?;
    }
    // 先写临时文件再改名：避免半写状态把整份令牌副本弄坏
    let tmp = vault_path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&doc)?)?;
    fs::rename(&tmp, vault_path).context("写入 tokens.json 失败")?;
    Ok(())
}

/// 读取整份副本（文件不存在或解不开时返回空表）。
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

/// 写入/更新一条副本。
pub fn put(token: VaultToken) -> Result<()> {
    let mut vault = load();
    vault.tokens.insert(token.uid.clone(), token);
    save(&vault)
}

/// 副本里有多少个账号。
pub fn count() -> usize {
    load().tokens.len()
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

    #[test]
    fn roundtrip_tokens() {
        let root = tmp_root("rt");
        let vault_path = root.join(VAULT_FILE);
        let key_path = root.join(KEY_FILE);

        let mut v = Vault::default();
        v.tokens.insert(
            "u1".into(),
            VaultToken {
                uid: "u1".into(),
                domain: "www.workbuddy.cn".into(),
                expires_at: 10,
                refresh_expires_at: 20,
                access_token: "a".into(),
                refresh_token: "r".into(),
                saved_at: 0,
            },
        );
        save_at(&v, &vault_path, &key_path).unwrap();

        let back = load_at(&vault_path, &key_path);
        assert_eq!(back.tokens["u1"].access_token, "a");
        assert_eq!(back.tokens["u1"].refresh_token, "r");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tampered_file_reads_as_empty() {
        let root = tmp_root("tamper");
        let vault_path = root.join(VAULT_FILE);
        let key_path = root.join(KEY_FILE);
        fs::write(&vault_path, r#"{"version":1,"envelope":"AAAA"}"#).unwrap();
        assert!(load_at(&vault_path, &key_path).tokens.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn master_key_is_stable() {
        let root = tmp_root("key");
        let key_path = root.join(KEY_FILE);
        let a = master_key_at(&key_path).unwrap().key_id().to_string();
        let b = master_key_at(&key_path).unwrap().key_id().to_string();
        assert_eq!(a, b, "hub.key 必须复用，不能每次重新生成");
        let _ = fs::remove_dir_all(&root);
    }
}
