//! Agent-hosted v1 generic panel: manifest, bounded read-only views and local log admin.

use std::path::{Component, Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::io::ReaderStream;

use crate::remote::ui::{
    load_settings, policy_path, save_settings, AgentLogSettings, TaskLogPolicy, AGENT_LOG_POLICY_SCHEMA, UI_PROTOCOL_VERSION,
};
use crate::remote_agent::log_manager;
use crate::remote_agent::record::AgentState;
use crate::remote::protocol::AgentTaskView;

const INDEX_HTML: &str = include_str!("ui_assets/index.html");

fn ok_json(value: Value) -> Response { Json(value).into_response() }
fn bad(message: impl Into<String>) -> Response {
    (axum::http::StatusCode::BAD_REQUEST, Json(json!({"ok":false,"error":message.into()}))).into_response()
}

pub async fn manifest() -> Json<Value> {
    Json(json!({"ok":true,"ui_protocol":UI_PROTOCOL_VERSION,"agent_version":crate::models::AGENT_VERSION,
        "title":"Agent 控制台","entry":"index.html","theme":"auto",
        "capabilities":["tasks.read","tasks.events","logs.read","logs.policy","logs.clear","files.read","theme.auto"]}))
}

pub async fn index_html() -> Response {
    (
        [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "no-store"),
            ("content-security-policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; base-uri 'none'; frame-ancestors 'self'"),
        ],
        INDEX_HTML,
    ).into_response()
}

fn task_json(state: &AgentState, t: &AgentTaskView) -> Value {
    let dir = state.paths.recordings.join(&t.id);
    let acked_count = t.segments.iter().filter(|s| s.acked).count();
    let destroyed_count = t.segments.iter().filter(|s| s.destroyed).count();
    let quarantine_count = t.segments.iter().filter(|s| s.quarantine.is_some()).count();
    let unacked_count = t.segments.len().saturating_sub(acked_count);
    let segment_bytes: u64 = t.segments.iter().map(|s| s.size_bytes).sum();
    let mut parts = 0u32;
    let mut dir_bytes = 0u64;
    let mut current_bytes = 0u64;
    let mut newest = 0i64;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if !m.is_file() { continue; }
            dir_bytes += m.len();
            if let Ok(mt) = m.modified() {
                if let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH) { newest = newest.max(d.as_secs() as i64); }
            }
            if e.file_name().to_string_lossy().ends_with(".ts") {
                parts += 1;
                current_bytes = current_bytes.max(m.len());
            }
        }
    }
    json!({"id":t.id,"status":t.status,"stop_reason":t.stop_reason,"last_error":t.last_error,
        "started_at":t.started_at,"ended_at":t.ended_at,"updated_at":t.updated_at,"pid":t.ffmpeg_pid,
        "segment_secs":t.segment_secs,"segment_count":t.segments.len(),"disk_parts":parts,
        "acked_count":acked_count,"destroyed_count":destroyed_count,"unacked_count":unacked_count,
        "quarantine_count":quarantine_count,"segment_bytes":segment_bytes,
        "expired_at":t.expired_at,"expiry_reason":t.expiry_reason,
        "expired_segments":t.expired_segments,"expired_bytes":t.expired_bytes,
        "current_part_bytes":current_bytes,"task_dir_bytes":dir_bytes,"last_growth_at":newest,
        "stop_requested":matches!(t.status.as_str(),"starting"|"stopping"),
        "room_id":t.room_id,"platform":t.platform,"room_key":t.room_key,"anchor_name":t.anchor_name,"display_name":t.display_name})
}

pub async fn tasks(State(state): State<Arc<AgentState>>) -> Json<Value> {
    let health = state.health().await;
    let view = state.list_tasks();
    let settings = load_settings(&state.paths.root);
    let now = chrono::Utc::now().timestamp();
    let active = state.active_task_ids();
    let storage = log_manager::storage_stats(&state.paths.logs, &settings, &active);
    let rows: Vec<Value> = view.tasks.iter().map(|t| task_json(&state, t)).collect();
    Json(json!({"ok":true,"agent_version":crate::models::AGENT_VERSION,
        "active_tasks":health.active_tasks,"max_recordings":health.max_recordings,"metrics":health.metrics,
        "started_at":now.saturating_sub(health.uptime_secs as i64),"uptime_secs":health.uptime_secs,
        "tasks":rows,"diagnostic_level":settings.effective_diagnostic_level(now),
        "diagnostic_until":if settings.diagnostic_active(now) { settings.diagnostic_until } else { 0 },
        "diagnostic_remaining_secs":settings.diagnostic_remaining(now),
        "log_total_bytes":storage["total_bytes"],"log_over_budget":storage["over_budget"]}))
}

