use hub_core::{
    account_store, auth_crypto::AtRestKey, auth_seen, checkin, client_compat, credit, daemon,
    model_probe, portable, profile, rate_limit, switch_engine, task_index, task_unify, transcript,
};
use serde::{Deserialize, Serialize};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

/// 取当前客户端 at-rest 密钥；任何失败都返回 None。
///
/// `force=true` 用于用户明确手动触发的操作（绕过失败冷却）；
/// 后台轮询用 `force=false`，失败一次后会安静冷却，不会反复拉起客户端进程。
/// 不是 Electron 本体 / RunAsNode 被关闭的客户端直接跳过，避免误启动 GUI。
fn probe_client_key(force: bool) -> Option<AtRestKey> {
    let exe = client_compat::find_exe()?;
    if !client_compat::can_probe_secret(&exe) {
        return None;
    }
    let secret = if force {
        client_compat::at_rest_secret_force(&exe)
    } else {
        client_compat::at_rest_secret(&exe)
    }
    .ok()?;
    Some(AtRestKey::from_secret(&secret))
}

/// 后台/自动路径：带失败冷却的密钥读取（读不到时可退回 hub 令牌副本）。
fn account_client_key() -> Option<AtRestKey> {
    probe_client_key(false)
}

/// 手动路径：用户明确点击（导出、导入、主动探测、确认切号）时强制重试一次。
fn account_client_key_force() -> Option<AtRestKey> {
    probe_client_key(true)
}

/// 现在有没有可用于访问账号接口的明文令牌？
///
/// 后台签到/积分/资料的调度门禁：能读密钥解密存档，或者 hub 副本里还有
/// 刷新令牌未过期的条目，二者满足其一即可。两者都没有才整轮跳过，
/// 不再把「必须能读到客户端密钥」当成前提（5.12+ 无密钥但已有副本的用户
/// 过去因此被静默跳过整个后台任务）。
fn account_token_available() -> bool {
    if probe_client_key(false).is_some() {
        return true;
    }
    hub_core::vault::count() > 0
}

/// `sync_accounts` 的返回：当前账号 uid，以及从旧版 DSH 导入了几条。
/// 新限流事件：推给界面做右下角提醒。
#[derive(Serialize, Clone)]
pub struct LimitAlert {
    signal: rate_limit::LimitSignal,
    /// 建议切换到的账号（已经过滤掉当前账号与被限流账号）
    next_uid: Option<String>,
}

#[derive(Serialize)]
pub struct SyncAccountsOut {
    current: Option<String>,
    imported: usize,
}

/// 登录新账号后自动归集的结果，发给界面显示一条 toast 并刷新任务列表。
#[derive(Serialize, Clone)]
pub struct AutoUnifyResult {
    pub ok: bool,
    pub target_uid: String,
    pub target_label: String,
    pub updated_rows: usize,
    pub updated_space_rows: usize,
    /// `ok = false` 时的失败原因；成功时为 null。
    pub error: Option<String>,
}

fn account_label_for(uid: &str) -> String {
    client_compat::hub_dir()
        .ok()
        .map(|d| profile::ProfileStore::load(&d.join("profiles.json")))
        .and_then(|s| s.profiles.get(uid).map(|p| p.label().to_string()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uid.chars().take(8).collect())
}

/// 客户端登录新账号成功后，把本地任务和分组自动归集到当前账号名下。
///
/// 已经归集过、没有可归集的本地会话或数据库还没建立时返回 `Ok(None)`，不打扰界面。
/// 和手动切号/同步共用 `SWITCH_RUNNING`，由调用方先拿锁。
fn auto_unify_after_login(
    target_uid: &str,
) -> Result<Option<task_unify::UnifyReport>, String> {
    let db = db_path()?;
    let (_, ownership_path, backup_dir) = daemon::hub_paths().map_err(|e| e.to_string())?;
    task_unify::unify_after_login(&db, &ownership_path, target_uid, &backup_dir)
        .map_err(|e| e.to_string())
}

/// 无感登录（OAuth）状态：只存内存，10 分钟过期。
#[derive(Clone)]
struct OAuthPending {
    login_id: String,
    state: String,
    auth_url: String,
    expires_at: i64,
}

static OAUTH_PENDING: std::sync::Mutex<Option<OAuthPending>> = std::sync::Mutex::new(None);
static OAUTH_POLL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const OAUTH_TIMEOUT_SECS: i64 = 600;

#[derive(Serialize, Clone)]
pub struct OAuthStartOut {
    pub login_id: String,
    pub verification_uri: String,
    pub expires_in: u64,
}

#[derive(Serialize, Clone)]
pub struct OAuthAdded {
    pub uid: String,
    pub nickname: String,
    pub label: String,
    /// 非致命提醒（例如客户端未登录 / 无 at-rest 密钥）。
    pub warning: Option<String>,
}

#[derive(Serialize)]
pub struct OAuthPollOut {
    /// pending | done | error
    pub status: String,
    pub account: Option<OAuthAdded>,
    pub error: Option<String>,
}

fn open_browser_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map_err(|e| format!("打开浏览器失败：{e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("打开浏览器失败：{e}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("打开浏览器失败：{e}"))?;
    }
    Ok(())
}

fn validate_oauth_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    let Some(rest) = u.strip_prefix("https://") else {
        return Err("授权地址不是 HTTPS，已拒绝打开".into());
    };
    let host = rest.split('/').next().unwrap_or("");
    if host == "www.workbuddy.cn" || host == "workbuddy.cn" {
        Ok(())
    } else {
        Err("授权地址不是 WorkBuddy 官方域名，已拒绝打开".into())
    }
}

fn oauth_clear_pending(login_id: &str) {
    let mut slot = OAUTH_PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().map(|p| p.login_id == login_id).unwrap_or(false) {
        *slot = None;
    }
}

fn oauth_start_blocking() -> Result<OAuthStartOut, String> {
    let started = hub_core::oauth_login::request_state().map_err(|e| e.to_string())?;
    let url = started.auth_url.trim().to_string();
    validate_oauth_url(&url)?;
    let login_id = started.state.clone();
    let now = hub_core::now_secs();
    {
        let mut slot = OAUTH_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(OAuthPending {
            login_id: login_id.clone(),
            state: started.state,
            auth_url: url.clone(),
            expires_at: now + OAUTH_TIMEOUT_SECS,
        });
    }
    if let Err(e) = open_browser_url(&url) {
        oauth_clear_pending(&login_id);
        return Err(e);
    }
    Ok(OAuthStartOut {
        login_id,
        verification_uri: url,
        expires_in: OAUTH_TIMEOUT_SECS as u64,
    })
}

fn save_oauth_completion(
    c: &hub_core::oauth_login::OAuthCompletion,
) -> Result<OAuthAdded, String> {
    let uid = c
        .account
        .get("uid")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "登录响应里没有账号 uid".to_string())?
        .to_string();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|_| hub_core::now_secs() * 1000);
    let current_doc = client_compat::auth_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let mut doc = hub_core::oauth_login::build_auth_document(
        &c.token,
        &c.account,
        c.snapshot.as_deref(),
        current_doc.as_ref(),
        now_ms,
    );
    let auth = doc.get("auth").cloned().unwrap_or(serde_json::Value::Null);
    let access = auth
        .get("accessToken")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let refresh = auth
        .get("refreshToken")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_at = auth
        .get("expiresAt")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let refresh_expires_at = auth
        .get("refreshExpiresAt")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let domain = auth
        .get("domain")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let logged_in_now = client_compat::auth_file().is_some();

    let mut warnings: Vec<String> = Vec::new();
    match account_client_key_force() {
        Some(key) => {
            hub_core::oauth_login::encrypt_auth_document(&mut doc, &key)
                .map_err(|e| format!("封装登录凭据失败：{e}"))?;
        }
        None => warnings.push("未取得客户端 at-rest 密钥，新账号已保存，但可能无法切号".into()),
    }
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    hub_core::account_store::save_snapshot(&dir, &uid, &doc).map_err(|e| e.to_string())?;
    if let Ok(hub) = client_compat::hub_dir() {
        let profiles_path = hub.join("profiles.json");
        if let Some(profile) = hub_core::oauth_login::profile_from_account(&c.account, hub_core::now_secs()) {
            let _ = hub_core::profile::ProfileStore::update(&profiles_path, |store| {
                store.profiles.insert(uid.clone(), profile);
                Ok(())
            });
        }
    }
    if !access.is_empty() && !refresh.is_empty() {
        let _ = hub_core::vault::put(hub_core::vault::VaultToken {
            uid: uid.clone(),
            domain,
            expires_at: expires_at / 1000,
            refresh_expires_at: refresh_expires_at / 1000,
            access_token: access,
            refresh_token: refresh,
            saved_at: hub_core::now_secs(),
        });
    }
    clear_stale_auth_marks(&uid);
    if !logged_in_now {
        warnings.push("客户端当前未登录，账号已加入列表；请先在 WorkBuddy 登录一次后再切换".into());
    }
    let nickname = c
        .account
        .get("nickname")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(OAuthAdded {
        label: account_label_for(&uid),
        uid,
        nickname,
        warning: if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("；"))
        },
    })
}

fn oauth_poll_blocking(
    app: &tauri::AppHandle,
    login_id: &str,
) -> Result<OAuthPollOut, String> {
    use tauri::Emitter;
    let _serial = OAUTH_POLL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pending = {
        let mut slot = OAUTH_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(p) if p.login_id == login_id => {
                if hub_core::now_secs() > p.expires_at {
                    *slot = None;
                    return Err("登录请求已超时，请重新点击「登录新账号」".into());
                }
                p.clone()
            }
            _ => return Err("登录请求不存在或已过期，请重新点击「登录新账号」".into()),
        }
    };
    match hub_core::oauth_login::poll_once(&pending.state) {
        Err(e) => Err(format!("查询登录状态失败：{e}")),
        Ok(hub_core::oauth_login::OAuthPoll::Pending) => Ok(OAuthPollOut {
            status: "pending".into(),
            account: None,
            error: None,
        }),
        Ok(hub_core::oauth_login::OAuthPoll::Failed(msg)) => {
            oauth_clear_pending(login_id);
            Ok(OAuthPollOut {
                status: "error".into(),
                account: None,
                error: Some(msg),
            })
        }
        Ok(hub_core::oauth_login::OAuthPoll::Ready(c)) => match save_oauth_completion(&c) {
            Ok(added) => {
                oauth_clear_pending(login_id);
                let _ = app.emit("accounts-updated", "");
                Ok(OAuthPollOut {
                    status: "done".into(),
                    account: Some(added),
                    error: None,
                })
            }
            Err(e) => {
                oauth_clear_pending(login_id);
                Ok(OAuthPollOut {
                    status: "error".into(),
                    account: None,
                    error: Some(format!("登录成功，但保存账号失败：{e}")),
                })
            }
        },
    }
}

#[tauri::command]
async fn oauth_start() -> Result<OAuthStartOut, String> {
    on_blocking(oauth_start_blocking).await
}

#[tauri::command]
async fn oauth_poll(app: tauri::AppHandle, login_id: String) -> Result<OAuthPollOut, String> {
    on_blocking(move || oauth_poll_blocking(&app, &login_id)).await
}

