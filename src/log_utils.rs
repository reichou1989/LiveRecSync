//! Shared log rotation, bounded tail-reading and redaction helpers.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

pub const DEFAULT_LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_LOG_KEEP_FILES: usize = 3;
pub const MAX_LOG_READ_BYTES: u64 = 512 * 1024;

/// Effective policy for the local fnOS App. Registered at engine startup and
/// whenever settings are saved, so all append_line writers use the selected mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppLogPolicy {
    pub mode: String,
    pub max_bytes: u64,
    pub max_days: u64,
    /// Total files kept for one logical log INCLUDING the file being written.
    pub max_files_total: usize,
}

impl AppLogPolicy {
    pub fn from_settings(s: &crate::models::Settings) -> Self {
        let keep = s.log_keep_files.clamp(1, 20);
        Self {
            mode: match s.log_rotation.as_str() { "daily" => "daily", "both" => "both", _ => "size" }.into(),
            max_bytes: s.log_max_bytes_mb.max(1).saturating_mul(1024 * 1024),
            max_days: s.log_max_days.clamp(1, 365),
            max_files_total: keep,
        }
    }
    pub fn uses_size(&self) -> bool { self.mode == "size" || self.mode == "both" }
    pub fn uses_daily(&self) -> bool { self.mode == "daily" || self.mode == "both" }
    pub fn archives(&self) -> usize { self.max_files_total.saturating_sub(1) }
}

static APP_LOG_POLICY: RwLock<Option<AppLogPolicy>> = RwLock::new(None);

pub fn configure_app_log_policy(settings: &crate::models::Settings) {
    let mut guard = APP_LOG_POLICY.write().unwrap_or_else(|e| e.into_inner());
    *guard = Some(AppLogPolicy::from_settings(settings));
}

pub fn app_log_policy() -> Option<AppLogPolicy> {
    APP_LOG_POLICY.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn redact_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_inclusive(char::is_whitespace) {
        let lead: String = token.chars().take_while(|c| !c.is_whitespace()).collect();
        let lower = lead.to_ascii_lowercase();
        if lower.contains("cookie=") || lower.starts_with("cookie:") || lower.starts_with("set-cookie:") || lower.starts_with("authorization:") || lower.contains("token=") || lower.contains("password=") || lower.contains("passwd=") || lower.contains("secret=") || lower.contains("api_key=") {
            if let Some((key, _)) = lead.split_once('=') {
                out.push_str(key); out.push_str("=[REDACTED]");
            } else {
                out.push_str("[REDACTED]");
            }
            let ws: String = token.chars().rev().take_while(|c| c.is_whitespace()).collect::<String>().chars().rev().collect();
            out.push_str(&ws);
            continue;
        }
        out.push_str(token);
    }
    out
}

pub fn rotated_path(path: &Path, index: usize) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("log");
    path.with_file_name(format!("{name}.{index}"))
}

/// Legacy rename rotation used only by older/inner helpers. Prefer the policy functions.
pub fn rotate_if_needed(path: &Path, max_bytes: u64, keep_files: usize) -> std::io::Result<()> {
    let Ok(meta) = fs::metadata(path) else { return Ok(()) };
    if max_bytes == 0 || meta.len() < max_bytes { return Ok(()); }
    let keep = keep_files.max(1);
    for i in (1..=keep).rev() {
        let src = if i == 1 { path.to_path_buf() } else { rotated_path(path, i - 1) };
        let dst = rotated_path(path, i);
        if src.exists() {
            if i == keep && dst.exists() { let _ = fs::remove_file(&dst); }
            let _ = fs::rename(&src, &dst);
        }
    }
    Ok(())
}

/// Copy a live file into `.1` and shift older copies, then truncate the original
/// INODE in place. This is safe for tracing, log pumps and external services
/// holding an append descriptor. `archives` excludes the active file.
pub fn copytruncate_rotate(path: &Path, archives: usize) -> std::io::Result<bool> {
    let meta = match fs::metadata(path) { Ok(m) if m.is_file() => m, _ => return Ok(false) };
    if meta.len() == 0 { return Ok(false); }
    if archives == 0 {
        OpenOptions::new().write(true).open(path)?.set_len(0)?;
        return Ok(true);
    }
    // Drop the oldest, then shift .n-1 -> .n, stopping before .1.
    let oldest = rotated_path(path, archives);
    if oldest.exists() { let _ = fs::remove_file(&oldest); }
    for i in (2..=archives).rev() {
        let src = rotated_path(path, i - 1);
        if src.exists() {
            let _ = fs::remove_file(rotated_path(path, i));
            let _ = fs::rename(&src, rotated_path(path, i));
        }
    }
    let first = rotated_path(path, 1);
    // fs::copy replaces content atomically enough for logs; on failure leave active intact.
    fs::copy(path, &first)?;
    OpenOptions::new().write(true).open(path)?.set_len(0)?;
    Ok(true)
}

/// Local-date based rotation, independent of wall-clock timezone assumptions.
pub fn date_changed_since_write(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    if meta.len() == 0 { return false; }
    let Ok(modified) = meta.modified() else { return false };
    let Ok(age) = modified.elapsed() else { return false };
    // Natural-day boundary: compare local calendar dates, not just elapsed 24h.
    let m: chrono::DateTime<chrono::Local> = modified.into();
    m.format("%Y-%m-%d").to_string() != chrono::Local::now().format("%Y-%m-%d").to_string()
        && age.as_secs() > 0
}

/// Rotate one local file according to policy. Returns Ok(true) when rotated.
pub fn rotate_by_policy(path: &Path, policy: &AppLogPolicy) -> std::io::Result<bool> {
    let meta = match fs::metadata(path) { Ok(m) if m.is_file() => m, _ => return Ok(false) };
    let by_size = policy.uses_size() && meta.len() >= policy.max_bytes;
    let by_date = policy.uses_daily() && date_changed_since_write(path);
    if !(by_size || by_date) { return Ok(false); }
    copytruncate_rotate(path, policy.archives())
}

