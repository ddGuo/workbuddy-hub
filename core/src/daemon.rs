//! L1 半自动守护：发现限流 → 冷却当前账号 → 换号 → 归集 → 重启 → 提示继续。
//!
//! 它做不到「无感」，但能省掉「自己发现被限流、自己找账号、自己切」这三步。
//! 有意保留两个安全阀：
//!
//! - **有任务在跑就不切**。重启会打断所有进行中的任务，等它们结束再说。
//! - **冷却表持久化**。同一个账号不会因为同一条错误被反复切走。

use crate::client_control;
use crate::rate_limit::{self, LimitSignal};
use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cooldown {
    pub until: i64,
    pub strikes: u32,
    pub reason: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RuntimeState {
    pub version: u32,
    /// uid -> 冷却信息
    pub cooldowns: BTreeMap<String, Cooldown>,
    /// 已处理过的 session id，避免重复动作
    pub handled: Vec<String>,
    /// 界面已经提醒过的「会话@时间」。持久化，重启后不重播。
    #[serde(default)]
    pub alerted: Vec<String>,
    pub last_scan: i64,
}

impl RuntimeState {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Self {
                version: 1,
                ..Default::default()
            })
    }

    pub fn save(&self, path: &Path) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = crate::fs_atomic::write_atomic(path, text.as_bytes());
        }
    }

    pub fn is_cooling(&self, uid: &str, now: i64) -> bool {
        self.cooldowns
            .get(uid)
            .map(|c| c.until > now)
            .unwrap_or(false)
    }

    pub fn mark(&mut self, uid: &str, until: i64, reason: &str) {
        let e = self.cooldowns.entry(uid.to_string()).or_insert(Cooldown {
            until,
            strikes: 0,
            reason: String::new(),
        });
        e.strikes += 1;
        e.until = until;
        e.reason = reason.to_string();
    }
}

/// 把 `cwd` 编码成 `projects/` 下的目录名。
///
/// 实测规则：`C:/Users/x` → `c-Users-x`，即 `:/` `:\` 先折叠成一个 `-`，
/// 其余分隔符各自变成 `-`，盘符转小写。
pub fn encode_cwd(cwd: &str) -> String {
    let s = cwd
        .replace(":/", "-")
        .replace(":\\", "-")
        .replace(['/', '\\'], "-");
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() => format!("{}{}", c.to_ascii_lowercase(), chars.as_str()),
        _ => s,
    }
}

/// 扫描所有 `status='error'` 的会话，返回其中的限流信号。
pub fn scan(
    tasks: &[crate::task_index::TaskRow],
    projects_dir: &Path,
    state: &mut RuntimeState,
) -> Vec<LimitSignal> {
    let now = crate::now_secs();
    let mut out = Vec::new();
    let mut scanned = 0usize;

    // 不能只看 status='error'：单模型被限流后客户端常会换模型重试成功，
    // 任务最终是 completed，但限流确实发生过。这里扫最近 24 小时内更新的会话。
    for t in tasks.iter() {
        if scanned >= 60 {
            break;
        }
        if now - t.updated_at > 24 * 3600 {
            continue;
        }
        scanned += 1;

        let jsonl = projects_dir
            .join(encode_cwd(&t.cwd))
            .join(format!("{}.jsonl", t.id));
        if let Ok(Some(mut sig)) = rate_limit::scan_session_cached(&jsonl, &t.id, &t.uid) {
            if sig.detected_at == 0 {
                sig.detected_at = t.updated_at;
            }
            // 消息太旧就不报了，避免把几天前的限流当成「现在」
            if now - sig.detected_at > 24 * 3600 {
                continue;
            }
            // 同一会话可能先后多次被限流，按「会话 + 时间」去重
            let key = format!("{}@{}", t.id, sig.detected_at);
            if state.handled.iter().any(|h| h == &key) {
                continue;
            }
            state.handled.push(key);
            // 这张表是持久化的（重启后不该把十分钟前的限流重新弹一遍），
            // 但也不能无限长，只留最近 400 条。
            if state.handled.len() > 400 {
                let cut = state.handled.len() - 400;
                state.handled.drain(0..cut);
            }
            out.push(sig);
        }
    }
    out
}

/// 当前仍处于限流状态的账号。
///
/// 自动切号必须避开这些账号：切到一个同样被限流的账号，等于把刚打断的任务
/// 再打断一次。判定与界面上的「限流」标记保持一致——上游给了恢复时间就用它，
/// 没给就按 24 小时内的信号算（没有恢复时间的限流只能靠重新探测确认）。
pub fn limited_uids(signals: &[LimitSignal], now: i64) -> HashSet<String> {
    signals
        .iter()
        .filter(|s| match s.reset_at {
            Some(t) => t > now,
            None => s.detected_at == 0 || now - s.detected_at < 24 * 3600,
        })
        .map(|s| s.uid.clone())
        .collect()
}