#[tauri::command]
fn oauth_open(login_id: String) -> Result<(), String> {
    let url = {
        let slot = OAUTH_PENDING.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(p) if p.login_id == login_id => p.auth_url.clone(),
            _ => return Err("登录请求不存在或已过期".into()),
        }
    };
    validate_oauth_url(&url)?;
    open_browser_url(&url)
}

#[tauri::command]
fn oauth_cancel(login_id: String) -> Result<(), String> {
    oauth_clear_pending(&login_id);
    Ok(())
}

/// 每日备份令牌保活的持久化状态（不含令牌本身）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TokenRefreshRecord {
    #[serde(default)]
    day: String,
    #[serde(default)]
    at: i64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    expires_at: i64,
    #[serde(default)]
    refresh_expires_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TokenRefreshState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    accounts: std::collections::BTreeMap<String, TokenRefreshRecord>,
}

impl TokenRefreshState {
    fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &std::path::Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(body) = serde_json::to_string_pretty(self) {
            let _ = hub_core::fs_atomic::write_atomic(path, body.as_bytes());
        }
    }
}

/// 每天一次：给**非当前账号**的备份刷新 refresh token，并加密写回账号存档。
///
/// 安全约束（WorkDaddy issue #23 的教训）：
/// - 当前账号由官方客户端自己刷新，hub 绝不主动刷新它；
/// - 切片前再看一眼当前 uid（用户可能在客户端里登录/切号）；
/// - 批次进行期间置 TOKEN_REFRESH_RUNNING，switch 会等待批次结束再写当前账号；
/// - 只在拿到客户端 at-rest 密钥（能重新封装）时执行；
/// - 刷新失败不覆盖旧凭据，也不清掉旧令牌。
fn token_keepalive_once(handle: &tauri::AppHandle) {
    use tauri::Emitter;
    let Ok(_guard) = BusyGuard::acquire(&TOKEN_REFRESH_RUNNING, "正在刷新其它账号的令牌") else {
        return;
    };
    if SWITCH_RUNNING.load(Ordering::SeqCst) {
        return;
    }
    let Some(key) = account_client_key() else {
        return;
    };
    let Ok(dir) = client_compat::accounts_dir() else {
        return;
    };
    let Ok(accounts) = account_store::load(&dir) else {
        return;
    };
    let Ok(hub) = client_compat::hub_dir() else {
        return;
    };
    let state_path = hub.join("token-refresh-state.json");
    let mut state = TokenRefreshState::load(&state_path);
    state.version = 1;
    let now = hub_core::now_secs();
    let today = hub_core::format_date(now);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|_| now * 1000);
    let current_uid = || {
        client_compat::auth_file()
            .and_then(|p| switch_engine::current_uid(&p).ok())
            .filter(|u| !u.trim().is_empty())
    };
    let mut changed = false;
    let mut any_ok = false;
    let mut current = current_uid();
    for a in &accounts {
        if current.as_deref() == Some(a.uid.as_str()) {
            continue;
        }
        let rec = state.accounts.get(&a.uid).cloned().unwrap_or_default();
        if rec.ok && rec.day == today {
            continue;
        }
        if !rec.ok && rec.at > 0 && now - rec.at < 6 * 3600 {
            continue;
        }
        if a.refresh_expires_at <= now {
            continue;
        }
        // 用户可能刚在客户端里登录了另一个账号：每次请求前重读当前 uid，
        // 绝不刷新刚成为当前账号的那一份。
        current = current_uid();
        if current.as_deref() == Some(a.uid.as_str()) {
            continue;
        }
        let short = &a.uid[..a.uid.len().min(8)];
        match hub_core::token_refresh::refresh_account(a, &key, now_ms) {
            Ok(r) => {
                state.accounts.insert(
                    a.uid.clone(),
                    TokenRefreshRecord {
                        day: today.clone(),
                        at: now,
                        ok: true,
                        error: String::new(),
                        expires_at: r.expires_at / 1000,
                        refresh_expires_at: r.refresh_expires_at / 1000,
                    },
                );
                changed = true;
                any_ok = true;
                clear_stale_auth_marks(&a.uid);
                eprintln!("[token-keepalive] 已刷新备份账号 {short} 的令牌");
            }
            Err(e) => {
                let msg: String = e.to_string().chars().take(200).collect();
                state.accounts.insert(
                    a.uid.clone(),
                    TokenRefreshRecord {
                        day: today.clone(),
                        at: now,
                        ok: false,
                        error: msg.clone(),
                        expires_at: a.expires_at,
                        refresh_expires_at: a.refresh_expires_at,
                    },
                );
                changed = true;
                eprintln!("[token-keepalive] 刷新备份账号 {short} 失败：{msg}");
            }
        }
    }
    if changed {
        state.save(&state_path);
    }
    if any_ok {
        let _ = handle.emit("accounts-updated", "");
    }
}

#[derive(Serialize)]
pub struct ProbeOut {
    exe: Option<String>,
    auth_file: Option<String>,
    data_root: String,
    db_ok: bool,
    accounts_dir: String,
    at_rest_key_id: Option<String>,
    /// hub 自己保存的明文令牌副本数量（无密钥时签到/积分靠它）
    vault_tokens: usize,
}


const ERR_NO_LOGIN: &str = "NO_LOGIN:";
const ERR_EXPIRED: &str = "EXPIRED:";

fn no_login() -> String {
    format!("{ERR_NO_LOGIN}客户端未登录，请先在 WorkBuddy 客户端登录至少一个账号")
}

fn expired(uid: &str) -> String {
    let short = &uid[..uid.len().min(8)];
    format!("{ERR_EXPIRED}账号 {short} 的凭据已过期，请先在客户端重新登录")
}

/// 把阻塞逻辑丢到 Tauri 的阻塞线程池。
///
/// 同步的 `#[tauri::command]` 会在 WebView2 的 IPC 回调（主线程）里内联执行，
/// 中间任何 sleep / 子进程等待都会让窗口「未响应」，进度事件也发不出去。
async fn on_blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("后台任务异常退出：{e}"))?
}

static SWITCH_RUNNING: AtomicBool = AtomicBool::new(false);
/// 后台正在给非当前账号做 refresh token 保活。切号前必须等它结束，
/// 避免刚写入的新当前账号同时又在本机被后台轮换。
static TOKEN_REFRESH_RUNNING: AtomicBool = AtomicBool::new(false);