/// Apply rotation and conditional age pruning to one local log.
pub fn maintain_local_log(path: &Path, policy: &AppLogPolicy) {
    if let Ok(true) = rotate_by_policy(path, policy) {
        if policy.uses_daily() { prune_rotated_by_age(path, policy.max_days); }
    }
    // Size-only mode deliberately ignores max_days. Daily/both prune old archives
    // even if the active file was rotated earlier by another append call.
    if policy.uses_daily() { prune_rotated_by_age(path, policy.max_days); }
}

/// Append one sanitized line. When the App policy is registered it is applied
/// immediately; the legacy constants are only a fallback for isolated tests.
pub fn append_line(path: &Path, line: &str, max_bytes: u64, keep_files: usize) {
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    if let Some(policy) = app_log_policy() {
        let _ = fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
        maintain_local_log(path, &policy);
    } else {
        let _ = rotate_if_needed(path, max_bytes, keep_files);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", redact_secrets(line).chars().take(4000).collect::<String>());
    }
}

pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                while let Some(&x) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&x) { break; }
                }
                continue;
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Normalize CRLF, LF and standalone CR (FFmpeg progress overwrites), strip ANSI
/// and bound each line so a terminal-style log renders as readable rows.
pub fn normalize_log_lines(text: &str, max_chars: usize) -> Vec<String> {
    let clean = strip_ansi(text);
    let max_chars = max_chars.max(64);
    clean.split(|c| c == '\n' || c == '\r')
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            if l.chars().count() > max_chars {
                let mut s: String = l.chars().take(max_chars.saturating_sub(1)).collect();
                s.push('…');
                s
            } else { l.to_string() }
        })
        .collect()
}

/// Conservative display-only severity inference for raw FFmpeg/system lines.
pub fn infer_log_level(line: &str) -> &'static str {
    let l = line.to_ascii_lowercase();
    let errs = [" error", "error:", "failed", "failure", "fatal", "panic", "invalid data", "connection refused", "no such host", "timed out", "broken pipe", "cannot open", "could not", "无法", "失败", "错误"];
    let warns = ["warn", "deprecated", "non-monotonic", "discontinuity", "corrupt", "missing", "reconnect", "slow", "overrun", "dropped", "警告"];
    if errs.iter().any(|p| l.contains(p)) || l.starts_with("error") { "error" }
    else if warns.iter().any(|p| l.contains(p)) { "warn" }
    else if l.contains("debug") || l.contains("trace") { "debug" }
    else { "info" }
}

pub fn tail_text(path: &Path, lines: usize, max_bytes: u64) -> (Vec<String>, bool) {
    let Ok(meta) = fs::metadata(path) else { return (Vec::new(), false) };
    let len = meta.len();
    let start = len.saturating_sub(max_bytes.max(1));
    let truncated = start > 0;
    let mut f = match fs::File::open(path) { Ok(f) => f, Err(_) => return (Vec::new(), truncated) };
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::with_capacity((len - start) as usize);
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let mut out = normalize_log_lines(&text, 4000);
    if truncated && !out.is_empty() { out.remove(0); }
    let take = lines.clamp(1, 10000);
    if out.len() > take { out = out.split_off(out.len() - take); }
    (out, truncated)
}

pub fn prune_rotated_by_age(path: &Path, max_days: u64) {
    if max_days == 0 { return; }
    let cutoff = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(max_days.saturating_mul(86400)));
    let Some(cutoff) = cutoff else { return };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
    let Some(parent) = path.parent() else { return };
    let prefix = format!("{name}.");
    if let Ok(entries) = fs::read_dir(parent) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if let Some(suffix) = n.strip_prefix(&prefix) {
                if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(meta) = e.metadata() {
                        if let Ok(modified) = meta.modified() {
                            if modified < cutoff { let _ = fs::remove_file(e.path()); }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalize_handles_cr_progress_and_ansi() {
        let lines = normalize_log_lines("\u{1b}[33mframe= 10\u{1b}[0m\rframe= 20\r\nlast\n", 100);
        assert_eq!(lines, vec!["frame= 10", "frame= 20", "last"]);
        assert_eq!(infer_log_level("ERROR: Connection refused"), "error");
        assert_eq!(infer_log_level("non-monotonic DTS warning"), "warn");
    }
    #[test]
    fn app_policy_size_only_ignores_days_and_counts_active() {
        let dir = std::env::temp_dir().join(format!("lr-logpolicy-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.log");
        let pol = AppLogPolicy { mode: "size".into(), max_bytes: 10, max_days: 1, max_files_total: 3 };
        for i in 0..10 { fs::write(&p, format!("{:010}", i)).unwrap(); }
        rotate_by_policy(&p, &pol).unwrap();
        assert!(p.exists() && fs::metadata(&p).unwrap().len() == 0);
        assert!(rotated_path(&p, 1).exists());
        assert!(!rotated_path(&p, 2).exists());
        for i in 0..10 { fs::write(&p, format!("{:010}", i)).unwrap(); }
        rotate_by_policy(&p, &pol).unwrap();
        assert!(rotated_path(&p, 2).exists());
        for i in 0..10 { fs::write(&p, format!("{:010}", i)).unwrap(); }
        rotate_by_policy(&p, &pol).unwrap();
        // Always exactly active + two archives with total slots = 3.
        let count = fs::read_dir(&dir).unwrap().flatten().count();
        assert_eq!(count, 3);
        let _ = fs::remove_dir_all(dir);
    }
}
