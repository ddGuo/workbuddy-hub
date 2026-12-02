//! L1 半自动守护：发现限流 → 冷却当前账号 → 换号 → 归集 → 重启 → 提示继续。
//!
//! 它做不到「无感」，但能省掉「自己发现被限流、自己找账号、自己切」这三步。
//! 有意保留两个安全阀：
//!
//! - **有任务在跑就不切**。重启会打断所有进行中的任务，等它们结束再说。
//! - **冷却表持久化**。同一个账号不会因为同一条错误被反复切走。

use crate::client_control;
use crate::rate_limit::{self, LimitSignal};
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
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, text);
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

/// 一次完整的换号动作。调用方负责确保此刻没有任务在跑。
///
/// 顺序：退出客户端 → 写凭据 → 归集任务 → 启动客户端。
/// 之所以先退再写，是避免与客户端争抢 auth 文件和数据库写锁。
///
/// `report` 会在每一步之前被调用，界面据此显示「正在切换…」的进度，
/// 而不是让用户对着一个没有反馈的按钮干等十几秒。
pub fn switch_now(
    target: &crate::account_store::Account,
    at_rest: Option<&crate::auth_crypto::AtRestKey>,
    auth_path: &Path,
    db: &Path,
    ownership_path: &Path,
    backup_dir: &Path,
    exe: &Path,
    mut report: impl FnMut(&str),
) -> Result<(), String> {
    report("正在退出客户端…");
    let graceful = client_control::quit(client_control::QUIT_TIMEOUT)
        .map_err(|e| format!("退出客户端失败：{e}"))?;
    if !graceful {
        report("客户端未正常退出，已强制结束");
    }

    report("正在写入凭据…");
    crate::switch_engine::apply(target, at_rest, auth_path, backup_dir, false)
        .map_err(|e| format!("写入凭据失败：{e}"))?;

    report("正在同步任务到当前账号…");
    crate::task_unify::unify(db, ownership_path, &target.uid, backup_dir, false)
        .map_err(|e| format!("任务归集失败：{e}"))?;

    report("正在启动客户端…");
    client_control::start(exe).map_err(|e| format!("启动客户端失败：{e}"))?;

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
}