/// 切号 / 归集互斥。Drop 释放，闭包 panic 也不会把锁留在手里。
struct BusyGuard(&'static AtomicBool);

impl BusyGuard {
    fn acquire(flag: &'static AtomicBool, msg: &str) -> Result<Self, String> {
        if flag.swap(true, Ordering::SeqCst) {
            Err(msg.to_string())
        } else {
            Ok(Self(flag))
        }
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn match_account<'a>(
    accounts: &'a [account_store::Account],
    target: &str,
) -> Result<&'a account_store::Account, String> {
    let hits: Vec<_> = accounts
        .iter()
        .filter(|a| a.uid.starts_with(target))
        .collect();
    match hits.len() {
        0 => Err(format!("找不到 uid 以 {target} 开头的账号")),
        1 => Ok(hits[0]),
        _ => Err(format!("{target} 匹配到多个账号，请写长一点")),
    }
}

/// 客户端登录态。永不抛错，前端可以安全地放进 Promise.all。
#[derive(Serialize)]
pub struct AuthState {
    logged_in: bool,
    current_uid: Option<String>,
    auth_file: Option<String>,
    /// no_auth_file / empty_uid / unreadable
    reason: Option<&'static str>,
}

#[tauri::command]
fn auth_state() -> AuthState {
    let Some(path) = client_compat::auth_file() else {
        return AuthState {
            logged_in: false,
            current_uid: None,
            auth_file: None,
            reason: Some("no_auth_file"),
        };
    };
    let file = Some(path.display().to_string());
    match switch_engine::current_uid(&path) {
        Ok(uid) if !uid.trim().is_empty() => AuthState {
            logged_in: true,
            current_uid: Some(uid),
            auth_file: file,
            reason: None,
        },
        Ok(_) => AuthState {
            logged_in: false,
            current_uid: None,
            auth_file: file,
            reason: Some("empty_uid"),
        },
        Err(_) => AuthState {
            logged_in: false,
            current_uid: None,
            auth_file: file,
            reason: Some("unreadable"),
        },
    }
}

fn db_path() -> Result<std::path::PathBuf, String> {
    let root = client_compat::data_root().map_err(|e| e.to_string())?;
    Ok(root.join("workbuddy.db"))
}

/// 新登录的账号在「能读到密钥」时顺手存一份明文副本。
///
/// 这样以后客户端升级到 5.12（不再提供密钥），签到/积分/导出还能靠副本继续跑。
/// 读不到密钥就静默跳过，不影响登录本身。
fn seed_vault(uid: &str) {
    // 以最新存档为准：只有存档里的令牌比副本新时才覆盖，绝不拿旧副本回写。
    // 同步后清掉旧令牌造成的「登录失效」标记。
    let _ = sync_vault_from_archive(uid);
    clear_stale_auth_marks(uid);
}

/// 忘记某个账号基于旧令牌产生的失败缓存。
///
/// 重新登录或令牌刷新后调用：旧的「登录态已失效」签到记录与 credits 标记
/// 必须清掉，否则界面会一直显示过期，直到 6 小时退避结束或下一次后台刷新。
fn clear_stale_auth_marks(uid: &str) {
    // 签到：当天（或任何日期）的凭据类错误记录直接移除，让下一轮立即重试。
    if let Ok(path) = checkin_store_path() {
        let has_stale = checkin::CheckinStore::load(&path)
            .records
            .get(uid)
            .map(|r| r.state == "error" && checkin::is_auth_failure(&r.message))
            .unwrap_or(false);
        if has_stale {
            let _ = checkin::CheckinStore::update(&path, |store| {
                store.records.remove(uid);
                Ok(())
            });
        }
    }
    // 积分：valid=false 是基于旧令牌的 401 标记。清除后下一轮刷新会重新判断。
    if let Ok(path) = credits_store_path() {
        let has_stale = credit::CreditStore::load(&path)
            .credits
            .get(uid)
            .map(|c| !c.valid)
            .unwrap_or(false);
        if has_stale {
            let _ = credit::CreditStore::update(&path, |store| {
                store.credits.remove(uid);
                Ok(())
            });
        }
    }
}

/// 从存档同步当前账号到 hub 副本，并清掉旧令牌造成的失效标记。
///
/// 用于客户端登录/刷新令牌后（mtime 变化）以及重新登录后的恢复路径。
/// 返回同步的 uid（若有）。
fn sync_vault_from_archive(uid: &str) -> bool {
    let Some(exe) = client_compat::find_exe() else {
        return false;
    };
    if !client_compat::can_probe_secret(&exe) {
        return false;
    }
    let Ok(secret) = client_compat::at_rest_secret_force(&exe) else {
        return false;
    };
    let key = AtRestKey::from_secret(&secret);
    let Ok(dir) = client_compat::accounts_dir() else {
        return false;
    };
    let Ok(list) = account_store::load(&dir) else {
        return false;
    };
    let Some(a) = list.iter().find(|a| a.uid == uid) else {
        return false;
    };
    match a.sync_vault(&key) {
        Ok(changed) => {
            clear_stale_auth_marks(uid);
            changed
        }
        Err(_) => false,
    }
}

/// 同步账号库：把客户端当前登录的账号存一份，并把旧版 DSH 里没有的存档导进来。
#[tauri::command]
fn sync_accounts() -> Result<SyncAccountsOut, String> {
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let current = match client_compat::auth_file() {
        Some(auth) => account_store::save_current(&auth, &dir).map_err(|e| e.to_string())?,
        None => None,
    };
    if let Some(uid) = &current {
        // 保存到存档后立刻同步到 hub 令牌副本并清掉旧令牌的失效标记，
        // 这样用户刚在客户端重新登录完，切回 hub 就能看到新鲜状态。
        seed_vault(uid);
    }
    let imported = match client_compat::legacy_accounts_dir() {
        Ok(dsh) => account_store::import_from_dsh(&dsh, &dir).map_err(|e| e.to_string())?,
        Err(_) => 0,
    };
    Ok(SyncAccountsOut { current, imported })
}

#[tauri::command]
async fn probe() -> Result<ProbeOut, String> {
    on_blocking(probe_blocking).await
}

fn probe_blocking() -> Result<ProbeOut, String> {
    let root = client_compat::data_root().map_err(|e| e.to_string())?;
    let accounts_dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;

    // 取密钥会启动一个短命的 Node 进程，放在这里只为在界面上显示 keyId；
    // 失败不影响其它功能。
    let exe = client_compat::find_exe();
    let at_rest_key_id = exe
        .as_deref()
        // 不是 Electron 就别试了：跑一次只会把客户端窗口叫到前台
        .filter(|path| client_compat::can_probe_secret(path))
        .and_then(|path| client_compat::at_rest_secret(path).ok())
        .map(|s| AtRestKey::from_secret(&s).key_id().to_string());

    Ok(ProbeOut {
        exe: exe.map(|p| p.display().to_string()),
        auth_file: client_compat::auth_file().map(|p| p.display().to_string()),
        data_root: root.display().to_string(),
        db_ok: db_path().map(|p| p.is_file()).unwrap_or(false),
        accounts_dir: accounts_dir.display().to_string(),
        at_rest_key_id,
        vault_tokens: hub_core::vault::count(),
    })
}

#[tauri::command]
fn list_tasks() -> Result<Vec<task_index::TaskRow>, String> {
    let db = db_path()?;
    task_index::load_tasks(&db).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_accounts() -> Result<Vec<account_store::AccountSummary>, String> {
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    Ok(accounts.iter().map(|a| a.summary()).collect())
}

/// 检查更新。**永远返回成功**：网络问题写进 `error` 字段，
/// 界面按「提示一句」处理，绝不影响其它功能。
#[tauri::command]
async fn check_update() -> Result<hub_core::update::UpdateInfo, String> {
    on_blocking(|| Ok(hub_core::update::check_lenient(env!("CARGO_PKG_VERSION")))).await
}

/// 打开本项目的发布页（只允许 GitHub 上的本项目地址）。
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    let link = validate_release_url(url.trim())?;
    // 使用系统 ShellExecute 直接打开，不经过 cmd.exe，杜绝元字符解释。
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", &link])
            .spawn()
            .map_err(|e| format!("打开浏览器失败：{e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&link)
            .spawn()
            .map_err(|e| format!("打开浏览器失败：{e}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&link)
            .spawn()
            .map_err(|e| format!("打开浏览器失败：{e}"))?;
    }
    Ok(())
}

/// 只允许打开本项目 GitHub 上固定域名 + 固定仓库路径的链接。
///
/// 旧实现只做字符串前缀判断：`https://github.com/ddGuo/workbuddy-hub-xxx`
/// 之类的其它仓库也能通过；而且经 `cmd /C start` 解释存在命令元字符风险。
fn validate_release_url(link: &str) -> Result<String, String> {
    let allowed_hosts = ["github.com/ddGuo/workbuddy-hub", "api.github.com/repos/ddGuo/workbuddy-hub"];
    for base in allowed_hosts {
        if let Some(rest) = link.strip_prefix("https://").and_then(|s| s.strip_prefix(base)) {
            // 前缀之后必须是结尾、/、? 或 #，不能匹配到 workbuddy-hub-evil 这类别的仓库。
            let boundary_ok = rest.is_empty()
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#');
            // 只允许正常 URL 字符（RFC 3986 保留/未保留字符），拒绝空白、控制字符、
            // 非 ASCII、反斜杠、以及 shell 元字符 $ ` ' " ( ) 等。
            let safe_chars = rest.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '-' | '.' | '_' | '~' | '/' | '?' | '=' | '&' | '#' | ':' | '+')
            });
            // 路径层数限制在本项目发布页常见深度内（/releases/tag/v0.1.31、/releases/latest）。
            let depth_ok = rest.trim_start_matches(['/', '?', '#']).matches('/').count() <= 4;
            if boundary_ok && safe_chars && depth_ok {
                return Ok(link.to_string());
            }
        }
    }
    Err("只允许打开本项目的 GitHub 仓库或发布页".into())
}

/// 手动指定客户端可执行文件。
///
/// 5.12 起客户端外面套了激活器，自动探测可能只找到外壳；
/// 用户在界面上选中真正的主程序后存进 `~/.workbuddy-hub/config.json`。
#[tauri::command]
async fn set_client_exe(path: String) -> Result<String, String> {
    on_blocking(move || {
        let exe = std::path::PathBuf::from(path.trim());
        if !exe.is_file() {
            return Err(format!("文件不存在：{}", exe.display()));
        }
        client_compat::set_configured_exe(&exe).map_err(|e| e.to_string())?;
        match client_compat::at_rest_secret_force(&exe) {
            Ok(secret) => {
                let key = AtRestKey::from_secret(&secret);
                Ok(format!("已设置客户端：{}（密钥可读，keyId={}）", exe.display(), key.key_id()))
            }
            Err(e) => Err(format!("路径已保存，但读密钥仍失败：{e}")),
        }
    })
    .await
}

/// 删除本机账号存档。当前正在使用的账号不允许删。
#[tauri::command]
async fn delete_account(app: tauri::AppHandle, uid: String) -> Result<(), String> {
    on_blocking(move || delete_account_blocking(&app, &uid)).await
}

fn delete_account_blocking(app: &tauri::AppHandle, uid: &str) -> Result<(), String> {
    use tauri::Emitter;

    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    if let Some(auth) = client_compat::auth_file() {
        if let Ok(current) = switch_engine::current_uid(&auth) {
            if current == uid {
                return Err("当前正在使用的账号不能删除，请先切换到别的账号".into());
            }
        }
    }
    account_store::delete_account(&dir, uid).map_err(|e| e.to_string())?;
    // 存档删除后，hub 自己的令牌副本与对应的显示缓存也不应再保留。
    let _ = hub_core::vault::remove(uid);
    if let Ok(path) = credits_store_path() {
        let mut store = credit::CreditStore::load(&path);
        if store.credits.remove(uid).is_some() {
            let _ = store.save(&path);
        }
    }
    if let Ok(path) = checkin_store_path() {
        let mut store = checkin::CheckinStore::load(&path);
        if store.records.remove(uid).is_some() {
            let _ = store.save(&path);
        }
    }
    let _ = app.emit("accounts-updated", "");
    Ok(())
}

#[tauri::command]
fn current_uid() -> Result<String, String> {
    let path = client_compat::auth_file().ok_or_else(no_login)?;
    switch_engine::current_uid(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_client() -> Result<(), String> {
    let exe = client_compat::find_exe().ok_or("找不到 WorkBuddy.exe")?;
    Command::new(exe)
        .spawn()
        .map_err(|e| format!("启动客户端失败：{e}"))?;
    Ok(())
}

#[tauri::command]
fn open_folder(path: String) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("路径为空".into());
    }
    if !std::path::Path::new(&path).exists() {
        return Err(format!("路径不存在：{path}"));
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开目录失败：{e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开目录失败：{e}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开目录失败：{e}"))?;
    }
    Ok(())
}

/// 生成切号计划。纯只读，不写任何文件。
#[tauri::command]
async fn switch_plan(target: String) -> Result<switch_engine::SwitchPlan, String> {
    on_blocking(move || switch_plan_blocking(&target)).await
}

fn switch_plan_blocking(target: &str) -> Result<switch_engine::SwitchPlan, String> {
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let account = match_account(&accounts, target)?;

    // 先判登录态与有效期，别等用户确认完、客户端都退了才发现不可用
    let auth = client_compat::auth_file().ok_or_else(no_login)?;
    if account.refresh_expires_at <= hub_core::now_secs() {
        return Err(expired(&account.uid));
    }

    let current = switch_engine::current_uid(&auth).map_err(|e| e.to_string())?;
    let tasks = task_index::load_tasks(&db_path()?).map_err(|e| e.to_string())?;
    Ok(switch_engine::plan(account, &current, &tasks))
}

/// 归集计划：把多少条会话改到目标账号名下。纯只读。
#[tauri::command]
async fn unify_plan(target: Option<String>) -> Result<task_unify::UnifyPlan, String> {
    on_blocking(move || unify_plan_blocking(target)).await
}

fn unify_plan_blocking(target: Option<String>) -> Result<task_unify::UnifyPlan, String> {
    let db = db_path()?;
    let (_, ownership_path, _) = daemon::hub_paths().map_err(|e| e.to_string())?;
    let ownership = task_unify::Ownership::load(&ownership_path).map_err(|e| e.to_string())?;
    let target_uid = resolve_target_uid(target)?;
    task_unify::plan(&db, &ownership, &target_uid).map_err(|e| e.to_string())
}

/// 执行归集。会写数据库，写前自动做在线快照。
#[tauri::command]
async fn unify_apply(target: Option<String>) -> Result<task_unify::UnifyReport, String> {
    on_blocking(move || unify_apply_blocking(target)).await
}

fn unify_apply_blocking(target: Option<String>) -> Result<task_unify::UnifyReport, String> {
    let _guard = BusyGuard::acquire(&SWITCH_RUNNING, "正在切换或同步，请稍候")?;
    let db = db_path()?;
    let (_, ownership_path, backup_dir) = daemon::hub_paths().map_err(|e| e.to_string())?;
    let target_uid = resolve_target_uid(target)?;
    task_unify::unify(&db, &ownership_path, &target_uid, &backup_dir, false)
        .map_err(|e| e.to_string())
}

/// 按原始归属表恢复。
#[tauri::command]
async fn unify_rollback() -> Result<usize, String> {
    on_blocking(unify_rollback_blocking).await
}

fn unify_rollback_blocking() -> Result<usize, String> {
    let _guard = BusyGuard::acquire(&SWITCH_RUNNING, "正在切换或同步，请稍候")?;
    let db = db_path()?;
    let (_, ownership_path, backup_dir) = daemon::hub_paths().map_err(|e| e.to_string())?;
    task_unify::rollback(&db, &ownership_path, &backup_dir).map_err(|e| e.to_string())
}

/// 当前归集状态。
#[tauri::command]
fn unify_status() -> Result<task_unify::Ownership, String> {
    let (_, ownership_path, _) = daemon::hub_paths().map_err(|e| e.to_string())?;
    task_unify::status(&ownership_path).map_err(|e| e.to_string())
}

/// 读取一个会话的正文预览。
#[tauri::command]
async fn session_detail(id: String) -> Result<transcript::Transcript, String> {
    on_blocking(move || session_detail_blocking(&id)).await
}

fn session_detail_blocking(id: &str) -> Result<transcript::Transcript, String> {
    let tasks = task_index::load_tasks(&db_path()?).map_err(|e| e.to_string())?;
    let task = tasks
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| format!("任务列表里没有 {id}"))?;
    let projects = client_compat::data_root()
        .map_err(|e| e.to_string())?
        .join("projects");
    let path = transcript::find_session_file(&projects, &id, &task.cwd)
        .ok_or_else(|| format!("找不到会话正文：{}", projects.display()))?;
    transcript::parse(&path).map_err(|e| format!("解析会话失败：{e}"))
}

/// 扫描最近的限流信号（只读，不改冷却表）。
#[tauri::command]
async fn scan_limits() -> Result<Vec<rate_limit::LimitSignal>, String> {
    on_blocking(scan_limits_blocking).await
}

fn scan_limits_blocking() -> Result<Vec<rate_limit::LimitSignal>, String> {
    let tasks = task_index::load_tasks(&db_path()?).map_err(|e| e.to_string())?;
    let projects = client_compat::data_root()
        .map_err(|e| e.to_string())?
        .join("projects");
    let (runtime_path, _, _) = daemon::hub_paths().map_err(|e| e.to_string())?;
    let mut state = daemon::RuntimeState::load(&runtime_path);
    // 用一份临时状态扫，避免把界面上的「看一眼」变成「已处理」
    state.handled.clear();
    let mut signals = daemon::scan(&tasks, &projects, &mut state);

    // 切号时任务会被归集到新账号，旧限流不该算到新账号头上：
    // 按「消息时间当时是谁在线」重新归属，而不是丢弃。
    if let Some(auth) = client_compat::auth_file() {
        let _ = auth_seen::refresh(&auth);
        if let Ok(path) = auth_seen::path() {
            let history = auth_seen::load(&path);
            for sig in &mut signals {
                if let Some(uid) = history.owner_at(sig.detected_at) {
                    sig.uid = uid;
                }
            }
        }
    }
    Ok(signals)
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "WorkBuddyHub";

/// 同一时间只允许一轮签到：调度线程和用户点「立即签到」可能撞在一起。
static CHECKIN_RUNNING: AtomicBool = AtomicBool::new(false);

fn checkin_store_path() -> Result<std::path::PathBuf, String> {
    let hub = client_compat::hub_dir().map_err(|e| e.to_string())?;
    Ok(hub.join("checkin.json"))
}

/// 逐账号签到。已经签过的直接跳过，不再打接口。
///
/// `only` 给定时只处理匹配的账号（界面上单个账号补签）。
fn run_checkins(
    app: Option<&tauri::AppHandle>,
    only: Option<String>,
    force: bool,
) -> Result<checkin::CheckinStore, String> {
    use tauri::Emitter;

    if CHECKIN_RUNNING.swap(true, Ordering::SeqCst) {
        return Err("正在签到，请稍候".into());
    }
    let result = (|| -> Result<checkin::CheckinStore, String> {
        let path = checkin_store_path()?;
        let snapshot = checkin::CheckinStore::load(&path);
        let today = hub_core::format_date(hub_core::now_secs());

        // 5.12 之后可能拿不到密钥：此时退回 hub 自己的令牌副本，所以找不到 exe
        // 或取密钥失败都不应阻断整轮签到。
        let key = client_compat::find_exe()
            .and_then(|exe| {
                if force {
                    client_compat::at_rest_secret_force(&exe)
                } else {
                    client_compat::at_rest_secret(&exe)
                }
                .ok()
            })
            .map(|secret| AtRestKey::from_secret(&secret));
        let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
        let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;

        let mut claimed = 0usize;
        let mut already = 0usize;
        let mut failed = 0usize;
        // 本轮各账号的结果先放这里，最后在锁内一次性合并进最新存储。
        let mut results: Vec<checkin::CheckinRecord> = Vec::new();

        for a in &accounts {
            if let Some(f) = only.as_deref() {
                if !a.uid.starts_with(f) {
                    continue;
                }
            }
            // 已签过的账号也要拉一次状态：剩余积分会随使用变化，列表要显示最新值。
            // 只有「今天失败过」的账号在 6 小时内不重试（手动点击除外）。
            if let Some(r) = snapshot.records.get(&a.uid) {
                // 凭据类失败不适用 6 小时退避：重新登录/刷新令牌后应该立刻重试。
                // 注意不能只找 "401"：旧版本会把 401 改写成不含状态码的中文文案。
                if !force
                    && r.date == today
                    && r.state == "error"
                    && !checkin::is_auth_failure(&r.message)
                    && hub_core::now_secs() - r.updated_at < 6 * 3600
                {
                    failed += 1;
                    continue;
                }
            }
            if a.refresh_expires_at <= hub_core::now_secs() {
                // 存档已过期：同样计入失败（不再静默跳过，摘要才准确）。
                failed += 1;
                continue;
            }
            if let Some(app) = app {
                let _ = app.emit("checkin-progress", format!("正在签到 {}", &a.uid[..8.min(a.uid.len())]));
            }
            let token = match a.access_token_any(key.as_ref()) {
                Ok(t) => t,
                Err(e) => {
                    failed += 1;
                    results.push(
                        checkin::CheckinRecord {
                            uid: a.uid.clone(),
                            date: today.clone(),
                            state: "error".into(),
                            credit: 0,
                            streak_days: 0,
                            total_credits: -1,
                            message: format!("读取令牌失败：{e}"),
                            updated_at: hub_core::now_secs(),
                        },
                    );
                    continue;
                }
            };
            let creds = checkin::Credentials {
                token: &token,
                uid: &a.uid,
                domain: &a.domain,
            };
            let mut rec = checkin::check_and_claim(&creds, &today);
            if rec.state == "error" {
                let lower = rec.message.to_lowercase();
                if rec.message.contains("401")
                    || lower.contains("unauthorized")
                    || rec.message.contains("登录态已失效")
                {
                    rec.message = if a.expires_at <= hub_core::now_secs()
                        && a.refresh_expires_at > hub_core::now_secs()
                    {
                        "访问令牌已过期，切回该账号时客户端会自动续期".into()
                    } else {
                        "登录态已失效，请重新登录该账号".into()
                    };
                }
            }
            match rec.state.as_str() {
                "claimed" => claimed += 1,
                "already" => already += 1,
                "inactive" => {}
                _ => failed += 1,
            }
            results.push(rec);
        }

        let last_run = hub_core::now_secs();
        let last_summary = if failed > 0 {
            format!("新签 {claimed} · 已签 {already} · 失败 {failed}")
        } else {
            format!("新签 {claimed} · 已签 {already}")
        };
        // 重新读最新的 auto/其它记录，只并入本轮结果，不覆盖期间别的线程写入。
        let store = checkin::CheckinStore::update(&path, |latest| {
            for rec in &results {
                latest.records.insert(rec.uid.clone(), rec.clone());
            }
            latest.last_run = last_run;
            latest.last_summary = last_summary.clone();
            Ok(latest.clone())
        })
        .map_err(|e| e.to_string())?;
        if let Some(app) = app {
            let _ = app.emit("checkin-updated", &store);
        }
        Ok(store)
    })();

    CHECKIN_RUNNING.store(false, Ordering::SeqCst);
    result
}

fn credits_store_path() -> Result<std::path::PathBuf, String> {
    let hub = client_compat::hub_dir().map_err(|e| e.to_string())?;
    Ok(hub.join("credits.json"))
}

#[derive(Serialize)]
pub struct ImportOut {
    imported: usize,
    skipped: usize,
    /// 没有客户端密钥，只写进了 hub 的令牌副本（签到/积分可用，切号存档没变）
    vault_only: bool,
}

/// 把账号库里所有可用账号导出成一个密码加密的文件。
#[tauri::command]
async fn export_credentials(path: String, password: String) -> Result<usize, String> {
    on_blocking(move || export_credentials_blocking(&path, &password)).await
}

fn export_credentials_blocking(path: &str, password: &str) -> Result<usize, String> {
    // 导出只要有明文令牌就行：先看 hub 副本，再退回客户端密钥
    let key = account_client_key_force();
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let now = hub_core::now_secs();

    let mut payload = portable::ExportPayload::default();
    for a in &accounts {
        if a.refresh_expires_at <= now {
            continue;
        }
        let Ok((access, refresh)) = a.tokens(key.as_ref()) else {
            continue;
        };
        payload.accounts.push(portable::ExportedAccount {
            uid: a.uid.clone(),
            domain: a.domain.clone(),
            expires_at: a.expires_at,
            refresh_expires_at: a.refresh_expires_at,
            access_token: access,
            refresh_token: refresh,
        });
    }
    if payload.accounts.is_empty() {
        return Err("没有可导出的账号：令牌都读不出来，或者都已过期".into());
    }

    let text = portable::seal(&payload, password).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("写入文件失败：{e}"))?;
    Ok(payload.accounts.len())
}

/// 导入密码加密的凭据文件，用本机 at-rest 密钥重新封装后写入账号库。
#[tauri::command]
async fn import_credentials(
    app: tauri::AppHandle,
    path: String,
    password: String,
) -> Result<ImportOut, String> {
    on_blocking(move || import_credentials_blocking(&app, &path, &password)).await
}

fn import_credentials_blocking(
    app: &tauri::AppHandle,
    path: &str,
    password: &str,
) -> Result<ImportOut, String> {
    use tauri::Emitter;

    let text = std::fs::read_to_string(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let payload = portable::open(&text, password).map_err(|e| e.to_string())?;

    // 导入有两种模式：
    // - 有密钥：重新封装成客户端信封写进账号库（能切号）
    // - 没密钥（5.12）：只写 hub 的令牌副本（签到/积分/导出可用，不能切到该账号）
    let key = account_client_key_force();
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建账号库目录失败：{e}"))?;
    let existing = account_store::load(&dir).map_err(|e| e.to_string())?;

    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut vault_only = false;
    for acc in payload.accounts {
        let uid = acc.uid.trim();
        if uid.is_empty() || acc.access_token.trim().is_empty() || acc.refresh_token.trim().is_empty()
        {
            skipped += 1;
            continue;
        }
        let Some(key) = key.as_ref() else {
            // 没有密钥：只更新令牌副本
            hub_core::vault::put(hub_core::vault::VaultToken {
                uid: uid.to_string(),
                domain: acc.domain.clone(),
                expires_at: acc.expires_at,
                refresh_expires_at: acc.refresh_expires_at,
                access_token: acc.access_token.clone(),
                refresh_token: acc.refresh_token.clone(),
                saved_at: hub_core::now_secs(),
            })
            .map_err(|e| format!("写入令牌副本失败：{e}"))?;
            vault_only = true;
            imported += 1;
            continue;
        };

        // 本机已有更新的令牌就不要覆盖
        if let Some(old) = existing.iter().find(|a| a.uid == uid) {
            if old.refresh_expires_at >= acc.refresh_expires_at {
                skipped += 1;
                continue;
            }
        }

        // 有密钥时顺带写一份副本，之后客户端升级也能继续用
        let _ = hub_core::vault::put(hub_core::vault::VaultToken {
            uid: uid.to_string(),
            domain: acc.domain.clone(),
            expires_at: acc.expires_at,
            refresh_expires_at: acc.refresh_expires_at,
            access_token: acc.access_token.clone(),
            refresh_token: acc.refresh_token.clone(),
            saved_at: hub_core::now_secs(),
        });

        let access_env = hub_core::auth_crypto::encrypt_field(&acc.access_token, &key, None)
            .map_err(|e| format!("封装令牌失败：{e}"))?;
        let refresh_env = hub_core::auth_crypto::encrypt_field(&acc.refresh_token, &key, None)
            .map_err(|e| format!("封装令牌失败：{e}"))?;
        let doc = serde_json::json!({
            "account": { "uid": uid },
            "auth": {
                "accessToken": { "$wbEncrypted": 1, "envelope": access_env },
                "refreshToken": { "$wbEncrypted": 1, "envelope": refresh_env },
                "expiresAt": acc.expires_at,
                "refreshExpiresAt": acc.refresh_expires_at,
                "domain": acc.domain,
            }
        });
        let target = dir.join(format!("{uid}.json"));
        std::fs::write(&target, serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?)
            .map_err(|e| format!("写入账号库失败：{e}"))?;
        imported += 1;
    }

    if imported > 0 {
        let _ = app.emit("accounts-updated", "");
    }
    Ok(ImportOut {
        imported,
        skipped,
        vault_only,
    })
}

/// 用账号凭据 + 指定模型发一次最小请求，直接问服务端是否限流。
#[tauri::command]
async fn probe_model(uid: String, model: String) -> Result<model_probe::ProbeResult, String> {
    on_blocking(move || probe_model_blocking(&uid, &model)).await
}

fn probe_model_blocking(uid: &str, model: &str) -> Result<model_probe::ProbeResult, String> {
    let key = account_client_key_force();
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let account = accounts
        .iter()
        .find(|a| a.uid.starts_with(uid))
        .ok_or_else(|| format!("找不到 uid 以 {uid} 开头的账号"))?;
    if account.refresh_expires_at <= hub_core::now_secs() {
        return Err(expired(&account.uid));
    }
    let token = account
        .access_token_any(key.as_ref())
        .map_err(|e| e.to_string())?;
    let creds = checkin::Credentials {
        token: &token,
        uid: &account.uid,
        domain: &account.domain,
    };
    model_probe::probe(&creds, model).map_err(|e| e.to_string())
}

/// 剩余积分缓存（只读本地文件）。
#[tauri::command]
fn credits_overview() -> Result<credit::CreditStore, String> {
    Ok(credit::CreditStore::load(&credits_store_path()?))
}

/// 拉取各账号剩余积分。`uid` 为空时处理全部账号。
#[tauri::command]
async fn credits_refresh(
    app: tauri::AppHandle,
    uid: Option<String>,
) -> Result<credit::CreditStore, String> {
    on_blocking(move || credits_refresh_blocking(Some(&app), uid)).await
}

fn credits_refresh_blocking(
    app: Option<&tauri::AppHandle>,
    only: Option<String>,
) -> Result<credit::CreditStore, String> {
    use tauri::Emitter;

    // 与手动签到触发的刷新、后台定时线程串行，避免两个线程各读各写把结果覆盖。
    static CREDITS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = CREDITS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = credits_store_path()?;
    let key = account_client_key();
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let now = hub_core::now_secs();
    let mut updates: Vec<(String, Option<credit::CreditSummary>)> = Vec::new();

    for a in &accounts {
        if let Some(f) = only.as_deref() {
            if !a.uid.starts_with(f) {
                continue;
            }
        }
        if a.refresh_expires_at <= now {
            continue;
        }
        let Ok(token) = a.access_token_any(key.as_ref()) else {
            // 完全拿不到可用凭据：旧的 401 标记已不代表当前状态（可能重新登录过），
            // 清掉以免界面一直显示「登录失效」。
            updates.push((a.uid.clone(), None));
            continue;
        };
        let creds = checkin::Credentials {
            token: &token,
            uid: &a.uid,
            domain: &a.domain,
        };
        match credit::fetch(&creds) {
            Ok(summary) => {
                updates.push((a.uid.clone(), Some(summary)));
            }
            Err(e) if e.to_string().contains("401") || e.to_string().contains("403") => {
                // 服务端不认这个令牌了，界面上直接标「登录失效」。
                // 只有确实是刚取到的新鲜令牌才标；若只是令牌副本过期，走上面的分支。
                // 若 access token 已过期但 refresh token 仍有效：官方客户端切回该账号时
                // 会用 refresh token 自动续期，这不是永久失效，由前端显示为「访问令牌过期」。
                updates.push((
                    a.uid.clone(),
                    Some(credit::CreditSummary {
                        remaining: 0.0,
                        total: 0.0,
                        packages: 0,
                        updated_at: hub_core::now_secs(),
                        valid: false,
                        access_expired: a.expires_at <= now && a.refresh_expires_at > now,
                    }),
                ));
            }
            Err(_) => {}
        }
    }

    let store = if updates.is_empty() && path.exists() {
        credit::CreditStore::load(&path)
    } else {
        credit::CreditStore::update(&path, |latest| {
            for (uid, value) in &updates {
                match value {
                    Some(summary) => {
                        latest.credits.insert(uid.clone(), summary.clone());
                    }
                    None => {
                        latest.credits.remove(uid);
                    }
                }
            }
            Ok(latest.clone())
        })
        .map_err(|e| e.to_string())?
    };
    if let Some(app) = app {
        let _ = app.emit("credits-updated", &store);
    }
    Ok(store)
}

/// 用量统计：Token 来自本地 transcripts，积分来自官方用量接口。
/// `uid` 为空统计全部账号；`days` 支持 1–90 天。
#[tauri::command]
async fn usage_stats(
    days: Option<i64>,
    uid: Option<String>,
) -> Result<hub_core::usage_stats::UsageStatsOut, String> {
    on_blocking(move || usage_stats_blocking(days.unwrap_or(7), uid)).await
}

fn usage_stats_blocking(
    days: i64,
    uid: Option<String>,
) -> Result<hub_core::usage_stats::UsageStatsOut, String> {
    use hub_core::usage_stats;

    let days = days.clamp(1, 90);
    let now = hub_core::now_secs();
    let filter = uid
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let selected: Vec<&account_store::Account> = accounts
        .iter()
        .filter(|a| filter.as_deref().map(|f| a.uid == f).unwrap_or(true))
        .collect();
    if selected.is_empty() {
        return Err(if filter.is_some() {
            "找不到选择的账号".to_string()
        } else {
            "账号库为空，先登录一个账号".to_string()
        });
    }

    // sessionId -> 当前归属账号（与任务列表同源；已删除会话没有归属，留给未知）。
    let mut owners: std::collections::HashMap<String, String> = Default::default();
    if let Ok(db) = db_path() {
        if let Ok(tasks) = task_index::load_tasks(&db) {
            for t in tasks {
                owners.insert(t.id, t.uid);
            }
        }
    }
    let projects = client_compat::data_root().map_err(|e| e.to_string())?.join("projects");
    let mut token = usage_stats::scan_token_stats(&projects, &owners, days, now, filter.as_deref());
    usage_stats::ensure_token_days(&mut token, days, now);

    // 积分用量必须用各账号自己的 access token 查询；拿不到凭据/接口报错的账号
    // 只记录为 failure，不影响其它账号的统计结果。
    let key = account_client_key();
    let (from, _until) = usage_stats::bounds_for_days(days, now);
    let selected_owned: Vec<account_store::Account> = selected.iter().map(|a| (*a).clone()).collect();
    // 各账号互相独立，最多 4 个并发查询；否则 10 个账号串行时 401 也会把页面拖到 20 秒。
    let results: std::sync::Mutex<Vec<(String, Result<Vec<usage_stats::CreditUsageRow>, String>)>> =
        std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = 4usize.min(selected_owned.len()).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let results = &results;
            let selected_owned = &selected_owned;
            let key = &key;
            scope.spawn(move || loop {
                let idx = next.fetch_add(1, Ordering::SeqCst);
                if idx >= selected_owned.len() {
                    break;
                }
                let a = &selected_owned[idx];
                let outcome = (|| -> Result<Vec<usage_stats::CreditUsageRow>, String> {
                    let access = a
                        .access_token_any(key.as_ref())
                        .map_err(|e| format!("读取登录令牌失败：{e}"))?;
                    let domain = if a.domain.trim().is_empty() {
                        "www.workbuddy.cn".to_string()
                    } else {
                        a.domain.trim().to_string()
                    };
                    usage_stats::fetch_credit_usage(&access, &domain, from, now, 100).map_err(|e| {
                        let msg = e.to_string();
                        if msg.contains("401") {
                            "登录凭据已失效（HTTP 401），请重新登录该账号".to_string()
                        } else if msg.contains("403") {
                            "无权限查询积分用量（HTTP 403）".to_string()
                        } else {
                            msg.chars().take(200).collect()
                        }
                    })
                })();
                results
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((a.uid.clone(), outcome));
            });
        }
    });
    let mut credit_acc = usage_stats::CreditAccumulator::default();
    for (uid, outcome) in results.into_inner().unwrap_or_else(|e| e.into_inner()) {
        match outcome {
            Ok(rows) => credit_acc.add_account(&uid, &rows),
            Err(e) => credit_acc.add_failure(&uid, &e),
        }
    }
    let credit = credit_acc.finish(days, now);
    Ok(hub_core::usage_stats::UsageStatsOut {
        days,
        generated_at: now,
        token,
        credit,
    })
}