pub async fn logs_sources(State(state): State<Arc<AgentState>>) -> Json<Value> {
    let settings = load_settings(&state.paths.root);
    let now = chrono::Utc::now().timestamp();
    let active = state.active_task_ids();
    let storage = log_manager::storage_stats(&state.paths.logs, &settings, &active);
    let mut items = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&state.paths.logs) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.ends_with(".log") || name.contains(".log.")) { continue; }
            if name.starts_with("task-events-") { continue; }
            if let Ok(m) = e.metadata() {
                if !m.is_file() { continue; }
                let modified = m.modified().ok().and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok()).map(|x| x.as_secs()).unwrap_or(0) as i64;
                let archive = name.rsplit_once(".log.").map(|(_, s)| s.chars().all(|c| c.is_ascii_digit())).unwrap_or(false);
                items.push(json!({"name":name,"size":m.len(),"modified_at":modified,
                    "task":name.starts_with("task-")&&!name.starts_with("task-events-"),"archive":archive}));
            }
        }
    }
    items.sort_by(|a,b| b["modified_at"].as_i64().cmp(&a["modified_at"].as_i64()));
    let task_bytes = storage["groups"].as_array().and_then(|g| g.iter().find(|x| x["id"]=="task")).map(|x| x["total_bytes"].clone()).unwrap_or(json!(0));
    Json(json!({"ok":true,"sources":items,"total_task_log_bytes":task_bytes,"storage":storage,
        "policy":settings,"effective_diagnostic_level":settings.effective_diagnostic_level(now),
        "diagnostic_remaining_secs":settings.diagnostic_remaining(now)}))
}

#[derive(Deserialize, Default)]
pub struct LogQuery {
    pub file: Option<String>, pub lines: Option<usize>, pub q: Option<String>, pub level: Option<String>,
    #[serde(default)] pub combined: Option<bool>,
}

fn valid_log_name(name: &str) -> bool {
    !name.is_empty() && name.len() < 128 && !name.contains('/') && !name.contains('\\') && !name.contains("..")
        && !name.starts_with("task-events-")
        && (name == "agent.log" || name == "audit.log" || name == "upgrade.log" || name == "hysteria.log" || name == "net.log"
            || (name.starts_with("task-") && name.contains(".log")))
}

fn log_base_name(name: &str) -> String {
    if let Some((base, suffix)) = name.rsplit_once('.') {
        if suffix.chars().all(|c| c.is_ascii_digit()) && base.ends_with(".log") { return base.to_string(); }
    }
    name.to_string()
}

