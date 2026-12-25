//! Logging setup and log redaction helpers.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone)]
struct SharedFile {
    path: PathBuf,
    state: Arc<Mutex<FileState>>,
}

struct FileState {
    file: Option<File>,
    opened_at: Instant,
}

impl SharedFile {
    fn new(path: PathBuf, file: File) -> Self {
        Self {
            path,
            state: Arc::new(Mutex::new(FileState { file: Some(file), opened_at: Instant::now() })),
        }
    }

    fn write_bytes(&self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Close/reopen periodically so the hourly log rotation can rename the active file
        // (especially on Windows, where an open handle blocks rename).
        if state.file.is_none() || state.opened_at.elapsed() >= Duration::from_secs(2) {
            state.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
            state.opened_at = Instant::now();
        }
        state.file.as_mut().unwrap().write(buf)
    }

    fn flush(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = state.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

struct FileHandle(SharedFile);

impl Write for FileHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_bytes(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<'a> MakeWriter<'a> for SharedFile {
    type Writer = FileHandle;
    fn make_writer(&'a self) -> Self::Writer {
        FileHandle(self.clone())
    }
}

/// Initialise tracing to a file (and optionally stdout when `LIVERECSYNC_LOG_STDOUT=1`).
pub fn init(log_path: &Path) -> Result<()> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("打开日志文件失败：{}", log_path.display()))?;
    let shared = SharedFile::new(log_path.to_path_buf(), file);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,liverecsync=debug"));
    let stdout = matches!(std::env::var("LIVERECSYNC_LOG_STDOUT").as_deref(), Ok("1") | Ok("true"));
    if stdout {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_target(false)
            .with_writer(shared)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_target(false)
            .with_writer(shared)
            .try_init();
    }
    Ok(())
}

/// Append a sanitized line to a per-room/recording log file.
pub fn append_room_log(path: &Path, line: &str) {
    let out = format!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), redact(line));
    crate::log_utils::append_line(path, &out, crate::log_utils::DEFAULT_LOG_ROTATE_BYTES, crate::log_utils::DEFAULT_LOG_KEEP_FILES);
}

/// Redact URLs' query strings, cookies and authorization headers from text that may be logged.
pub fn redact(input: &str) -> String {
    // 1) Redact query strings on http(s)/rtmp URLs, keeping scheme+host+path for diagnosis.
    let schemes = ["https://", "http://", "rtmp://", "rtmps://"];
    let mut out = String::with_capacity(input.len());
    let mut remaining = input;
    loop {
        let mut earliest: Option<(usize, &str)> = None;
        for scheme in schemes {
            if let Some(pos) = remaining.find(scheme) {
                if earliest.map_or(true, |(p, _)| pos < p) {
                    earliest = Some((pos, scheme));
                }
            }
        }
        let Some((pos, scheme)) = earliest else {
            out.push_str(remaining);
            break;
        };
        out.push_str(&remaining[..pos]);
        let after = pos + scheme.len();
        let rest = &remaining[after..];
        let end_rel = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(rest.len());
        let segment = &remaining[pos..after + end_rel];
        if let Some(q) = segment.find('?') {
            out.push_str(&segment[..q]);
            out.push_str("?<redacted>");
        } else {
            out.push_str(segment);
        }
        remaining = &remaining[after + end_rel..];
    }
    // 2) Redact header-like secrets line by line.
    let markers = ["cookie:", "set-cookie:", "authorization:", "password=", "passwd=", "szpassword=", "token=", "secret=", "api_key="];
    out.lines()
        .map(|line| {
            let lower = line.to_ascii_lowercase();
            let mut cut: Option<usize> = None;
            for marker in markers {
                if let Some(pos) = lower.find(marker) {
                    let keep_end = pos + marker.len();
                    cut = Some(cut.map_or(keep_end, |c| c.min(keep_end)));
                }
            }
            match cut {
                Some(k) => format!("{} <redacted>", &line[..k]),
                None => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read the tail of a log file. Never fails the API for a missing file.
pub fn tail_lines(path: &Path, max_lines: usize) -> (Vec<String>, Option<u64>) {
    let (lines, _) = crate::log_utils::tail_text(path, max_lines, crate::log_utils::MAX_LOG_READ_BYTES);
    let age = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs());
    (lines, age)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_url_query_and_cookie() {
        let line = "GET https://example.com/live/master.m3u8?aid=secret&token=abc failed; Cookie: ttwid=123; session=xyz";
        let out = redact(line);
        assert!(!out.contains("secret"));
        assert!(!out.contains("token=abc"));
        assert!(!out.contains("ttwid=123"));
        assert!(out.contains("https://example.com/live/master.m3u8?<redacted>"));
    }

    #[test]
    fn redacts_rtmp_query() {
        let out = redact("rtmp://cdn.example.com/live/room?key=abcdef");
        assert_eq!(out, "rtmp://cdn.example.com/live/room?<redacted>");
    }
}