/// 今日签到概览（只读本地记录，不发请求）。
#[tauri::command]
fn checkin_overview() -> Result<checkin::CheckinStore, String> {
    Ok(checkin::CheckinStore::load(&checkin_store_path()?))
}

/// 立即签到。`uid` 为空时处理所有账号。
#[tauri::command]
async fn checkin_run(
    app: tauri::AppHandle,
    uid: Option<String>,
) -> Result<checkin::CheckinStore, String> {
    on_blocking(move || {
        // 手动点击：即使是今天失败过的账号也重试一次
        run_checkins(Some(&app), uid, true)
    })
    .await
}

/// 开关自动签到。
#[tauri::command]
fn checkin_set_auto(enabled: bool) -> Result<checkin::CheckinStore, String> {
    let path = checkin_store_path()?;
    checkin::set_auto(&path, enabled).map_err(|e| e.to_string())
}

fn profile_store_path() -> Result<std::path::PathBuf, String> {
    let hub = client_compat::hub_dir().map_err(|e| e.to_string())?;
    Ok(hub.join("profiles.json"))
}

/// 账号资料缓存（文件里只有脱敏手机号）。
#[tauri::command]
fn profiles_overview() -> Result<profile::ProfileStore, String> {
    Ok(profile::ProfileStore::load(&profile_store_path()?))
}

