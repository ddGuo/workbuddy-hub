//! 切号引擎：备份 → 写凭据 → 重启 → 验证 / 回滚。
//!
//! 这里的每一步都真的会动客户端，所以默认只做「计划」（[`plan`]）和
//! 「演练」（[`apply`] 且 `dry_run = true`）。真正执行必须显式开启，
//! 因为退出客户端会中断正在跑的任务 —— 包括你正在和它对话的那个会话。

use crate::account_store::Account;
use crate::auth_crypto::{encrypt_field, AtRestKey};
use crate::task_index::TaskRow;
use crate::{format_ts, now_secs};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// 切号前的现状分析。全部只读。
#[derive(Debug, Serialize)]
pub struct SwitchPlan {
    pub target_uid: String,
    pub target_short: String,
    pub current_uid: String,
    pub current_short: String,
    pub client_running: bool,
    /// 客户端里状态为 working 的任务数（>0 时切号会打断它们）
    pub working_tasks: Vec<(String, String)>,
    /// 目标账号在本地有多少任务
    pub target_task_count: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ApplyReport {
    pub dry_run: bool,
    pub backup_path: Option<String>,
    pub written_fields: Vec<String>,
    pub steps: Vec<String>,
    pub rollback_performed: bool,
}

/// 生成切号计划，不做任何写入。
pub fn plan(
    target: &Account,
    current_uid: &str,
    tasks: &[TaskRow],
) -> SwitchPlan {
    let working: Vec<(String, String)> = tasks
        .iter()
        .filter(|t| t.status == "working")
        .map(|t| (t.short_uid.clone(), t.title.clone()))
        .collect();

    let target_task_count = tasks.iter().filter(|t| t.uid == target.uid).count();
    let client_running = is_client_running();

    let mut warnings = Vec::new();
    if !working.is_empty() {
        warnings.push(format!(
            "客户端有 {} 个任务处于 running 状态，切号需要重启客户端，会中断它们",
            working.len()
        ));
    }
    if target_task_count == 0 {
        warnings.push("目标账号在本地没有任务记录，切过去会看到空列表".into());
    }
    if target.uid == current_uid {
        warnings.push("目标账号就是当前账号，无需切换".into());
    }

    SwitchPlan {
        target_uid: target.uid.clone(),
        target_short: target.summary().short_uid,
        current_uid: current_uid.to_string(),
        current_short: current_uid.chars().take(8).collect(),
        client_running,
        working_tasks: working,
        target_task_count,
        warnings,
    }
}

/// 执行（或演练）切号。
///
/// `dry_run = true` 时只走完备份之后的构造过程，把「将会写入什么」报出来，
/// 不碰客户端进程、不改 auth 文件。
pub fn apply(
    target: &Account,
    key: Option<&AtRestKey>,
    auth_path: &Path,
    backup_dir: &Path,
    dry_run: bool,
) -> Result<ApplyReport> {
    let mut steps = Vec::new();
    let mut report = ApplyReport {
        dry_run,
        backup_path: None,
        written_fields: Vec::new(),
        steps: vec![],
        rollback_performed: false,
    };

    // 1. 读当前凭据文件
    let text = fs::read_to_string(auth_path)
        .with_context(|| format!("读取凭据文件失败：{}", auth_path.display()))?;
    let current: Value = serde_json::from_str(&text).context("凭据文件不是合法 JSON")?;
    steps.push("读取当前凭据文件".into());

    // 兼容性检查：目标存档的信封是不是「当前这台客户端」这套密钥封的。
    // 换机器，或客户端轮换过密钥时，写进去客户端也解不开，只会被踢回登录页。
    // 当前凭据文件里的信封 keyId 就是客户端此刻在用的密钥标识。
    if let (Some(cur), Some(target_key)) = (
        crate::auth_crypto::field_key_id(&current["auth"]["accessToken"]),
        target.key_id(),
    ) {
        if cur != target_key {
            bail!(
                "账号 {} 的令牌是用另一套密钥封装的（换过机器，或客户端轮换过密钥），                 客户端解不开；请先在客户端重新登录一次该账号再切换",
                &target.uid[..target.uid.len().min(8)]
            );
        }
    }

    // 2~3. 拿到要写入的令牌字段
    //
    // 有密钥：解开存档里的令牌，再用本机密钥重新封装（跨机器存档也能用）。
    // 没密钥（客户端 5.12 不再提供）：**原样搬运客户端自己的信封**——
    // 存档就是这台机器上的客户端写的，它启动后自己能解开，hub 不需要知道明文。
    let (access_v, refresh_v) = match key {
        Some(k) => {
            let access = target.access_token(k)?;
            let refresh = target.refresh_token(k)?;
            steps.push("解密目标账号令牌".into());
            let a = encrypt_field(&access, k, None)?;
            let r = encrypt_field(&refresh, k, None)?;
            steps.push("用 at-rest 密钥重新封装令牌".into());
            (
                json!({ "$wbEncrypted": 1, "envelope": a }),
                json!({ "$wbEncrypted": 1, "envelope": r }),
            )
        }
        None => {
            let a = target.auth_value("accessToken")?.clone();
            let r = target.auth_value("refreshToken")?.clone();
            // 没加密的存档必须靠密钥重新封装；拿不到密钥就只能报错，
            // 免得把明文写进客户端凭据文件（客户端可能不认）。
            if !crate::auth_crypto::is_encrypted(&a)
                || !crate::auth_crypto::is_encrypted(&r)
            {
                bail!(
                    "存档 {} 里的令牌是明文，需要客户端密钥才能写入；请先在客户端登录一次该账号",
                    &target.uid[..target.uid.len().min(8)]
                );
            }
            steps.push("直接搬运客户端令牌信封（无需本机密钥）".into());
            (a, r)
        }
    };

    // 4. 组装新文档：替换 auth、account 与会话快照，保留其余结构
    // WorkBuddy 5.13.2 的 agent harness 会用 account.displayName 做 schema 校验
    // （string | null）。旧实现切号后只删掉旧账号的 nickname / phoneNumber，
    // 目标账号又只剩 uid，导致 displayName 变成 undefined：账号看着没失效，
    // 但发消息时预热/建会话直接报 SchemaError（界面显示 10000 / 任务被中断）。
    let display_name = display_name_for(target);
    let next = build_next(&current, target, &access_v, &refresh_v, &display_name)?;
    report.written_fields = vec![
        "auth.accessToken".into(),
        "auth.refreshToken".into(),
        "auth.expiresAt".into(),
        "auth.refreshExpiresAt".into(),
        "auth.lastRefreshTime".into(),
        "auth.domain".into(),
        "account.uid".into(),
        "account.displayName".into(),
        "accounts / allAccounts".into(),
    ];
    steps.push("组装新凭据文档".into());
    steps.push("替换 account.uid 并清除上一账号的身份字段".into());
    steps.push("同步 accounts / allAccounts 到目标账号".into());

    if dry_run {
        steps.push("演练模式：不写文件、不动进程".into());
        report.steps = steps;
        return Ok(report);
    }

    // 5. 备份
    fs::create_dir_all(backup_dir)
        .with_context(|| format!("创建备份目录失败：{}", backup_dir.display()))?;
    let stamp = format_ts(now_secs()).replace(['-', ' ', ':'], "");
    let backup = backup_dir.join(format!("workbuddy-desktop.{stamp}.info"));
    fs::copy(auth_path, &backup).context("备份凭据文件失败")?;
    cleanup_old_backups(backup_dir, 10);
    report.backup_path = Some(backup.display().to_string());
    steps.push(format!("备份到 {}", backup.display()));

    // 6. 原子写入
    let serialized = serde_json::to_string_pretty(&next)?;
    if let Err(e) = atomic_write(auth_path, serialized.as_bytes()) {
        // 写入失败时原文件未被替换，直接返回
        report.steps = steps;
        report.rollback_performed = true;
        return Err(e.context("写入凭据失败，原文件未改动"));
    }
    steps.push("原子写入凭据文件".into());

    // 7. 校验回读：能解出新 uid 才算成功
    let verify_text = fs::read_to_string(auth_path)?;
    let verify: Value = serde_json::from_str(&verify_text)?;
    let got_uid = verify
        .get("account")
        .and_then(|a| a.get("uid"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if got_uid != target.uid {
        // 回滚
        if let Err(re) = fs::copy(&backup, auth_path) {
            steps.push(format!("回滚失败：{re}"));
        } else {
            report.rollback_performed = true;
            steps.push("回读校验失败，已回滚".into());
        }
        report.steps = steps;
        bail!("回读校验失败：期望 {}，实际 {}", target.uid, got_uid);
    }
    steps.push("回读校验通过".into());

    report.steps = steps;
    Ok(report)
}

/// 从备份恢复。
pub fn rollback(backup: &Path, auth_path: &Path) -> Result<()> {
    if !backup.is_file() {
        bail!("备份不存在：{}", backup.display());
    }
    fs::copy(backup, auth_path)
        .with_context(|| format!("回滚失败，无法把 {} 写回 {}", backup.display(), auth_path.display()))?;
    Ok(())
}

/// 临时文件 + rename，避免写一半留下坏文件。
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("凭据文件没有父目录")?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        now_secs()
    ));
    fs::write(&tmp, bytes).context("写临时文件失败")?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// 只保留最近 N 份备份。
fn cleanup_old_backups(dir: &Path, keep: usize) {
    let mut entries: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("workbuddy-desktop.") && n.ends_with(".info"))
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => return,
    };
    if entries.len() <= keep {
        return;
    }
    entries.sort();
    let remove_count = entries.len() - keep;
    for p in entries.into_iter().take(remove_count) {
        let _ = fs::remove_file(p);
    }
}

