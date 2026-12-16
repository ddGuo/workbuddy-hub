//! 本地状态文件的原子写入：同目录临时文件 + fsync + rename。
//!
//! `tokens.json`、`ownership.json`、`credits.json` 这类文件既是程序随时会读的
//! 状态，也是出错时唯一的恢复依据。直接 `fs::write` 覆盖有两个问题：
//! 写一半时断电/被杀会留下半截 JSON；多个线程同时写同一个固定临时名会互相踩。
//! 因此这里用「进程号 + 时间 + 序号」生成唯一临时文件，写完刷盘后再原子替换。

use anyhow::{Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_path(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        ".{name}.tmp-{}-{nanos}-{seq}",
        std::process::id()
    )))
}

/// 把 `bytes` 写到 `path`：先写唯一临时文件并刷盘，再原子替换目标文件。
///
/// 失败时尽量清理临时文件，目标文件保持原样。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_path(path)?;
    let written = (|| -> Result<()> {
        if let Some(dir) = tmp.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)
                    .with_context(|| format!("创建目录失败：{}", dir.display()))?;
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("创建临时文件失败：{}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("写入临时文件失败：{}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("同步临时文件失败：{}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, path)
            .with_context(|| format!("替换文件失败：{}", path.display()))?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_content_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!("hub-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        write_atomic(&path, b"old").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writes_never_leave_half_a_file() {
        let dir = std::env::temp_dir().join(format!("hub-atomic-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        write_atomic(&path, b"init").unwrap();
        let mut handles = Vec::new();
        for i in 0..8u8 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                let body = vec![i + b'a'; 4096];
                write_atomic(&p, &body).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let got = fs::read(&path).unwrap();
        assert_eq!(got.len(), 4096);
        assert!(got.iter().all(|b| *b == got[0]), "读到半写/混合内容");
        let _ = fs::remove_dir_all(&dir);
    }
}