/// 拉取账号资料。默认只补缺的和超过 7 天的；`force` 时全部重拉。
#[tauri::command]
async fn profiles_refresh(force: Option<bool>) -> Result<profile::ProfileStore, String> {
    on_blocking(move || profiles_refresh_blocking(force)).await
}

fn profiles_refresh_blocking(force: Option<bool>) -> Result<profile::ProfileStore, String> {
    let path = profile_store_path()?;
    let snapshot = profile::ProfileStore::load(&path);
    let now = hub_core::now_secs();
    let force = force.unwrap_or(false);

    let key = account_client_key();
    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let mut fetched: Vec<profile::Profile> = Vec::new();

    for a in &accounts {
        if a.refresh_expires_at <= now {
            continue;
        }
        let Ok(token) = a.access_token_any(key.as_ref()) else {
            continue;
        };
        if !force {
            if let Some(p) = snapshot.profiles.get(&a.uid) {
                // 手机号不常变，7 天更新一次就够
                if !p.phone.is_empty() && now - p.fetched_at < 7 * 86_400 {
                    continue;
                }
            }
        }
        if let Ok(p) = profile::fetch(&a.domain, &token, &a.uid) {
            fetched.push(p);
        }
    }

    // 只把本轮成功拉到的资料合并进最新 store，避免覆盖其它线程的写入。
    profile::ProfileStore::update(&path, |store| {
        for p in &fetched {
            store.profiles.insert(p.uid.clone(), p.clone());
        }
        store.last_run = now;
        Ok(store.clone())
    })
    .map_err(|e| e.to_string())
}