/// 客户端是否在运行（直接复用进程控制模块，避免重复探测逻辑）。
pub fn is_client_running() -> bool {
    crate::client_control::is_running()
}

/// 读取凭据文件里当前登录的 uid。
pub fn current_uid(auth_path: &Path) -> Result<String> {
    let text = fs::read_to_string(auth_path)
        .with_context(|| format!("读取凭据文件失败：{}", auth_path.display()))?;
    let doc: Value = serde_json::from_str(&text)?;
    Ok(doc
        .get("account")
        .and_then(|a| a.get("uid"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string())
}

/// 把目标账号的凭据合并进当前凭据文件。
///
/// - 时间戳统一写**毫秒**（客户端格式）
/// - `account` 与 `accounts` / `allAccounts` 一起换成目标 uid，
///   并清掉上一账号的身份字段（客户端登录后会自己补回）
fn build_next(
    current: &Value,
    target: &crate::account_store::Account,
    access_token: &Value,
    refresh_token: &Value,
    display_name: &str,
) -> Result<Value> {
    let mut next = current.clone();
    let auth = next
        .get_mut("auth")
        .and_then(|v| v.as_object_mut())
        .context("凭据文件缺少 auth 对象")?;
    auth.insert("accessToken".into(), access_token.clone());
    auth.insert("refreshToken".into(), refresh_token.clone());
    // 账号库对外是归一化后的秒；客户端凭据文件用毫秒。
    let expires_ms = target.expires_at.saturating_mul(1000);
    let refresh_ms = target.refresh_expires_at.saturating_mul(1000);
    auth.insert("expiresAt".into(), json!(expires_ms));
    auth.insert("refreshExpiresAt".into(), json!(refresh_ms));
    auth.insert(
        "lastRefreshTime".into(),
        json!(now_secs().saturating_mul(1000)),
    );
    if !target.domain.is_empty() {
        auth.insert("domain".into(), json!(target.domain));
    }

    if let Some(account) = next.get_mut("account").and_then(|v| v.as_object_mut()) {
        account.insert("uid".into(), json!(target.uid));
        // nickname / phoneNumber 属于上一个账号，必须清掉，
        // 否则客户端会显示错误的身份信息（它会在登录后自己补回来）。
        account.remove("nickname");
        account.remove("phoneNumber");
        account.remove("uin");
        // 新账号必须带一个字符串 displayName：5.13.2 的 `toHarnessAccount` 把它交给
        // schema 校验，缺失（undefined）会直接让发送消息失败。
        account.insert("displayName".into(), json!(display_name));
    }

    // accounts / allAccounts 是客户端的会话快照，刷新会话时要求这里非空且
    // 包含当前账号。只改 account.uid 会让快照仍指向旧账号，客户端判定会话失效。
    for key in ["accounts", "allAccounts"] {
        if let Some(arr) = next.get_mut(key).and_then(|v| v.as_array_mut()) {
            if let Some(first) = arr.first_mut().and_then(|v| v.as_object_mut()) {
                first.insert("uid".into(), json!(target.uid));
                first.remove("nickname");
                first.remove("phoneNumber");
                first.remove("uin");
                first.insert("displayName".into(), json!(display_name));
            }
            arr.truncate(1);
        }
    }
    Ok(next)
}

/// 切号后的 `account.displayName`。
///
/// 优先用存档里还留着的显示名，其次用 hub 账号资料里的脱敏手机号/昵称
/// （`profiles.json`，与界面显示一致），最后退回 uid 前 8 位，保证永远是字符串。
fn display_name_for(target: &crate::account_store::Account) -> String {
    let store = crate::client_compat::hub_dir()
        .ok()
        .map(|d| crate::profile::ProfileStore::load(&d.join("profiles.json")));
    pick_display_name(target, store.as_ref())
}

fn pick_display_name(
    target: &crate::account_store::Account,
    profiles: Option<&crate::profile::ProfileStore>,
) -> String {
    if let Some(account) = target.doc.get("account") {
        for key in ["displayName", "enterpriseUserName", "nickname"] {
            if let Some(name) = account.get(key).and_then(Value::as_str).map(str::trim) {
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    if let Some(p) = profiles.and_then(|s| s.profiles.get(&target.uid)) {
        let label = p.label().trim();
        if !label.is_empty() {
            return label.to_string();
        }
    }
    target.uid.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_millisecond_expiry_and_syncs_accounts() {
        let current = json!({
            "auth": {
                "accessToken": "old",
                "expiresAt": 1,
                "refreshExpiresAt": 2,
                "lastRefreshTime": 0,
                "scope": "openid"
            },
            "account": { "uid": "old", "nickname": "n", "phoneNumber": "p", "uin": 1 },
            "accounts": [{ "uid": "old", "nickname": "n", "phoneNumber": "p", "uin": 1 }],
            "allAccounts": [{ "uid": "old", "nickname": "n", "phoneNumber": "p", "uin": 1 }]
        });
        let target = crate::account_store::Account {
            uid: "new".into(),
            file: "f.json".into(),
            path: std::path::PathBuf::new(),
            domain: "www.workbuddy.cn".into(),
            expires_at: 1_795_082_450,
            refresh_expires_at: 1_795_255_250,
            doc: Value::Null,
        };

        let next = build_next(&current, &target, &json!("a"), &json!("r"), "177****5326").unwrap();
        // 客户端是毫秒：写秒等于 1970 年过期
        assert_eq!(next["auth"]["expiresAt"], 1_795_082_450_000_i64);
        assert_eq!(next["auth"]["refreshExpiresAt"], 1_795_255_250_000_i64);
        assert_eq!(next["auth"]["scope"], "openid", "无关字段要保留");
        assert_eq!(next["account"]["uid"], "new");
        assert!(next["account"].get("nickname").is_none());
        assert_eq!(next["account"]["displayName"], "177****5326");
        assert_eq!(next["accounts"][0]["uid"], "new");
        assert_eq!(next["accounts"][0]["displayName"], "177****5326");
        assert_eq!(next["allAccounts"][0]["uid"], "new");
        assert!(next["allAccounts"][0].get("phoneNumber").is_none());
        assert_eq!(next["allAccounts"][0]["displayName"], "177****5326");
    }

    #[test]
    fn switch_display_name_uses_profile_label_then_uid_fallback() {
        let target = crate::account_store::Account {
            uid: "90a5bf59-2875-4f3d-a5b4-67351b135341".into(),
            file: "f.json".into(),
            path: std::path::PathBuf::new(),
            domain: String::new(),
            expires_at: 1,
            refresh_expires_at: 2,
            doc: json!({ "account": { "uid": "90a5bf59-2875-4f3d-a5b4-67351b135341" } }),
        };
        let mut store = crate::profile::ProfileStore::default();
        store.profiles.insert(
            target.uid.clone(),
            crate::profile::Profile {
                uid: target.uid.clone(),
                nickname: "昵称".into(),
                phone: "177****5326".into(),
                ..Default::default()
            },
        );
        // 资料里有脱敏手机号时优先显示它（与 hub 的账号标签一致）
        assert_eq!(pick_display_name(&target, Some(&store)), "177****5326");
        // 资料还没抓到也不能留空：退回 uid 前 8 位，保证 schema 拿到的是 string
        assert_eq!(pick_display_name(&target, None), "90a5bf59");
        // 存档本身若已有明文显示名则优先保留
        let mut with_doc = target.clone();
        with_doc.doc["account"]["displayName"] = json!("存档名");
        assert_eq!(pick_display_name(&with_doc, Some(&store)), "存档名");
    }

    #[test]
    fn keyless_apply_copies_client_envelope() {
        let root = std::env::temp_dir().join(format!("hub-switch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let auth = root.join("workbuddy-desktop.info");
        fs::write(
            &auth,
            json!({
                "auth": {
                    "accessToken": { "$wbEncrypted": 1, "envelope": "old-a" },
                    "refreshToken": { "$wbEncrypted": 1, "envelope": "old-r" }
                },
                "account": { "uid": "old" }
            })
            .to_string(),
        )
        .unwrap();

        let target = crate::account_store::Account {
            uid: "new".into(),
            file: "f.json".into(),
            path: std::path::PathBuf::new(),
            domain: "www.workbuddy.cn".into(),
            expires_at: 1,
            refresh_expires_at: 2,
            doc: json!({
                "auth": {
                    "accessToken": { "$wbEncrypted": 1, "envelope": "keep-a" },
                    "refreshToken": { "$wbEncrypted": 1, "envelope": "keep-r" }
                }
            }),
        };

        // key=None：不解密，原样把客户端信封搬过去
        let report = apply(&target, None, &auth, &root.join("bak"), false).unwrap();
        assert!(report.backup_path.is_some(), "写之前要备份");
        let written: Value =
            serde_json::from_str(&fs::read_to_string(&auth).unwrap()).unwrap();
        assert_eq!(written["auth"]["accessToken"]["envelope"], "keep-a");
        assert_eq!(written["auth"]["refreshToken"]["envelope"], "keep-r");
        assert_eq!(written["account"]["uid"], "new");
        // 5.13.2 harness 会校验 account.displayName 必须是 string|null。
        assert_eq!(written["account"]["displayName"], "new");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keyless_apply_rejects_plaintext_storage() {
        let root = std::env::temp_dir().join(format!("hub-switch-plain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let auth = root.join("workbuddy-desktop.info");
        fs::write(&auth, json!({ "auth": {}, "account": { "uid": "old" } }).to_string()).unwrap();

        let target = crate::account_store::Account {
            uid: "new".into(),
            file: "f.json".into(),
            path: std::path::PathBuf::new(),
            domain: String::new(),
            expires_at: 1,
            refresh_expires_at: 2,
            doc: json!({ "auth": { "accessToken": "plain-a", "refreshToken": "plain-r" } }),
        };
        let err = apply(&target, None, &auth, &root.join("bak"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("明文"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_envelope_from_another_key() {
        let root = std::env::temp_dir().join(format!("hub-switch-key-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let auth = root.join("workbuddy-desktop.info");

        let key_a = AtRestKey::from_secret("machine-a");
        let key_b = AtRestKey::from_secret("machine-b");
        let env_a = crate::auth_crypto::encrypt_field("tok", &key_a, None).unwrap();
        let env_b = crate::auth_crypto::encrypt_field("tok", &key_b, None).unwrap();

        fs::write(
            &auth,
            json!({
                "auth": { "accessToken": { "$wbEncrypted": 1, "envelope": env_a } },
                "account": { "uid": "old" }
            })
            .to_string(),
        )
        .unwrap();

        let target = crate::account_store::Account {
            uid: "new".into(),
            file: "f.json".into(),
            path: std::path::PathBuf::new(),
            domain: String::new(),
            expires_at: 1,
            refresh_expires_at: 2,
            doc: json!({
                "auth": {
                    "accessToken": { "$wbEncrypted": 1, "envelope": env_b },
                    "refreshToken": { "$wbEncrypted": 1, "envelope": env_b }
                }
            }),
        };

        let err = apply(&target, None, &auth, &root.join("bak"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("另一套密钥"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_write_replaces_content() {
        let dir = std::env::temp_dir().join("hub-test-atomic");
        let _ = fs::create_dir_all(&dir);
        let f = dir.join("x.info");
        fs::write(&f, b"old").unwrap();
        atomic_write(&f, b"new").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_keeps_newest() {
        let dir = std::env::temp_dir().join("hub-test-cleanup");
        let _ = fs::create_dir_all(&dir);
        for i in 0..15 {
            fs::write(dir.join(format!("workbuddy-desktop.20260101{i:04}.info")), b"x").unwrap();
        }
        cleanup_old_backups(&dir, 10);
        let n = fs::read_dir(&dir).unwrap().count();
        assert_eq!(n, 10);
        let _ = fs::remove_dir_all(&dir);
    }
}