/// 从账号里挑下一个可用的：不在冷却、不在限流、不是当前账号、凭据未过期。
pub fn pick_next(
    accounts: &[crate::account_store::Account],
    state: &RuntimeState,
    current_uid: &str,
    now: i64,
    limited: &HashSet<String>,
) -> Option<crate::account_store::Account> {
    accounts
        .iter()
        .filter(|a| a.uid != current_uid)
        .filter(|a| a.refresh_expires_at > now)
        .filter(|a| !state.is_cooling(&a.uid, now))
        .filter(|a| !limited.contains(&a.uid))
        .max_by_key(|a| a.refresh_expires_at)
        .cloned()
}

/// 目标账号不具备切换条件的原因。
#[derive(Debug, PartialEq, Eq)]
pub enum SwitchDenied {
    /// 客户端没有任何登录态（auth 文件不存在），无处写入凭据
    NoLogin,
    /// 目标账号的刷新令牌已过期
    Expired,
}

/// 切换前的硬性检查：必须有登录态，且目标凭据未过期。
pub fn check_switchable(
    target: &crate::account_store::Account,
    auth_file: Option<&Path>,
    now: i64,
) -> Result<(), SwitchDenied> {
    if auth_file.is_none() {
        return Err(SwitchDenied::NoLogin);
    }
    if target.refresh_expires_at <= now {
        return Err(SwitchDenied::Expired);
    }
    Ok(())
}

/// 切号前已存在的凭据与数据库各自备份文件的路径。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SwitchBackups {
    /// 写凭据前对 auth 文件做的备份（`workbuddy-desktop.<stamp>.info`）
    pub auth: Option<PathBuf>,
    /// 归集前对 SQLite 做的在线快照（`workbuddy-<stamp>.db`）
    pub db: Option<PathBuf>,
    /// 本次操作前 `ownership.json` 的原始字节；None 表示此前不存在
    pub ownership_previous: Option<Vec<u8>>,
}

impl SwitchBackups {
    /// 只回滚任务归属与 ownership.json；不碰凭据、不重启客户端。
    ///
    /// 供 `task_unify::unify` 在提交后写 ownership 失败时自愈使用。
    pub fn rollback_db_only(&self, db: &Path, ownership_path: &Path) -> anyhow::Result<()> {
        if let Some(snapshot) = &self.db {
            crate::task_unify::restore_db_from(snapshot, db)?;
        }
        match &self.ownership_previous {
            Some(bytes) => crate::fs_atomic::write_atomic(ownership_path, bytes)?,
            None => {
                if ownership_path.exists() {
                    std::fs::remove_file(ownership_path)?;
                }
            }
        }
        Ok(())
    }
}

/// 备份凭据文件，供切号失败时恢复。
pub fn backup_auth(auth_path: &Path, backup_dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(backup_dir)?;
    let stamp = crate::format_ts(crate::now_secs()).replace(['-', ' ', ':'], "");
    let backup = backup_dir.join(format!("workbuddy-desktop.{stamp}.info"));
    let _ = std::fs::remove_file(&backup);
    std::fs::copy(auth_path, &backup).context("备份凭据文件失败")?;
    Ok(backup)
}

/// 完整切换：退出客户端 → 写凭据 → 归集 → 启动；**任一步失败自动回滚并恢复客户端**。
///
/// 与旧实现相比：
/// - 在动手之前先备份凭据文件与 `ownership.json`，并写好可恢复的 SQLite 快照；
/// - 写凭据失败：客户端已退出，使用凭据备份恢复 auth 文件后重启客户端；
/// - 归集失败或启动失败：恢复归档前快照、凭据备份与 ownership，再重启原账号客户端；
/// - 回滚路径也覆盖「成功之后才被发现需要恢复」的情况，不需要人工拼接步骤。
///
/// `backups` 记录本次使用的备份位置，成功或失败都回填；失败时返回的 `Err` 文本会说明
/// 是否已自动回滚成功。
pub fn switch_now(
    target: &crate::account_store::Account,
    at_rest: Option<&crate::auth_crypto::AtRestKey>,
    auth_path: &Path,
    db: &Path,
    ownership_path: &Path,
    backup_dir: &Path,
    exe: &Path,
    report: impl FnMut(&str),
) -> Result<(), String> {
    let mut backups = SwitchBackups::default();
    switch_now_with_backups(
        target,
        at_rest,
        auth_path,
        db,
        ownership_path,
        backup_dir,
        exe,
        &mut backups,
        report,
    )
}