/// 是否已加入开机自启（读 HKCU Run 项，不写任何东西）。
#[tauri::command]
fn autostart_get() -> bool {
    #[cfg(target_os = "windows")]
    {
        hub_core::proc::hidden("reg")
            .args(["query", RUN_KEY, "/v", RUN_NAME])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// 加入 / 取消开机自启。
///
/// 直接用注册表 `HKCU\...\Run`，不引入额外插件：这个位置只影响当前用户，
/// 不需要管理员权限，卸载时也能一眼看到并手动删掉。
#[tauri::command]
fn autostart_set(enabled: bool) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("取程序路径失败：{e}"))?;
            // 带上 `--hidden`：开机时只在托盘起来，不抢前台
            let value = format!("\"{}\" {HIDDEN_FLAG}", exe.display());
            let ok = hub_core::proc::hidden("reg")
                .args([
                    "add",
                    RUN_KEY,
                    "/v",
                    RUN_NAME,
                    "/t",
                    "REG_SZ",
                    "/d",
                    value.as_str(),
                    "/f",
                ])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !ok {
                return Err("写入注册表失败".into());
            }
        } else {
            // 不存在时 reg 会返回非零，这里不需要区分
            let _ = hub_core::proc::hidden("reg")
                .args(["delete", RUN_KEY, "/v", RUN_NAME, "/f"])
                .output();
        }
        Ok(autostart_get())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
        Err("开机自启目前只支持 Windows".into())
    }
}

/// 把老的自启项补成带 `--hidden` 的版本。
///
/// 0.1.12 及以前写的是 `"…\workbuddy-hub.exe"`，开机后窗口直接摆到桌面上；
/// 用户没有重新点过开关的话，注册表里还是旧值，所以启动时顺手迁移一次。
fn migrate_autostart_hidden() {
    #[cfg(target_os = "windows")]
    {
        let Ok(out) = hub_core::proc::hidden("reg")
            .args(["query", RUN_KEY, "/v", RUN_NAME])
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return; // 没开自启
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if text.to_lowercase().contains(HIDDEN_FLAG) {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        // 只改指向自己的那一项，别把别的安装路径覆盖成当前路径
        let mine = exe.display().to_string().to_lowercase();
        if !text.to_lowercase().contains(mine.as_str()) {
            return;
        }
        let value = format!("\"{}\" {HIDDEN_FLAG}", exe.display());
        let _ = hub_core::proc::hidden("reg")
            .args([
                "add",
                RUN_KEY,
                "/v",
                RUN_NAME,
                "/t",
                "REG_SZ",
                "/d",
                value.as_str(),
                "/f",
            ])
            .output();
    }
}

/// 完整切换：退出客户端 → 写凭据 → 归集任务 → 启动客户端。
///
/// 这会重启 WorkBuddy，正在跑的任务会被中断。界面上必须先做二次确认。
/// 每一步都会通过 `switch-progress` 事件推给前端，避免长时间无反馈。
#[tauri::command]
async fn switch_apply(app: tauri::AppHandle, target: String) -> Result<String, String> {
    on_blocking(move || switch_apply_blocking(&app, &target)).await
}

fn switch_apply_blocking(app: &tauri::AppHandle, target: &str) -> Result<String, String> {
    use tauri::Emitter;

    let _guard = BusyGuard::acquire(&SWITCH_RUNNING, "正在切换账号，请稍候")?;

    // WorkDaddy issue #23 的教训：切号（或刚切过去的官方客户端刷新）不能与
    // hub 后台的 refresh token 轮换并发，否则同一枚 refresh token 被用两次，
    // 后到者会被服务端判 revoked，工作区就掉登录了。后台批次最多通常几秒。
    for _ in 0..300 {
        if !TOKEN_REFRESH_RUNNING.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if TOKEN_REFRESH_RUNNING.load(Ordering::SeqCst) {
        return Err("后台正在刷新其它账号的登录令牌，请稍候再试".into());
    }

    let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
    let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
    let account = match_account(&accounts, target)?;

    // 切走之前先把**当前账号**的最新令牌存进账号库。
    // 否则刚在客户端登录完就切走，后台 10 秒轮询还没跑到，存档里还是旧令牌，
    // 下次切回来就会因为令牌过期/被轮换而要求重新登录。
    if let Some(auth) = client_compat::auth_file() {
        let _ = account_store::save_current(&auth, &dir);
    }

    // 登录态与有效期要在退出客户端之前判掉
    let auth_path = client_compat::auth_file().ok_or_else(no_login)?;
    if account.refresh_expires_at <= hub_core::now_secs() {
        return Err(expired(&account.uid));
    }

    let exe = client_compat::find_exe().ok_or("找不到 WorkBuddy.exe")?;
    let short = &account.uid[..account.uid.len().min(8)];

    let _ = app.emit("switch-progress", "正在读取账号密钥…");
    // 客户端 5.12 起可能拿不到 at-rest 密钥。这时仍然可以切号：
    // 存档里的令牌就是本机客户端封装的，原样搬回去它自己解的开；
    // 只是没法读明文做「登录态预检」。
    let key = client_compat::at_rest_secret_force(&exe)
        .ok()
        .map(|secret| AtRestKey::from_secret(&secret));
    if key.is_none() {
        let _ = app.emit("switch-progress", "未取得客户端密钥，按原样搬运令牌");
    } else {
        // 能解密时以最新存档为准，顺手更新副本供以后无密钥时使用
        let _ = account.tokens(key.as_ref());
    }

    // 只有确实能拿到「与即将写入内容一致的新鲜令牌」时才做服务端预检：
    // - 有密钥：account.tokens 已优先解密最新存档并刷新副本；
    // - 无密钥：拿不到明文，跳过预检。旧实现会拿陈旧副本去探测，旧令牌过期返回
    //   401 就把本可正常切换的账号误判为 TOKEN_EXPIRED 拦下来。
    if key.is_some() {
        // 切之前先问服务端这个令牌还认不认。失效的账号写进去，客户端启动后
        // 只会把用户踢回登录页；不如在这里拦下来，并告诉用户去登录一次。
        let _ = app.emit("switch-progress", "正在校验账号登录态…");
        let token = account
            .access_token_any(key.as_ref())
            .map_err(|e| format!("读取账号令牌失败：{e}"))?;
        let probe = checkin::Credentials {
            token: &token,
            uid: &account.uid,
            domain: &account.domain,
        };
        // access token 还没到期却被 401，说明会话已被服务端吊销（换机沿用旧存档、
        // 在别处登录过同一账号），切过去只会被踢回登录页。
        // 如果 access token 本来就过期了，客户端还能用 refresh token 续期，放行。
        let access_expired = account.expires_at <= hub_core::now_secs();
        if !access_expired
            && matches!(credit::check_token(&probe), credit::TokenState::Invalid)
        {
            return Err(format!(
                "TOKEN_EXPIRED:账号 {short} 的登录态已失效，请先在 WorkBuddy 客户端登录一次该账号，再回来切换"
            ));
        }
        let _ = app.emit("switch-progress", "登录态校验通过");
    }

    let db = db_path()?;
    let (_, ownership_path, backup_dir) = daemon::hub_paths().map_err(|e| e.to_string())?;

    let app2 = app.clone();
    let result = daemon::switch_now(
        account,
        key.as_ref(),
        &auth_path,
        &db,
        &ownership_path,
        &backup_dir,
        &exe,
        move |msg| {
            let _ = app2.emit("switch-progress", msg);
        },
    );
    match result {
        Ok(()) => {
            // 切号成功：目标账号已有的旧的「登录失效」显示标记不再可信，清掉。
            clear_stale_auth_marks(account.uid.as_str());
            Ok(format!(
                "已切换到 {short}，任务与分组已归集。客户端正在重启，请等待约 20 秒让任务和上下文完成同步。"
            ))
        }
        Err(e) => Err(e),
    }

}

/// 把 `None` / `"current"` 解析成当前登录账号的 uid。
fn resolve_target_uid(target: Option<String>) -> Result<String, String> {
    let auth = client_compat::auth_file().ok_or_else(no_login)?;
    match target.as_deref() {
        None | Some("") | Some("current") => {
            switch_engine::current_uid(&auth).map_err(|e| e.to_string())
        }
        Some(prefix) => {
            let dir = client_compat::accounts_dir().map_err(|e| e.to_string())?;
            let accounts = account_store::load(&dir).map_err(|e| e.to_string())?;
            let hits: Vec<_> = accounts
                .iter()
                .filter(|a| a.uid.starts_with(prefix))
                .collect();
            match hits.len() {
                0 => Err(format!("找不到 uid 以 {prefix} 开头的账号")),
                1 => Ok(hits[0].uid.clone()),
                _ => Err(format!("{prefix} 匹配到多个账号，请写长一点")),
            }
        }
    }
}

/// 把主窗口拉回前台（托盘菜单 / 双击托盘图标 / 第二个实例都走这里）。
///
/// `reason` 只写进 `~/.workbuddy-hub/window.log`：这个行为在别的电脑上偶发，
/// 没有日志就只能靠猜是托盘误触还是互斥端口被扫。
fn show_main(app: &tauri::AppHandle, reason: &str) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") {
        log_window_event(reason);
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        nudge_repaint(&w);
    }
}

