//! 任务归集：把所有账号的本地会话归属改到当前账号，让客户端原生任务列表显示全部。
//!
//! 客户端只按 `sessions.user_id` 过滤，所以把归属统一到当前账号，就能在原生
//! 列表里看到所有历史任务。5.13 起左侧「分组」存在 `spaces` 表里，客户端用
//! `spaces.user_id = sessions.user_id` 的 JOIN 取会话分组；只改 sessions 会让
//! 任务还在、分组全消失。所以 `spaces.user_id` 也要一并归集（同样可回滚）。
//! 这条路能走通，是因为几个实测前提（现在写入前会主动检查）：
//!
//! - 归集只改写**本地**会话/分组（`COALESCE(transport,'local') = 'local'`）；
//!   云端行由服务端同步决定，不归集、也不在归属表里记录。
//! - 若数据库里存在引用会话/分组的触发器、视图或外键，则拒绝真实写入，
//!   不做「先改了再说」的盲目操作。
//!
//! 代价是归属被抹平，所以必须配一张原始归属表（[`Ownership`]）才能回滚。
//! 归集是幂等的：只对「映射里还没有」的会话记录原始归属，重复执行不会把
//! 已经改过的 uid 再当成原始值记一遍。
//! 归属表本身损坏时必须报错，不能当成空表继续——否则下一次归集会永久
//! 覆盖真实原始归属。

use anyhow::{bail, Context, Result};
use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 会话原始归属表，落在 hub 自己的数据目录里。
#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Ownership {
    pub version: u32,
    /// 当前被统一到的账号；None 表示已回滚 / 未归集
    pub unified_to: Option<String>,
    /// session_id -> 最初归属的 uid
    pub sessions: BTreeMap<String, String>,
    /// space_id -> 最初归属的 uid（客户端左侧「分组」，5.13+ 才有）
    #[serde(default)]
    pub spaces: BTreeMap<String, String>,
    pub updated_at: i64,
}

impl Ownership {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self {
                version: 1,
                ..Default::default()
            });
        }
        let text = fs::read_to_string(path)?;
        let mut v: Self = serde_json::from_str(&text)
            .with_context(|| format!("原始归属表损坏，拒绝按空表继续：{}", path.display()))?;
        if v.version == 0 {
            v.version = 1;
        }
        Ok(v)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        crate::fs_atomic::write_atomic(path, text.as_bytes())
    }
}

#[derive(Debug, Serialize)]
pub struct UnifyPlan {
    pub target_uid: String,
    pub target_short: String,
    pub total_sessions: usize,
    pub total_spaces: usize,
    /// 需要改归属的条数
    pub to_update: usize,
    /// 需要改归属的分组（spaces）数
    pub spaces_to_update: usize,
    pub already_target: usize,
    /// 本次会新记入原始归属表的条数
    pub new_records: usize,
    /// 本次会新记入原始归属表的分组数
    pub new_space_records: usize,
    /// 非本地（不上云前提不成立）被跳过的会话数
    #[serde(default)]
    pub skipped_non_local: usize,
    /// 非本地被跳过的分组数
    #[serde(default)]
    pub skipped_non_local_spaces: usize,
    /// 写入前发现的结构性风险：非空时拒绝真实归集
    #[serde(default)]
    pub blockers: Vec<String>,
    pub known_records: usize,
    /// 原始归属分布（uid 前缀 -> 条数）
    pub by_account: Vec<(String, usize)>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct UnifyReport {
    pub dry_run: bool,
    pub backup_path: Option<String>,
    pub updated_rows: usize,
    pub recorded: usize,
    pub total_sessions: usize,
    pub updated_space_rows: usize,
    pub recorded_spaces: usize,
}

fn open_rw(db: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("无法打开数据库 {}", db.display()))?;
    // 客户端可能正持有写锁，给它让路而不是直接报 SQLITE_BUSY
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for name in rows {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 哪些会话/分组属于可安全归集的本地数据。
///
/// 旧版客户端没有 `transport` 列时所有行都是本地；
/// 新版客户端只归集 `transport` 为空或 `local` 的行，云端行不碰。
struct LocalScope {
    sessions_has_transport: bool,
    spaces_has_transport: bool,
}

impl LocalScope {
    fn detect(conn: &Connection) -> Result<Self> {
        Ok(Self {
            sessions_has_transport: column_exists(conn, "sessions", "transport")?,
            spaces_has_transport: table_exists(conn, "spaces")?
                && column_exists(conn, "spaces", "transport")?,
        })
    }

    fn sessions_filter(&self) -> &'static str {
        if self.sessions_has_transport {
            "COALESCE(transport, 'local') = 'local'"
        } else {
            "1 = 1"
        }
    }

    fn spaces_filter(&self) -> &'static str {
        if self.spaces_has_transport {
            "COALESCE(transport, 'local') = 'local'"
        } else {
            "1 = 1"
        }
    }
}