/// 带备份回执的完整切换，供 GUI 在失败时展示/再次恢复。
#[allow(clippy::too_many_arguments)]
pub fn switch_now_with_backups(
    target: &crate::account_store::Account,
    at_rest: Option<&crate::auth_crypto::AtRestKey>,
    auth_path: &Path,
    db: &Path,
    ownership_path: &Path,
    backup_dir: &Path,
    exe: &Path,
    backups: &mut SwitchBackups,
    mut report: impl FnMut(&str),
) -> Result<(), String> {
    // 0. 先留好一切可恢复的东西。任何一步失败都不会让当前登录态丢在半路。
    backups.auth = Some(backup_auth(auth_path, backup_dir).map_err(|e| format!("备份凭据失败：{e:#}"))?);
    backups.ownership_previous = std::fs::read(ownership_path).ok();
    backups.db = Some(
        crate::task_unify::backup_db(db, backup_dir)
            .map_err(|e| format!("备份数据库失败：{e:#}"))?,
    );

    let rollback = |backups: &SwitchBackups, report: &mut dyn FnMut(&str)| -> String {
        let mut problems = Vec::new();
        report("操作失败，正在回滚…");
        if let Err(e) = backups.rollback_db_only(db, ownership_path) {
            problems.push(format!("恢复任务数据库/归属失败：{e:#}"));
        }
        if let Some(auth_backup) = &backups.auth {
            if let Err(e) = crate::switch_engine::rollback(auth_backup, auth_path) {
                problems.push(format!("恢复凭据失败：{e:#}"));
            }
        }
        if let Err(e) = client_control::start(exe) {
            problems.push(format!("重新启动客户端失败：{e}"));
        } else if !client_control::wait_started(client_control::START_TIMEOUT) {
            report("已回滚，但客户端启动较慢，请稍候");
        }
        if problems.is_empty() {
            "已自动回滚到切换前的凭据与任务归属，并重新启动客户端".to_string()
        } else {
            format!("回滚过程中出现问题：{}", problems.join("；"))
        }
    };

    report("正在退出客户端…");
    let graceful = match client_control::quit(client_control::QUIT_TIMEOUT) {
        Ok(g) => g,
        Err(e) => {
            // 客户端可能根本没退出：此时什么都没改，不需要恢复文件。
            let note = if client_control::is_running() {
                String::new()
            } else {
                let _ = client_control::start(exe);
                "；已重新启动客户端".to_string()
            };
            return Err(format!("退出客户端失败：{e}{note}"));
        }
    };
    if !graceful {
        report("客户端未正常退出，已强制结束");
    }

    report("正在写入凭据…");
    if let Err(e) = crate::switch_engine::apply(target, at_rest, auth_path, backup_dir, false) {
        let note = rollback(backups, &mut report);
        return Err(format!("写入凭据失败：{e:#}；{note}"));
    }

    report("正在同步任务到当前账号…");
    if let Err(e) = crate::task_unify::unify_with_backups(db, ownership_path, &target.uid, backups) {
        let note = rollback(backups, &mut report);
        return Err(format!("任务归集失败：{e:#}；{note}"));
    }

    report("正在启动客户端…");
    if let Err(e) = client_control::start(exe) {
        let note = rollback(backups, &mut report);
        return Err(format!("启动客户端失败：{e}；{note}"));
    }

    report("等待客户端启动…");
    let ok = client_control::wait_started(client_control::START_TIMEOUT);
    report(if ok { "切换完成" } else { "已切换，但客户端启动较慢，请稍候" });
    Ok(())
}