/// 窗口事件日志，保留最近 300 行。
fn log_window_event(reason: &str) {
    let Ok(dir) = client_compat::hub_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("window.log");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().collect();
    if lines.len() > 300 {
        lines = lines[lines.len() - 300..].to_vec();
    }
    let mut body = lines.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(&format!(
        "{} {reason}\n",
        hub_core::format_ts(hub_core::now_secs())
    ));
    let _ = std::fs::write(path, body);
}

enum Instance {
    /// 抢到了端口，负责监听后续实例的「显示窗口」请求
    Primary(std::net::TcpListener),
    /// 已有实例在跑，已经通知它把窗口叫到前台
    AlreadyRunning,
    /// 端口被别的程序占用：照常启动，只是失去互斥
    PortBusy,
}

/// 互斥端口。第二个实例连上来时先发一句口令，主实例回了 `OK` 才算数。
const INSTANCE_PORT: u16 = 47821;
/// 口令：不是这个字节串的连接一律忽略。
///
/// 以前收到任何连接就把窗口 `show()` 出来 —— 端口扫描、安全软件的探活、
/// 别的程序恰好用到 47821，都会让窗口莫名其妙弹到前台。
const INSTANCE_MAGIC: &[u8] = b"WBHUB/SHOW/1";
const INSTANCE_ACK: &[u8] = b"OK";
/// 开机自启时带的参数：不抢前台，只在托盘里等。
const HIDDEN_FLAG: &str = "--hidden";

/// 用 127.0.0.1:47821 做互斥。
///
/// 必须在**建窗口之前**调用：放在 setup 里的话，第二个进程会先建出一个
/// 黑窗口，再被退出逻辑杀掉，用户看到的就是一次黑屏闪烁。
fn claim_instance() -> Instance {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::time::Duration;

    match TcpListener::bind(("127.0.0.1", INSTANCE_PORT)) {
        Ok(listener) => Instance::Primary(listener),
        Err(_) => {
            // 端口被占：只有对面真的按口令回了 OK，才认定是已有实例；
            // 否则可能只是别的程序占了这个端口，照常启动。
            let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, INSTANCE_PORT));
            let acked = (|| -> Option<bool> {
                let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(400)).ok()?;
                s.set_write_timeout(Some(Duration::from_millis(400))).ok()?;
                s.set_read_timeout(Some(Duration::from_millis(800))).ok()?;
                s.write_all(INSTANCE_MAGIC).ok()?;
                s.flush().ok()?;
                let mut buf = [0u8; 2];
                s.read_exact(&mut buf).ok()?;
                Some(buf.as_slice() == INSTANCE_ACK)
            })()
            .unwrap_or(false);
            if acked {
                Instance::AlreadyRunning
            } else {
                Instance::PortBusy
            }
        }
    }
}

/// 读一条「显示窗口」请求：口令对得上才算，顺手回一个 `OK`。
fn accepts_show_request(mut stream: std::net::TcpStream) -> bool {
    use std::io::{Read, Write};
    use std::time::Duration;

    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 32];
    let mut got = 0usize;
    while got < INSTANCE_MAGIC.len() {
        match stream.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return false,
        }
    }
    if got != INSTANCE_MAGIC.len() || &buf[..got] != INSTANCE_MAGIC {
        log_window_event("instance:rejected");
        return false;
    }
    let _ = stream.write_all(INSTANCE_ACK);
    let _ = stream.flush();
    true
}