/// 读取所有分组（spaces）的 (id, user_id)。旧版客户端没有 spaces 表，返回空。
fn read_spaces(conn: &Connection) -> Result<Vec<(String, String)>> {
    if !table_exists(conn, "spaces")? {
        return Ok(Vec::new());
    }
    let scope = LocalScope::detect(conn)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT id, user_id FROM spaces WHERE {}",
        scope.spaces_filter()
    ))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// 数据库里可能导致归集不安全的既有结构。
///
/// 写入前主动检查触发器、视图和外键，命中就拒绝真实归集。
/// 外键只看它引用的那一列：客户端 5.13.x 的 `session_model_switch_events.session_id`
/// 引用 `sessions.id`，归集改的是 `user_id`、不会碰 `id`，这类外键是安全的；
/// 只有引用的正是会被改写的 `user_id` 列时才会拦截。
fn structural_blockers(conn: &Connection) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT type, name, sql FROM sqlite_master
         WHERE type IN ('trigger','view') AND sql IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (kind, name, sql) = row?;
        let lower = sql.to_lowercase();
        if lower.contains("sessions") || lower.contains("spaces") {
            if kind == "trigger" {
                out.push(format!("存在引用会话/分组的触发器 {name}，归集可能触发副作用"));
            } else {
                out.push(format!("存在引用会话/分组的视图 {name}，归集可能改变其语义"));
            }
        }
    }
    let mut tables = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let table_names: Vec<String> = tables
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for table in table_names {
        let fk_sql = format!("PRAGMA foreign_key_list({})", table.replace('"', "\"\""));
        let Ok(mut fk_stmt) = conn.prepare(&fk_sql) else { continue };
        let Ok(fks) = fk_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        }) else {
            continue;
        };
        for fk in fks.flatten() {
            let (target, from, to) = fk;
            let t = target.to_lowercase();
            if t != "sessions" && t != "spaces" {
                continue;
            }
            let hits_owner_column = match to {
                Some(col) => col.eq_ignore_ascii_case("user_id"),
                None => primary_key_has_user_id(conn, &target)?,
            };
            if hits_owner_column {
                out.push(format!(
                    "表 {table} 有外键（{from} → {target}.user_id）引用归集要改写的归属列"
                ));
            }
        }
    }
    Ok(out)
}

/// 省略父列名时 SQLite 外键指向父表主键；只有主键包含 `user_id` 才需要拦。
fn primary_key_has_user_id(conn: &Connection, table: &str) -> Result<bool> {
    let sql = format!("PRAGMA table_info({})", table.replace('"', "\"\""));
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let pk: i64 = row.get(5)?;
        if pk > 0 && name.eq_ignore_ascii_case("user_id") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 只读列出会话/分组上的索引，写进报告帮助确认局部索引不影响 local 行。
pub fn indexes_on_owner(db: &Path) -> Result<Vec<String>> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut out = Vec::new();
    for table in ["sessions", "spaces"] {
        if !table_exists(&conn, table)? {
            continue;
        }
        let mut stmt = conn.prepare(&format!("PRAGMA index_list({table})"))?;
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for name in names {
            out.push(format!("{table}.{name}"));
        }
    }
    Ok(out)
}