pub async fn logs(State(state): State<Arc<AgentState>>, Query(q): Query<LogQuery>) -> Response {
    let file = q.file.unwrap_or_else(|| "agent.log".into());
    if !valid_log_name(&file) { return bad("不允许读取该日志文件"); }
    let mut parts: Vec<PathBuf> = Vec::new();
    if q.combined.unwrap_or(false) {
        let base = log_base_name(&file);
        if !valid_log_name(&base) { return bad("不允许读取该日志文件"); }
        let mut archives: Vec<(usize, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&state.paths.logs) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if let Some(idx) = n.strip_prefix(&format!("{base}.")).and_then(|s| s.parse::<usize>().ok()) {
                    if e.metadata().map(|m| m.is_file()).unwrap_or(false) { archives.push((idx, e.path())); }
                }
            }
        }
        archives.sort_by(|a,b| b.0.cmp(&a.0)); // oldest archive first
        parts.extend(archives.into_iter().map(|(_,p)| p));
        parts.push(state.paths.logs.join(&base));
    } else {
        let path = state.paths.logs.join(&file);
        if !path.starts_with(&state.paths.logs) { return bad("不允许读取该日志文件"); }
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() || !meta.is_file() { return bad("不允许读取该日志文件"); }
        }
        parts.push(path);
    }
    let primary = parts.last().cloned().unwrap_or_else(|| state.paths.logs.join(&file));
    let meta = match std::fs::metadata(&primary) { Ok(m) if m.is_file() => m, _ => return bad("日志文件不存在或已轮转") };
    let max_lines = q.lines.unwrap_or(300).clamp(1, 2000);
    let needle = q.q.unwrap_or_default().trim().to_ascii_lowercase();
    let level = q.level.unwrap_or_default().trim().to_ascii_lowercase();
    let mut all = Vec::new();
    let mut raw_truncated = false;
    let max_parts = parts.len().min(20);
    for p in parts.iter().skip(parts.len().saturating_sub(max_parts)) {
        let raw = crate::log_utils::tail_text(p, 5000, 1536 * 1024);
        raw_truncated |= raw.1;
        let lines = raw.0;
        if lines.len() >= 5000 { raw_truncated = true; }
        all.extend(lines);
    }
    let mut filtered: Vec<String> = all.into_iter()
        .map(|l| crate::logging::redact(&l))
        .filter(|l| needle.is_empty() || l.to_ascii_lowercase().contains(&needle))
        .filter(|l| level.is_empty() || crate::log_utils::infer_log_level(l) == level)
        .collect();
    let truncated = raw_truncated || filtered.len() > max_lines;
    let start = filtered.len().saturating_sub(max_lines);
    filtered = filtered[start..].to_vec();
    let modified = meta.modified().ok().and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok()).map(|x| x.as_secs()).unwrap_or(0);
    ok_json(json!({"ok":true,"file":file,"lines":filtered,"truncated":truncated,"size":meta.len(),
        "modified_at":modified,"combined":q.combined.unwrap_or(false),"parts":max_parts,
        "level_hint":"任务/FFmpeg 原始行无统一级别字段时按内容推断"}))
}

#[derive(Deserialize, Default)]
pub struct EventQuery { pub id: Option<String> }

pub async fn task_events(State(state): State<Arc<AgentState>>, Query(q): Query<EventQuery>) -> Response {
    let id = q.id.unwrap_or_default();
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return bad("任务号无效"); }
    let events = log_manager::read_events(&state.paths.task_journal_dir(), &id, 1000);
    let task = state.get_task(&id).ok().map(|t| task_json(&state, &t));
    ok_json(json!({"ok":true,"task_id":id,"events":events,"task":task}))
}

pub async fn task_detail(State(state): State<Arc<AgentState>>, Query(q): Query<EventQuery>) -> Response {
    let id = q.id.unwrap_or_default();
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return bad("任务号无效"); }
    let task = match state.get_task(&id) {
        Ok(t) => t,
        Err(e) => return (axum::http::StatusCode::NOT_FOUND, Json(json!({"ok":false,"error":e.message}))).into_response(),
    };
    let events = log_manager::read_events(&state.paths.task_journal_dir(), &id, 1000);
    let segments: Vec<Value> = task.segments.iter().map(|s| json!({
        "seq":s.seq,"size_bytes":s.size_bytes,"sha256":s.sha256,"duration_sec":s.duration_sec,
        "fingerprint":s.fingerprint,"created_at":s.created_at,"acked":s.acked,"destroyed":s.destroyed,
        "destroy_reason":s.destroy_reason,"quarantine":s.quarantine
    })).collect();
    let mut detail = task_json(&state, &task);
    detail["segments"] = json!(segments);
    ok_json(json!({"ok":true,"task":detail,"events":events,"source":"agent"}))
}

#[derive(Deserialize, Default)]
pub struct ClearBody { pub group: Option<String> }

pub async fn logs_clear(State(state): State<Arc<AgentState>>, Json(body): Json<ClearBody>) -> Response {
    let group = body.group.unwrap_or_default();
    let active = state.active_task_ids();
    match log_manager::clear_group(&state.paths.logs, &group, &active) {
        Ok(report) => {
            let msg = if report["protected_files"].as_u64().unwrap_or(0) > 0 {
                format!("清理完成：删除 {} 个文件，清空 {} 个当前文件，释放 {} 字节；已保护 {} 个活动任务日志文件", report["removed_files"], report["cleared_active"], report["freed_bytes"], report["protected_files"])
            } else {
                format!("清理完成：删除 {} 个文件，清空 {} 个当前文件，释放 {} 字节", report["removed_files"], report["cleared_active"], report["freed_bytes"])
            };
            ok_json(json!({"ok":true,"message":msg,"report":report}))
        }
        Err(e) => bad(e),
    }
}

