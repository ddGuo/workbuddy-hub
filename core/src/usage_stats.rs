//! 用量统计：本机会话的 Token 消耗 + 官方用量接口的积分消耗。
//!
//! - Token 来自 `~/.workbuddy/projects/**/*.jsonl`，按 `sessionId` 映射到账号；
//!   同一份记录（导入/复制出来的整行）按整行 sha256 + 文件内出现序号去重。
//! - 积分来自官方 `POST /billing/meter/get-user-request-usage`；请求需要账号自己的
//!   access token，由调用方（Tauri 层）按账号逐个获取。
//! - 时间统一按 hub 现有约定 UTC+8 展示和切天。

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

const TOKEN_INPUT_FIELDS: &[&str] = &["input_tokens", "prompt_tokens", "inputTokens", "promptTokens"];
const TOKEN_OUTPUT_FIELDS: &[&str] = &["output_tokens", "completion_tokens", "outputTokens", "completionTokens"];
const TOKEN_CACHE_READ_FIELDS: &[&str] = &["cache_read_input_tokens", "cache_read_tokens", "cacheReadTokens", "cached_tokens", "cacheTokens"];
const TOKEN_CACHE_WRITE_FIELDS: &[&str] = &["cache_write_input_tokens", "cacheWriteInputTokens", "cache_creation_input_tokens", "cache_write_tokens", "prompt_cache_write_tokens", "cacheWriteTokens", "cachedWriteTokens"];

fn has_usage_hint(line: &str) -> bool {
    const HINTS: &[&str] = &[
        "\"inputTokens\"", "\"input_tokens\"", "\"prompt_tokens\"", "\"promptTokens\"",
        "\"outputTokens\"", "\"output_tokens\"", "\"completion_tokens\"", "\"completionTokens\"",
        "\"cacheReadTokens\"", "\"cache_read_tokens\"", "\"cache_write_input_tokens\"",
    ];
    HINTS.iter().any(|h| line.contains(h))
}