/// 生成归集计划，不做任何写入。
pub fn plan(db: &Path, ownership: &Ownership, target_uid: &str) -> Result<UnifyPlan> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("无法只读打开 {}", db.display()))?;
    let scope = LocalScope::detect(&conn)?;
    let sessions = read_local_sessions(&conn, &scope)?;
    let spaces = read_spaces(&conn)?;
    let total_sessions: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
    let total_spaces: i64 = if table_exists(&conn, "spaces")? {
        conn.query_row("SELECT COUNT(*) FROM spaces", [], |r| r.get(0))?
    } else {
        0
    };
    let blockers = structural_blockers(&conn)?;

    if sessions.is_empty() {
        bail!("数据库里没有任何会话记录");
    }

    let mut to_update = 0;
    let mut already = 0;
    let mut new_records = 0;
    let mut spaces_to_update = 0;
    let mut new_space_records = 0;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    for (id, uid) in &sessions {
        // 原始归属：映射里记过就以映射为准，否则以当前 uid 为准
        let owner = ownership
            .sessions
            .get(id)
            .cloned()
            .unwrap_or_else(|| uid.clone());

        if uid == target_uid {
            already += 1;
        } else {
            to_update += 1;
        }
        if !ownership.sessions.contains_key(id) && uid != target_uid {
            new_records += 1;
        }
        let short: String = owner.chars().take(8).collect();
        *counts.entry(short).or_default() += 1;
    }

    for (id, uid) in &spaces {
        if uid == target_uid {
            continue;
        }
        spaces_to_update += 1;
        if !ownership.spaces.contains_key(id) {
            new_space_records += 1;
        }
    }

    let mut warnings = Vec::new();
    for b in &blockers {
        warnings.push(format!("结构性风险，拒绝真实归集：{b}"));
    }
    if sessions.is_empty() {
        warnings.push("没有可归集的本地会话".into());
    }
    if to_update == 0 && spaces_to_update == 0 {
        warnings.push("所有任务已经在目标账号名下，无需归集".into());
    } else if to_update == 0 {
        warnings.push(format!(
            "任务已在目标账号名下，但还有 {spaces_to_update} 个分组属于旧账号，需要一起归集"
        ));
    }
    if let Some(prev) = &ownership.unified_to {
        if prev != target_uid {
            warnings.push(format!(
                "此前归集到 {}，本次会改为 {}（原始归属沿用首次记录）",
                &prev[..prev.len().min(8)],
                &target_uid[..target_uid.len().min(8)]
            ));
        }
    }

    Ok(UnifyPlan {
        target_uid: target_uid.to_string(),
        target_short: target_uid.chars().take(8).collect(),
        total_sessions: sessions.len(),
        total_spaces: spaces.len(),
        to_update,
        spaces_to_update,
        already_target: already,
        new_records,
        new_space_records,
        skipped_non_local: (total_sessions - sessions.len() as i64).max(0) as usize,
        skipped_non_local_spaces: (total_spaces - spaces.len() as i64).max(0) as usize,
        blockers,
        known_records: ownership.sessions.len(),
        by_account: counts.into_iter().collect(),
        warnings,
    })
}

fn read_local_sessions(conn: &Connection, scope: &LocalScope) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id, user_id FROM sessions WHERE {}",
        scope.sessions_filter()
    ))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// 用 SQLite 在线备份接口做一致性快照（WAL 里未 checkpoint 的数据也会带上）。
pub fn backup_db(db: &Path, backup_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(backup_dir)?;
    let stamp = crate::format_ts(crate::now_secs()).replace(['-', ' ', ':'], "");
    let out = backup_dir.join(format!("workbuddy-{stamp}.db"));
    if out.exists() {
        fs::remove_file(&out)?;
    }

    let src = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("备份时无法打开源数据库")?;
    let mut dst = Connection::open(&out).context("无法创建备份文件")?;
    {
        let backup = Backup::new(&src, &mut dst).context("初始化在线备份失败")?;
        backup
            .run_to_completion(200, Duration::from_millis(20), None)
            .context("在线备份过程中失败")?;
    }
    Ok(out)
}

/// 执行归集。`dry_run = true` 只统计不写入。
pub fn unify(
    db: &Path,
    ownership_path: &Path,
    target_uid: &str,
    backup_dir: &Path,
    dry_run: bool,
) -> Result<UnifyReport> {
    let mut backups = crate::daemon::SwitchBackups::default();
    if ownership_path.is_file() {
        backups.ownership_previous = fs::read(ownership_path).ok();
    }
    if dry_run {
        let ownership = Ownership::load(ownership_path)?;
        let plan = plan(db, &ownership, target_uid)?;
        return Ok(UnifyReport {
            dry_run: true,
            backup_path: None,
            updated_rows: plan.to_update,
            recorded: plan.new_records,
            total_sessions: plan.total_sessions,
            updated_space_rows: plan.spaces_to_update,
            recorded_spaces: plan.new_space_records,
        });
    }
    backups.db = Some(backup_db(db, backup_dir)?);
    unify_with_backups(db, ownership_path, target_uid, &backups)
}