/// Owns a temporary archive while its response is streamed. Dropping it on
/// completion, client disconnect or error removes the Agent-side temp file.
struct CleanupFile {
    file: tokio::fs::File,
    path: PathBuf,
}

impl AsyncRead for CleanupFile {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.file).poll_read(cx, buf)
    }
}

impl Drop for CleanupFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn cleanup_stale_archives(dir: &FsPath) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with(".archive-") || !name.ends_with(".part") { continue; }
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() { continue; }
        let stale = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).map(|d| d.as_secs() >= 3600).unwrap_or(false);
        if stale { let _ = std::fs::remove_file(e.path()); }
    }
}

/// Build the archive incrementally on disk, one redacted line at a time.
/// Returns the complete temporary ZIP path; the caller removes it if opening
/// the streaming response fails.
fn build_archive_file(
    logs_dir: &FsPath,
    journal_dir: &FsPath,
    group: &str,
    active: &std::collections::HashSet<String>,
    tmp_dir: &FsPath,
) -> Result<PathBuf, String> {
    let files = log_manager::archive_selection(logs_dir, group, active)?;
    let planned_bytes: u64 = files.iter().map(|f| f.2).sum();
    std::fs::create_dir_all(tmp_dir).map_err(|e| format!("创建日志导出临时目录失败：{e}"))?;
    cleanup_stale_archives(tmp_dir);
    const DISK_MARGIN: u64 = 64 * 1024 * 1024;
    let available = fs2::available_space(tmp_dir).unwrap_or(0);
    if available < planned_bytes.saturating_add(DISK_MARGIN) {
        return Err(format!("Agent 临时目录磁盘余量不足：需要保留至少 {} 字节安全余量", DISK_MARGIN));
    }
    let path = tmp_dir.join(format!(".archive-{}.part", uuid::Uuid::new_v4().simple()));
    let build = || -> Result<(), String> {
        let file = std::fs::File::create(&path).map_err(|e| format!("创建日志归档临时文件失败：{e}"))?;
        let mut zw = crate::zip_util::ZipWriter::new(file);
        let mut meta = Vec::new();
        let mut original_total = 0u64;
        for (rel, source, _, modified) in files {
            if !source.is_file() { continue; }
            let (orig, included) = zw.add_redacted_file(&rel, &source)?;
            original_total = original_total.saturating_add(orig);
            meta.push(json!({"path":rel,"size":orig,"included_bytes":included,"modified_at":modified}));
        }
        if group == "all" {
            if let Ok(rd) = std::fs::read_dir(journal_dir) {
                let mut events: Vec<(String, PathBuf)> = rd.flatten().filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".jsonl") || name.contains('/') || name.contains('\\') { return None; }
                    let p = e.path();
                    if !p.is_file() { return None; }
                    Some((name, p))
                }).collect();
                events.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, p) in events {
                    let rel = format!("events/{name}");
                    let (orig, included) = zw.add_redacted_file(&rel, &p)?;
                    original_total = original_total.saturating_add(orig);
                    meta.push(json!({"path":rel,"size":orig,"included_bytes":included}));
                }
            }
        }
        let now = chrono::Local::now();
        let manifest = json!({"format":"liverecsync-log-archive-v1","source":"Agent","agent_version":crate::models::AGENT_VERSION,
            "group":group,"created_at":now.to_rfc3339(),"redacted":true,"streamed":true,
            "uncompressed_original_bytes":original_total,"files":meta});
        let txt = format!("Liverecsync Agent 日志保存包\n保存时间：{}\nAgent {}\n类型：{}\n文件数：{}\n原始大小：{} 字节\n说明：导出时逐行再次脱敏，不包含配置、证书、密钥或 Agent Token。\n活动日志按读取时快照保存，不暂停录制；ZIP 以流式方式写入临时文件，发送完成后自动清理临时文件。\n", now.format("%Y-%m-%d %H:%M:%S"), crate::models::AGENT_VERSION, group, meta.len(), original_total);
        zw.add_entry("manifest.txt", txt.as_bytes())?;
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| format!("序列化日志清单失败：{e}"))?;
        zw.add_entry("manifest.json", &manifest_bytes)?;
        let file = zw.finish()?;
        file.sync_all().map_err(|e| format!("刷新日志归档失败：{e}"))?;
        Ok(())
    };
    if let Err(e) = build() {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// Stream one complete ZIP of existing logs in a category. The App saves the
/// response under its recordings root; this endpoint is never exposed as a
/// browser URL. Logs are snapshotted per file and never paused or modified.
pub async fn logs_archive(State(state): State<Arc<AgentState>>, Json(body): Json<ClearBody>) -> Response {
    let group = body.group.unwrap_or_default();
    if !matches!(group.as_str(), "task" | "diagnostics" | "audit" | "all") { return bad("不支持的日志保存类型"); }
    let active = state.active_task_ids();
    let logs_dir = state.paths.logs.clone();
    let journal_dir = state.paths.task_journal_dir();
    let tmp_dir = state.paths.data.join("log-export-tmp");
    let group_build = group.clone();
    let built = tokio::task::spawn_blocking(move || build_archive_file(&logs_dir, &journal_dir, &group_build, &active, &tmp_dir)).await;
    let path = match built {
        Ok(Ok(path)) => path,
        Ok(Err(e)) => return bad(e),
        Err(e) => return bad(format!("日志归档任务异常结束：{e}")),
    };
    let meta = match tokio::fs::metadata(&path).await { Ok(m) => m, Err(e) => { let _ = tokio::fs::remove_file(&path).await; return bad(format!("读取日志归档信息失败：{e}")); } };
    let file = match tokio::fs::File::open(&path).await { Ok(f) => f, Err(e) => { let _ = tokio::fs::remove_file(&path).await; return bad(format!("打开日志归档失败：{e}")); } };
    let stream = ReaderStream::new(CleanupFile { file, path });
    Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(CONTENT_TYPE, "application/zip")
        .header(CACHE_CONTROL, "no-store")
        .header(CONTENT_LENGTH, meta.len().to_string())
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| bad("无法发送日志归档"))
}