fn num_value(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn number_field(v: &Value, fields: &[&str]) -> i64 {
    let Some(obj) = v.as_object() else { return 0 };
    for field in fields {
        if let Some(n) = obj.get(*field).and_then(|x| num_value(x)) {
            if n.is_finite() && n >= 0.0 {
                return n.round() as i64;
            }
        }
    }
    0
}

fn positive_number_field(v: &Value, fields: &[&str]) -> i64 {
    let value = number_field(v, fields);
    if value > 0 { value } else { 0 }
}

fn token_fields_present(obj: &serde_json::Map<String, Value>) -> bool {
    TOKEN_INPUT_FIELDS.iter().chain(TOKEN_OUTPUT_FIELDS.iter())
        .chain(TOKEN_CACHE_READ_FIELDS.iter()).chain(TOKEN_CACHE_WRITE_FIELDS.iter())
        .any(|f| obj.contains_key(*f))
}

fn find_usage(value: &Value, depth: u8) -> Option<&Value> {
    if depth > 4 { return None; }
    match value {
        Value::Object(map) => {
            if token_fields_present(map) {
                return Some(value);
            }
            for child in map.values() {
                if let Some(found) = find_usage(child, depth + 1) {
                    return Some(found);
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_usage(child, depth + 1) {
                    return Some(found);
                }
            }
        }
        _ => {}
    }
    None
}

fn find_text(value: &Value, fields: &[&str], depth: u8) -> String {
    if depth > 4 { return String::new(); }
    match value {
        Value::Object(map) => {
            for field in fields {
                if let Some(s) = map.get(*field).and_then(Value::as_str) {
                    let t = s.trim();
                    if !t.is_empty() { return t.to_string(); }
                }
            }
            for child in map.values() {
                let t = find_text(child, fields, depth + 1);
                if !t.is_empty() { return t; }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                let t = find_text(child, fields, depth + 1);
                if !t.is_empty() { return t; }
            }
        }
        _ => {}
    }
    String::new()
}

fn cache_read_of(usage: &Value) -> i64 {
    let flat = positive_number_field(usage, TOKEN_CACHE_READ_FIELDS);
    if flat > 0 { return flat; }
    if let Some(v) = usage.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")).and_then(num_value) {
        if v > 0.0 { return v.round() as i64; }
    }
    if let Some(arr) = usage.get("inputTokensDetails").and_then(Value::as_array) {
        for item in arr {
            if let Some(v) = item.get("cached_tokens").and_then(num_value) {
                if v > 0.0 { return v.round() as i64; }
            }
        }
    }
    0
}

fn cache_write_of(usage: &Value) -> i64 {
    let flat = positive_number_field(usage, TOKEN_CACHE_WRITE_FIELDS);
    if flat > 0 { return flat; }
    0
}

fn cache_write_for_record(record: &Value, usage: &Value) -> i64 {
    let selected = cache_write_of(usage);
    if selected > 0 { return selected; }
    let candidates = [
        record.get("message").and_then(|m| m.get("usage")),
        record.get("providerData").and_then(|p| p.get("usage")),
        record.get("usage"),
        record.get("providerData").and_then(|p| p.get("rawUsage")),
    ];
    for candidate in candidates.into_iter().flatten() {
        let n = cache_write_of(candidate);
        if n > 0 { return n; }
    }
    0
}

// ---------- 本地时间（UTC+8） ----------

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn local_day_start(secs: i64) -> i64 {
    (secs + 8 * 3600).div_euclid(86_400) * 86_400 - 8 * 3600
}

/// 本地日期（UTC+8）转回当天 00:00 的 unix 秒。
pub fn day_start_secs(date: &str) -> Option<i64> {
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' { return None; }
    let y: i64 = date[0..4].parse().ok()?;
    let m: u32 = date[5..7].parse().ok()?;
    let d: u32 = date[8..10].parse().ok()?;
    Some(days_from_civil(y, m, d) * 86_400 - 8 * 3600)
}

pub fn format_local_datetime(secs: i64) -> String {
    let local = secs + 8 * 3600;
    let day = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// 解析数字（秒/毫秒）或 `YYYY-MM-DD[ T]HH:MM:SS` 本地时间字符串，返回 unix 秒。
pub fn parse_time_value(v: &Value) -> Option<i64> {
    let raw = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() { return None; }
            let numeric = t.parse::<f64>().ok();
            if let Some(n) = numeric { n } else { return parse_datetime_string(t); }
        }
        _ => return None,
    };
    if !raw.is_finite() || raw <= 0.0 { return None; }
    let secs = if raw < 1e12 { raw } else { raw / 1000.0 };
    Some(secs.round() as i64)
}

fn parse_datetime_string(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() < 19 { return None; }
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b' ' && b[10] != b'T') || b[13] != b':' || b[16] != b':' { return None; }
    let y: i64 = text[0..4].parse().ok()?;
    let m: u32 = text[5..7].parse().ok()?;
    let d: u32 = text[8..10].parse().ok()?;
    let hh: i64 = text[11..13].parse().ok()?;
    let mm: i64 = text[14..16].parse().ok()?;
    let ss: i64 = text[17..19].parse().ok()?;
    let zone = text.get(19..).unwrap_or("").trim();
    let offset = if zone.ends_with('Z') { 0 } else { 8 * 3600 };
    Some(days_from_civil(y, m, d) * 86_400 + hh * 3600 + mm * 60 + ss - offset)
}

/// 最近 `days` 天的本地日期（升序，含今天）。
pub fn date_range_days(days: i64, now_secs: i64) -> Vec<String> {
    let days = days.clamp(1, 90);
    let today = local_day_start(now_secs);
    (0..days).map(|i| crate::format_date(today - (days - 1 - i) * 86_400)).collect()
}

pub fn bounds_for_days(days: i64, now_secs: i64) -> (i64, i64) {
    let days = days.clamp(1, 90);
    let from = local_day_start(now_secs) - (days - 1) * 86_400;
    (from, now_secs + 60)
}

// ---------- Token 统计 ----------