/// 登录/换号后自动归集：只有确实有可归集内容时才写库。
///
/// 已经全部在当前账号名下、没有本地会话（例如全新库/只有云端会话）或库还不存在时
/// 返回 `Ok(None)`，不算失败也不打扰界面；结构风险等真实错误仍向上返回。
pub fn unify_after_login(
    db: &Path,
    ownership_path: &Path,
    target_uid: &str,
    backup_dir: &Path,
) -> Result<Option<UnifyReport>> {
    if !db.is_file() {
        return Ok(None);
    }
    let ownership = Ownership::load(ownership_path)?;
    let p = match plan(db, &ownership, target_uid) {
        Ok(p) => p,
        Err(e) if e.to_string().contains("没有任何会话记录") => return Ok(None),
        Err(e) => return Err(e),
    };
    if !p.blockers.is_empty() {
        bail!(
            "数据库结构不适合自动归集：{}（未改动任何数据）",
            p.blockers.join("；")
        );
    }
    if p.to_update == 0 && p.spaces_to_update == 0 {
        return Ok(None);
    }
    unify(db, ownership_path, target_uid, backup_dir, false).map(Some)
}

/// 用调用方已做好的备份执行归集（切号编排在动手前统一做快照，避免重复备份）。
///
/// - 拒绝真实写入结构性风险（触发器/视图/外键引用 sessions/spaces）；
/// - 只改本地（transport=local）行；
/// - 事务提交后写 ownership.json 或任意中途失败：从备份恢复数据库与
///   ownership.json，不留「数据库已改但归属表还是旧的」状态。
pub fn unify_with_backups(
    db: &Path,
    ownership_path: &Path,
    target_uid: &str,
    backups: &crate::daemon::SwitchBackups,
) -> Result<UnifyReport> {
    let mut ownership = Ownership::load(ownership_path)?;
    let plan = plan(db, &ownership, target_uid)?;

    if !plan.blockers.is_empty() {
        bail!(
            "数据库结构不适合自动归集：{}（未改动任何数据）",
            plan.blockers.join("；")
        );
    }
    let result = (|| -> Result<UnifyReport> {
        let conn = open_rw(db)?;
        let scope = LocalScope::detect(&conn)?;
        let sessions = read_local_sessions(&conn, &scope)?;
        let spaces = read_spaces(&conn)?;

        let mut recorded = 0;
        for (id, uid) in &sessions {
            if uid != target_uid && !ownership.sessions.contains_key(id) {
                ownership.sessions.insert(id.clone(), uid.clone());
                recorded += 1;
            }
        }
        let mut recorded_spaces = 0;
        for (id, uid) in &spaces {
            if uid != target_uid && !ownership.spaces.contains_key(id) {
                ownership.spaces.insert(id.clone(), uid.clone());
                recorded_spaces += 1;
            }
        }

        let tx = conn.unchecked_transaction()?;
        let updated = tx.execute(
            &format!(
                "UPDATE sessions SET user_id = ?1 WHERE user_id <> ?1 AND {}",
                scope.sessions_filter()
            ),
            [target_uid],
        )?;
        let updated_spaces = if spaces.is_empty() {
            0
        } else {
            tx.execute(
                &format!(
                    "UPDATE spaces SET user_id = ?1 WHERE user_id <> ?1 AND {}",
                    scope.spaces_filter()
                ),
                [target_uid],
            )?
        };
        tx.commit().context("提交事务失败")?;

        // 先落归属表再报告成功；失败由外层补偿恢复数据库。
        ownership.unified_to = Some(target_uid.to_string());
        ownership.updated_at = crate::now_secs();
        ownership.save(ownership_path)?;
        Ok(UnifyReport {
            dry_run: false,
            backup_path: backups.db.as_ref().map(|p| p.display().to_string()),
            updated_rows: updated,
            recorded,
            total_sessions: sessions.len(),
            updated_space_rows: updated_spaces,
            recorded_spaces,
        })
    })();

    if result.is_err() {
        // 尽力回滚；即使回滚也失败，错误仍会返回给调用方并由上层展示。
        let _ = backups.rollback_db_only(db, ownership_path);
    }
    result
}