#[derive(Deserialize, Default)]
pub struct FileQuery { pub path: Option<String>, pub preview: Option<bool> }

fn safe_rel(input: &str) -> Result<PathBuf, String> {
    let trimmed = input.trim().trim_start_matches('/');
    let mut out = PathBuf::new();
    for c in FsPath::new(trimmed).components() {
        match c { Component::Normal(n) => out.push(n), Component::CurDir => {}, _ => return Err("路径包含非法跳转".into()) }
    }
    Ok(out)
}
fn sensitive(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.starts_with("config/") || l.starts_with("certs/") || l.contains("secret") || l.ends_with(".key") || l.ends_with(".pem") || l.starts_with("run/") || l.contains(".sock")
}
fn resolve_in_root(root: &FsPath, input: &str) -> Result<(PathBuf, String), String> {
    let rel = safe_rel(input)?;
    let canonical_root = std::fs::canonicalize(root).map_err(|_| "Agent 根目录不可用".to_string())?;
    let joined = canonical_root.join(&rel);
    let canonical = std::fs::canonicalize(&joined).map_err(|_| "文件或目录不存在".to_string())?;
    if !canonical.starts_with(&canonical_root) { return Err("越界路径：目标不在 /opt/liverecsync 内".into()); }
    let rel_text = rel.to_string_lossy().replace('\\', "/");
    Ok((canonical, rel_text))
}