#[derive(Debug, Clone, Serialize, Default)]
pub struct TokenTotals {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total: i64,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TokenDay {
    pub date: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total: i64,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TokenModel {
    pub model: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total: i64,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TokenAccount {
    pub uid: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total: i64,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TokenStats {
    pub totals: TokenTotals,
    pub daily: Vec<TokenDay>,
    pub models: Vec<TokenModel>,
    pub accounts: Vec<TokenAccount>,
    pub files: usize,
    pub parse_errors: usize,
}

#[derive(Default, Clone)]
struct Bucket { input: i64, output: i64, cache_read: i64, cache_write: i64, calls: i64 }

impl Bucket {
    fn add(&mut self, input: i64, output: i64, cache_read: i64, cache_write: i64, calls: i64) {
        self.input += input;
        self.output += output;
        self.cache_read += cache_read;
        self.cache_write += cache_write;
        self.calls += calls;
    }
    fn total(&self) -> i64 { self.input + self.output + self.cache_write }
}

fn collect_jsonl(dir: &Path, out: &mut Vec<std::path::PathBuf>, limit: usize) {
    if out.len() >= limit { return; }
    let Ok(entries) = std::fs::read_dir(dir) else { return; };
    for entry in entries.flatten() {
        if out.len() >= limit { return; }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') { continue; }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue; };
        if ft.is_dir() {
            if name == "subagents" { continue; }
            collect_jsonl(&path, out, limit);
        } else if ft.is_file() && name.ends_with(".jsonl") {
            out.push(path);
        }
    }
}

fn record_timestamp(record: &Value, usage: &Value) -> Option<i64> {
    for key in ["timestamp", "created_at", "createdAt", "startedAt"] {
        if let Some(v) = record.get(key) {
            if let Some(t) = parse_time_value(v) { return Some(t); }
        }
    }
    usage.get("timestamp").and_then(parse_time_value)
}

fn direct_account(record: &Value) -> String {
    for key in ["accountUid", "accountId", "uid", "userId"] {
        if let Some(s) = record.get(key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() { return t.to_string(); }
        }
    }
    String::new()
}

fn source_session(record: &Value) -> String {
    for key in ["sessionId", "conversationId", "session_id", "conversation_id"] {
        if let Some(s) = record.get(key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() { return t.to_string(); }
        }
    }
    String::new()
}

/// 扫描 `projects` 下的本机会话 JSONL，聚合成近 `days` 天的 Token 用量。
pub fn scan_token_stats(
    projects: &Path,
    owners: &HashMap<String, String>,
    days: i64,
    now_secs: i64,
    account_filter: Option<&str>,
) -> TokenStats {
    let days = days.clamp(1, 90);
    let (from, until) = bounds_for_days(days, now_secs);
    let mut paths = Vec::new();
    if projects.is_dir() {
        collect_jsonl(projects, &mut paths, 5000);
    }
    let mut stats = TokenStats::default();
    stats.files = paths.len();
    let mut totals = Bucket::default();
    let mut by_day: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_model: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_account: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut seen: HashSet<String> = HashSet::new();

    for path in &paths {
        let Ok(file) = File::open(path) else { continue; };
        let mut occurrences: HashMap<String, usize> = HashMap::new();
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { continue; };
            let line = line.trim();
            if line.is_empty() || !has_usage_hint(line) { continue; }
            let record: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => { stats.parse_errors += 1; continue; },
            };
            if record.get("isSnapshotUpdate").and_then(Value::as_bool) == Some(true) { continue; }
            let usage = record.get("message").and_then(|m| find_usage(m, 0))
                .or_else(|| record.get("providerData").and_then(|p| find_usage(p, 0)))
                .or_else(|| find_usage(&record, 0));
            let Some(usage) = usage else { continue; };
            let input = number_field(usage, TOKEN_INPUT_FIELDS);
            let output = number_field(usage, TOKEN_OUTPUT_FIELDS);
            let cache_read = cache_read_of(usage);
            let cache_write = cache_write_for_record(&record, usage);
            if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 { continue; }
            let ts = record_timestamp(&record, usage).unwrap_or(now_secs);
            if ts < from || ts > until { continue; }
            let model = {
                let m = find_text(&record, &["model", "modelName", "model_id", "modelId"], 0);
                if m.is_empty() { find_text(usage, &["model", "modelName", "model_id", "modelId"], 0) } else { m }
            };
            let mut account = direct_account(&record);
            if account.is_empty() {
                let session = source_session(&record);
                let lookup = if !session.is_empty() { session.as_str() } else { stem.as_str() };
                if let Some(uid) = owners.get(lookup) {
                    account = uid.trim().to_string();
                }
            }
            if let Some(wanted) = account_filter {
                if !wanted.is_empty() && account != wanted { continue; }
            }
            let digest = hex::encode(Sha256::digest(line.as_bytes()));
            let count = occurrences.entry(digest.clone()).or_insert(0);
            *count += 1;
            if !seen.insert(format!("{digest}:{count}")) { continue; }

            totals.add(input, output, cache_read, cache_write, 1);
            let day = crate::format_date(ts);
            by_day.entry(day).or_default().add(input, output, cache_read, cache_write, 1);
            if !model.is_empty() {
                by_model.entry(model).or_default().add(input, output, cache_read, cache_write, 1);
            }
            if !account.is_empty() {
                by_account.entry(account).or_default().add(input, output, cache_read, cache_write, 1);
            }
        }
    }

    stats.totals = TokenTotals { input: totals.input, output: totals.output, cache_read: totals.cache_read, cache_write: totals.cache_write, total: totals.total(), calls: totals.calls };
    stats.daily = by_day.into_iter().map(|(date, b)| TokenDay {
        date, input: b.input, output: b.output, cache_read: b.cache_read, cache_write: b.cache_write, total: b.total(), calls: b.calls,
    }).collect();
    let mut models: Vec<TokenModel> = by_model.into_iter().map(|(model, b)| TokenModel {
        model, input: b.input, output: b.output, cache_read: b.cache_read, cache_write: b.cache_write, total: b.total(), calls: b.calls,
    }).collect();
    models.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.model.cmp(&b.model)));
    stats.models = models;
    let mut accounts: Vec<TokenAccount> = by_account.into_iter().map(|(uid, b)| TokenAccount {
        uid, input: b.input, output: b.output, cache_read: b.cache_read, cache_write: b.cache_write, total: b.total(), calls: b.calls,
    }).collect();
    accounts.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.uid.cmp(&b.uid)));
    stats.accounts = accounts;
    stats
}