/// 用 SQLite 在线备份接口把快照写回目标数据库（页面级替换，能正确处理 WAL）。
pub fn restore_db_from(snapshot: &Path, db: &Path) -> Result<()> {
    if !snapshot.is_file() {
        bail!("找不到数据库快照：{}", snapshot.display());
    }
    let mut src = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut dst = open_rw(db)?;
    let backup = Backup::new(&mut src, &mut dst).context("初始化恢复备份失败")?;
    backup
        .run_to_completion(200, Duration::from_millis(20), None)
        .context("恢复数据库快照失败")?;
    Ok(())
}

/// 按原始归属表恢复。
pub fn rollback(db: &Path, ownership_path: &Path, backup_dir: &Path) -> Result<usize> {
    let mut ownership = Ownership::load(ownership_path)?;
    if ownership.sessions.is_empty() {
        bail!("没有原始归属记录，无法回滚（可能是首次使用或已回滚）");
    }

    backup_db(db, backup_dir)?;

    let conn = open_rw(db)?;
    let has_spaces = table_exists(&conn, "spaces")?;
    let scope = LocalScope::detect(&conn)?;
    let tx = conn.unchecked_transaction()?;
    let mut restored = 0;
    {
        let mut stmt = tx.prepare(&format!(
            "UPDATE sessions SET user_id = ?1 WHERE id = ?2 AND {}",
            scope.sessions_filter()
        ))?;
        for (session_id, owner) in &ownership.sessions {
            restored += stmt.execute([owner, session_id])?;
        }
    }
    if has_spaces && !ownership.spaces.is_empty() {
        let mut stmt = tx.prepare(&format!(
            "UPDATE spaces SET user_id = ?1 WHERE id = ?2 AND {}",
            scope.spaces_filter()
        ))?;
        for (space_id, owner) in &ownership.spaces {
            stmt.execute([owner, space_id])?;
        }
    }
    tx.commit()?;

    ownership.unified_to = None;
    ownership.updated_at = crate::now_secs();
    ownership.save(ownership_path)?;

    Ok(restored)
}

