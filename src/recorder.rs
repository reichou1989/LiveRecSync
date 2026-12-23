//! FFmpeg supervision, direct-to-archive segmented MPEG-TS capture and per-segment lossless MP4 conversion.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

use crate::config::AppPaths;
use crate::logging::{append_room_log, redact};
use crate::models::{
    FfmpegHealth, Quality, RecordingFile, Settings,
};
use crate::platform::{StreamInfo as PlatformStreamInfo, StreamProtocol};
use crate::socks_bridge::SocksBridge;

#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error("启动 FFmpeg 失败：{0}")]
    Spawn(String),
    #[error("准备工作目录失败：{0}")]
    WorkDir(String),
    #[error("FFmpeg 进程错误：{0}")]
    Process(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Natural,
    Stopped,
    StorageLow,
    StallDetected,
    StartupTimeout,
}

#[derive(Debug)]
pub struct SessionOutcome {
    pub reason: StopReason,
    pub exit_code: Option<i32>,
    pub confirmed: bool,
    pub forced_kill: bool,
    pub size_bytes: u64,
    pub stderr_tail: Vec<String>,
    pub error: Option<String>,
    /// Final per-segment files produced by this session, in part order. Set by `record_session`
    /// after completed TS segments have been remuxed/validated (or preserved on failure).
    pub files: Vec<RecordingFile>,
    pub conversion_errors: Vec<String>,
}

pub struct SessionRequest<'a> {
    pub paths: &'a AppPaths,
    pub room_id: u64,
    pub platform: crate::models::Platform,
    pub stream: PlatformStreamInfo,
    pub quality: Quality,
    pub settings: Settings,
    /// Archive directory that directly receives `{file_prefix}_NNN.ts` and MP4 files.
    pub output_dir: PathBuf,
    pub file_prefix: String,
    pub log_file: PathBuf,
    pub progress: Arc<AtomicU64>,
    /// Live disk threshold in bytes, updated immediately when settings are saved.
    pub threshold_bytes: Arc<AtomicU64>,
    /// Test-only override for segment duration in seconds. Production passes None and derives from settings.
    pub segment_override_secs: Option<u64>,
    /// Optional saved SOCKS5 upstream for the FFmpeg media stream only. When set, a loopback-only
    /// HTTP CONNECT bridge relays FFmpeg through that SOCKS5 proxy; when None the stream is direct.
    pub stream_proxy_url: Option<String>,
}

/// Information about the ffmpeg/ffprobe pair actually available at runtime.
pub async fn check_ffmpeg(paths: &AppPaths) -> FfmpegHealth {
    let mut ffmpeg_ok = false;
    let mut version = String::new();
    match Command::new(&paths.ffmpeg).arg("-version").stdin(Stdio::null()).output().await {
        Ok(out) if out.status.success() => {
            ffmpeg_ok = true;
            let text = String::from_utf8_lossy(&out.stdout);
            version = text
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches("ffmpeg version ")
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
        }
        _ => {}
    }
    let ffprobe_ok = Command::new(&paths.ffprobe)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);
    FfmpegHealth {
        available: ffmpeg_ok,
        path: paths.ffmpeg.display().to_string(),
        version,
        ffprobe_available: ffprobe_ok,
    }
}

pub fn available_bytes(path: &Path) -> u64 {
    fs2::available_space(path).unwrap_or(0)
}

pub fn total_bytes(path: &Path) -> u64 {
    fs2::total_space(path).unwrap_or(0)
}

fn segment_sequence(name: &str, prefix: &str, ext: &str) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?.strip_prefix('_')?;
    let digits = rest.strip_suffix(ext)?.strip_suffix('.')?;
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Public files are 1-based (`_001.ts`, `_001.mp4`, `_002.ts`, `_002.mp4`, ...). FFmpeg's
    // segment muxer is invoked with `-segment_start_number 1` so it writes the same public names.
    digits.parse::<u32>().ok().filter(|n| *n >= 1)
}

fn raw_ts_for_part(output_dir: &Path, prefix: &str, public_part: u32) -> PathBuf {
    output_dir.join(format!("{prefix}_{public_part:03}.ts"))
}

fn mp4_for_part(output_dir: &Path, prefix: &str, public_part: u32) -> PathBuf {
    output_dir.join(format!("{prefix}_{public_part:03}.mp4"))
}

fn list_segment_files(dir: &Path, prefix: &str, ext: &str) -> Vec<(u32, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(seq) = segment_sequence(&name, prefix, ext) {
                let path = entry.path();
                if entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
                    out.push((seq, path));
                }
            }
        }
    }
    out.sort_by_key(|(seq, _)| *seq);
    out
}

fn session_size_by_ext(dir: &Path, prefix: &str, ext: &str) -> u64 {
    list_segment_files(dir, prefix, ext)
        .into_iter()
        .filter_map(|(_, path)| fs::metadata(path).ok().map(|m| m.len()))
        .sum()
}

fn session_output_size(dir: &Path, prefix: &str) -> u64 {
    session_size_by_ext(dir, prefix, "ts").saturating_add(session_size_by_ext(dir, prefix, "mp4"))
}