pub async fn files(State(state): State<Arc<AgentState>>, Query(q): Query<FileQuery>) -> Response {
    let (path, rel) = match resolve_in_root(&state.paths.root, q.path.as_deref().unwrap_or("")) { Ok(v) => v, Err(e) => return bad(e) };
    let meta = match std::fs::metadata(&path) { Ok(m) => m, Err(_) => return bad("无法读取文件信息") };
    if meta.is_dir() {
        let mut entries = Vec::new();
        let rd = match std::fs::read_dir(&path) { Ok(r) => r, Err(_) => return bad("无法读取目录") };
        for e in rd.flatten().take(1000) {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let modified = m.modified().ok().and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok()).map(|x| x.as_secs()).unwrap_or(0);
            entries.push(json!({"name":name,"path":child_rel,"dir":m.is_dir(),"symlink":m.file_type().is_symlink(),"size":m.len(),"modified_at":modified,"sensitive":sensitive(&child_rel)}));
        }
        entries.sort_by(|a,b| b["dir"].as_bool().cmp(&a["dir"].as_bool()).then(a["name"].as_str().cmp(&b["name"].as_str())));
        return ok_json(json!({"ok":true,"root":state.paths.root,"path":rel,"kind":"dir","entries":entries,"truncated":entries.len()>=1000}));
    }
    let is_sensitive = sensitive(&rel);
    let mut preview = None; let mut preview_error = None;
    if q.preview.unwrap_or(false) {
        if is_sensitive { preview_error = Some("敏感配置文件不提供内容预览，避免泄露凭据".to_string()); }
        else if meta.len() > 512 * 1024 { preview_error = Some("文件超过 512 KiB，仅显示元数据".to_string()); }
        else {
            match std::fs::read(&path) {
                Ok(bytes) if bytes.iter().take(1024).any(|b| *b == 0) => preview_error = Some("二进制文件仅显示元数据".to_string()),
                Ok(bytes) => preview = Some(crate::logging::redact(&String::from_utf8_lossy(&bytes))),
                Err(_) => preview_error = Some("读取失败或无权限".to_string()),
            }
        }
    }
    let modified = meta.modified().ok().and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok()).map(|x| x.as_secs()).unwrap_or(0);
    ok_json(json!({"ok":true,"path":rel,"kind":"file","size":meta.len(),"modified_at":modified,"sensitive":is_sensitive,"preview":preview,"preview_error":preview_error}))
}

pub async fn settings_get(State(state): State<Arc<AgentState>>) -> Json<Value> {
    let policy = load_settings(&state.paths.root);
    let now = chrono::Utc::now().timestamp();
    Json(json!({"ok":true,"policy":policy,"defaults":AgentLogSettings::default(),
        "effective_diagnostic_level":policy.effective_diagnostic_level(now),"diagnostic_remaining_secs":policy.diagnostic_remaining(now),
        "effective_diagnostic_level_now":policy.effective_diagnostic_level(now),
        "path":policy_path(&state.paths.root),"schema":AGENT_LOG_POLICY_SCHEMA,
        "note":"Agent 本地全部日志策略；任务新任务立即生效、运行中任务下次滚动生效；其他日志下一维护周期或写入时生效；临时 info 仅对之后启动的任务生效"}))
}

pub async fn settings_put(State(state): State<Arc<AgentState>>, Json(value): Json<Value>) -> Response {
    let now = chrono::Utc::now().timestamp();
    let settings = if value.get("task").is_some() {
        match serde_json::from_value::<AgentLogSettings>(value) { Ok(v) => v, Err(e) => return bad(format!("日志策略 JSON 无效：{e}")) }
    } else {
        match serde_json::from_value::<TaskLogPolicy>(value) {
            Ok(mut old) => { old.keep_files = old.keep_files.saturating_add(1).min(11); AgentLogSettings { task: old, ..AgentLogSettings::default() } }
            Err(e) => return bad(format!("日志策略 JSON 无效：{e}")),
        }
    };
    if let Err(e) = settings.validate_for_save(now) { return bad(e); }
    if let Err(e) = save_settings(&state.paths.root, &settings) { return bad(e); }
    let saved = load_settings(&state.paths.root);
    ok_json(json!({"ok":true,"policy":saved,"effective_diagnostic_level":saved.effective_diagnostic_level(now),
        "diagnostic_remaining_secs":saved.diagnostic_remaining(now),
        "message":"已保存并生效：任务日志新任务立即采用、运行中任务下次滚动采用；系统日志下个维护周期采用；info 诊断仅影响之后启动的任务"}))
}