/// 统计当前归集状态（只读）。
pub fn status(ownership_path: &Path) -> Result<Ownership> {
    Ownership::load(ownership_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, deleted_at INTEGER);
             INSERT INTO sessions VALUES ('s1','uid_a',NULL),('s2','uid_b',NULL),('s3','uid_a',NULL);",
        )
        .unwrap();
        c
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hub-unify-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn db_with_spaces(tag: &str, sessions_users: &[&str], space_users: &[&str]) -> (PathBuf, PathBuf, PathBuf) {
        let root = temp_root(tag);
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL);
                 CREATE TABLE spaces (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, deleted_at INTEGER NOT NULL DEFAULT -1);",
            )
            .unwrap();
            for (i, uid) in sessions_users.iter().enumerate() {
                c.execute("INSERT INTO sessions VALUES (?1, ?2)", (format!("s{i}"), uid))
                    .unwrap();
            }
            for (i, uid) in space_users.iter().enumerate() {
                c.execute("INSERT INTO spaces (id, user_id) VALUES (?1, ?2)", (format!("sp{i}"), uid))
                    .unwrap();
            }
        }
        let ownership = root.join("ownership.json");
        let backups = root.join("backups");
        (db, ownership, backups)
    }

    #[test]
    fn ownership_roundtrip() {
        let dir = std::env::temp_dir().join("hub-test-ownership");
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("ownership.json");
        let mut o = Ownership::default();
        o.version = 1;
        o.sessions.insert("s1".into(), "uid_a".into());
        o.save(&p).unwrap();
        let back = Ownership::load(&p).unwrap();
        assert_eq!(back.sessions.get("s1").unwrap(), "uid_a");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_ownership_without_spaces_field_still_loads() {
        let o: Ownership = serde_json::from_str(
            r#"{"version":1,"unified_to":null,"sessions":{"s1":"uid_a"},"updated_at":0}"#,
        )
        .unwrap();
        assert_eq!(o.sessions.get("s1").unwrap(), "uid_a");
        assert!(o.spaces.is_empty());
    }

    #[test]
    fn unify_updates_spaces_and_rolls_them_back() {
        let (db, own_path, backups) = db_with_spaces(
            "spaces",
            &["uid_a", "uid_b", "uid_new"],
            &["uid_a", "uid_b", "uid_new"],
        );

        let o = Ownership::load(&own_path).unwrap();
        let p = plan(&db, &o, "uid_new").unwrap();
        assert_eq!(p.total_spaces, 3);
        assert_eq!(p.spaces_to_update, 2);
        assert_eq!(p.new_space_records, 2);
        assert_eq!(p.to_update, 2);

        let r = unify(&db, &own_path, "uid_new", &backups, false).unwrap();
        assert_eq!(r.updated_rows, 2);
        assert_eq!(r.updated_space_rows, 2);
        assert_eq!(r.recorded_spaces, 2);

        let c = Connection::open(&db).unwrap();
        let remaining: i64 = c
            .query_row("SELECT COUNT(*) FROM spaces WHERE user_id <> 'uid_new'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0, "侧栏分组也要归到当前账号，否则 JOIN 不到 sessions");

        let saved = Ownership::load(&own_path).unwrap();
        assert_eq!(saved.spaces.get("sp0").map(String::as_str), Some("uid_a"));
        assert_eq!(saved.spaces.get("sp1").map(String::as_str), Some("uid_b"));
        assert!(!saved.spaces.contains_key("sp2"), "已经是目标账号的分组不用记原始归属");

        let again = plan(&db, &saved, "uid_new").unwrap();
        assert_eq!(again.to_update, 0);
        assert_eq!(again.spaces_to_update, 0);

        assert_eq!(rollback(&db, &own_path, &backups).unwrap(), 2);
        let owner = |id: &str| -> String {
            c.query_row("SELECT user_id FROM spaces WHERE id = ?1", [id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(owner("sp0"), "uid_a");
        assert_eq!(owner("sp1"), "uid_b");
        assert_eq!(owner("sp2"), "uid_new");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn repairs_space_groups_when_sessions_are_already_unified() {
        // 0.1.30 之前归集过的库：sessions 都是当前账号，但 spaces.user_id 还是旧账号。
        let (db, own_path, backups) =
            db_with_spaces("stale-spaces", &["uid_new", "uid_new"], &["uid_a", "uid_a"]);
        let o = Ownership::load(&own_path).unwrap();
        let p = plan(&db, &o, "uid_new").unwrap();
        assert_eq!(p.to_update, 0);
        assert_eq!(p.spaces_to_update, 2);
        assert!(p.warnings.iter().any(|w| w.contains("分组")));

        let r = unify(&db, &own_path, "uid_new", &backups, false).unwrap();
        assert_eq!(r.updated_rows, 0);
        assert_eq!(r.updated_space_rows, 2);
        assert_eq!(r.recorded_spaces, 2);
        let saved = Ownership::load(&own_path).unwrap();
        assert_eq!(saved.spaces.len(), 2);
        assert_eq!(saved.spaces.get("sp0").map(String::as_str), Some("uid_a"));
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn unify_still_works_when_client_has_no_spaces_table() {
        let root = temp_root("no-spaces");
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL);
                 INSERT INTO sessions VALUES ('s1','uid_a'),('s2','uid_new');",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        let p = plan(&db, &Ownership::load(&own_path).unwrap(), "uid_new").unwrap();
        assert_eq!(p.total_spaces, 0);
        assert_eq!(p.spaces_to_update, 0);
        let r = unify(&db, &own_path, "uid_new", &root.join("backups"), false).unwrap();
        assert_eq!(r.updated_rows, 1);
        assert_eq!(r.updated_space_rows, 0);
        assert_eq!(r.recorded_spaces, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unify_is_idempotent() {
        let c = mem_db();
        c.execute("UPDATE sessions SET user_id='uid_x' WHERE user_id<>'uid_x'", [])
            .unwrap();
        // 第二次执行不应再有任何行被改动
        let n = c
            .execute("UPDATE sessions SET user_id='uid_x' WHERE user_id<>'uid_x'", [])
            .unwrap();
        assert_eq!(n, 0);
        let distinct: i64 = c
            .query_row("SELECT COUNT(DISTINCT user_id) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(distinct, 1);
    }

    #[test]
    fn auto_unify_runs_on_login_and_is_noop_afterwards() {
        let (db, own_path, backups) = db_with_spaces(
            "auto-login",
            &["uid_a", "uid_b", "uid_new"],
            &["uid_a", "uid_new"],
        );
        let r = unify_after_login(&db, &own_path, "uid_new", &backups)
            .unwrap()
            .expect("登录到新账号应自动归集");
        assert_eq!(r.updated_rows, 2);
        assert_eq!(r.updated_space_rows, 1);

        // 已归集到同一账号：不再写库，也不重复做备份
        let second = unify_after_login(&db, &own_path, "uid_new", &backups).unwrap();
        assert!(second.is_none(), "幂等：已经归集过应返回 None");
        let backups_after_first = fs::read_dir(&backups).unwrap().count();
        assert_eq!(backups_after_first, 1);
        assert!(unify_after_login(&db, &own_path, "uid_new", &backups).unwrap().is_none());
        assert_eq!(fs::read_dir(&backups).unwrap().count(), backups_after_first);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn auto_unify_without_local_sessions_is_noop() {
        let (db, own_path, backups) = db_with_spaces("auto-empty", &[], &[]);
        assert!(unify_after_login(&db, &own_path, "uid_new", &backups)
            .unwrap()
            .is_none());
        assert!(!backups.exists(), "没有可归集内容不应做备份");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn auto_unify_already_unified_does_not_touch_db_or_backups() {
        let (db, own_path, backups) = db_with_spaces(
            "auto-same",
            &["uid_new", "uid_new"],
            &["uid_new"],
        );
        assert!(unify_after_login(&db, &own_path, "uid_new", &backups)
            .unwrap()
            .is_none());
        assert!(!backups.exists(), "已全部在当前账号下不应备份");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn only_local_rows_are_unified_and_cloud_rows_are_untouched() {
        let root = temp_root("mixed-transport");
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, transport TEXT);
                 CREATE TABLE spaces (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, transport TEXT);
                 INSERT INTO sessions VALUES ('l1','uid_a','local'),('l2','uid_b',NULL),('c1','uid_x','cloud');
                 INSERT INTO spaces   VALUES ('ls1','uid_a','local'),('cs1','uid_z','cloud');",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        let backups = root.join("backups");
        let p = plan(&db, &Ownership::load(&own_path).unwrap(), "uid_new").unwrap();
        assert_eq!(p.total_sessions, 2);
        assert_eq!(p.skipped_non_local, 1);
        assert_eq!(p.total_spaces, 1);
        assert_eq!(p.skipped_non_local_spaces, 1);

        let r = unify(&db, &own_path, "uid_new", &backups, false).unwrap();
        assert_eq!(r.updated_rows, 2);
        assert_eq!(r.updated_space_rows, 1);
        let c = Connection::open(&db).unwrap();
        let cloud_owner: String = c
            .query_row("SELECT user_id FROM sessions WHERE id='c1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cloud_owner, "uid_x", "云端会话归属不能改");
        let cloud_space: String = c
            .query_row("SELECT user_id FROM spaces WHERE id='cs1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cloud_space, "uid_z");
        let saved = Ownership::load(&own_path).unwrap();
        assert!(!saved.sessions.contains_key("c1"));
        assert!(!saved.spaces.contains_key("cs1"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_real_unify_when_triggers_reference_sessions() {
        let root = temp_root("trigger");
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL);
                 INSERT INTO sessions VALUES ('s1','uid_a');
                 CREATE TABLE audit (note TEXT);
                 CREATE TRIGGER trg_owner AFTER UPDATE OF user_id ON sessions
                 BEGIN INSERT INTO audit VALUES ('changed'); END;",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        let backups = root.join("backups");
        let p = plan(&db, &Ownership::load(&own_path).unwrap(), "uid_new").unwrap();
        assert!(!p.blockers.is_empty());
        let err = unify(&db, &own_path, "uid_new", &backups, false).unwrap_err();
        assert!(err.to_string().contains("触发器"), "{err}");
        let c = Connection::open(&db).unwrap();
        let owner: String = c
            .query_row("SELECT user_id FROM sessions WHERE id='s1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owner, "uid_a", "被拒绝时数据库不应有任何改动");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn allows_fk_to_sessions_id_but_still_checks_the_referenced_column() {
        // 客户端 5.13.x 实际结构：session_model_switch_events.session_id -> sessions.id。
        // 归集改 user_id、不改 id，这条外键不会被触发，不能因此拒绝切号。
        let root = temp_root("fk-sessions-id");
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL, transport TEXT);
                 CREATE TABLE session_model_switch_events (
                     id TEXT PRIMARY KEY,
                     session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                     user_id TEXT NOT NULL
                 );
                 INSERT INTO sessions VALUES ('s1','uid_a','local'),('s2','uid_b','local');
                 INSERT INTO session_model_switch_events VALUES ('e1','s1','uid_a');",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        let backups = root.join("backups");
        let p = plan(&db, &Ownership::load(&own_path).unwrap(), "uid_new").unwrap();
        assert!(p.blockers.is_empty(), "引用 sessions.id 的外键不应阻塞：{:?}", p.blockers);
        let r = unify(&db, &own_path, "uid_new", &backups, false).unwrap();
        assert_eq!(r.updated_rows, 2);
        let c = Connection::open(&db).unwrap();
        let distinct: i64 = c
            .query_row("SELECT COUNT(DISTINCT user_id) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(distinct, 1);
        let mut fk = c.prepare("PRAGMA foreign_key_check").unwrap();
        let violations = fk
            .query_map([], |_| Ok(()))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(violations.is_empty(), "归集后外键约束仍然必须成立");
        let child: String = c
            .query_row("SELECT session_id FROM session_model_switch_events WHERE id='e1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(child, "s1");
        let _ = fs::remove_dir_all(&root);

        // 真正引用被改写列的外键仍然必须拦下。
        let root = temp_root("fk-owner-column");
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL UNIQUE);
                 CREATE TABLE audit_owner (uid TEXT REFERENCES sessions(user_id) ON UPDATE CASCADE);
                 INSERT INTO sessions VALUES ('s1','uid_a');
                 INSERT INTO audit_owner VALUES ('uid_a');",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        let p = plan(&db, &Ownership::load(&own_path).unwrap(), "uid_new").unwrap();
        assert!(p.blockers.iter().any(|b| b.contains("user_id")), "{:?}", p.blockers);
        let err = unify(&db, &own_path, "uid_new", &root.join("backups"), false).unwrap_err();
        assert!(err.to_string().contains("外键"), "{err}");
        let c = Connection::open(&db).unwrap();
        let owner: String = c
            .query_row("SELECT user_id FROM sessions WHERE id='s1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owner, "uid_a", "被拒绝时不能改数据");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_ownership_is_an_error_not_an_empty_map() {
        let root = temp_root("corrupt-ownership");
        let own_path = root.join("ownership.json");
        fs::write(&own_path, "{not-json").unwrap();
        let err = Ownership::load(&own_path).unwrap_err();
        assert!(err.to_string().contains("损坏"), "{err}");
        assert_eq!(fs::read_to_string(&own_path).unwrap(), "{not-json", "损坏文件必须原样保留");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_ownership_save_restores_database() {
        // ownership.json 的目标位置被一个目录占住 → save 的 rename 失败。
        let root = temp_root("save-fail");
        let db = root.join("workbuddy.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, user_id TEXT NOT NULL);
                 INSERT INTO sessions VALUES ('s1','uid_a'),('s2','uid_b');",
            )
            .unwrap();
        }
        let own_path = root.join("ownership.json");
        fs::create_dir_all(&own_path).unwrap(); // 目录，无法作为文件替换
        let backups = root.join("backups");
        let err = unify(&db, &own_path, "uid_new", &backups, false).unwrap_err();
        assert!(err.to_string().contains("替换文件失败") || err.to_string().contains("ownership"), "{err}");
        let c = Connection::open(&db).unwrap();
        let owners: Vec<String> = c
            .prepare("SELECT user_id FROM sessions ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(owners, vec!["uid_a", "uid_b"], "归属表保存失败时数据库必须恢复原状");
        let _ = fs::remove_dir_all(&root);
    }
}
