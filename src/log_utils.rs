//! Shared log rotation and bounded tail-reading helpers.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_LOG_KEEP_FILES: usize = 3;
pub const MAX_LOG_READ_BYTES: u64 = 512 * 1024;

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
            if token.ends_with('\n') { out.push('\n'); }
            continue;
        }
        out.push_str(token);
    }
    out
}

fn rotated_path(path: &Path, index: usize) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("log");
    path.with_file_name(format!("{name}.{index}"))
}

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

pub fn append_line(path: &Path, line: &str, max_bytes: u64, keep_files: usize) {
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    let _ = rotate_if_needed(path, max_bytes, keep_files);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", redact_secrets(line).chars().take(4000).collect::<String>());
    }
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
    let mut out: Vec<String> = text.lines().map(|l| l.chars().take(4000).collect()).collect();
    if truncated && !out.is_empty() { out.remove(0); }
    let take = lines.clamp(1, 2000);
    if out.len() > take { out = out.split_off(out.len() - take); }
    (out, truncated)
}

pub fn prune_rotated_by_age(path: &Path, max_days: u64) {
    if max_days == 0 { return; }
    let cutoff = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(max_days * 86400));
    let Some(cutoff) = cutoff else { return };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
    let Some(parent) = path.parent() else { return };
    let prefix = format!("{name}.");
    if let Ok(entries) = fs::read_dir(parent) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with(&prefix) && n != name {
                if let Ok(meta) = e.metadata() {
                    if let Ok(modified) = meta.modified() {
                        if modified < cutoff { let _ = fs::remove_file(e.path()); }
                    }
                }
            }
        }
    }
}
