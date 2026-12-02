//! 检查更新：问 GitHub 最新 Release 是哪个版本。
//!
//! 两条路，都是**可失败**的：
//! 1. `api.github.com/repos/.../releases/latest` —— 有版本号、发布时间、更新说明，
//!    但未登录调用有速率限制（60 次/小时/IP）；
//! 2. API 失败时退到网页版 `releases/latest`，跟随 302 拿最终地址里的 tag。
//!
//! 网络不通、被墙、curl 缺失都只返回 Err，由调用方决定「静默忽略」还是
//! 「弹一句提示」。这个模块不碰任何本地状态，检查更新失败绝不影响软件使用。

use crate::http;
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

const REPO: &str = "ddGuo/workbuddy-hub";
const API_LATEST: &str = "https://api.github.com/repos/ddGuo/workbuddy-hub/releases/latest";
const WEB_LATEST: &str = "https://github.com/ddGuo/workbuddy-hub/releases/latest";
const WEB_HOME: &str = "https://github.com/ddGuo/workbuddy-hub/releases/";

/// 一次检查的结果。`has_update` 由版本号比较得出。
#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub has_update: bool,
    /// 发布页地址（点「去下载」时打开）
    pub url: String,
    /// 发布时间（原样字符串）
    #[serde(default)]
    pub published_at: String,
    /// Release 说明，截断到 2000 字
    #[serde(default)]
    pub notes: String,
    /// 拿不到最新版本时，这里给出失败原因（界面仍可展示当前版本）
    #[serde(default)]
    pub error: String,
}

/// 解析 `v0.1.25` / `0.1.25` / `v1.2` 这类版本号。
pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let s = text.trim().trim_start_matches(['v', 'V']);
    let mut parts = s.split(['.', '-', '+']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// 检查最新版本。`current` 传 `CARGO_PKG_VERSION`。
pub fn check(current: &str) -> Result<UpdateInfo> {
    let current = current.trim();
    match check_api() {
        Ok(mut info) => {
            info.current = current.to_string();
            info.has_update = is_newer(&info.latest, current);
            Ok(info)
        }
        Err(api_err) => {
            // 退到网页版：只能拿到版本号，拿不到更新说明
            let latest = check_web().with_context(|| format!("接口失败：{api_err}"))?;
            Ok(UpdateInfo {
                current: current.to_string(),
                has_update: is_newer(&latest, current),
                latest,
                url: WEB_HOME.to_string(),
                published_at: String::new(),
                notes: String::new(),
                error: String::new(),
            })
        }
    }
}

/// 检查只用于界面显示：失败也不打扰用户，返回带 `error` 的结果。
pub fn check_lenient(current: &str) -> UpdateInfo {
    match check(current) {
        Ok(info) => info,
        Err(e) => UpdateInfo {
            current: current.to_string(),
            latest: String::new(),
            has_update: false,
            url: WEB_HOME.to_string(),
            published_at: String::new(),
            notes: String::new(),
            error: e.to_string(),
        },
    }
}

fn check_api() -> Result<UpdateInfo> {
    let headers = vec![
        (
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        ),
        (
            "User-Agent".to_string(),
            format!("workbuddy-hub/{}", env!("CARGO_PKG_VERSION")),
        ),
    ];
    // 6 秒：被墙/超时都不能拖住界面
    let (code, body) = http::send_raw_timeout("GET", API_LATEST, &headers, None, 6)?;
    if code >= 400 {
        anyhow::bail!("HTTP {code}");
    }
    let v: Value = serde_json::from_str(&body).context("Release 接口返回的不是 JSON")?;
    let tag = v
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .context("Release 里没有 tag_name")?;
    Ok(UpdateInfo {
        current: String::new(),
        latest: tag.trim().to_string(),
        has_update: false,
        url: v
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or(WEB_HOME)
            .to_string(),
        published_at: v
            .get("published_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        notes: truncate(
            v.get("body").and_then(Value::as_str).unwrap_or(""),
            2000,
        ),
        error: String::new(),
    })
}

fn check_web() -> Result<String> {
    let final_url = http::effective_url(WEB_LATEST, 6)?;
    let tag = final_url
        .split("/tag/")
        .nth(1)
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .context("重定向地址里没有 tag")?;
    Ok(tag.to_string())
}

/// `latest` 是否比 `current` 新。解析不出来时按「没有更新」处理，
/// 免得因为奇怪的 tag 名弹一个假的升级提示。
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn truncate(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let cut: String = t.chars().take(max).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_shapes() {
        assert_eq!(parse_version("v0.1.25"), Some((0, 1, 25)));
        assert_eq!(parse_version("0.2"), Some((0, 2, 0)));
        assert_eq!(parse_version("V1.0.0-beta.1"), Some((1, 0, 0)));
        assert_eq!(parse_version("nightly"), None);
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.1.26", "0.1.25"));
        assert!(!is_newer("v0.1.25", "0.1.25"));
        assert!(!is_newer("v0.1.9", "0.1.25"));
        assert!(!is_newer("garbage", "0.1.25"));
    }

    #[test]
    fn truncates_long_notes() {
        let text = "a".repeat(30);
        let cut = truncate(&text, 10);
        assert!(cut.ends_with('…'));
        assert_eq!(cut.chars().count(), 11);
    }
}
