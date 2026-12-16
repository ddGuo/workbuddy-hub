//! 令牌来源与新鲜度回归测试（独立进程，环境变量互不干扰）。
//!
//! 复现真实故障：客户端刷新/重登后存档里的令牌是最新的，但 hub 的令牌副本
//! 还是旧的；旧实现无条件直接用副本，导致签到/积分 401「登录态已失效」。

use hub_core::account_store::Account;
use hub_core::auth_crypto::{encrypt_field, AtRestKey};
use hub_core::vault::{self, VaultToken};

use std::sync::{Mutex, MutexGuard, OnceLock};

/// 同一集成测试二进制里的用例共享进程环境变量，必须串行执行。
static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct TempHub {
    dir: std::path::PathBuf,
    _guard: MutexGuard<'static, ()>,
}
impl TempHub {
    fn new(tag: &str) -> Self {
        let guard = ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("wb-hub-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // SAFETY: 持有 ENV_LOCK 串行化，无其他用例同时读写该环境变量。
        unsafe { std::env::set_var("WORKBUDDY_HUB_DIR", &root) };
        Self { dir: root, _guard: guard }
    }
}
impl Drop for TempHub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn account_with_archive(key: &AtRestKey, uid: &str, access: &str, refresh: &str, exp: i64, rexp: i64) -> Account {
    let a = encrypt_field(access, key, None).unwrap();
    let r = encrypt_field(refresh, key, None).unwrap();
    Account {
        uid: uid.into(),
        file: format!("{uid}.json"),
        path: std::path::PathBuf::from(format!("{uid}.json")),
        domain: "www.workbuddy.cn".into(),
        expires_at: exp,
        refresh_expires_at: rexp,
        doc: serde_json::json!({
            "account": { "uid": uid },
            "auth": {
                "accessToken": { "$wbEncrypted": 1, "envelope": a },
                "refreshToken": { "$wbEncrypted": 1, "envelope": r },
                "expiresAt": exp * 1000,
                "refreshExpiresAt": rexp * 1000,
                "domain": "www.workbuddy.cn"
            }
        }),
    }
}

#[test]
fn fresh_archive_tokens_win_over_stale_vault_and_refresh_the_vault() {
    let _hub = TempHub::new("fresh");
    let now = hub_core::now_secs();
    let key = AtRestKey::from_secret("test-at-rest-secret");
    let uid = "223d342c-f055-4f89-893b-f44b58889fbb";

    // 80 小时前种下的旧副本：access 已过期，refresh 还有效。
    vault::put(VaultToken {
        uid: uid.into(),
        domain: "www.workbuddy.cn".into(),
        expires_at: now - 12 * 86400,
        refresh_expires_at: now + 17 * 86400,
        access_token: "OLD-ACCESS".into(),
        refresh_token: "OLD-REFRESH".into(),
        saved_at: now - 80 * 3600,
    })
    .unwrap();

    // 客户端重新登录：存档是 28 天后才过期的新令牌。
    let account = account_with_archive(&key, uid, "NEW-ACCESS", "NEW-REFRESH", now + 28 * 86400, now + 30 * 86400);

    // 1) 有密钥时永远用存档，而不是旧副本。
    let (a, r) = account.tokens(Some(&key)).unwrap();
    assert_eq!((a.as_str(), r.as_str()), ("NEW-ACCESS", "NEW-REFRESH"));

    // 2) 副本已被顺手刷新为新令牌，不再是旧值。
    let v = vault::get(uid).unwrap();
    assert_eq!(v.access_token, "NEW-ACCESS");
    assert_eq!(v.refresh_token, "NEW-REFRESH");
    assert_eq!(v.expires_at, now + 28 * 86400);

    // 3) 之后即使拿不到密钥（5.12+），也能用刷新后的副本继续签到/积分。
    let (a, r) = account.tokens(None).unwrap();
    assert_eq!((a.as_str(), r.as_str()), ("NEW-ACCESS", "NEW-REFRESH"));
}

#[test]
fn stale_vault_with_expired_refresh_is_not_used_keyless() {
    let _hub = TempHub::new("expired-vault");
    let now = hub_core::now_secs();
    let uid = "2b3863e8-d5a8-4182-a89c-20685d1ddfe3";
    vault::put(VaultToken {
        uid: uid.into(),
        domain: "www.workbuddy.cn".into(),
        expires_at: now - 100,
        refresh_expires_at: now - 10,
        access_token: "OLD".into(),
        refresh_token: "OLD-R".into(),
        saved_at: now - 9999,
    })
    .unwrap();
    let account = Account {
        uid: uid.into(),
        file: format!("{uid}.json"),
        path: "x".into(),
        domain: "www.workbuddy.cn".into(),
        expires_at: now + 1000,
        refresh_expires_at: now + 2000,
        doc: serde_json::json!({ "auth": { "accessToken": { "$wbEncrypted": 1, "envelope": "opaque" } } }),
    };
    let err = account.tokens(None).unwrap_err().to_string();
    assert!(err.contains("已过期"), "{err}");
    assert_eq!(vault::count(), 0, "刷新令牌已过期的副本不计入可用数量");
}

#[test]
fn newer_token_in_vault_is_not_downgraded_by_older_archive() {
    let _hub = TempHub::new("no-downgrade");
    let now = hub_core::now_secs();
    let key = AtRestKey::from_secret("another-secret");
    let uid = "e953a88e-c038-4891-a8be-da8e8ba0df54";
    // 副本先保存了刷新过的新令牌
    vault::put(VaultToken {
        uid: uid.into(),
        domain: "www.workbuddy.cn".into(),
        expires_at: now + 40 * 86400,
        refresh_expires_at: now + 42 * 86400,
        access_token: "VAULT-NEWER".into(),
        refresh_token: "VAULT-NEWER-R".into(),
        saved_at: now,
    })
    .unwrap();
    // 一个较旧的存档来同步副本：不应覆盖更新的副本
    let older = account_with_archive(&key, uid, "ARCHIVE-OLDER", "ARCHIVE-OLDER-R", now + 20 * 86400, now + 22 * 86400);
    let (a, _) = older.tokens(Some(&key)).unwrap();
    assert_eq!(a, "ARCHIVE-OLDER", "有密钥时以存档为准返回给本次调用");
    let v = vault::get(uid).unwrap();
    assert_eq!(v.access_token, "VAULT-NEWER", "较旧存档不能把较新的副本降级");
}