/// 把没有用量的日期补 0，保证 7/30 天里每天都能显示（按日期升序）。
pub fn ensure_token_days(token: &mut TokenStats, days: i64, now_secs: i64) {
    let mut map: BTreeMap<String, TokenDay> = token.daily.drain(..).map(|d| (d.date.clone(), d)).collect();
    for date in date_range_days(days, now_secs) {
        map.entry(date.clone()).or_insert(TokenDay { date, ..Default::default() });
    }
    token.daily = map.into_values().collect();
}

// ---------- 积分用量 ----------

#[derive(Debug, Clone)]
pub struct CreditUsageRow {
    pub request_id: String,
    pub request_time: i64,
    pub usage_date: String,
    pub credit: f64,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CreditTotals { pub credit: f64, pub requests: i64 }
#[derive(Debug, Clone, Serialize, Default)]
pub struct CreditDay { pub date: String, pub credit: f64, pub requests: i64 }
#[derive(Debug, Clone, Serialize, Default)]
pub struct CreditModel { pub model: String, pub credit: f64, pub requests: i64 }
#[derive(Debug, Clone, Serialize, Default)]
pub struct CreditAccount { pub uid: String, pub credit: f64, pub requests: i64 }
#[derive(Debug, Clone, Serialize, Default)]
pub struct CreditFailure { pub uid: String, pub error: String }
#[derive(Debug, Clone, Serialize, Default)]
pub struct CreditStats {
    pub totals: CreditTotals,
    pub daily: Vec<CreditDay>,
    pub models: Vec<CreditModel>,
    pub accounts: Vec<CreditAccount>,
    pub failures: Vec<CreditFailure>,
}

fn round2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }

fn safe_text(value: &Value, max_len: usize) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    text.chars().filter(|c| *c != '\0').take(max_len).collect::<String>().trim().to_string()
}

fn model_text(value: &Value, depth: u8) -> String {
    if depth > 2 { return String::new(); }
    match value {
        Value::String(_) | Value::Number(_) => safe_text(value, 200),
        Value::Object(map) => {
            for key in ["name", "modelName", "model_name", "id", "modelId", "model_id", "slug"] {
                if let Some(child) = map.get(key) {
                    let t = model_text(child, depth + 1);
                    if !t.is_empty() { return t; }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn usage_row_model(row: &Value) -> String {
    for key in ["model", "modelName", "model_name", "modelId", "model_id", "modelInfo", "model_info"] {
        if let Some(v) = row.get(key) {
            let t = model_text(v, 0);
            if !t.is_empty() { return t; }
        }
    }
    String::new()
}

fn normalize_usage_row(raw: &Value) -> Result<CreditUsageRow> {
    let obj = raw.as_object().context("用量记录不是对象")?;
    let request_id = obj.get("requestId").map(|v| safe_text(v, 512)).unwrap_or_default();
    if request_id.is_empty() { bail!("用量记录缺少 requestId"); }
    let request_time = obj.get("requestTime").and_then(parse_time_value)
        .context("用量记录缺少有效 requestTime")?;
    let credit = obj.get("credit").and_then(num_value).filter(|v| v.is_finite() && *v >= 0.0)
        .context("用量记录的 credit 无效")?;
    Ok(CreditUsageRow {
        request_id,
        request_time,
        usage_date: crate::format_date(request_time),
        credit,
        model: usage_row_model(raw),
    })
}

fn json_code_ok(payload: &Value) -> bool {
    match payload.get("code") {
        None => true,
        Some(Value::Number(n)) => matches!(n.as_i64(), Some(0) | Some(200)),
        Some(Value::String(s)) => matches!(s.parse::<i64>().ok(), Some(0) | Some(200)),
        _ => false,
    }
}

fn api_msg(payload: &Value) -> String {
    for key in ["msg", "message", "error"] {
        if let Some(s) = payload.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return s.chars().take(160).collect();
        }
    }
    "未知错误".into()
}

/// 拉取一个账号在 [start_secs, end_secs] 内的全部积分用量（自动翻页）。
/// 返回的 rows 已按 requestId 去重；任何一页失败或分页不完整都会返回错误。
pub fn fetch_credit_usage(
    access_token: &str,
    domain: &str,
    start_secs: i64,
    end_secs: i64,
    max_pages: usize,
) -> Result<Vec<CreditUsageRow>> {
    let domain = domain.trim().trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    let domain = if domain.is_empty() { "www.workbuddy.cn" } else { domain };
    let api_host = format!("https://{domain}");
    let url = format!("{api_host}/billing/meter/get-user-request-usage");
    let headers = vec![
        ("accept".to_string(), "application/json, text/plain, */*".to_string()),
        ("content-type".to_string(), "application/json".to_string()),
        ("authorization".to_string(), format!("Bearer {access_token}")),
        ("x-client-platform".to_string(), "web".to_string()),
        ("origin".to_string(), api_host.clone()),
        ("referer".to_string(), format!("{api_host}/profile/plans-usage")),
    ];
    let page_size = 1000usize;
    let max_pages = max_pages.clamp(1, 100);
    let mut out: Vec<CreditUsageRow> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut expected_total: Option<usize> = None;
    for page in 1..=max_pages {
        let body = serde_json::json!({
            "startTime": format_local_datetime(start_secs),
            "endTime": format_local_datetime(end_secs),
            "pageNum": page,
            "pageSize": page_size,
        }).to_string();
        let (_, payload) = crate::http::send("POST", &url, &headers, Some(&body))?;
        if !json_code_ok(&payload) { bail!("官方用量接口：{}", api_msg(&payload)); }
        let data = payload.get("data").context("官方用量接口响应缺少 data")?;
        let total = data.get("total").and_then(num_value).map(|v| v as usize).context("官方用量接口分页结构无效")?;
        let list = data.get("data").and_then(Value::as_array).context("官方用量接口分页结构无效")?;
        if let Some(exp) = expected_total {
            if exp != total { bail!("官方用量接口分页总数发生变化"); }
        } else { expected_total = Some(total); }
        if list.is_empty() {
            if out.len() >= total { break; }
            bail!("官方用量分页不完整：已读取 {}/{}", out.len(), total);
        }
        for raw in list {
            let row = normalize_usage_row(raw)?;
            if seen.insert(row.request_id.clone()) { out.push(row); }
        }
        if out.len() >= total { break; }
    }
    let total = expected_total.unwrap_or(0);
    if out.len() < total { bail!("官方用量分页不完整：已读取 {}/{}", out.len(), total); }
    Ok(out)
}

#[derive(Default)]
struct CreditPair { credit: f64, requests: i64 }

/// 把多个账号的积分用量合并成页面需要的按天/模型/账号聚合。
#[derive(Default)]
pub struct CreditAccumulator {
    total_credit: f64,
    requests: i64,
    daily: BTreeMap<String, CreditPair>,
    models: BTreeMap<String, CreditPair>,
    accounts: BTreeMap<String, CreditPair>,
    failures: Vec<CreditFailure>,
}

impl CreditAccumulator {
    pub fn add_account(&mut self, uid: &str, rows: &[CreditUsageRow]) {
        for row in rows {
            self.total_credit += row.credit;
            self.requests += 1;
            let d = self.daily.entry(row.usage_date.clone()).or_default();
            d.credit += row.credit; d.requests += 1;
            let model = if row.model.is_empty() { "（未知模型）" } else { row.model.as_str() };
            let m = self.models.entry(model.to_string()).or_default();
            m.credit += row.credit; m.requests += 1;
            let a = self.accounts.entry(uid.to_string()).or_default();
            a.credit += row.credit; a.requests += 1;
        }
    }
    pub fn add_failure(&mut self, uid: &str, error: &str) {
        self.failures.push(CreditFailure { uid: uid.to_string(), error: error.chars().take(200).collect() });
    }
    pub fn finish(self, days: i64, now_secs: i64) -> CreditStats {
        let mut daily = self.daily;
        for date in date_range_days(days, now_secs) {
            daily.entry(date).or_default();
        }
        let mut models: Vec<CreditModel> = self.models.into_iter().map(|(model, p)| CreditModel { model, credit: round2(p.credit), requests: p.requests }).collect();
        models.sort_by(|a, b| b.credit.partial_cmp(&a.credit).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.requests.cmp(&a.requests)));
        let mut accounts: Vec<CreditAccount> = self.accounts.into_iter().map(|(uid, p)| CreditAccount { uid, credit: round2(p.credit), requests: p.requests }).collect();
        accounts.sort_by(|a, b| b.credit.partial_cmp(&a.credit).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.requests.cmp(&a.requests)));
        CreditStats {
            totals: CreditTotals { credit: round2(self.total_credit), requests: self.requests },
            daily: daily.into_iter().map(|(date, p)| CreditDay { date, credit: round2(p.credit), requests: p.requests }).collect(),
            models,
            accounts,
            failures: self.failures,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageStatsOut {
    pub days: i64,
    pub generated_at: i64,
    pub token: TokenStats,
    pub credit: CreditStats,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("hub-usage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn local_datetime_roundtrip() {
        let secs = 1_792_571_760_i64; // 2026-10-21 16:36:00 UTC+8
        assert_eq!(format_local_datetime(secs), "2026-10-21 16:36:00");
        assert_eq!(parse_datetime_string("2026-10-21 16:36:00"), Some(secs));
        assert_eq!(parse_datetime_string("2026-10-21T16:36:00"), Some(secs));
        assert_eq!(crate::format_date(secs), "2026-10-21");
    }

    #[test]
    fn scans_token_usage_dedupes_and_maps_account() {
        let root = tmp("tokens");
        let now = 1_792_571_760_i64; // 2026-10-21 16:36 UTC+8
        let ts_ms = now * 1000;
        let record = json!({
            "type": "message", "timestamp": ts_ms, "sessionId": "sess-1",
            "providerData": { "model": "glm-5.2", "usage": { "inputTokens": 100, "outputTokens": 20, "inputTokensDetails": [{"cached_tokens": 30}], "outputTokensDetails": [{"reasoning_tokens": 5}] } },
        });
        let line = record.to_string();
        std::fs::create_dir_all(root.join("cwd-a")).unwrap();
        std::fs::write(root.join("cwd-a/sess-1.jsonl"), format!("{line}\n{}", json!({"type":"message","timestamp":ts_ms,"message":{"usage":{"input_tokens": 5, "output_tokens": 2}}}).to_string())).unwrap();
        std::fs::create_dir_all(root.join("cwd-b")).unwrap();
        // 同一整行在别处出现（导入/复制）→ 只能算一次；再加上旧日期的一条。
        std::fs::write(root.join("cwd-b/sess-1-copy.jsonl"), format!("{line}\n{}", json!({"type":"message","timestamp":1_700_000_000_000_i64,"providerData":{"usage":{"inputTokens":999,"outputTokens":999}}}).to_string())).unwrap();
        let mut owners = HashMap::new();
        owners.insert("sess-1".to_string(), "uid-a".to_string());
        let stats = scan_token_stats(&root, &owners, 7, now, None);
        assert_eq!(stats.totals.input, 105);
        assert_eq!(stats.totals.output, 22);
        assert_eq!(stats.totals.cache_read, 30);
        assert_eq!(stats.totals.calls, 2);
        assert_eq!(stats.totals.total, 127);
        assert_eq!(stats.daily.len(), 1);
        assert_eq!(stats.accounts[0].uid, "uid-a");
        assert_eq!(stats.models[0].model, "glm-5.2");
        let filtered = scan_token_stats(&root, &owners, 7, now, Some("uid-b"));
        assert_eq!(filtered.totals.calls, 0);
    }

    #[test]
    fn aggregates_credit_rows_with_rounding_and_zero_days() {
        let now = 1_792_571_760_i64;
        let rows = vec![
            CreditUsageRow { request_id: "r1".into(), request_time: now, usage_date: crate::format_date(now), credit: 0.1, model: "m1".into() },
            CreditUsageRow { request_id: "r2".into(), request_time: now, usage_date: crate::format_date(now), credit: 0.2, model: "m1".into() },
        ];
        let mut acc = CreditAccumulator::default();
        acc.add_account("u1", &rows);
        let out = acc.finish(7, now);
        assert_eq!(out.totals.credit, 0.3);
        assert_eq!(out.totals.requests, 2);
        assert_eq!(out.daily.len(), 7);
        assert_eq!(out.models[0].model, "m1");
        assert_eq!(out.accounts[0].uid, "u1");
        assert_eq!(out.daily.last().unwrap().date, "2026-10-21");
    }

    #[test]
    fn normalizes_credit_row_model_shapes() {
        let row = json!({ "requestId": "r1", "requestTime": "2026-10-21 16:36:00", "credit": "0.15", "model": { "name": "GLM-5.2" } });
        let n = normalize_usage_row(&row).unwrap();
        assert_eq!(n.usage_date, "2026-10-21");
        assert_eq!(n.credit, 0.15);
        assert_eq!(n.model, "GLM-5.2");
    }

    #[test]
    fn live_scan_actual_projects_if_present() {
        let Ok(root) = crate::client_compat::data_root() else { return; };
        let projects = root.join("projects");
        if !projects.is_dir() { return; }
        let now = crate::now_secs();
        let stats = scan_token_stats(&projects, &HashMap::new(), 7, now, None);
        assert!(stats.files > 0);
        eprintln!("live token scan: files={} calls={} tokens={} models={} errors={}", stats.files, stats.totals.calls, stats.totals.total, stats.models.len(), stats.parse_errors);
    }
}