#[allow(dead_code)]
fn _assert_task_policy_default(p: TaskLogPolicy) -> TaskLogPolicy { p }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::protocol::{AgentFileConfig, AgentHysteriaConfig};
    use crate::remote_agent::record::{AgentPaths, AgentState};
    use axum::extract::State;

    async fn test_state(root: &FsPath) -> Arc<AgentState> {
        let paths = AgentPaths::from_root(root);
        for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin, &paths.run] {
            std::fs::create_dir_all(d).unwrap();
        }
        let cfg = AgentFileConfig {
            root_dir: root.display().to_string(), bind_addr: "127.0.0.1:0".into(), agent_token: "test-token-1234567890".into(),
            hysteria: AgentHysteriaConfig { listen_port: 24443, hop_start: 30000, hop_end: 30100, hop_interval_secs: 30, brutal_mbps: 50, salamander_password: "s".into(), hysteria_auth: "h".into() },
            min_free_bytes: 0, reserve_bytes: 0, max_recordings: 2, config_revision: 1, unacked_ttl_days: 7,
            ffmpeg_path: None, ffprobe_path: None, skip_firewall: true, hysteria_service: String::new(), agent_service: String::new(),
        };
        std::fs::write(paths.agent_config_file(), serde_json::to_vec(&cfg).unwrap()).unwrap();
        AgentState::init(paths).await.unwrap()
    }

    #[tokio::test]
    async fn archive_endpoint_streams_real_zip_redacts_and_cleans_temp() {
        let root = std::env::temp_dir().join(format!("lr-ui-archive-{}", uuid::Uuid::new_v4().simple()));
        let state = test_state(&root).await;
        std::fs::write(state.paths.logs.join("agent.log"), "启动成功\r\nGET https://example.test/live.m3u8?token=leak-me-1\r\nAuthorization: Bearer leak-me-2\r\n").unwrap();
        std::fs::write(state.paths.logs.join("task-demo.log.1"), "old task line\n").unwrap();
        std::fs::write(state.paths.logs.join("task-demo.log"), "current task line\n").unwrap();
        std::fs::create_dir_all(state.paths.task_journal_dir()).unwrap();
        std::fs::write(state.paths.task_journal_dir().join("demo.jsonl"), "{\"stage\":\"created\",\"message\":\"Cookie: leak-me-3\"}\n").unwrap();

        let resp = logs_archive(State(state.clone()), Json(ClearBody { group: Some("all".into()) })).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert_eq!(resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()), Some("application/zip"));
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap();
        assert!(bytes.len() > 100);
        // Body was fully read and dropped, so CleanupFile must have removed the temp ZIP.
        let temp_dir = state.paths.data.join("log-export-tmp");
        let leftovers = std::fs::read_dir(&temp_dir).map(|rd| rd.flatten().count()).unwrap_or(0);
        assert_eq!(leftovers, 0, "Agent temp ZIP must be cleaned after streaming");
        let out = root.join("result.zip");
        std::fs::write(&out, &bytes).unwrap();
        assert_eq!(crate::zip_util::validate_zip_file(&out).unwrap(), 6);
        let entries = crate::zip_util::read_stored_zip_bytes(&bytes);
        let names: Vec<&str> = entries.iter().map(|e| e.0.as_str()).collect();
        for required in ["system/agent.log", "tasks/task-demo.log", "tasks/task-demo.log.1", "events/demo.jsonl", "manifest.txt", "manifest.json"] {
            assert!(names.contains(&required), "missing archive entry {required}: {names:?}");
        }
        for (_, body) in &entries {
            let text = String::from_utf8_lossy(body);
            assert!(!text.contains("leak-me-1") && !text.contains("leak-me-2") && !text.contains("leak-me-3"), "secret leaked into archive");
        }
        let agent = entries.iter().find(|e| e.0 == "system/agent.log").unwrap();
        let text = String::from_utf8_lossy(&agent.1);
        assert!(text.contains("<redacted>"));
        assert!(text.contains("启动成功\n"));
        let manifest: Value = serde_json::from_slice(&entries.iter().find(|e| e.0 == "manifest.json").unwrap().1).unwrap();
        assert_eq!(manifest["redacted"], true);
        assert_eq!(manifest["streamed"], true);
        assert_eq!(manifest["uncompressed_original_bytes"].as_u64().unwrap() > 0, true);

        // A category export excludes other groups and the structured event journal.
        let task_resp = logs_archive(State(state.clone()), Json(ClearBody { group: Some("task".into()) })).await;
        let task_bytes = axum::body::to_bytes(task_resp.into_body(), 64 * 1024 * 1024).await.unwrap();
        let task_entries = crate::zip_util::read_stored_zip_bytes(&task_bytes);
        let task_names: Vec<&str> = task_entries.iter().map(|e| e.0.as_str()).collect();
        assert!(task_names.contains(&"tasks/task-demo.log") && task_names.contains(&"tasks/task-demo.log.1"));
        assert!(!task_names.iter().any(|n| n.starts_with("system/") || n.starts_with("events/")));

        // An unsupported category is rejected before touching any archive.
        let bad_resp = logs_archive(State(state.clone()), Json(ClearBody { group: Some("../bad".into()) })).await;
        assert_eq!(bad_resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&root);
    }
}