/// Remove only files belonging to one direct-output session (raw TS, temp MP4 and final MP4).
pub fn cleanup_session_outputs(output_dir: &Path, prefix: &str) {
    let hidden_prefix = format!(".{prefix}_");
    if let Ok(entries) = fs::read_dir(output_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_session_output = segment_sequence(&name, prefix, "ts").is_some()
                || segment_sequence(&name, prefix, "mp4").is_some()
                || (name.starts_with(&hidden_prefix) && name.ends_with(".tmp.mp4"));
            if is_session_output && entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let _ = fs::remove_dir(output_dir);
}

/// Choose the session stem `<anchor>_<YYYY-MM-DD>_<HH-MM-SS>` in local time. If another session
/// with the same stem already exists in the archive directory (e.g. a very fast reconnect in the
/// same second), advance the timestamp one second at a time until the prefix is unique.
pub fn make_session_file_prefix(anchor: &str, started_at: i64, archive_dir: &Path) -> String {
    let base_dt: DateTime<Local> = DateTime::from_timestamp(started_at, 0)
        .map(|d| d.with_timezone(&Local))
        .unwrap_or_else(Local::now);
    let clean_anchor = sanitize_component(anchor, 40).replace('%', "_");
    let existing: Vec<String> = fs::read_dir(archive_dir)
        .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default();
    for shift in 0..3600i64 {
        let dt = base_dt + chrono::Duration::seconds(shift);
        let candidate = format!("{clean_anchor}_{}", dt.format("%Y-%m-%d_%H-%M-%S"));
        let normal_prefix = format!("{candidate}_");
        let hidden_prefix = format!(".{candidate}_");
        let collision = existing
            .iter()
            .any(|name| name.starts_with(&normal_prefix) || name.starts_with(&hidden_prefix));
        if !collision {
            return candidate;
        }
    }
    let dt = base_dt + chrono::Duration::seconds(3600);
    format!("{clean_anchor}_{}", dt.format("%Y-%m-%d_%H-%M-%S"))
}

fn signal_int(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(pid as i32, libc::SIGINT);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

pub(crate) fn append_input_args(args: &mut Vec<String>, stream: &PlatformStreamInfo, http_proxy: Option<&str>) {
    // HTTP input tuning (all four adapters return HLS/FLV over HTTP(S)).
    if matches!(stream.protocol, StreamProtocol::Hls | StreamProtocol::Flv) {
        args.extend([
            // Give HLS/FLV demuxers enough time to see real codec parameters. Without this,
            // some overseas CDN playlists (observed on PandaTV) start with metadata-only packets
            // and stream-copy output fails with "dimensions not set".
            "-analyzeduration".into(),
            "30000000".into(),
            "-probesize".into(),
            "15000000".into(),
            "-rw_timeout".into(),
            "15000000".into(),
            "-reconnect".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_delay_max".into(),
            "10".into(),
        ]);
    }
    if let Some(proxy) = http_proxy {
        // Loopback HTTP-CONNECT bridge for the opt-in stream-through-proxy mode. FFmpeg's native
        // -http_proxy cannot speak SOCKS5 directly; the bridge does, and binds to loopback only.
        args.extend(["-http_proxy".into(), proxy.into()]);
    }
    let mut user_agent: Option<String> = None;
    let mut referer: Option<String> = None;
    let mut extra_headers: Vec<String> = Vec::new();
    for (k, v) in &stream.headers {
        let kl = k.to_ascii_lowercase();
        if kl == "user-agent" {
            user_agent = Some(v.clone());
        } else if kl == "referer" {
            referer = Some(v.clone());
        } else {
            extra_headers.push(format!("{k}: {v}"));
        }
    }
    if let Some(ua) = user_agent {
        args.extend(["-user_agent".into(), ua]);
    }
    if let Some(r) = referer {
        args.extend(["-referer".into(), r]);
    }
    if !extra_headers.is_empty() {
        let joined = format!("{}\r\n", extra_headers.join("\r\n"));
        args.extend(["-headers".into(), joined]);
    }
    args.extend(["-i".into(), stream.url.clone()]);
}

fn build_ffmpeg_args(req: &SessionRequest<'_>, segment_secs: u64, http_proxy: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "warning".into(),
        "-y".into(),
    ];
    append_input_args(&mut args, &req.stream, http_proxy);
    args.extend(["-map".into(), "0:v?".into(), "-map".into(), "0:a?".into(), "-c".into(), "copy".into()]);
    if segment_secs > 0 {
        // FFmpeg's segment muxer expands `%03d`; `-segment_start_number 1` makes the first file
        // `_001.ts` directly. Completed segments are remuxed losslessly while FFmpeg continues
        // into the next numbered `.ts` file.
        let seg_pattern = req.output_dir.join(format!("{}_%03d.ts", req.file_prefix));
        args.extend([
            "-f".into(),
            "segment".into(),
            "-segment_time".into(),
            segment_secs.to_string(),
            "-segment_format".into(),
            "mpegts".into(),
            "-segment_start_number".into(),
            "1".into(),
            seg_pattern.display().to_string(),
        ]);
    } else {
        // No segment muxer: write the single public TS directly.
        args.extend([
            "-f".into(),
            "mpegts".into(),
            req.output_dir.join(format!("{}_001.ts", req.file_prefix)).display().to_string(),
        ]);
    }
    args
}

/// Test an actual direct CDN pull by running the same supervised recorder used for real captures
/// into a temporary directory until a meaningful amount of media arrives, then stopping it
/// gracefully and discarding the temporary files. Used by the proxy diagnostic.
pub async fn probe_stream(
    paths: &AppPaths,
    stream: &PlatformStreamInfo,
    _seconds: u64,
    stream_proxy_url: Option<&str>,
) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("liverecsync-probe-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&dir).map_err(|e| format!("创建拉流探测临时目录失败：{e}"))?;
    let output_dir = dir.join("output");
    let log_file = dir.join("probe.log");
    let progress = Arc::new(AtomicU64::new(0));
    let progress_poll = progress.clone();
    let (tx, rx) = watch::channel(false);
    let paths_owned = paths.clone();
    let stream_owned = stream.clone();
    let stream_proxy_owned = stream_proxy_url.map(str::to_string);
    let mut settings = Settings::default();
    settings.min_free_gb = 0.0;
    settings.stop_grace_secs = 5;
    settings.stall_timeout_secs = 15;
    let handle = tokio::spawn(async move {
        let request = SessionRequest {
            paths: &paths_owned,
            room_id: 0,
            platform: crate::models::Platform::Bilibili,
            stream: stream_owned,
            quality: Quality::Origin,
            settings,
            output_dir,
            file_prefix: "probe".to_string(),
            log_file,
            progress,
            threshold_bytes: Arc::new(AtomicU64::new(0)),
            segment_override_secs: None,
            stream_proxy_url: stream_proxy_owned,
        };
        record_session(request, rx).await
    });
    let started = Instant::now();
    // Direct CDN startup can be slow from some NAS networks; match the recorder's 40s startup
    // window plus a small margin so a slow-but-working stream is not misreported as a pull failure.
    let deadline = started + Duration::from_secs(48);
    loop {
        if handle.is_finished() {
            break;
        }
        if progress_poll.load(Ordering::Relaxed) >= 65536 {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let _ = tx.send(true);
    let outcome = match tokio::time::timeout(Duration::from_secs(12), handle).await {
        Ok(Ok(Ok(outcome))) => outcome,
        Ok(Ok(Err(e))) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("FFmpeg 拉流探测启动失败：{e}"));
        }
        Ok(Err(_)) => {
            let _ = fs::remove_dir_all(&dir);
            return Err("FFmpeg 拉流探测任务异常终止".into());
        }
        Err(_) => {
            let _ = fs::remove_dir_all(&dir);
            return Err("FFmpeg 拉流探测未在宽限时间内结束".into());
        }
    };
    let received = outcome.size_bytes.max(progress_poll.load(Ordering::Relaxed));
    let failure = match (outcome.error.clone(), outcome.stderr_tail.last().cloned()) {
        (Some(err), Some(stderr)) if !stderr.trim().is_empty() => Some(format!("{err}；FFmpeg: {stderr}")),
        (Some(err), _) => Some(err),
        (None, Some(stderr)) => Some(stderr),
        (None, None) => None,
    };
    let _ = fs::remove_dir_all(&dir);
    if outcome.confirmed && received >= 8192 {
        let route = if stream_proxy_url.is_some() { "通过已配置代理" } else { "直连 CDN" };
        Ok(format!(
            "FFmpeg 已{route}拉取到有效媒体数据 {} 字节（耗时 {:.1}s；临时数据已丢弃）",
            received,
            started.elapsed().as_secs_f64()
        ))
    } else {
        Err(failure.unwrap_or_else(|| "FFmpeg 未在 48 秒内收到有效媒体数据".to_string()))
    }
}

/// Spawn FFmpeg and supervise one capture session until natural end, stop request, low disk or stall.
pub async fn record_session(req: SessionRequest<'_>, mut stop_rx: watch::Receiver<bool>) -> Result<SessionOutcome, RecordError> {
    if *stop_rx.borrow() {
        return Ok(SessionOutcome {
            reason: StopReason::Stopped,
            exit_code: None,
            confirmed: false,
            forced_kill: false,
            size_bytes: 0,
            stderr_tail: Vec::new(),
            error: None,
            files: Vec::new(),
            conversion_errors: Vec::new(),
        });
    }
    fs::create_dir_all(&req.output_dir).map_err(|e| RecordError::WorkDir(e.to_string()))?;
    let segment_secs = req.segment_override_secs.unwrap_or_else(|| req.settings.segment_minutes.saturating_mul(60));
    let file_prefix = req.file_prefix.trim().to_string();
    if file_prefix.is_empty() {
        return Err(RecordError::WorkDir("录制文件名前缀为空".into()));
    }
    // Completed segments are converted to MP4 right beside their TS originals while FFmpeg keeps
    // recording into the next numbered TS file. Only part numbers observed for *this* prefix are
    // considered, so an older recording in the same date folder is never touched.
    let known_completed: Arc<Mutex<BTreeSet<u32>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let (conversion_tx, mut conversion_rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    let outputs_for_convert = req.output_dir.clone();
    let outputs_for_watch = req.output_dir.clone();
    let prefix_for_convert = file_prefix.clone();
    let prefix_for_watch = file_prefix.clone();
    let paths_for_convert = req.paths.clone();
    let log_for_convert = req.log_file.clone();
    let queued_for_watch = known_completed.clone();
    let converter = tokio::spawn(async move {
        let mut produced: Vec<RecordingFile> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        while let Some(part) = conversion_rx.recv().await {
            let result = convert_completed_ts(&paths_for_convert, &outputs_for_convert, &prefix_for_convert, part).await;
            match result {
                Ok(file) => {
                    append_room_log(
                        &log_for_convert,
                        &format!("分段 {part:03} 已无损转为 MP4：{}", file.mp4_path),
                    );
                    produced.push(file);
                }
                Err(err) => {
                    append_room_log(&log_for_convert, &format!("分段 {part:03} 转 MP4 失败：{err}"));
                    errors.push(format!("第 {part} 段转封装失败：{err}"));
                    // Preserve the raw TS as a playable fallback entry for this part.
                    let raw_ts = raw_ts_for_part(&outputs_for_convert, &prefix_for_convert, part);
                    produced.push(RecordingFile {
                        mp4_path: String::new(),
                        raw_path: Some(raw_ts.display().to_string()),
                        size_bytes: fs::metadata(&raw_ts).map(|m| m.len()).unwrap_or(0),
                        duration_sec: 0.0,
                        part,
                    });
                }
            }
        }
        (produced, errors)
    });
    let stream_proxy = req.stream_proxy_url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let stream_bridge = match stream_proxy {
        Some(url) => Some(SocksBridge::start(url).await.map_err(RecordError::Process)?),
        None => None,
    };
    let http_proxy = stream_bridge.as_ref().map(|b| b.http_proxy_url());
    let args = build_ffmpeg_args(&req, segment_secs, http_proxy.as_deref());
    tracing::info!(
        room_id = req.room_id,
        platform = %req.platform,
        quality = ?req.quality,
        protocol = ?req.stream.protocol,
        segment_secs,
        stream_via_proxy = stream_bridge.is_some(),
        output_dir = %req.output_dir.display(),
        file_prefix = %file_prefix,
        "启动录制进程"
    );
    append_room_log(
        &req.log_file,
        &format!(
            "启动录制：平台={} 房间={} 分段={}秒 文件前缀={} 直写目录={} 拉流={}",
            req.platform.display_name(),
            req.room_id,
            segment_secs,
            file_prefix,
            req.output_dir.display(),
            if stream_bridge.is_some() { "经已配置代理" } else { "直连 CDN" }
        ),
    );
    // Poll once per second for `NNN.ts` files that were closed by FFmpeg's segment muxer (a later
    // part exists). Send each completed part exactly once to the converter. The final part is
    // converted only after the recorder process has fully exited (see below).
    let watcher_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher_stop_clone = watcher_stop.clone();
    let conversion_tx_watch = conversion_tx.clone();
    let watcher = tokio::spawn(async move {
        while !watcher_stop_clone.load(Ordering::Relaxed) {
            let found: BTreeSet<u32> = list_segment_files(&outputs_for_watch, &prefix_for_watch, "ts")
                .into_iter()
                .map(|(seq, _)| seq)
                .collect();
            let max_seq = found.iter().next_back().copied().unwrap_or(0);
            let mut to_send: Vec<u32> = Vec::new();
            {
                let mut done = queued_for_watch.lock().unwrap_or_else(|e| e.into_inner());
                for seq in found.iter().copied().filter(|n| *n < max_seq) {
                    if done.insert(seq) {
                        to_send.push(seq);
                    }
                }
            }
            for part in to_send {
                let _ = conversion_tx_watch.send(part);
            }
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
    });
    let mut command = Command::new(&req.paths.ffmpeg);
    command.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    // Never inherit ambient proxy variables. Direct mode only talks to the CDN; opt-in stream-proxy
    // mode talks only to our explicit loopback HTTP-CONNECT bridge, which relays via the saved
    // SOCKS5 upstream. In both cases FFmpeg itself never receives upstream proxy credentials.
    for var in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        command.env_remove(var);
    }
    let mut child = command.spawn().map_err(|e| RecordError::Spawn(e.to_string()))?;
    let pid = child.id();
    let stderr = child.stderr.take();
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let log_file = req.log_file.clone();
    let tail_clone = tail.clone();
    let reader_task = tokio::spawn(async move {
        if let Some(stderr) = stderr {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let clean = redact(&line);
                append_room_log(&log_file, &format!("[ffmpeg] {clean}"));
                let mut guard = tail_clone.lock().unwrap_or_else(|e| e.into_inner());
                if guard.len() >= 40 {
                    guard.pop_front();
                }
                guard.push_back(clean);
            }
        }
    });

    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut reason: Option<StopReason> = None;
    let mut confirmed = false;
    let started = Instant::now();
    // Overseas HLS variants can need a sizeable probe window before the first media bytes flow.
    let startup_timeout = Duration::from_secs(40);
    // Phase 1: wait until the muxer has produced a meaningful amount of media or the process exits.
    loop {
        if *stop_rx.borrow() {
            reason = Some(StopReason::Stopped);
            break;
        }
        let size = session_output_size(&req.output_dir, &file_prefix);
        req.progress.store(size, Ordering::Relaxed);
        if size >= 2048 {
            confirmed = true;
            break;
        }
        if started.elapsed() >= startup_timeout {
            reason = Some(StopReason::StartupTimeout);
            break;
        }
        tokio::select! {
            res = child.wait() => {
                match res {
                    Ok(st) => { exit_status = Some(st); break; }
                    Err(e) => { reason = Some(StopReason::Stopped); let _ = e; break; }
                }
            }
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    reason = Some(StopReason::Stopped);
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
    // A short finite stream can be fully consumed and FFmpeg can exit between two size polls.
    // If the process has already exited but the muxer produced real media, it was still a valid capture.
    if exit_status.is_some() && !confirmed {
        let size = session_output_size(&req.output_dir, &file_prefix);
        req.progress.store(size, Ordering::Relaxed);
        if size >= 2048 {
            confirmed = true;
        }
    }

    // Phase 2: supervise a confirmed recording.
    if confirmed && exit_status.is_none() && reason.is_none() {
        let mut last_size = session_output_size(&req.output_dir, &file_prefix);
        let mut last_growth = Instant::now();
        let stall_timeout = Duration::from_secs(req.settings.stall_timeout_secs.max(5));
        loop {
            if *stop_rx.borrow() {
                reason = Some(StopReason::Stopped);
                break;
            }
            tokio::select! {
                res = child.wait() => {
                    match res {
                        Ok(st) => { exit_status = Some(st); }
                        Err(_) => { reason = Some(StopReason::Stopped); }
                    }
                    break;
                }
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        reason = Some(StopReason::Stopped);
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    let size = session_output_size(&req.output_dir, &file_prefix);
                    req.progress.store(size, Ordering::Relaxed);
                    if size > last_size {
                        last_size = size;
                        last_growth = Instant::now();
                    } else if last_growth.elapsed() >= stall_timeout {
                        reason = Some(StopReason::StallDetected);
                        break;
                    }
                    let threshold_bytes = req.threshold_bytes.load(Ordering::Relaxed);
                    if available_bytes(&req.paths.recordings_dir) < threshold_bytes {
                        reason = Some(StopReason::StorageLow);
                        break;
                    }
                }
            }
        }
    }

    let mut forced_kill = false;
    if exit_status.is_none() {
        if confirmed {
            append_room_log(
                &req.log_file,
                &format!("请求 FFmpeg 优雅结束：{:?}", reason.unwrap_or(StopReason::Stopped)),
            );
        }
        signal_int(pid);
        let grace = Duration::from_secs(req.settings.stop_grace_secs.max(1));
        match tokio::time::timeout(grace, child.wait()).await {
            Ok(Ok(st)) => exit_status = Some(st),
            Ok(Err(_)) => {}
            Err(_) => {
                forced_kill = true;
                append_room_log(&req.log_file, "FFmpeg 未在宽限期内退出，发送强制终止");
                let _ = child.kill().await;
                if let Ok(st) = child.wait().await {
                    exit_status = Some(st);
                }
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), reader_task).await;
    let final_size = session_output_size(&req.output_dir, &file_prefix);
    req.progress.store(final_size, Ordering::Relaxed);
    let tail_lines: Vec<String> = tail.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
    let exit_code = exit_status.and_then(|s| s.code());
    let mut error = None;
    if !confirmed {
        error = Some(match reason {
            Some(StopReason::StartupTimeout) => "FFmpeg 启动超时，未产生有效媒体数据".to_string(),
            Some(StopReason::Stopped) => "录制在启动阶段被停止".to_string(),
            _ => {
                let last = tail_lines.last().cloned().unwrap_or_default();
                if last.is_empty() {
                    "FFmpeg 提前退出，未产生有效媒体数据".to_string()
                } else {
                    format!("FFmpeg 提前退出：{last}")
                }
            }
        });
    } else if forced_kill {
        error = Some("FFmpeg 未及时响应优雅停止，已被强制终止".to_string());
    } else if reason.is_none() && exit_code.unwrap_or(1) != 0 {
        let last = tail_lines.last().cloned().unwrap_or_default();
        error = Some(if last.is_empty() {
            format!("FFmpeg 异常退出（code={:?}）", exit_code)
        } else {
            format!("FFmpeg 异常退出：{last}")
        });
    }
    let reason = reason.unwrap_or(StopReason::Natural);
    tracing::info!(
        room_id = req.room_id,
        confirmed,
        exit_code = ?exit_code,
        forced_kill,
        size_bytes = final_size,
        reason = ?reason,
        "录制进程结束"
    );
    append_room_log(
        &req.log_file,
        &format!(
            "录制进程结束：confirmed={confirmed} code={:?} size={} reason={:?} forced_kill={forced_kill}",
            exit_code, final_size, reason
        ),
    );
    // FFmpeg has exited and closed its last TS segment. Stop the watcher, queue the final part, and
    // wait for all background conversions (each is lossless `-c copy` to MP4 + ffprobe validation).
    watcher_stop.store(true, Ordering::Relaxed);
    let _ = tokio::time::timeout(Duration::from_secs(3), watcher).await;
    let raw_parts: Vec<(u32, PathBuf)> = list_segment_files(&req.output_dir, &file_prefix, "ts")
        .into_iter()
        .filter(|(_, p)| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
        .collect();
    for (seq, _) in &raw_parts {
        let need_send = {
            let mut done = known_completed.lock().unwrap_or_else(|e| e.into_inner());
            done.insert(*seq)
        };
        if need_send {
            let _ = conversion_tx.send(*seq);
        }
    }
    drop(conversion_tx);
    let (files, conversion_errors) = match tokio::time::timeout(Duration::from_secs(1800), converter).await {
        Ok(Ok(v)) => v,
        _ => (Vec::new(), vec!["后台分段转封装任务异常终止".to_string()]),
    };
    let keep_ts = req.settings.keep_ts;
    // Delete each source TS only after its MP4 was successfully produced and validated.
    let mut files = files;
    if !keep_ts && conversion_errors.is_empty() {
        let success_parts: Vec<u32> = files.iter().filter(|f| !f.mp4_path.is_empty()).map(|f| f.part).collect();
        for part in success_parts {
            let raw_path = files.iter().find(|f| f.part == part).and_then(|f| f.raw_path.clone());
            if let Some(raw) = raw_path {
                if fs::remove_file(&raw).is_ok() || !Path::new(&raw).exists() {
                    if let Some(f) = files.iter_mut().find(|f| f.part == part) {
                        f.raw_path = None;
                    }
                }
            }
        }
    }
    let mut files: Vec<RecordingFile> = if !files.is_empty() {
        files
    } else {
        // Converter never produced entries (e.g. timer expired): fall back to raw TS entries.
        raw_parts
            .iter()
            .map(|(seq, p)| RecordingFile {
                mp4_path: String::new(),
                raw_path: Some(p.display().to_string()),
                size_bytes: fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                duration_sec: 0.0,
                part: *seq,
            })
            .collect()
    };
    // If any part failed to convert, make sure every raw TS still present is preserved as fallback.
    if !conversion_errors.is_empty() {
        for (seq, p) in &raw_parts {
            if !files.iter().any(|f| f.part == *seq) {
                files.push(RecordingFile {
                    mp4_path: String::new(),
                    raw_path: Some(p.display().to_string()),
                    size_bytes: fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                    duration_sec: 0.0,
                    part: *seq,
                });
            }
        }
    }
    files.sort_by_key(|f| f.part);
    if !keep_ts {
        // Part 1..N-1 were converted while FFmpeg was still recording; delete their validated TS
        // sources once every in-flight conversion has finished. On any conversion error, raw TS
        // files are preserved for recovery instead.
        let all_ok = conversion_errors.is_empty() && !files.is_empty() && files.iter().all(|f| !f.mp4_path.is_empty());
        if all_ok {
            for f in files.iter_mut() {
                if let Some(raw) = f.raw_path.take() {
                    if fs::remove_file(&raw).is_err() && Path::new(&raw).exists() {
                        f.raw_path = Some(raw);
                    }
                }
            }
        }
    }
    Ok(SessionOutcome { reason, exit_code, confirmed, forced_kill, size_bytes: final_size, stderr_tail: tail_lines, error, files, conversion_errors })
}

/// Sanitize one path component for use as a file or directory name on NAS filesystems.
pub fn sanitize_component(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for c in input.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        let bad = c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        if c == '\t' {
            out.push(' ');
        } else if bad || c == '\u{0}' {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "未命名".to_string()
    } else {
        collapsed
    }
}

#[derive(Debug, Clone)]
pub struct ProbeInfo {
    pub duration: f64,
    pub streams: Vec<(String, String)>,
    pub size: u64,
}

async fn probe_mp4(paths: &AppPaths, file: &Path) -> Result<ProbeInfo, String> {
    let output = Command::new(&paths.ffprobe)
        .args(["-v", "error", "-show_entries", "format=duration,size:stream=codec_type,codec_name", "-of", "json"])
        .arg(file)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("运行 ffprobe 失败：{e}"))?;
    if !output.status.success() {
        return Err(format!("ffprobe 校验失败：{}", redact(&String::from_utf8_lossy(&output.stderr)).trim()));
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|e| format!("解析 ffprobe 输出失败：{e}"))?;
    let format = value.get("format").cloned().unwrap_or(Value::Null);
    let duration = format
        .get("duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let size = format
        .get("size")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| fs::metadata(file).ok().map(|m| m.len()))
        .unwrap_or(0);
    let mut streams = Vec::new();
    if let Some(arr) = value.get("streams").and_then(|v| v.as_array()) {
        for s in arr {
            let ct = s.get("codec_type").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cn = s.get("codec_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !ct.is_empty() {
                streams.push((ct, cn));
            }
        }
    }
    Ok(ProbeInfo { duration, streams, size })
}

/// Losslessly remux one completed `{prefix}_{part:03}.ts` into `{prefix}_{part:03}.mp4` in the
/// same archive directory, validate it with ffprobe, then (unless `keep_ts`) delete the TS.
/// The TS is never deleted when remux or validation fails, so the raw recording is always kept.
pub fn list_public_ts_parts(output_dir: &Path, prefix: &str) -> Vec<(u32, PathBuf)> {
    list_segment_files(output_dir, prefix, "ts")
        .into_iter()
        .filter(|(_, p)| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
        .collect()
}

pub async fn probe_media(paths: &AppPaths, file: &Path) -> Result<ProbeInfo, String> {
    probe_mp4(paths, file).await
}

/// Remove files of a finalized recording only when they are inside its own archive directory
/// (or the recording root for legacy records). Direct-output records have explicit MP4/TS paths;
/// legacy `.work` records are intentionally not deleted by this simplified cleanup.
pub fn delete_recording_files(paths: &AppPaths, recording: &crate::models::Recording) -> (usize, u64) {
    let mut removed = 0usize;
    let mut freed = 0u64;
    let root_to_use = if !recording.root_dir.is_empty() {
        PathBuf::from(&recording.root_dir)
    } else {
        paths.recordings_dir.clone()
    };
    let Ok(root) = fs::canonicalize(&root_to_use) else { return (0, 0) };
    let archive_guard = if recording.archive_dir.is_empty() {
        None
    } else {
        fs::canonicalize(&recording.archive_dir).ok()
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    for f in &recording.files {
        if !f.mp4_path.is_empty() {
            candidates.push(PathBuf::from(&f.mp4_path));
        }
        if let Some(raw) = &f.raw_path {
            candidates.push(PathBuf::from(raw));
        }
    }
    for p in candidates {
        let Ok(resolved) = fs::canonicalize(&p) else { continue };
        let inside_root = resolved.starts_with(&root);
        let inside_archive = archive_guard.as_ref().map(|a| resolved.starts_with(a)).unwrap_or(false);
        if !inside_root || !inside_archive {
            tracing::warn!(path = %resolved.display(), "拒绝删除录像归档目录之外的文件");
            continue;
        }
        let size = fs::metadata(&resolved).map(|m| m.len()).unwrap_or(0);
        if fs::remove_file(&resolved).is_ok() {
            removed += 1;
            freed = freed.saturating_add(size);
        }
    }
    // Clean empty directories bottom-up, never removing the recording root.
    if let Some(mut dir) = archive_guard {
        while dir.starts_with(&root) && dir != root {
            if fs::remove_dir(&dir).is_err() {
                break;
            }
            match dir.parent() {
                Some(parent) => dir = parent.to_path_buf(),
                None => break,
            }
        }
    }
    (removed, freed)
}

pub async fn convert_completed_ts(
    paths: &AppPaths,
    output_dir: &Path,
    prefix: &str,
    part: u32,
) -> Result<RecordingFile, String> {
    let raw_ts = raw_ts_for_part(output_dir, prefix, part);
    let final_mp4 = mp4_for_part(output_dir, prefix, part);
    let tmp_mp4 = output_dir.join(format!(".{prefix}_{part:03}.tmp.mp4"));
    let raw_size = fs::metadata(&raw_ts).map(|m| m.len()).unwrap_or(0);
    if raw_size < 2048 {
        return Err(format!("TS 分段 {part:03}（{}）过小或不存在（{raw_size} 字节）", raw_ts.display()));
    }
    let _ = fs::remove_file(&tmp_mp4);
    let result = tokio::time::timeout(
        Duration::from_secs(600),
        Command::new(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
            .arg(&raw_ts)
            .args(["-map", "0:v?", "-map", "0:a?", "-c", "copy", "-movflags", "+faststart", "-f", "mp4"])
            .arg(&tmp_mp4)
            .stdin(Stdio::null())
            .output(),
    )
    .await;
    match result {
        Ok(Ok(out)) if out.status.success() && tmp_mp4.exists() => match probe_mp4(paths, &tmp_mp4).await {
            Ok(info) if info.duration > 0.0 && !info.streams.is_empty() => {
                fs::rename(&tmp_mp4, &final_mp4).map_err(|e| {
                    let _ = fs::remove_file(&tmp_mp4);
                    format!("移动 MP4 到归档目录失败：{e}")
                })?;
                Ok(RecordingFile {
                    mp4_path: final_mp4.display().to_string(),
                    // Caller deletes TS after successful conversion unless keep_ts is enabled.
                    raw_path: Some(raw_ts.display().to_string()),
                    size_bytes: info.size,
                    duration_sec: info.duration,
                    part,
                })
            }
            Ok(_) => {
                let _ = fs::remove_file(&tmp_mp4);
                Err("ffprobe 校验未通过：无有效音视频流或时长为 0".into())
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_mp4);
                Err(format!("ffprobe 校验失败：{e}"))
            }
        },
        Ok(Ok(out)) => {
            let _ = fs::remove_file(&tmp_mp4);
            let msg = redact(&String::from_utf8_lossy(&out.stderr)).trim().chars().take(300).collect::<String>();
            Err(if msg.is_empty() { format!("FFmpeg 转封装失败（退出码 {:?}）", out.status.code()) } else { msg })
        }
        Ok(Err(e)) => {
            let _ = fs::remove_file(&tmp_mp4);
            Err(format!("启动 FFmpeg 转封装失败：{e}"))
        }
        Err(_) => {
            let _ = fs::remove_file(&tmp_mp4);
            Err("FFmpeg 转封装超时（600 秒）".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_component_removes_dangerous_chars() {
        assert_eq!(sanitize_component("a/b\\c:d*e?f\"g<h>i|j", 80), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize_component("  ..hello..  ", 80), "hello");
        assert_eq!(sanitize_component("", 80), "未命名");
        assert_eq!(sanitize_component("主播/名字\n测试", 80), "主播_名字_测试");
        assert!(sanitize_component(&"长".repeat(100), 40).chars().count() <= 40);
        assert_eq!(sanitize_component("a  b\tc", 80), "a b c");
    }

    #[test]
    fn args_never_use_shell_and_select_segmented_muxer() {
        let base = std::env::temp_dir().join(format!("liverecsync-args-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let paths = crate::config::AppPaths {
            key_file: base.join("k"),
            settings_file: base.join("s"),
            secrets_file: base.join("sec"),
            rooms_file: base.join("r"),
            recordings_file: base.join("rec"),
            data_dir: base.clone(),
            recordings_dir: base.join("recordings"),
            work_dir: PathBuf::new(),
            logs_dir: base.join("logs"),
            covers_dir: base.join("covers"),
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            socket_path: None,
            tcp_addr: None,
            dev_bypass_auth: true,
            gateway_prefix: "/app/liverecsync".into(),
        };
        let req = SessionRequest {
            paths: &paths,
            room_id: 1,
            platform: crate::models::Platform::Bilibili,
            stream: PlatformStreamInfo {
                url: "https://example.invalid/live.m3u8?token=abc".into(),
                protocol: StreamProtocol::Hls,
                headers: vec![
                    ("Referer".into(), "https://live.bilibili.com/".into()),
                    ("Origin".into(), "https://live.bilibili.com".into()),
                    ("User-Agent".into(), "UA".into()),
                ],
                quality_label: "原画".into(),
            },
            quality: Quality::Origin,
            settings: Settings::default(),
            output_dir: base.join("out"),
            file_prefix: "主播_2026-12-20_01-00-00".into(),
            log_file: base.join("room.log"),
            progress: Arc::new(AtomicU64::new(0)),
            threshold_bytes: Arc::new(AtomicU64::new(0)),
            segment_override_secs: None,
            stream_proxy_url: None,
        };
        let args = build_ffmpeg_args(&req, 3600, None);
        assert!(args.windows(2).any(|w| w == ["-f", "segment"]));
        assert!(args.windows(2).any(|w| w == ["-segment_time", "3600"]));
        assert!(args.windows(2).any(|w| w == ["-segment_format", "mpegts"]));
        // reset_timestamps=0 breaks filename %03d expansion on the target fnOS FFmpeg 8.1.1 build.
        assert!(!args.windows(2).any(|w| w == ["-reset_timestamps", "0"]));
        assert!(!args.iter().any(|a| a.contains("segments.csv") || a == "-segment_list"));
        assert!(args.last().unwrap().ends_with("_%03d.ts"), "segment muxer filename pattern must end with %03d.ts: {:?}", args.last());
        assert!(!args.iter().any(|a| a.contains("segments.csv") || a == "-segment_list"));
        assert!(!args.iter().any(|a| a.contains(".work")));
        assert_eq!(args.last().unwrap(), &base.join("out/主播_2026-12-20_01-00-00_%03d.ts").display().to_string());
        assert!(args.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-referer", "https://live.bilibili.com/"]));
        assert!(!args.iter().any(|a| a == "sh" || a == "-c:v"));
        assert!(!args.iter().any(|a| a == "-http_proxy"));
        let args_proxied = build_ffmpeg_args(&req, 3600, Some("http://127.0.0.1:45678"));
        let proxy_at = args_proxied.iter().position(|a| a == "-http_proxy").expect("http proxy option");
        assert_eq!(args_proxied[proxy_at + 1], "http://127.0.0.1:45678");
        let input_at = args_proxied.iter().position(|a| a == "-i").expect("input option");
        assert!(proxy_at < input_at);
        assert!(!args_proxied.windows(2).any(|w| w == ["-c", "libx264"]));
        let args_single = build_ffmpeg_args(&req, 0, None);
        assert!(args_single.windows(2).any(|w| w == ["-f", "mpegts"]));
        assert!(!args_single.iter().any(|a| a == "segment" || a == "-segment_list"));
        assert_eq!(args_single.last().unwrap(), &base.join("out/主播_2026-12-20_01-00-00_001.ts").display().to_string());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn file_prefix_uses_exact_local_date_time_layout_and_avoids_same_second_collision() {
        let base = std::env::temp_dir().join(format!("liverecsync-prefix-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let ts = 1_800_000_000i64;
        let first = make_session_file_prefix("示例主播-demo123", ts, &base);
        let expected_dt: chrono::DateTime<Local> = chrono::DateTime::from_timestamp(ts, 0).unwrap().with_timezone(&Local);
        assert_eq!(first, format!("示例主播-demo123_{}", expected_dt.format("%Y-%m-%d_%H-%M-%S")));
        // A second session in the same second must advance the timestamp instead of overwriting.
        fs::write(base.join(format!("{first}_001.ts")), b"x").unwrap();
        let second = make_session_file_prefix("示例主播-demo123", ts, &base);
        assert_ne!(second, first);
        assert_eq!(second, format!("示例主播-demo123_{}", (expected_dt + chrono::Duration::seconds(1)).format("%Y-%m-%d_%H-%M-%S")));
        // A different anchor in the same folder may keep the same timestamp.
        assert_eq!(make_session_file_prefix("另一个主播", ts, &base), format!("另一个主播_{}", expected_dt.format("%Y-%m-%d_%H-%M-%S")));
        // Unsafe path separators are sanitised into the anchor part of the file name.
        assert!(!make_session_file_prefix("bad/name\\x", ts, &base).contains('/'));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn segment_listing_matches_only_current_prefix() {
        let base = std::env::temp_dir().join(format!("liverecsync-list-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let prefix = "主播_2026-12-20_01-00-00";
        for name in [
            format!("{prefix}_001.ts"),
            format!("{prefix}_002.ts"),
            format!("{prefix}_003.mp4"),
            format!("{prefix}extra_004.ts"),
            format!("other_005.ts"),
            format!(".{prefix}_001.tmp.mp4"),
        ] {
            fs::write(base.join(name), b"data").unwrap();
        }
        let ts = list_segment_files(&base, prefix, "ts");
        assert_eq!(ts.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![1, 2]);
        let mp4 = list_segment_files(&base, prefix, "mp4");
        assert_eq!(mp4.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![3]);
        assert!(segment_sequence("主播_2026-12-20_01-00-00_000.ts", prefix, "ts").is_none());
        assert_eq!(segment_sequence("主播_2026-12-20_01-00-00_007.ts", prefix, "ts"), Some(7));
        cleanup_session_outputs(&base, prefix);
        assert!(base.join("other_005.ts").exists());
        assert!(!base.join(format!("{prefix}_001.ts")).exists());
        let _ = fs::remove_dir_all(&base);
    }
}