/// WebView2 在窗口隐藏/恢复后偶尔只画一帧黑屏。
/// 轻微改一次尺寸再改回来，强制它重新计算视口 —— 放在后台线程里，不挡 UI。
fn nudge_repaint(w: &tauri::WebviewWindow) {
    let w = w.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(80));
        // 最大化窗口改尺寸会被系统当成还原，跳过
        if w.is_maximized().unwrap_or(false) {
            return;
        }
        let Ok(size) = w.inner_size() else {
            return;
        };
        let scale = w.scale_factor().unwrap_or(1.0);
        let logical = size.to_logical::<f64>(scale);
        let _ = w.set_size(tauri::LogicalSize::new(logical.width + 1.0, logical.height));
        std::thread::sleep(std::time::Duration::from_millis(120));
        let _ = w.set_size(tauri::LogicalSize::new(logical.width, logical.height));
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 开机自启带 `--hidden`：只在托盘里起来，不把窗口摆到脸上
    let start_hidden = std::env::args().skip(1).any(|a| a == HIDDEN_FLAG);

    // 单实例判定要在建窗口之前，避免第二个进程闪一个黑窗口
    let instance = claim_instance();
    if matches!(&instance, Instance::AlreadyRunning) {
        return;
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(move |app| {
            use tauri::Manager;

            // 窗口在 tauri.conf.json 里是 visible=false，这里决定要不要显示：
            // 手动启动立刻显示；开机自启留在托盘。
            if !start_hidden {
                show_main(app.handle(), "startup");
            }

            // 首次显示时 WebView2 偶尔不跟随窗口完成布局，延后修正一次
            if !start_hidden {
                if let Some(w) = app.get_webview_window("main") {
                    let fix = w.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        nudge_repaint(&fix);
                    });
                }
            }

            // 老版本写进注册表的自启项没有 `--hidden`，开机时会把窗口摆到脸上。
            // 这里补上（只改自己那条路径，别的值不动）。
            migrate_autostart_hidden();

            // 托盘常驻：这是后台应用，关掉窗口不等于退出
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

            let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;

            let mut builder = TrayIconBuilder::new()
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("WorkBuddy Hub");
            if let Ok(img) = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png")) {
                builder = builder.icon(img);
            } else if let Some(icon) = app.default_window_icon().cloned() {
                builder = builder.icon(icon);
            }

            builder
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => show_main(app, "tray-menu"),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main(tray.app_handle(), "tray-click");
                    }
                })
                .build(app)?;

            // 主实例负责接受「显示窗口」的请求：口令对不上就忽略，
            // 不能让任意本地连接把窗口弹到前台。
            if let Instance::Primary(listener) = instance {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        if accepts_show_request(stream) {
                            show_main(&handle, "instance");
                        }
                    }
                });
            }

            // 剩余积分：当前账号每 30 秒刷新（余额随使用变化），
            // 其余账号每 10 分钟全量刷新一次。
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(25));
                    let mut last_full = 0i64;
                    loop {
                        let now = hub_core::now_secs();
                        // 只要还有可用明文（可读密钥且能解密，或 hub 副本仍有效）就继续。
                        // 以前这里要求必须能读到密钥，导致无密钥+有副本的机器后台刷新永远不走。
                        if !account_token_available() {
                            std::thread::sleep(std::time::Duration::from_secs(300));
                            continue;
                        }
                        if let Some(auth) = client_compat::auth_file() {
                            if let Ok(Some(seen)) = auth_seen::refresh(&auth) {
                                let _ = credits_refresh_blocking(Some(&handle), Some(seen.uid));
                            }
                        }
                        if now - last_full >= 600 {
                            let _ = credits_refresh_blocking(Some(&handle), None);
                            last_full = now;
                        }
                        std::thread::sleep(std::time::Duration::from_secs(30));
                    }
                });
            }

            // 限流监听：每 5 秒扫一次最近会话（有 mtime 缓存，基本只剩 stat），
            // 发现新的限流就推给界面做右下角提醒。
            {
                use tauri::Emitter;
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        let Ok(db) = db_path() else { continue };
                        let Ok(tasks) = task_index::load_tasks(&db) else { continue };
                        let Ok(projects) = client_compat::data_root().map(|r| r.join("projects"))
                        else {
                            continue;
                        };
                        let Ok((runtime_path, _, _)) = daemon::hub_paths() else {
                            continue;
                        };
                        // `alerted` 是持久化的「已经提醒过」：以前只放在内存里，
                        // 于是每次启动 hub 都会把十分钟内的限流重播一遍——
                        // 界面上看起来就是自己弹出了「账号被限流 · 切换到 xxx」。
                        let mut state = daemon::RuntimeState::load(&runtime_path);
                        // scan 的 handled 是给 daemon 动作去重用的，别被界面提醒污染
                        let mut scan_state = daemon::RuntimeState::load(&runtime_path);
                        scan_state.handled.clear();
                        let signals = daemon::scan(&tasks, &projects, &mut scan_state);
                        let mut alerted = false;

                        if let Some(auth) = client_compat::auth_file() {
                            let _ = auth_seen::refresh(&auth);
                        }
                        let history = auth_seen::path()
                            .ok()
                            .map(|p| auth_seen::load(&p))
                            .unwrap_or_default();
                        let accounts = client_compat::accounts_dir()
                            .ok()
                            .and_then(|d| account_store::load(&d).ok())
                            .unwrap_or_default();
                        let profiles = client_compat::hub_dir()
                            .ok()
                            .map(|d| profile::ProfileStore::load(&d.join("profiles.json")))
                            .unwrap_or_default();
                        let now = hub_core::now_secs();
                        let current = history
                            .current()
                            .map(|s| s.uid.clone())
                            .unwrap_or_default();

                        // 自动切号要避开仍在限流的账号（包括刚扫到的这一批）
                        let limited = daemon::limited_uids(&signals, now);

                        for mut sig in signals {
                            // 按消息时间归属到当时在线的账号
                            if let Some(uid) = history.owner_at(sig.detected_at) {
                                sig.uid = uid;
                            }
                            // 只提醒刚发生的，避免启动时把历史全弹一遍
                            if now - sig.detected_at > 600 {
                                continue;
                            }
                            // 这条已经提醒过（可能在上一轮进程里）就不再弹
                            let key = format!("{}@{}", sig.session_id, sig.detected_at);
                            if state.alerted.iter().any(|k| k == &key) {
                                continue;
                            }
                            state.alerted.push(key);
                            if state.alerted.len() > 400 {
                                let cut = state.alerted.len() - 400;
                                state.alerted.drain(0..cut);
                            }
                            alerted = true;
                            let next_uid =
                                daemon::pick_next(&accounts, &state, &current, now, &limited)
                                    .filter(|a| a.uid != sig.uid)
                                    .map(|a| a.uid);
                            // 记进冷却表：下一次挑选（以及 CLI watch）也知道这个账号刚被限流
                            let until = sig.cooldown_until(
                                now,
                                state.cooldowns.get(&sig.uid).map(|c| c.strikes).unwrap_or(0),
                            );
                            state.mark(&sig.uid, until, &sig.message);
                            // 窗口不在前台时补一条系统通知，托盘状态下也能看到
                            let focused = handle
                                .get_webview_window("main")
                                .and_then(|w| w.is_focused().ok())
                                .unwrap_or(false);
                            if !focused {
                                use tauri_plugin_notification::NotificationExt;
                                let label = profiles
                                    .profiles
                                    .get(&sig.uid)
                                    .map(|p| p.phone.clone())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| sig.uid.chars().take(8).collect());
                                let model = sig.model.clone().unwrap_or_else(|| {
                                    if sig.kind == rate_limit::LimitKind::Account {
                                        "账号额度".to_string()
                                    } else {
                                        "未知模型".to_string()
                                    }
                                });
                                let body = match sig.reset_at {
                                    Some(t) => format!(
                                        "{label} · {model} · {} 恢复",
                                        hub_core::format_ts(t)
                                    ),
                                    None => format!("{label} · {model} · 限流中"),
                                };
                                let _ = handle
                                    .notification()
                                    .builder()
                                    .title("账号被限流")
                                    .body(body)
                                    .show();
                            }

                            let _ = handle.emit(
                                "limit-detected",
                                LimitAlert {
                                    signal: sig,
                                    next_uid,
                                },
                            );
                        }

                        // 只有真的提醒过才落盘：避免每 5 秒重写一次状态文件
                        if alerted {
                            state.save(&runtime_path);
                        }
                    }
                });
            }

            // 备份账号 refresh token 保活：启动 20 秒后跑一次，此后每 30 分钟检查
            // 是否到了新的一天。只刷新非当前账号；当前账号交给官方客户端自己刷新。
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(20));
                    loop {
                        token_keepalive_once(&handle);
                        std::thread::sleep(std::time::Duration::from_secs(1800));
                    }
                });
            }

            // 客户端登录新账号时自动存档：轮询凭据文件的 mtime，
            // 变化就把它写进 hub 自己的账号库，并通知前端刷新列表。
            //
            // 账号真的变了（登录了另一个账号，或退出后重新登录）时，再把本地任务和分组
            // 自动归集到新账号名下，省掉用户还要再点一次「同步任务」。令牌刷新（uid 没变）
            // 不触发，避免把用户手动做过的回滚又改回去。
            {
                use tauri::Emitter;
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let mut last_stamp = None;
                    // 启动时以当前账号为基线：只对 hub 运行期间发生的登录/换号自动归集，
                    // 这样重启 hub 不会把用户之前手动做的回滚又自动改回去。
                    let mut last_uid = client_compat::auth_file()
                        .and_then(|p| switch_engine::current_uid(&p).ok())
                        .filter(|u| !u.trim().is_empty());
                    let mut pending_login: Option<String> = None;
                    let mut auto_attempts: u32 = 0;

                    loop {
                        match client_compat::auth_file() {
                            Some(auth) => {
                                let stamp = std::fs::metadata(&auth)
                                    .and_then(|m| m.modified())
                                    .ok();
                                if stamp.is_some() && stamp != last_stamp {
                                    if let Ok(dir) = client_compat::accounts_dir() {
                                        if let Ok(Some(uid)) =
                                            account_store::save_current(&auth, &dir)
                                        {
                                            // 存档内容真的变了：令牌副本要同步为新值，
                                            // 旧的「登录失效」标记要清掉，并通知前端立刻重读任务与状态。
                                            seed_vault(&uid);
                                            let _ = handle.emit("accounts-updated", uid.clone());
                                            let _ = handle.emit("auth-changed", uid);
                                        }
                                    }
                                    let now_uid = switch_engine::current_uid(&auth)
                                        .ok()
                                        .filter(|u| !u.trim().is_empty());
                                    if let Some(uid) = &now_uid {
                                        if last_uid.as_deref() != Some(uid.as_str()) {
                                            pending_login = Some(uid.clone());
                                            auto_attempts = 0;
                                        }
                                    }
                                    last_uid = now_uid;
                                    last_stamp = stamp;
                                }
                            }
                            None => {
                                // 退出登录（或凭据文件暂时不存在）：清掉基线，
                                // 重新登录同一个账号也会被当作一次新的登录。
                                last_uid = None;
                                last_stamp = None;
                            }
                        }

                        if let Some(uid) = pending_login.clone() {
                            if let Ok(_guard) =
                                BusyGuard::acquire(&SWITCH_RUNNING, "正在切换或同步，请稍候")
                            {
                                let label = account_label_for(&uid);
                                match auto_unify_after_login(&uid) {
                                    Ok(Some(report)) => {
                                        pending_login = None;
                                        let _ = handle.emit(
                                            "auto-unify",
                                            AutoUnifyResult {
                                                ok: true,
                                                target_uid: uid,
                                                target_label: label,
                                                updated_rows: report.updated_rows,
                                                updated_space_rows: report.updated_space_rows,
                                                error: None,
                                            },
                                        );
                                    }
                                    Ok(None) => {
                                        pending_login = None;
                                    }
                                    Err(e) => {
                                        auto_attempts += 1;
                                        eprintln!("[auto-unify] 登录后自动同步任务失败：{e}");
                                        // 登录刚完成时客户端可能还在写库/锁库，给两次重试机会。
                                        if auto_attempts >= 3 {
                                            pending_login = None;
                                            let _ = handle.emit(
                                                "auto-unify",
                                                AutoUnifyResult {
                                                    ok: false,
                                                    target_uid: uid,
                                                    target_label: label,
                                                    updated_rows: 0,
                                                    updated_space_rows: 0,
                                                    error: Some(e),
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        std::thread::sleep(std::time::Duration::from_secs(10));
                    }
                });
            }

            // 启动 10 秒后静默查一次更新：只查一次、失败不管。
            // 有新版就 emit 给界面亮一个小提示，绝不打断任何操作。
            {
                use tauri::Emitter;
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let info = hub_core::update::check_lenient(env!("CARGO_PKG_VERSION"));
                    if info.has_update {
                        let _ = handle.emit("update-available", info);
                    }
                });
            }

            // 老用户升级后的兼容动作：只要能读到密钥，就把**所有账号**的
            // 明文令牌快照一份到 hub 副本。以后客户端不再提供密钥时，
            // 签到 / 积分 / 导出还能靠副本继续跑。
            {
                use tauri::Emitter;
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(20));
                    let Some(exe) = client_compat::find_exe() else {
                        return;
                    };
                    if !client_compat::can_probe_secret(&exe) {
                        return;
                    }
                    let Ok(secret) = client_compat::at_rest_secret(&exe) else {
                        return;
                    };
                    let key = AtRestKey::from_secret(&secret);
                    let Ok(dir) = client_compat::accounts_dir() else {
                        return;
                    };
                    let Ok(list) = account_store::load(&dir) else {
                        return;
                    };
                    let mut seeded = 0usize;
                    for a in &list {
                        // 只把副本同步为最新存档（不拿较旧存档降级较新副本）。
                        if a.sync_vault(&key).is_ok() {
                            seeded += 1;
                            clear_stale_auth_marks(&a.uid);
                        }
                    }
                    if seeded > 0 {
                        let _ = handle.emit("accounts-updated", "");
                    }
                });
            }

            // 账号资料：启动 8 秒后补一次（只有缺失或超过 7 天的才会真请求），
            // 之后每 10 分钟补一次 —— 取密钥失败一次不应该让手机号一直空着。
            {
                use tauri::Emitter;
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(8));
                    loop {
                        if let Ok(store) = profiles_refresh_blocking(None) {
                            let _ = handle.emit("profiles-updated", store);
                        }
                        // 取密钥失败/冷却时这段时间内反复请求没有意义；每轮自己判断是否真的发出了请求。
                        std::thread::sleep(std::time::Duration::from_secs(600));
                    }
                });
            }

            // 每日签到：启动 20 秒后先跑一轮，之后每 30 分钟看一次。
            // 今天已有结论的账号会直接跳过，不会反复打接口。
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(20));
                    loop {
                        let auto = checkin_store_path()
                            .map(|p| checkin::CheckinStore::load(&p).auto)
                            .unwrap_or(true);
                        // 只要存在可用明文令牌（钥匙可解密，或 hub 副本仍有效）就跑。
                        // 以前要求必须能读到密钥，无密钥+有副本的用户自动签到被静默跳过。
                        if auto && account_token_available() {
                            let _ = run_checkins(Some(&handle), None, false);
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1800));
                    }
                });
            }

            Ok(())
        })
        // 关窗只隐藏：切号、限流守护都需要进程继续活着。
        // 真要退出走托盘菜单的「退出」。
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            probe,
            auth_state,
            sync_accounts,
            list_tasks,
            list_accounts,
            current_uid,
            open_client,
            open_folder,
            switch_plan,
            switch_apply,
            unify_plan,
            unify_apply,
            unify_rollback,
            unify_status,
            scan_limits,
            session_detail,
            autostart_get,
            autostart_set,
            checkin_overview,
            credits_overview,
            credits_refresh,
            usage_stats,
            probe_model,
            export_credentials,
            import_credentials,
            delete_account,
            set_client_exe,
            check_update,
            open_url,
            checkin_run,
            checkin_set_auto,
            profiles_overview,
            profiles_refresh,
            oauth_start,
            oauth_poll,
            oauth_open,
            oauth_cancel
        ])
        .run(tauri::generate_context!())
        .expect("启动 Tauri 应用失败");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_url_allows_only_this_repository() {
        for ok in [
            "https://github.com/ddGuo/workbuddy-hub",
            "https://github.com/ddGuo/workbuddy-hub/releases/latest",
            "https://github.com/ddGuo/workbuddy-hub/releases/tag/v0.1.31",
            "https://api.github.com/repos/ddGuo/workbuddy-hub/releases/latest",
        ] {
            assert!(validate_release_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://github.com/ddGuo/workbuddy-hub/releases/latest",
            "https://github.com/ddGuo/workbuddy-hub-evil/releases/latest",
            "https://github.com/ddGuo/workbuddy-hub.evil.com",
            "https://github.com/ddGuo/workbuddy-hub@evil.com",
            "https://github.com.evil.com/ddGuo/workbuddy-hub",
            "https://github.com/ddGuo/workbuddy-hub/releases?x=$(calc)",
            "https://github.com/ddGuo/workbuddy-hub/%5cevil",
            "javascript:alert(1)",
            "https://github.com/ddGuo/other/releases/latest",
        ] {
            assert!(validate_release_url(bad).is_err(), "应拒绝：{bad}");
        }
    }

    #[test]
    fn oauth_url_allows_only_workbuddy_https() {
        for ok in [
            "https://www.workbuddy.cn/login?platform=workbuddy&state=abc",
            "https://workbuddy.cn/login/started?state=abc",
        ] {
            assert!(validate_oauth_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://www.workbuddy.cn/login",
            "https://www.workbuddy.cn.evil.com/login",
            "https://evil.com/https://www.workbuddy.cn/",
            "javascript:alert(1)",
            "",
        ] {
            assert!(validate_oauth_url(bad).is_err(), "应拒绝：{bad}");
        }
    }

    #[test]
    #[ignore = "live smoke test: reads local transcripts and calls official credit usage API"]
    fn live_usage_stats_smoke() {
        let out = usage_stats_blocking(7, None).expect("usage stats should run");
        eprintln!(
            "usage smoke: days={} token_calls={} token_total={} token_input={} token_output={} token_cache_read={} credit={} requests={} failures={} accounts={} models={}",
            out.days,
            out.token.totals.calls,
            out.token.totals.total,
            out.token.totals.input,
            out.token.totals.output,
            out.token.totals.cache_read,
            out.credit.totals.credit,
            out.credit.totals.requests,
            out.credit.failures.len(),
            out.credit.accounts.len(),
            out.credit.models.len(),
        );
        for f in &out.credit.failures {
            eprintln!("usage smoke failure uid={} error={}", &f.uid[..f.uid.len().min(8)], f.error);
        }
        assert!(out.token.files > 0 || !out.token.daily.is_empty());
        assert_eq!(out.token.daily.len(), 7);
    }
}