pub fn hub_paths() -> anyhow::Result<(PathBuf, PathBuf, PathBuf)> {
    let hub = crate::client_compat::hub_dir()?;
    Ok((
        hub.join("runtime.json"),
        hub.join("ownership.json"),
        hub.join("backups"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_windows_paths() {
        assert_eq!(
            encode_cwd("C:/Users/Administrator/WorkBuddy/2026-10-18-13-07-08"),
            "c-Users-Administrator-WorkBuddy-2026-10-18-13-07-08"
        );
        assert_eq!(
            encode_cwd(r"C:\Users\Administrator\WorkBuddy\2026-06-29-15-31-17"),
            "c-Users-Administrator-WorkBuddy-2026-06-29-15-31-17"
        );
        assert_eq!(encode_cwd(r"D:\workbuddy_p\yuyin"), "d-workbuddy_p-yuyin");
    }

    #[test]
    fn switch_requires_login_and_valid_credential() {
        let acct = |exp: i64| crate::account_store::Account {
            uid: "u".into(),
            file: "f.json".into(),
            path: std::path::PathBuf::new(),
            domain: "www.workbuddy.cn".into(),
            expires_at: 0,
            refresh_expires_at: exp,
            doc: serde_json::Value::Null,
        };
        let auth = Path::new("workbuddy-desktop.info");

        assert_eq!(
            check_switchable(&acct(2000), None, 1000),
            Err(SwitchDenied::NoLogin)
        );
        assert_eq!(
            check_switchable(&acct(1000), Some(auth), 1000),
            Err(SwitchDenied::Expired)
        );
        assert!(check_switchable(&acct(2000), Some(auth), 1000).is_ok());
    }

    #[test]
    fn cooling_respects_until() {
        let mut s = RuntimeState::default();
        s.mark("uid_a", 2000, "429");
        assert!(s.is_cooling("uid_a", 1000));
        assert!(!s.is_cooling("uid_a", 3000));
        assert!(!s.is_cooling("uid_b", 1000));
    }

    fn sig(uid: &str, reset_at: Option<i64>, detected_at: i64) -> LimitSignal {
        LimitSignal {
            session_id: format!("s-{uid}"),
            uid: uid.into(),
            message: "429 限流".into(),
            kind: rate_limit::LimitKind::Model,
            reset_at,
            detected_at,
            model: Some("m".into()),
        }
    }

    #[test]
    fn limited_set_drops_expired_and_stale() {
        let now = 10_000i64;
        let set = limited_uids(
            &[
                sig("a", Some(now + 60), now),
                sig("b", Some(now - 1), now),          // 已恢复
                sig("c", None, now - 60),              // 没有恢复时间，仍在 24h 内
                sig("d", None, now - 25 * 3600),       // 太旧
            ],
            now,
        );
        assert!(set.contains("a"));
        assert!(!set.contains("b"));
        assert!(set.contains("c"));
        assert!(!set.contains("d"));
    }

    #[test]
    fn pick_next_skips_limited_accounts() {
        let acct = |uid: &str, exp: i64| crate::account_store::Account {
            uid: uid.into(),
            file: format!("{uid}.json"),
            path: std::path::PathBuf::new(),
            domain: "www.workbuddy.cn".into(),
            expires_at: exp,
            refresh_expires_at: exp,
            doc: serde_json::Value::Null,
        };
        let accounts = vec![acct("cur", 9000), acct("a", 8000), acct("b", 7000)];
        let state = RuntimeState::default();
        let limited: HashSet<String> = ["a".to_string()].into_iter().collect();

        let picked = pick_next(&accounts, &state, "cur", 1000, &limited).unwrap();
        assert_eq!(picked.uid, "b", "被限流的账号要跳过");
    }

    #[test]
    fn backups_restore_credentials_database_and_ownership() {
        let root = std::env::temp_dir().join(format!("hub-switch-backups-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let db = root.join("workbuddy.db");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL);
                 INSERT INTO sessions VALUES ('s1','uid_old');",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        fs::write(&own_path, r#"{"version":1,"unified_to":null,"sessions":{},"updated_at":0}"#).unwrap();
        let auth = root.join("workbuddy-desktop.info");
        fs::write(&auth, r#"{"account":{"uid":"uid_old"}}"#).unwrap();

        // 调整时间让备份时间戳不同，避免与本次测试中其它调用撞名（同分钟会重名覆盖）。
        let backups_dir = root.join("backups");
        let mut backups = SwitchBackups {
            auth: Some(backup_auth(&auth, &backups_dir).unwrap()),
            db: Some(crate::task_unify::backup_db(&db, &backups_dir).unwrap()),
            ownership_previous: fs::read(&own_path).ok(),
        };
        let original_owner_bytes = fs::read(&own_path).unwrap();

        // 模拟：凭据已换、数据库归属已改、归属表已重写。
        fs::write(&auth, r#"{"account":{"uid":"uid_new"}}"#).unwrap();
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute("UPDATE sessions SET user_id='uid_new'", []).unwrap();
        }
        fs::write(&own_path, r#"{"version":1,"unified_to":"uid_new","sessions":{"s1":"uid_old"},"updated_at":1}"#).unwrap();

        // 回滚原语：任意一步失败后这些备份能把三者都恢复。
        backups.rollback_db_only(&db, &own_path).unwrap();
        let c = rusqlite::Connection::open(&db).unwrap();
        let owner: String = c
            .query_row("SELECT user_id FROM sessions WHERE id='s1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owner, "uid_old", "数据库归属必须恢复");
        assert_eq!(fs::read(&own_path).unwrap(), original_owner_bytes, "归属表必须恢复原文");
        crate::switch_engine::rollback(backups.auth.as_ref().unwrap(), &auth).unwrap();
        assert_eq!(fs::read_to_string(&auth).unwrap(), r#"{"account":{"uid":"uid_old"}}"#, "凭据必须恢复");

        // 归集前不存在 ownership 的情况：回滚后应删除这个新生成的文件。
        fs::remove_file(&own_path).unwrap();
        backups.ownership_previous = None;
        fs::write(&own_path, "{}").unwrap();
        backups.rollback_db_only(&db, &own_path).unwrap();
        assert!(!own_path.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
