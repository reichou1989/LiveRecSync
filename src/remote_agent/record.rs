//! Agent task lifecycle, FFmpeg segmentation, per-segment hashing and probes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::models::AGENT_VERSION;
use crate::version_utils::{normalize_ffmpeg_version, normalize_version};
use crate::remote::bundle::{render_hysteria_server_yaml, REMOTE_ROOT};
use crate::remote::models::{OldFileTask, StreamFingerprint, OLD_FILE_WARN_HOURS};
use crate::remote::planner::validate_hysteria_network;
use crate::remote::protocol::{
    AgentConfigAck, AgentConfigApply, AgentFileConfig, AgentHealth, AgentSimpleResponse,
    AgentComponentUpdateRequest, AgentComponentUpdateStatus, AgentStaleFilesView, AgentTaskCreated, AgentTaskView, AgentTasksView, CreateTaskRequest, SegmentMeta, SegmentQuarantineInfo,
};
use crate::remote::store::write_json_atomic;

use super::firewall::apply_hysteria_network;
use super::system::MetricsCollector;

#[derive(Clone, Debug)]
pub struct AgentPaths {
    pub root: PathBuf,
    pub bin: PathBuf,
    pub config: PathBuf,
    pub certs: PathBuf,
    pub data: PathBuf,
    pub recordings: PathBuf,
    pub logs: PathBuf,
    pub run: PathBuf,
}

impl AgentPaths {
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            bin: root.join("bin"),
            config: root.join("config"),
            certs: root.join("certs"),
            data: root.join("data"),
            recordings: root.join("recordings"),
            logs: root.join("logs"),
            run: root.join("run"),
            root,
        }
    }

    pub fn agent_config_file(&self) -> PathBuf {
        self.config.join("agent.json")
    }
    pub fn hysteria_config_file(&self) -> PathBuf {
        self.config.join("hysteria.yaml")
    }
    pub fn tasks_file(&self) -> PathBuf {
        self.data.join("tasks.json")
    }
    pub fn task_journal_dir(&self) -> PathBuf {
        self.data.join("task-journal")
    }
    pub fn pending_reload_file(&self) -> PathBuf {
        self.data.join("pending-reload.json")
    }
    pub fn agent_log(&self) -> PathBuf {
        self.logs.join("agent.log")
    }
    pub fn components_update_file(&self) -> PathBuf {
        self.data.join("components-update.json")
    }
}

pub struct AgentState {
    pub paths: AgentPaths,
    pub config: tokio::sync::RwLock<AgentFileConfig>,
    tasks: StdMutex<BTreeMap<String, LiveTask>>,
    pub metrics: StdMutex<MetricsCollector>,
    pub started: Instant,
    component_status: StdMutex<AgentComponentUpdateStatus>,
    component_busy: AtomicBool,
}

struct LiveTask {
    view: AgentTaskView,
    stop_requested: Arc<AtomicBool>,
    stop_reason: Arc<StdMutex<Option<String>>>,
}

#[derive(Clone, Debug)]
pub struct AgentError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl AgentError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct PersistedTasks {
    tasks: Vec<AgentTaskView>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingReload {
    revision: u64,
    old_config: AgentFileConfig,
    old_hysteria_yaml: String,
}

impl AgentState {
    pub async fn init(paths: AgentPaths) -> Result<Arc<Self>, String> {
        for dir in [
            &paths.root,
            &paths.bin,
            &paths.config,
            &paths.certs,
            &paths.data,
            &paths.recordings,
            &paths.logs,
            &paths.run,
        ] {
            fs::create_dir_all(dir).map_err(|e| format!("创建目录失败 {}：{e}", dir.display()))?;
        }
        let raw = fs::read_to_string(paths.agent_config_file())
            .map_err(|e| format!("读取 Agent 配置失败：{e}"))?;
        let config: AgentFileConfig =
            serde_json::from_str(&raw).map_err(|e| format!("解析 Agent 配置失败：{e}"))?;
        let persisted: PersistedTasks = fs::read_to_string(paths.tasks_file())
            .ok()
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default();
        let mut tasks = BTreeMap::new();
        let mut adopt: Vec<(String, u32, u64)> = Vec::new();
        // Persisted live tasks that are actually adopted keep recording. Their stop
        // flags must NOT be pre-armed: otherwise the adoption loop immediately sends
        // SIGINT to the surviving FFmpeg and turns a hot upgrade into an interruption.
        let mut adopted_flags: BTreeMap<String, (bool, Option<String>)> = BTreeMap::new();
        for mut view in persisted.tasks {
            let task_dir = paths.recordings.join(&view.id);
            if matches!(view.status.as_str(), "starting" | "recording" | "stopping") {
                let was_stopping = view.status == "stopping";
                let prior_stop_reason = view.stop_reason.clone();
                let alive = match (view.ffmpeg_pid, view.ffmpeg_start_ticks) {
                    (Some(pid), Some(ticks)) => pid_alive(pid, ticks) && process_is_task_ffmpeg(pid, &task_dir),
                    _ => false,
                };
                let found = if alive {
                    Some((view.ffmpeg_pid.unwrap(), view.ffmpeg_start_ticks.unwrap()))
                } else {
                    // Bootstrap adoption from older Agents whose task metadata had no PID fields.
                    find_running_ffmpeg(&task_dir)
                };
                if let Some((pid, ticks)) = found {
                    // Hot-upgrade handoff: the FFmpeg process survived the Agent restart.
                    view.status = if was_stopping { "stopping".into() } else { "recording".into() };
                    view.updated_at = Utc::now().timestamp();
                    view.ffmpeg_pid = Some(pid);
                    view.ffmpeg_start_ticks = Some(ticks);
                    if !was_stopping {
                        view.stop_reason = None;
                        view.last_error = None;
                        view.ended_at = None;
                    }
                    // Only a task that was already stopping before the restart keeps a
                    // stop request. Normal recording tasks resume with no stop reason.
                    adopted_flags.insert(
                        view.id.clone(),
                        if was_stopping {
                            (true, prior_stop_reason.or_else(|| Some("stopped".into())))
                        } else {
                            (false, None)
                        },
                    );
                    tracing::info!(target: "liverecsync::remote_agent::record", task_id = %view.id, pid, ticks, was_stopping, "热升级接管原 FFmpeg 录制任务");
                    adopt.push((view.id.clone(), pid, ticks));
                } else {
                    view.status = "ended".into();
                    view.stop_reason.get_or_insert_with(|| "agent_restart".into());
                    view.ended_at.get_or_insert_with(|| Utc::now().timestamp());
                    view.last_error = Some("Agent 重启时任务中断，已有分段保留待拉取".into());
                    view.ffmpeg_pid = None;
                    view.ffmpeg_start_ticks = None;
                    tracing::warn!(target: "liverecsync::remote_agent::record", task_id = %view.id, "重启后未找到原 FFmpeg，任务标记为 agent_restart 结束");
                }
            }
            view.updated_at = Utc::now().timestamp();
            let (stop_requested, stop_reason) = adopted_flags
                .get(&view.id)
                .cloned()
                .unwrap_or_else(|| (true, Some("agent_restart".into())));
            tasks.insert(
                view.id.clone(),
                LiveTask {
                    view,
                    stop_requested: Arc::new(AtomicBool::new(stop_requested)),
                    stop_reason: Arc::new(StdMutex::new(stop_reason)),
                },
            );
        }
        let recovered_status = fs::read_to_string(paths.components_update_file())
            .ok()
            .and_then(|raw| serde_json::from_str::<AgentComponentUpdateStatus>(&raw).ok())
            .map(|mut st| {
                if !matches!(st.state.as_str(), "idle" | "done" | "failed") {
                    st.error = Some("上次更新因 Agent 重启中断，可重新发起更新".into());
                    st.state = "failed".into();
                }
                st
            })
            .unwrap_or_default();
        let state = Arc::new(Self {
            paths,
            config: tokio::sync::RwLock::new(config),
            tasks: StdMutex::new(tasks),
            metrics: StdMutex::new(MetricsCollector::default()),
            started: Instant::now(),
            component_status: StdMutex::new(recovered_status),
            component_busy: AtomicBool::new(false),
        });
        state.recover_segments().await;
        state.cleanup_empty_task_dirs();
        state.persist_tasks().await?;
        let expiry_state = state.clone();
        tokio::spawn(async move {
            loop {
                expiry_state.expiry_scan().await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        for (id, pid, ticks) in adopt {
            let st = state.clone();
            tokio::spawn(async move {
                adopt_ffmpeg_task(st, id, pid, ticks).await;
            });
        }
        Ok(state)
    }

    fn cleanup_empty_task_dirs(&self) {
        if let Ok(entries) = fs::read_dir(&self.paths.recordings) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && fs::read_dir(&path).map(|mut d| d.next().is_none()).unwrap_or(false) {
                    let _ = fs::remove_dir(&path);
                }
            }
        }
    }

    fn delete_segment_file(&self, task_id: &str, seq: u32) {
        let path = self.paths.recordings.join(task_id).join(format!("seg_{seq:06}.ts"));
        let _ = fs::remove_file(path);
    }

    fn write_audit(&self, task_id: &str, line: &str) {
        let path = self.paths.logs.join("audit.log");
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = writeln!(f, "{} [{}] {}", Utc::now().format("%Y-%m-%d %H:%M:%S"), task_id, line);
        }
    }

    /// Scan terminal tasks. A task whose un-ACKed segments have exceeded the per-host TTL is
    /// auto-destroyed; tombstones stay in task metadata for diagnostics/audit.
    pub async fn expiry_scan(&self) {
        let ttl_days = self.config.read().await.unacked_ttl_days.max(1);
        let ttl_secs = ttl_days.saturating_mul(86_400);
        let now = Utc::now().timestamp();
        let mut changed = false;
        let mut logs: Vec<String> = Vec::new();
        let ids: Vec<String> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.keys().cloned().collect()
        };
        for id in ids {
            let mut to_delete: Vec<(u32, u64)> = Vec::new();
            let mut remove_dir = false;
            {
                let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
                let Some(task) = tasks.get_mut(&id) else { continue };
                if matches!(task.view.status.as_str(), "ended" | "failed") {
                    let ended = task.view.ended_at.unwrap_or(task.view.updated_at);
                    if task.view.expiry_reason.is_none() && now.saturating_sub(ended) >= ttl_secs as i64
                        && !task.view.segments.iter().any(|s| s.quarantine.as_ref().map(|q| q.state == "pending_review").unwrap_or(false)) {
                        let mut count = 0u32;
                        let mut bytes = 0u64;
                        for seg in task.view.segments.iter_mut() {
                            if !seg.acked && !seg.destroyed {
                                seg.destroyed = true;
                                seg.destroy_reason = Some("auto_expired".into());
                                count += 1;
                                bytes = bytes.saturating_add(seg.size_bytes);
                                to_delete.push((seg.seq, seg.size_bytes));
                            }
                        }
                        if count > 0 {
                            task.view.expired_at = Some(now);
                            task.view.expiry_reason = Some("auto_expired".into());
                            task.view.expired_segments = count;
                            task.view.expired_bytes = bytes;
                            task.view.updated_at = now;
                            changed = true;
                            logs.push(format!(
                                "AUTO_EXPIRED task={} segments={} bytes={} ttl_days={} ended_at={}",
                                id, count, bytes, ttl_days, ended
                            ));
                        }
                    }
                    if task.view.segments.iter().all(|s| s.acked || s.destroyed) {
                        remove_dir = true;
                    }
                }
            }
            for (seq, _) in &to_delete {
                self.delete_segment_file(&id, *seq);
            }
            if remove_dir {
                let _ = fs::remove_dir_all(self.paths.recordings.join(&id));
            }
        }
        if changed {
            let _ = self.persist_tasks().await;
        }
        for line in logs {
            tracing::warn!("{}", line);
            let task_id = line.split_whitespace().nth(1).and_then(|s| s.strip_prefix("task=")).unwrap_or("").to_string();
            self.write_audit(&task_id, &line);
        }
        self.expire_quarantine_reviews(now).await;
        self.prune_task_history();
        self.rotate_append_logs();
    }

    fn rotate_append_logs(&self) {
        let settings = crate::remote::ui::load_settings(&self.paths.root);
        let active = self.active_task_ids();
        let _ = super::log_manager::maintain(&self.paths.logs, &settings, &active);
    }

    pub fn active_task_ids(&self) -> std::collections::HashSet<String> {
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.values().filter(|t| matches!(t.view.status.as_str(), "starting" | "recording" | "stopping"))
            .map(|t| t.view.id.clone()).collect()
    }

    fn prune_task_history(&self) {
        let now = Utc::now().timestamp();
        let retention_days = crate::remote::ui::load_policy(&self.paths.root).retention_days;
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut terminal: Vec<(String, i64)> = tasks
            .values()
            .filter(|t| matches!(t.view.status.as_str(), "ended" | "failed"))
            .filter(|t| !t.view.segments.iter().any(|s| s.quarantine.as_ref().map(|q| q.state == "pending_review").unwrap_or(false)))
            .map(|t| (t.view.id.clone(), t.view.expired_at.or(t.view.ended_at).unwrap_or(t.view.updated_at)))
            .collect();
        terminal.sort_by_key(|(_, ts)| *ts);
        let mut remove: Vec<String> = Vec::new();
        for (id, ts) in terminal.iter() {
            if now.saturating_sub(*ts) > (retention_days.saturating_mul(86_400) as i64) {
                remove.push(id.clone());
            }
        }
        for id in &remove {
            tasks.remove(id);
            let _ = fs::remove_file(self.paths.task_journal_dir().join(format!("{id}.jsonl")));
            if let Ok(entries) = fs::read_dir(&self.paths.logs) {
                let prefix = format!("task-{id}.log");
                let events = format!("task-events-{id}.log");
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name == events || name.starts_with(&format!("{events}.")) || name == prefix || name.starts_with(&format!("{prefix}.")) {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
            let _ = fs::remove_dir_all(self.paths.recordings.join(id));
        }
    }

    pub fn stale_files_view(&self) -> AgentStaleFilesView {
        let now = Utc::now().timestamp();
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = Vec::new();
        for task in tasks.values() {
            if !matches!(task.view.status.as_str(), "ended" | "failed") {
                continue;
            }
            let unacked: Vec<&SegmentMeta> = task.view.segments.iter().filter(|s| !s.acked && !s.destroyed).collect();
            if unacked.is_empty() && task.view.expiry_reason.is_none() {
                continue;
            }
            let ended = task.view.ended_at.unwrap_or(task.view.updated_at);
            let age = now.saturating_sub(ended).max(0) as u64;
            let ttl_secs = self.config.try_read().map(|c| c.unacked_ttl_days.max(1)).unwrap_or(7).saturating_mul(86_400);
            let expired = task.view.expiry_reason.is_some();
            list.push(OldFileTask {
                task_id: task.view.id.clone(),
                status: task.view.status.clone(),
                ended_at: Some(ended),
                age_secs: age,
                ttl_secs,
                remaining_secs: ttl_secs as i64 - age as i64,
                old: !unacked.is_empty() && age >= OLD_FILE_WARN_HOURS * 3600,
                unacked_segments: unacked.len() as u32,
                unacked_bytes: unacked.iter().map(|s| s.size_bytes).sum(),
                expired,
                expiry_reason: task.view.expiry_reason.clone(),
                expired_at: task.view.expired_at,
                expired_segments: task.view.expired_segments,
                expired_bytes: task.view.expired_bytes,
                room_id: None,
                anchor_name: String::new(),
                display_name: String::new(),
                session_id: None,
                local_pending_segments: 0,
                local_can_pull: false,
            });
        }
        list.sort_by_key(|t| t.ended_at.unwrap_or(0));
        AgentStaleFilesView {
            ok: true,
            ttl_days: self.config.try_read().map(|c| c.unacked_ttl_days.max(1)).unwrap_or(7),
            warn_hours: OLD_FILE_WARN_HOURS,
            generated_at: now,
            tasks: list,
        }
    }

    /// Idempotent final outcome report from the authenticated App controller.
    /// A retry of the same report never extends the original seven-day deadline.
    pub async fn report_segment_quarantine(
        &self, task_id: &str, seq: u32, reason: &str, message: &str,
        auto_attempts: u32, integrity_failures: u32, no_progress_failures: u32,
    ) -> Result<SegmentQuarantineInfo, AgentError> {
        validate_task_id_str(task_id)?;
        let now = Utc::now().timestamp();
        let mut changed = false;
        let (info, size) = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let task = tasks.get_mut(task_id).ok_or_else(|| AgentError::new(404, "not_found", "录制任务不存在"))?;
            let seg = task.view.segments.iter_mut().find(|s| s.seq == seq)
                .ok_or_else(|| AgentError::new(404, "segment_not_found", "任务分段不存在"))?;
            if seg.acked { return Err(AgentError::new(409, "acked", "该分段已经成功拉回并确认")); }
            if seg.destroyed { return Err(AgentError::new(409, "destroyed", "该远程分段已经销毁")); }
            if let Some(existing) = seg.quarantine.as_ref() { (existing.clone(), seg.size_bytes) }
            else {
                let info = SegmentQuarantineInfo {
                    state: "pending_review".into(), reason: reason.chars().take(80).collect(),
                    message: crate::logging::redact(message).chars().take(500).collect(),
                    reported_at: now, deadline: now.saturating_add(crate::remote::protocol::QUARANTINE_REVIEW_DAYS.saturating_mul(86_400)),
                    auto_attempts, integrity_failures, no_progress_failures,
                    resolved_at: None, resolution: None,
                };
                seg.quarantine = Some(info.clone());
                task.view.updated_at = now;
                changed = true;
                (info, seg.size_bytes)
            }
        };
        if changed {
            super::log_manager::append_event_from(
                &self.paths.task_journal_dir(), task_id, "app", "warn", "app_quarantine",
                &format!("App报告分段 #{seq} 自动拉回多次失败并隔离，原因 {reason}，等待用户确认；保留至 {}", info.deadline),
                Some(serde_json::json!({"segment":seq,"reason":reason,"deadline":info.deadline,"attempts":auto_attempts,
                    "integrity_failures":integrity_failures,"no_progress_failures":no_progress_failures,"size_bytes":size})),
            );
            self.persist_tasks().await.map_err(|e| AgentError::new(500, "io", e))?;
            let line = format!("APP_QUARANTINED task={} segment={} reason={} bytes={} deadline={}", task_id, seq, reason, size, info.deadline);
            tracing::warn!("{}", line);
            self.write_audit(task_id, &line);
        }
        Ok(info)
    }

    /// Delete exactly one un-ACKed source segment. Used by the user's explicit
    /// quarantine decision or by the Agent's seven-day expiry. Never touches
    /// other segments of the same task and never masquerades as delivery ACK.
    pub async fn destroy_quarantined_segment(&self, task_id: &str, seq: u32, reason: &str) -> Result<(u32, u64, bool), AgentError> {
        validate_task_id_str(task_id)?;
        let now = Utc::now().timestamp();
        let (bytes, changed) = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let task = tasks.get_mut(task_id).ok_or_else(|| AgentError::new(404, "not_found", "录制任务不存在"))?;
            let seg = task.view.segments.iter_mut().find(|s| s.seq == seq)
                .ok_or_else(|| AgentError::new(404, "segment_not_found", "任务分段不存在"))?;
            if seg.acked { return Err(AgentError::new(409, "acked", "该分段已正常拉回确认，不能按隔离文件销毁")); }
            let q = seg.quarantine.as_mut().ok_or_else(|| AgentError::new(409, "not_quarantined", "该分段不在隔离待确认状态"))?;
            if seg.destroyed || q.state == "resolved" { return Ok((0, seg.size_bytes, false)); }
            if q.state != "pending_review" { return Err(AgentError::new(409, "not_pending_review", "该分段隔离状态不可销毁")); }
            seg.destroyed = true;
            seg.destroy_reason = Some(reason.into());
            q.state = "resolved".into(); q.resolved_at = Some(now); q.resolution = Some(reason.into());
            task.view.updated_at = now;
            task.view.expired_at.get_or_insert(now);
            task.view.expired_segments = task.view.expired_segments.saturating_add(1);
            task.view.expired_bytes = task.view.expired_bytes.saturating_add(seg.size_bytes);
            (seg.size_bytes, true)
        };
        if changed {
            self.delete_segment_file(task_id, seq);
            self.persist_tasks().await.map_err(|e| AgentError::new(500, "io", e))?;
            let line = format!("QUARANTINE_DESTROYED task={} segment={} reason={} bytes={}", task_id, seq, reason, bytes);
            tracing::warn!("{}", line);
            self.write_audit(task_id, &line);
            super::log_manager::append_event_from(
                &self.paths.task_journal_dir(), task_id, "agent", "warn", "quarantine_released",
                &format!("隔离分段 #{seq} 的远程源文件已释放：{reason}（{bytes} 字节）"),
                Some(serde_json::json!({"segment":seq,"resolution":reason,"bytes":bytes})),
            );
        }
        Ok((1, bytes, changed))
    }

    async fn expire_quarantine_reviews(&self, now: i64) {
        let due: Vec<(String, u32)> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.values().flat_map(|t| t.view.segments.iter().filter_map(move |s| {
                s.quarantine.as_ref().filter(|q| q.state == "pending_review" && q.deadline <= now)
                    .map(|_| (t.view.id.clone(), s.seq))
            })).collect()
        };
        for (task_id, seq) in due {
            let _ = self.destroy_quarantined_segment(&task_id, seq, "quarantine_review_expired").await;
        }
    }

    pub async fn destroy_task(self: &Arc<Self>, task_id: &str, reason: &str) -> Result<AgentSimpleResponse, AgentError> {
        validate_task_id_str(task_id)?;
        let reason = match reason {
            "user_destroyed" => "user_destroyed",
            _ => "user_destroyed",
        };
        let now = Utc::now().timestamp();
        let mut deleted: Vec<(u32, u64)> = Vec::new();
        let mut count = 0u32;
        let mut bytes = 0u64;
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let task = tasks.get_mut(task_id).ok_or_else(|| AgentError::new(404, "not_found", "录制任务不存在"))?;
            if !matches!(task.view.status.as_str(), "ended" | "failed") {
                return Err(AgentError::new(409, "task_active", "任务仍在录制或停止中，不能销毁"));
            }
            for seg in task.view.segments.iter_mut() {
                if !seg.acked && !seg.destroyed {
                    seg.destroyed = true;
                    seg.destroy_reason = Some(reason.into());
                    count += 1;
                    bytes = bytes.saturating_add(seg.size_bytes);
                    deleted.push((seg.seq, seg.size_bytes));
                }
            }
            if count > 0 {
                task.view.expired_at = Some(now);
                task.view.expiry_reason = Some(reason.into());
                task.view.expired_segments = task.view.expired_segments.saturating_add(count);
                task.view.expired_bytes = task.view.expired_bytes.saturating_add(bytes);
                task.view.updated_at = now;
            }
        }
        for (seq, _) in &deleted {
            self.delete_segment_file(task_id, *seq);
        }
        let _ = fs::remove_dir_all(self.paths.recordings.join(task_id));
        self.persist_tasks().await.map_err(|e| AgentError::new(500, "io", e))?;
        let line = format!("USER_DESTROYED task={} segments={} bytes={}", task_id, count, bytes);
        tracing::warn!("{}", line);
        self.write_audit(task_id, &line);
        Ok(AgentSimpleResponse::ok(format!("已销毁 {} 个未拉回分段（{} 字节）", count, bytes)))
    }

    pub fn ffmpeg_path(&self, cfg: &AgentFileConfig) -> PathBuf {
        cfg.ffmpeg_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.bin.join("ffmpeg"))
    }

    pub fn ffprobe_path(&self, cfg: &AgentFileConfig) -> PathBuf {
        cfg.ffprobe_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.bin.join("ffprobe"))
    }

    async fn recover_segments(&self) {
        let ids: Vec<String> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.keys().cloned().collect()
        };
        let cfg = self.config.read().await.clone();
        for id in ids {
            let dir = self.paths.recordings.join(&id);
            let known: Vec<u32> = {
                let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
                tasks
                    .get(&id)
                    .map(|t| t.view.segments.iter().map(|s| s.seq).collect())
                    .unwrap_or_default()
            };
            let live = {
                let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
                tasks
                    .get(&id)
                    .map(|t| matches!(t.view.status.as_str(), "starting" | "recording" | "stopping"))
                    .unwrap_or(false)
            };
            let files = list_segment_files(&dir);
            let max_seq = files.iter().map(|(s, _)| *s).max().unwrap_or(0);
            for (seq, path) in &files {
                if known.contains(seq) {
                    continue;
                }
                // A live/adopted task is still writing its highest-numbered file. Never
                // register that active segment during startup recovery; it is finalized
                // only after FFmpeg opens the next segment or exits.
                if live && *seq >= max_seq {
                    continue;
                }
                if let Ok(meta) = probe_segment(&cfg, &self.paths, path, *seq).await {
                    let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(task) = tasks.get_mut(&id) {
                        task.view.segments.push(meta);
                        task.view.segments.sort_by_key(|s| s.seq);
                    }
                }
            }
            if live && max_seq > 0 && !known.contains(&max_seq) {
                tracing::info!(target: "liverecsync::remote_agent::record", task_id = %id, active_seq = max_seq, "启动恢复跳过仍在写入的活跃分段，等待封口后登记");
            }
        }
    }

    pub async fn persist_tasks(&self) -> Result<(), String> {
        let mut tasks: Vec<AgentTaskView> = {
            let map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            map.values().map(|t| t.view.clone()).collect()
        };
        tasks.sort_by(|a, b| a.id.cmp(&b.id));
        write_json_atomic(&self.paths.tasks_file(), &PersistedTasks { tasks })
            .map_err(|e| format!("保存任务状态失败：{e}"))
    }

    pub async fn health(&self) -> AgentHealth {
        let cfg = self.config.read().await.clone();
        let (active_tasks, task_ids) = {
            let map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = map
                .values()
                .filter(|t| matches!(t.view.status.as_str(), "starting" | "recording" | "stopping"))
                .map(|t| t.view.id.clone())
                .collect();
            (ids.len() as u32, ids)
        };
        let metrics = self
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sample(&self.paths.root);
        let (quarantine_pending_segments, quarantine_pending_bytes, quarantine_earliest_deadline) = {
            let map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let mut count = 0u32; let mut bytes = 0u64; let mut earliest = i64::MAX;
            for seg in map.values().flat_map(|t| t.view.segments.iter()) {
                if let Some(q) = seg.quarantine.as_ref().filter(|q| q.state == "pending_review") {
                    count += 1; bytes = bytes.saturating_add(seg.size_bytes); earliest = earliest.min(q.deadline);
                }
            }
            (count, bytes, if earliest == i64::MAX { 0 } else { earliest })
        };
        AgentHealth {
            ok: true,
            protocol_version: crate::remote::protocol::AGENT_PROTOCOL_VERSION,
            agent_version: AGENT_VERSION.into(),
            hysteria_version: binary_version(&self.paths.bin.join("hysteria")).await,
            ffmpeg_version: binary_version(&self.ffmpeg_path(&cfg)).await,
            ffprobe_version: binary_version(&self.ffprobe_path(&cfg)).await,
            uptime_secs: self.started.elapsed().as_secs(),
            config_revision: cfg.config_revision,
            active_tasks,
            max_recordings: cfg.max_recordings,
            task_ids,
            metrics,
            quarantine_pending_segments,
            quarantine_pending_bytes,
            quarantine_earliest_deadline,
        }
    }

    pub fn list_tasks(&self) -> AgentTasksView {
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<AgentTaskView> = tasks.values().map(|t| scrub_view(&t.view)).collect();
        list.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        AgentTasksView { ok: true, tasks: list }
    }

    pub fn get_task(&self, id: &str) -> Result<AgentTaskView, AgentError> {
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks
            .get(id)
            .map(|t| scrub_view(&t.view))
            .ok_or_else(|| AgentError::new(404, "not_found", "录制任务不存在"))
    }

    pub async fn create_task(
        self: &Arc<Self>,
        req: CreateTaskRequest,
    ) -> Result<AgentTaskCreated, AgentError> {
        validate_task_id(&req.task_id)?;
        if req.stream_url.trim().is_empty() {
            return Err(AgentError::new(400, "bad_request", "直播流地址为空"));
        }
        if !(1..=3600).contains(&req.segment_secs) {
            return Err(AgentError::new(400, "bad_request", "分段时长必须在 1–3600 秒之间"));
        }
        let cfg = self.config.read().await.clone();
        {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = tasks.get(&req.task_id) {
                // Idempotent retry of the same controller task id: return the existing task
                // instead of creating a second FFmpeg process.
                return Ok(AgentTaskCreated { ok: true, task: existing.view.clone() });
            }
            let active = tasks
                .values()
                .filter(|t| matches!(t.view.status.as_str(), "starting" | "recording" | "stopping"))
                .count() as u32;
            if active >= cfg.max_recordings.max(1) {
                return Err(AgentError::new(409, "capacity_full", "远程主机已达到最大并发录制数"));
            }
        }
        let free = fs2::available_space(&self.paths.recordings).unwrap_or(0);
        // Keep both the configured disk floor and the reserved next-segment
        // headroom intact before accepting another FFmpeg task.
        let required_free = req
            .min_free_bytes
            .max(cfg.min_free_bytes)
            .saturating_add(req.reserve_bytes.max(cfg.reserve_bytes));
        if free <= required_free {
            return Err(AgentError::new(507, "disk_low", "远程主机剩余磁盘空间不足"));
        }
        let task_dir = self.paths.recordings.join(&req.task_id);
        fs::create_dir_all(&task_dir).map_err(|e| AgentError::new(500, "io", format!("创建任务目录失败：{e}")))?;
        let now = Utc::now().timestamp();
        let view = AgentTaskView {
            id: req.task_id.clone(),
            status: "starting".into(),
            stop_reason: None,
            last_error: None,
            segment_secs: req.segment_secs,
            started_at: now,
            ended_at: None,
            updated_at: now,
            segments: Vec::new(),
            expired_at: None,
            expiry_reason: None,
            expired_segments: 0,
            expired_bytes: 0,
            ffmpeg_pid: None,
            ffmpeg_start_ticks: None,
            room_id: req.room_id.chars().take(40).collect(),
            platform: req.platform.chars().take(32).collect(),
            room_key: req.room_key.chars().take(100).collect(),
            anchor_name: req.anchor_name.chars().take(140).collect(),
            display_name: req.display_name.chars().take(240).collect(),
        };
        let stop_requested = Arc::new(AtomicBool::new(false));
        let stop_reason = Arc::new(StdMutex::new(None));
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.insert(
                req.task_id.clone(),
                LiveTask {
                    view: view.clone(),
                    stop_requested: stop_requested.clone(),
                    stop_reason: stop_reason.clone(),
                },
            );
        }
        self.persist_tasks().await.map_err(|e| AgentError::new(500, "io", e))?;
        super::log_manager::append_event(&self.paths.task_journal_dir(), &req.task_id, "info", "created",
            &format!("任务已创建：{} {}，分段 {} 秒", if req.platform.is_empty() { "未知平台" } else { &req.platform },
                if req.display_name.is_empty() { &req.anchor_name } else { &req.display_name }, req.segment_secs));
        let state = self.clone();
        let id = req.task_id.clone();
        let cfg_task = cfg.clone();
        tokio::spawn(async move {
            run_task(state, id, req, cfg_task, stop_requested, stop_reason).await;
        });
        Ok(AgentTaskCreated { ok: true, task: view })
    }

    pub async fn stop_task(&self, id: &str, reason: &str) -> Result<AgentSimpleResponse, AgentError> {
        let updated = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(task) = tasks.get_mut(id) else {
                return Err(AgentError::new(404, "not_found", "录制任务不存在"));
            };
            if matches!(task.view.status.as_str(), "starting" | "recording" | "stopping") {
                task.stop_requested.store(true, Ordering::SeqCst);
                let mut r = task.stop_reason.lock().unwrap_or_else(|e| e.into_inner());
                if r.is_none() {
                    *r = Some(reason.to_string());
                }
                if task.view.status == "recording" || task.view.status == "starting" {
                    task.view.status = "stopping".into();
                }
                task.view.updated_at = Utc::now().timestamp();
                true
            } else {
                false
            }
        };
        if updated {
            self.persist_tasks().await.map_err(|e| AgentError::new(500, "io", e))?;
        }
        Ok(AgentSimpleResponse {
            ok: true,
            message: if updated { "已请求优雅停止任务".into() } else { "任务已结束".into() },
            config_revision: None,
            pending_restart: false,
        })
    }

    pub fn segment_path(&self, task_id: &str, seq: u32) -> Result<PathBuf, AgentError> {
        validate_task_id_str(task_id)?;
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let task = tasks.get(task_id).ok_or_else(|| AgentError::new(404, "not_found", "录制任务不存在"))?;
        let seg = task
            .view
            .segments
            .iter()
            .find(|s| s.seq == seq)
            .ok_or_else(|| AgentError::new(404, "not_found", "分段不存在或尚未就绪"))?;
        if seg.acked {
            return Err(AgentError::new(410, "acked", "分段已确认并删除"));
        }
        if seg.destroyed {
            let reason = seg.destroy_reason.as_deref().unwrap_or("destroyed");
            let code = if reason == "auto_expired" { "auto_expired" } else if reason == "user_destroyed" { "user_destroyed" } else { "destroyed" };
            return Err(AgentError::new(
                410,
                code,
                if reason == "auto_expired" { "远程分段已超过保留期并被自动清理" } else { "远程分段已被用户主动销毁" },
            ));
        }
        let path = self.paths.recordings.join(task_id).join(format!("seg_{seq:06}.ts"));
        if !path.is_file() {
            return Err(AgentError::new(404, "not_found", "分段文件不存在"));
        }
        Ok(path)
    }

    pub async fn ack_segment(&self, task_id: &str, seq: u32) -> Result<AgentSimpleResponse, AgentError> {
        validate_task_id_str(task_id)?;
        let already = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let task = tasks
                .get(task_id)
                .ok_or_else(|| AgentError::new(404, "not_found", "录制任务不存在"))?;
            let seg = task
                .view
                .segments
                .iter()
                .find(|s| s.seq == seq)
                .ok_or_else(|| AgentError::new(404, "not_found", "分段不存在或尚未就绪"))?;
            if seg.destroyed {
                let reason = seg.destroy_reason.as_deref().unwrap_or("destroyed");
                let code = if reason == "auto_expired" { "auto_expired" } else if reason == "user_destroyed" { "user_destroyed" } else { "destroyed" };
                return Err(AgentError::new(410, code, "分段已被过期清理或用户销毁"));
            }
            seg.acked
        };
        if already {
            return Ok(AgentSimpleResponse::ok("分段已确认"));
        }
        let path = self.paths.recordings.join(task_id).join(format!("seg_{seq:06}.ts"));
        match fs::remove_file(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(AgentError::new(500, "io", format!("删除分段失败：{e}"))),
        }
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = tasks.get_mut(task_id) {
                if let Some(seg) = task.view.segments.iter_mut().find(|s| s.seq == seq) {
                    seg.acked = true;
                    if let Some(q) = seg.quarantine.as_mut() {
                        if q.state == "pending_review" {
                            q.state = "resolved".into();
                            q.resolved_at = Some(Utc::now().timestamp());
                            q.resolution = Some("manual_recovery_acked".into());
                        }
                    }
                }
                task.view.updated_at = Utc::now().timestamp();
            }
        }
        self.persist_tasks().await.map_err(|e| AgentError::new(500, "io", e))?;
        Ok(AgentSimpleResponse::ok("已确认并删除远程分段"))
    }

    pub async fn apply_config(self: &Arc<Self>, apply: AgentConfigApply) -> Result<AgentSimpleResponse, AgentError> {
        validate_hysteria_network(
            apply.hysteria.listen_port,
            apply.hysteria.hop_start,
            apply.hysteria.hop_end,
            apply.hysteria.hop_interval_secs,
        )
        .map_err(|e| AgentError::new(400, "bad_request", e))?;
        if !(1..=10000).contains(&apply.hysteria.brutal_mbps) {
            return Err(AgentError::new(400, "bad_request", "Brutal 带宽无效"));
        }
        if !(1..=100).contains(&apply.max_recordings) {
            return Err(AgentError::new(400, "bad_request", "最大录制数无效"));
        }
        if !(1..=30).contains(&apply.unacked_ttl_days) {
            return Err(AgentError::new(400, "bad_request", "未 ACK 临时文件保留期必须在 1–30 天之间"));
        }
        let old_config = self.config.read().await.clone();
        if apply.config_revision <= old_config.config_revision {
            return Ok(AgentSimpleResponse {
                ok: true,
                message: "配置版本已是最新".into(),
                config_revision: Some(old_config.config_revision),
                pending_restart: false,
            });
        }
        let old_hysteria_yaml = fs::read_to_string(self.paths.hysteria_config_file()).unwrap_or_default();
        let mut new_cfg = old_config.clone();
        new_cfg.hysteria = apply.hysteria.clone();
        new_cfg.min_free_bytes = apply.min_free_bytes;
        new_cfg.reserve_bytes = apply.reserve_bytes;
        new_cfg.max_recordings = apply.max_recordings;
        new_cfg.unacked_ttl_days = apply.unacked_ttl_days;
        new_cfg.config_revision = apply.config_revision;
        apply_hysteria_network(&new_cfg.hysteria, new_cfg.skip_firewall)
            .map_err(|e| AgentError::new(500, "firewall", e))?;
        let hy = render_hysteria_server_yaml(&new_cfg.hysteria, REMOTE_ROOT, "updated configuration");
        write_private(&self.paths.hysteria_config_file(), hy.as_bytes())
            .map_err(|e| AgentError::new(500, "io", format!("写入 Hysteria 配置失败：{e}")))?;
        write_json_atomic(&self.paths.agent_config_file(), &new_cfg)
            .map_err(|e| AgentError::new(500, "io", format!("写入 Agent 配置失败：{e}")))?;
        let pending = PendingReload {
            revision: new_cfg.config_revision,
            old_config: old_config.clone(),
            old_hysteria_yaml,
        };
        write_json_atomic(&self.paths.pending_reload_file(), &pending)
            .map_err(|e| AgentError::new(500, "io", format!("写入回滚配置失败：{e}")))?;
        *self.config.write().await = new_cfg.clone();
        let state = self.clone();
        let service = new_cfg.hysteria_service.clone();
        let revision = new_cfg.config_revision;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = restart_service(&service).await;
            tokio::time::sleep(Duration::from_secs(45)).await;
            let still_pending = fs::read_to_string(state.paths.pending_reload_file())
                .ok()
                .and_then(|r| serde_json::from_str::<PendingReload>(&r).ok())
                .map(|p| p.revision == revision)
                .unwrap_or(false);
            if still_pending {
                let _ = state.rollback_pending().await;
            }
        });
        Ok(AgentSimpleResponse {
            ok: true,
            message: "配置已写入并将重载 Hysteria；需客户端提交确认，否则 45 秒后自动回滚".into(),
            config_revision: Some(new_cfg.config_revision),
            pending_restart: true,
        })
    }

    pub async fn commit_config(&self, revision: u64) -> Result<AgentConfigAck, AgentError> {
        let pending = fs::read_to_string(self.paths.pending_reload_file())
            .ok()
            .and_then(|r| serde_json::from_str::<PendingReload>(&r).ok());
        if let Some(p) = pending {
            if p.revision == revision {
                let _ = fs::remove_file(self.paths.pending_reload_file());
            }
        }
        Ok(AgentConfigAck { ok: true, revision })
    }

    pub async fn rollback_config(&self, revision: u64) -> Result<AgentSimpleResponse, AgentError> {
        let should = fs::read_to_string(self.paths.pending_reload_file())
            .ok()
            .and_then(|r| serde_json::from_str::<PendingReload>(&r).ok())
            .map(|p| p.revision == revision)
            .unwrap_or(false);
        if should {
            self.rollback_pending()
                .await
                .map_err(|e| AgentError::new(500, "rollback", e))?;
        }
        Ok(AgentSimpleResponse::ok("已回滚配置"))
    }

    async fn rollback_pending(&self) -> Result<(), String> {
        let path = self.paths.pending_reload_file();
        let pending: PendingReload = fs::read_to_string(&path)
            .ok()
            .and_then(|r| serde_json::from_str(&r).ok())
            .ok_or_else(|| "没有待回滚配置".to_string())?;
        write_private(&self.paths.hysteria_config_file(), pending.old_hysteria_yaml.as_bytes())
            .map_err(|e| e.to_string())?;
        write_json_atomic(&self.paths.agent_config_file(), &pending.old_config).map_err(|e| e.to_string())?;
        apply_hysteria_network(&pending.old_config.hysteria, pending.old_config.skip_firewall)?;
        *self.config.write().await = pending.old_config.clone();
        let _ = fs::remove_file(&path);
        let _ = restart_service(&pending.old_config.hysteria_service).await;
        Ok(())
    }

    pub fn restart_agent_requested(&self) {
        let service = self.config.try_read().ok().map(|c| c.agent_service.clone()).unwrap_or_default();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = restart_service(&service).await;
        });
    }

    /// Download and verify the latest Linux x86_64 Agent from GitHub Releases, then
    /// atomically replace `/opt/liverecsync/bin/liverecsync-agent` and restart the
    /// systemd unit. FFmpeg children survive because the unit uses `KillMode=process`.
    pub fn start_agent_self_update(self: &Arc<Self>, url: &str, target_version: &str) -> Result<AgentSimpleResponse, AgentError> {
        let target = target_version.trim().to_string();
        if target.is_empty() {
            return Err(AgentError::new(400, "bad_request", "缺少目标 Agent 版本"));
        }
        if self.component_busy.swap(true, Ordering::SeqCst) {
            return Err(AgentError::new(409, "busy", "已有组件更新任务正在进行"));
        }
        self.set_component_workflow("downloading", 5, format!("正在从 GitHub 下载校验 Agent {}", target), Some("agent"), Vec::new(), vec!["agent".into()], Some(&target), None);
        let state = self.clone();
        let download_url = url.trim().to_string();
        let target_version = target.clone();
        tokio::spawn(async move {
            let result = state.run_agent_self_update(&download_url, &target_version).await;
            match result {
                Ok(msg) => state.set_component_workflow("done", 100, msg, None, vec!["agent".into()], Vec::new(), Some(&target_version), None),
                Err(e) => state.set_component_workflow("failed", 0, e.clone(), Some("agent"), Vec::new(), vec!["agent".into()], Some(&target_version), Some(e)),
            }
            state.component_busy.store(false, Ordering::SeqCst);
        });
        Ok(AgentSimpleResponse::ok(format!("已开始从 GitHub 后台更新 Agent 到 {target}")))
    }

    async fn run_agent_self_update(&self, url: &str, target_version: &str) -> Result<String, String> {
        if url.is_empty() || !url.starts_with("https://github.com/") {
            return Err("Agent 更新地址不受信任：必须为 GitHub HTTPS 地址".into());
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .user_agent("liverecsync-agent-self-update")
            .build()
            .map_err(|e| e.to_string())?;
        let resp = client.get(url).send().await.map_err(|e| format!("下载 GitHub Agent 失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载 GitHub Agent 失败：HTTP {}", resp.status()));
        }
        let bytes = resp.bytes().await.map_err(|e| format!("读取 Agent 下载内容失败：{e}"))?.to_vec();
        if bytes.len() < 1_000_000 {
            return Err(format!("Agent 下载内容异常（{} 字节）", bytes.len()));
        }
        let bin = self.paths.root.join("bin").join("liverecsync-agent");
        let tmp = bin.with_extension("new");
        fs::write(&tmp, &bytes).map_err(|e| format!("写入新 Agent 失败：{e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
        }
        let check = tokio::process::Command::new(&tmp).args(["--version"]).output().await;
        match check {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                let actual = text.split_whitespace().last().unwrap_or("").trim_start_matches('v').to_string();
                if actual != target_version {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!("Agent 下载版本不匹配：期望 {}，实际 {}", target_version, actual));
                }
            }
            Ok(out) => {
                let _ = fs::remove_file(&tmp);
                return Err(format!("新 Agent 版本检查失败：{}", String::from_utf8_lossy(&out.stderr)));
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(format!("新 Agent 无法执行：{e}"));
            }
        }
        let old = self.paths.root.join("components").join("rollback").join("liverecsync-agent.prev");
        if let Some(parent) = old.parent() { let _ = fs::create_dir_all(parent); }
        if bin.is_file() { let _ = fs::copy(&bin, &old); }
        if let Err(e) = fs::rename(&tmp, &bin) {
            let _ = restore_prev(&old, &bin);
            return Err(format!("切换 Agent 失败：{e}"));
        }
        self.set_component_status("switching", 80, "Agent 已校验并切换，正在重启 Agent 服务");
        let service = self.config.try_read().ok().map(|c| c.agent_service.clone()).unwrap_or_default();
        if !service.trim().is_empty() {
            let _ = restart_service(&service).await;
        }
        Ok(format!("Agent 已从 GitHub 更新到 {}", target_version))
    }

    pub fn component_update_status(&self) -> AgentComponentUpdateStatus {
        self.component_status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_component_status(&self, state: &str, progress: u8, message: impl Into<String>) {
        let mut st = self.component_status.lock().unwrap_or_else(|e| e.into_inner());
        st.state = state.to_string();
        st.progress = progress;
        st.message = Some(message.into());
        st.updated_at = Utc::now().timestamp();
        let _ = write_json_atomic(&self.paths.components_update_file(), &*st);
    }
    fn set_component_workflow(&self, state: &str, progress: u8, message: impl Into<String>, current: Option<&str>, completed: Vec<String>, remaining: Vec<String>, target: Option<&str>, error: Option<String>) {
        let mut st = self.component_status.lock().unwrap_or_else(|e| e.into_inner());
        st.state = state.to_string();
        st.progress = progress;
        st.message = Some(message.into());
        st.current_component = current.map(str::to_string);
        st.completed_components = completed;
        st.remaining_components = remaining;
        st.target_version = target.map(str::to_string);
        st.error = error;
        st.can_rollback = matches!(state, "switching" | "restarting" | "failed");
        st.updated_at = Utc::now().timestamp();
        let _ = write_json_atomic(&self.paths.components_update_file(), &*st);
    }

    /// Start background runtime component update for the selected components.
    /// Agent binary update itself is orchestrated by the NAS through /v1/agent/self-update first.
    pub fn start_component_update(self: &Arc<Self>, req: AgentComponentUpdateRequest) -> Result<AgentSimpleResponse, AgentError> {
        let mut selected: Vec<String> = req
            .components
            .into_iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| matches!(c.as_str(), "ffmpeg" | "hysteria"))
            .collect();
        selected.sort_by_key(|c| if c == "ffmpeg" { 0u8 } else { 1u8 });
        selected.dedup();
        if selected.is_empty() {
            return Err(AgentError::new(400, "bad_request", "请选择 ffmpeg 或 hysteria 组件"));
        }
        if self.component_busy.swap(true, Ordering::SeqCst) {
            return Err(AgentError::new(409, "busy", "已有组件更新任务正在进行"));
        }
        self.set_component_workflow("queued", 2, format!("已排队更新：{}", selected.join(" → ")), selected.first().map(String::as_str), Vec::new(), selected.clone(), None, None);
        let state = self.clone();
        let job_selected = selected.clone();
        tokio::spawn(async move {
            let result = state.run_component_update(&job_selected).await;
            match result {
                Ok(msg) => state.set_component_workflow("done", 100, msg, None, job_selected.clone(), Vec::new(), None, None),
                Err(e) => state.set_component_workflow("failed", 0, e.clone(), job_selected.first().map(String::as_str), Vec::new(), job_selected.clone(), None, Some(e)),
            }
            state.component_busy.store(false, Ordering::SeqCst);
        });
        Ok(AgentSimpleResponse::ok(format!("已开始后台更新组件：{}", selected.join(" → "))))
    }

    async fn run_component_update(&self, selected: &[String]) -> Result<String, String> {
        let cache = crate::remote::components::ComponentCache::new(self.paths.root.join("components"));
        let mut done = Vec::new();
        let total = selected.len().max(1) as u8;
        for (idx, comp) in selected.iter().enumerate() {
            let base_progress = (idx as u8) * 45 / total;
            self.set_component_workflow("downloading", base_progress + 10, format!("正在下载并校验 {comp}"), Some(comp), done.iter().map(|s: &&str| s.to_ascii_lowercase()).collect(), selected.iter().cloned().collect(), None, None);
            match comp.as_str() {
                "ffmpeg" => {
                    let (ff, fp) = cache.ensure_ffmpeg_latest().await?;
                    self.set_component_workflow("switching", base_progress + 25, "FFmpeg 已校验，正在切换并验证 ffmpeg/ffprobe", Some("ffmpeg"), done.iter().map(|s: &&str| s.to_ascii_lowercase()).collect(), selected.iter().cloned().collect(), None, None);
                    let bin = &self.paths.bin;
                    let rollback = self.paths.root.join("components").join("rollback");
                    fs::create_dir_all(&rollback).map_err(|e| e.to_string())?;
                    let old_ff = bin.join("ffmpeg");
                    let old_fp = bin.join("ffprobe");
                    if old_ff.is_file() { fs::copy(&old_ff, rollback.join("ffmpeg.prev")).map_err(|e| e.to_string())?; }
                    if old_fp.is_file() { fs::copy(&old_fp, rollback.join("ffprobe.prev")).map_err(|e| e.to_string())?; }
                    if let Err(e) = install_atomic(&ff, &old_ff).and_then(|_| install_atomic(&fp, &old_fp)) {
                        let _ = restore_prev(&rollback.join("ffmpeg.prev"), &old_ff);
                        let _ = restore_prev(&rollback.join("ffprobe.prev"), &old_fp);
                        return Err(format!("切换 FFmpeg 失败：{e}"));
                    }
                    let out = tokio::process::Command::new(&old_ff).arg("-version").output().await;
                    let ok = out.map(|o| o.status.success()).unwrap_or(false);
                    if !ok {
                        let _ = restore_prev(&rollback.join("ffmpeg.prev"), &old_ff);
                        let _ = restore_prev(&rollback.join("ffprobe.prev"), &old_fp);
                        return Err("新 FFmpeg 版本校验失败，已回退旧版本".into());
                    }
                    done.push("FFmpeg");
                }
                "hysteria" => {
                    let hy = cache.ensure_hysteria_latest().await?;
                    self.set_component_workflow("switching", base_progress + 25, "Hysteria 已校验，正在切换并重启服务端", Some("hysteria"), done.iter().map(|s: &&str| s.to_ascii_lowercase()).collect(), selected.iter().cloned().collect(), None, None);
                    let bin = &self.paths.bin;
                    let rollback = self.paths.root.join("components").join("rollback");
                    fs::create_dir_all(&rollback).map_err(|e| e.to_string())?;
                    let old_hy = bin.join("hysteria");
                    if old_hy.is_file() { fs::copy(&old_hy, rollback.join("hysteria.prev")).map_err(|e| e.to_string())?; }
                    if let Err(e) = install_atomic(&hy, &old_hy) {
                        return Err(format!("切换 Hysteria 失败：{e}"));
                    }
                    let out = tokio::process::Command::new(&old_hy).arg("version").output().await;
                    let ok = out.map(|o| o.status.success()).unwrap_or(false);
                    if !ok {
                        let _ = restore_prev(&rollback.join("hysteria.prev"), &old_hy);
                        return Err("新 Hysteria 版本校验失败，已回退旧版本".into());
                    }
                    let cfg = self.config.read().await.clone();
                    if !cfg.skip_firewall && !cfg.hysteria_service.trim().is_empty() {
                        let _ = tokio::process::Command::new("systemctl").args(["restart", &cfg.hysteria_service]).status().await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        let active = tokio::process::Command::new("systemctl").args(["is-active", "--quiet", &cfg.hysteria_service]).status().await.map(|s| s.success()).unwrap_or(false);
                        if !active {
                            let _ = restore_prev(&rollback.join("hysteria.prev"), &old_hy);
                            let _ = tokio::process::Command::new("systemctl").args(["restart", &cfg.hysteria_service]).status().await;
                            return Err("新 Hysteria 服务启动失败，已回退旧版本并恢复服务".into());
                        }
                    }
                    done.push("Hysteria");
                }
                other => return Err(format!("不支持的组件：{other}")),
            }
        }
        // Re-detect binary versions immediately and report them as part of the update result.
        // This avoids showing a stale pre-update FFmpeg/Hysteria version after a successful switch
        // (the next heartbeat also refreshes them, but the component page should be exact now).
        self.persist_tasks().await.ok();
        let cfg = self.config.read().await.clone();
        let ff_ver = binary_version(&self.ffmpeg_path(&cfg)).await;
        let hy_ver = binary_version(&self.paths.bin.join("hysteria")).await;
        Ok(format!("组件更新完成：{}；当前 FFmpeg {}，Hysteria {}",
            done.join(" → "),
            if ff_ver.is_empty() { "未知" } else { &ff_ver },
            if hy_ver.is_empty() { "未知" } else { &hy_ver }))
    }
}

fn install_atomic(src: &Path, dest: &Path) -> Result<(), String> {
    let tmp = dest.with_extension("new");
    fs::copy(src, &tmp).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    fs::rename(&tmp, dest).map_err(|e| e.to_string())
}

fn restore_prev(prev: &Path, dest: &Path) -> Result<(), String> {
    if !prev.is_file() {
        return Ok(());
    }
    let tmp = dest.with_extension("rollback");
    fs::copy(prev, &tmp).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    fs::rename(&tmp, dest).map_err(|e| e.to_string())
}

impl AgentSimpleResponse {
    pub fn ok(msg: impl Into<String>) -> Self {
        Self { ok: true, message: msg.into(), config_revision: None, pending_restart: false }
    }
}

/// Read Linux /proc/<pid>/stat starttime (field 22) to guard against PID reuse across upgrades.
fn proc_start_ticks(pid: u32) -> Option<u64> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    let after = raw.get(close + 2..)?;
    let cols: Vec<&str> = after.split_whitespace().collect();
    let state = cols.first().copied().unwrap_or("");
    if state == "Z" || state == "X" {
        return None;
    }
    cols.get(19).and_then(|s| s.parse::<u64>().ok())
}

fn pid_alive(pid: u32, expected_start: u64) -> bool {
    proc_start_ticks(pid).map(|t| t == expected_start).unwrap_or(false)
}

/// Parse a Linux /proc/<pid>/cmdline image into argv strings.
fn cmdline_args(raw: &[u8]) -> Vec<String> {
    raw.split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .collect()
}

/// True only for the real FFmpeg process recording this task. The per-task log
/// keeper is itself an Agent process whose argv contains `-- <ffmpeg> ... seg_%06d.ts`;
/// matching on the executable name (argv[0]) avoids adopting the keeper by mistake.
fn is_task_ffmpeg_args(args: &[String], task_dir: &Path) -> bool {
    let Some(argv0) = args.first() else { return false };
    let name = Path::new(argv0)
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !name.starts_with("ffmpeg") || name.contains("liverecsync-agent") {
        return false;
    }
    let needle = task_dir.to_string_lossy();
    args.iter().skip(1).any(|a| a.contains(needle.as_ref()))
        && args.iter().skip(1).any(|a| a.contains("seg_%06d.ts"))
}

fn process_is_task_ffmpeg(pid: u32, task_dir: &Path) -> bool {
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    if raw.is_empty() { return false; }
    is_task_ffmpeg_args(&cmdline_args(&raw), task_dir)
}

fn find_running_ffmpeg(task_dir: &Path) -> Option<(u32, u64)> {
    let needle = task_dir.to_string_lossy().to_string();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_string_lossy().parse::<u32>().ok() else { continue };
        let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else { continue };
        if raw.is_empty() { continue; }
        let args = cmdline_args(&raw);
        if is_task_ffmpeg_args(&args, task_dir) {
            let cmd = args.join(" ");
            if !cmd.contains(&needle) { continue; }
            if let Some(ticks) = proc_start_ticks(pid) {
                return Some((pid, ticks));
            }
        }
    }
    None
}

async fn adopt_ffmpeg_task(state: Arc<AgentState>, task_id: String, pid: u32, start_ticks: u64) {
    let task_dir = state.paths.recordings.join(&task_id);
    let log_path = state.paths.logs.join(format!("task-{task_id}.log"));
    let cfg = state.config.read().await.clone();
    let mut known: std::collections::BTreeSet<u32> = {
        let tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.get(&task_id).map(|t| t.view.segments.iter().map(|s| s.seq).collect()).unwrap_or_default()
    };
    let mut signalled_at: Option<Instant> = None;
    let mut forced = false;
    loop {
        let files = list_segment_files(&task_dir);
        let max_seq = files.iter().map(|(s, _)| *s).max().unwrap_or(0);
        for (seq, path) in &files {
            if *seq < max_seq && known.insert(*seq) {
                if let Ok(meta) = probe_segment(&cfg, &state.paths, path, *seq).await {
                    let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(task) = tasks.get_mut(&task_id) {
                        if !task.view.segments.iter().any(|s| s.seq == *seq) {
                            super::log_manager::append_event(&state.paths.task_journal_dir(), &task_id, "info", "segment_ready",
                                &format!("分段 #{seq} 已完成并探测：{} 字节，{:.2} 秒", meta.size_bytes, meta.duration_sec));
                            task.view.segments.push(meta);
                            task.view.segments.sort_by_key(|s| s.seq);
                        }
                    }
                } else {
                    known.remove(seq);
                }
            }
        }
        let stop_requested = {
            let tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
            match tasks.get(&task_id) {
                Some(t) => t.stop_requested.clone(),
                None => return,
            }
        };
        if stop_requested.load(Ordering::SeqCst) && signalled_at.is_none() {
            signal_int(Some(pid));
            signalled_at = Some(Instant::now());
        }
        if let Some(t) = signalled_at {
            if t.elapsed() >= Duration::from_secs(15) && !forced {
                forced = true;
                #[cfg(unix)]
                unsafe { libc::kill(pid as i32, libc::SIGKILL); }
            }
        }
        if !pid_alive(pid, start_ticks) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
    }
    // The adopted FFmpeg is gone now, so its final (previously active) segment is
    // closed. Give the kernel/FFmpeg a brief moment to finish flushing, then probe
    // every remaining segment exactly once using the final on-disk bytes.
    tokio::time::sleep(Duration::from_millis(250)).await;
    for (seq, path) in list_segment_files(&task_dir) {
        if known.insert(seq) {
            if let Ok(meta) = probe_segment(&cfg, &state.paths, &path, seq).await {
                let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(task) = tasks.get_mut(&task_id) {
                    if !task.view.segments.iter().any(|s| s.seq == seq) {
                        super::log_manager::append_event(&state.paths.task_journal_dir(), &task_id, "info", "segment_ready",
                            &format!("分段 #{seq} 已完成并探测：{} 字节，{:.2} 秒", meta.size_bytes, meta.duration_sec));
                        task.view.segments.push(meta);
                        task.view.segments.sort_by_key(|s| s.seq);
                    }
                }
            }
        }
    }
    let reason = {
        let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(task) = tasks.get_mut(&task_id) else { return };
        let reason = task.stop_reason.lock().unwrap_or_else(|e| e.into_inner()).clone();
        task.view.status = "ended".into();
        task.view.stop_reason = Some(reason.clone().unwrap_or_else(|| "natural".into()));
        task.view.ended_at = Some(Utc::now().timestamp());
        task.view.updated_at = Utc::now().timestamp();
        task.view.ffmpeg_pid = None;
        task.view.ffmpeg_start_ticks = None;
        if reason.as_deref() == Some("ffmpeg_error") {
            let tail = fs::read_to_string(&log_path).unwrap_or_default();
            let lines: Vec<&str> = tail.lines().rev().take(5).collect();
            task.view.last_error = Some(format!("FFmpeg 异常退出：{}", lines.into_iter().rev().collect::<Vec<_>>().join(" | ")));
        }
        reason
    };
    let _ = reason;
    let _ = state.persist_tasks().await;
}

async fn run_task(
    state: Arc<AgentState>,
    task_id: String,
    req: CreateTaskRequest,
    cfg: AgentFileConfig,
    stop_requested: Arc<AtomicBool>,
    stop_reason: Arc<StdMutex<Option<String>>>,
) {
    let task_dir = state.paths.recordings.join(&task_id);
    let log_path = state.paths.logs.join(format!("task-{task_id}.log"));
    let res = run_ffmpeg_task(&state, &task_id, &req, &cfg, &task_dir, &log_path, &stop_requested, &stop_reason).await;
    let (status, ended_reason, error) = match res {
        Ok(reason) => ("ended", Some(reason), None),
        Err(e) => ("failed", stop_reason.lock().unwrap_or_else(|e| e.into_inner()).clone(), Some(e)),
    };
    {
        let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = tasks.get_mut(&task_id) {
            task.view.status = status.into();
            task.view.stop_reason = ended_reason.clone();
        if error.is_some() {
            task.view.last_error = error.clone();
        }
        task.view.ended_at = Some(Utc::now().timestamp());
        task.view.updated_at = Utc::now().timestamp();
        task.view.ffmpeg_pid = None;
        task.view.ffmpeg_start_ticks = None;
        }
    }
    let _ = state.persist_tasks().await;
    let level = if status == "failed" { "error" } else { "info" };
    let reason = ended_reason.clone().unwrap_or_else(|| "unknown".into());
    let message = match &error {
        Some(e) => format!("任务结束：status={status}，原因={reason}，错误={e}"),
        None => format!("任务结束：status={status}，原因={reason}"),
    };
    super::log_manager::append_event(&state.paths.task_journal_dir(), &task_id, level, "finished", &message);
}

#[allow(clippy::too_many_arguments)]
async fn run_ffmpeg_task(
    state: &Arc<AgentState>,
    task_id: &str,
    req: &CreateTaskRequest,
    cfg: &AgentFileConfig,
    task_dir: &Path,
    log_path: &Path,
    stop_requested: &Arc<AtomicBool>,
    stop_reason: &Arc<StdMutex<Option<String>>>,
) -> Result<String, String> {
    let ffmpeg = state.ffmpeg_path(cfg);
    let pattern = task_dir.join("seg_%06d.ts");
    let mut args = build_agent_ffmpeg_args(req, &pattern);
    let ffmpeg_log_level = crate::remote::ui::effective_ffmpeg_log_level(&state.paths.root);
    if args.len() >= 4 { args[3] = ffmpeg_log_level.to_string(); }
    let helper = std::env::current_exe().map_err(|e| format!("定位 Agent 日志程序失败：{e}"))?;
    let helper_name = helper.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let use_log_helper = std::env::var("LIVERECSYNC_DIRECT_FFMPEG_LOG").ok().as_deref() != Some("1")
        && (helper_name == "liverecsync-agent" || helper_name == "liverecsync-agent.exe");
    // Production Agent spawns the task-log keeper as the parent of FFmpeg. It owns
    // the bounded rolling stderr file and survives Agent hot upgrades. Unit-test
    // harness binaries do not implement hidden modes, so they use FFmpeg directly.
    let (mut child, pid) = if use_log_helper {
        let mut cmd = Command::new(&helper);
        cmd.arg("__task-log").arg(log_path).arg("--").arg(&ffmpeg).args(&args)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        for var in ["HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy"] {
            cmd.env_remove(var);
        }
        let mut child = cmd.spawn().map_err(|e| format!("启动 FFmpeg 失败：{e}"))?;
        let stdout = child.stdout.take().ok_or_else(|| "FFmpeg 日志进程未返回 PID".to_string())?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await;
        let parsed = match read {
            Ok(Ok(n)) if n > 0 => {
                let trimmed = line.trim().to_string();
                trimmed.strip_prefix("PID ").and_then(|s| s.trim().parse::<u32>().ok())
            }
            _ => None,
        };
        match parsed {
            Some(pid) => (child, pid),
            None => {
                let _ = child.start_kill();
                return Err("FFmpeg 日志进程未返回有效 PID".into());
            }
        }
    } else {
        let log_file = fs::OpenOptions::new().create(true).append(true).open(log_path)
            .map_err(|e| format!("打开任务日志失败：{e}"))?;
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(log_file));
        for var in ["HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy"] {
            cmd.env_remove(var);
        }
        let child = cmd.spawn().map_err(|e| format!("启动 FFmpeg 失败：{e}"))?;
        let pid = child.id().ok_or_else(|| "无法取得 FFmpeg PID".to_string())?;
        (child, pid)
    };
    let start_ticks = proc_start_ticks(pid);
    super::log_manager::append_event(&state.paths.task_journal_dir(), task_id, "info", "ffmpeg_started",
        &format!("FFmpeg 已启动 PID {pid}，日志级别 {ffmpeg_log_level}，分段 {} 秒", req.segment_secs));
    {
        let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = tasks.get_mut(task_id) {
            task.view.status = "recording".into();
            task.view.updated_at = Utc::now().timestamp();
            task.view.ffmpeg_pid = Some(pid);
            task.view.ffmpeg_start_ticks = start_ticks;
        }
    }
    let _ = state.persist_tasks().await;

    let mut known: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    let mut last_growth = Instant::now();
    let mut last_size = 0u64;
    let mut signalled_at: Option<Instant> = None;
    let mut send_stop = false;
    let mut loop_count = 0u32;
    let exit_status: std::process::ExitStatus;
    loop {
        loop_count = loop_count.wrapping_add(1);
        let files = list_segment_files(task_dir);
        let max_seq = files.iter().map(|(s, _)| *s).max().unwrap_or(0);
        let total_size: u64 = files
            .iter()
            .filter_map(|(_, p)| fs::metadata(p).ok().map(|m| m.len()))
            .sum();
        if total_size > last_size {
            last_size = total_size;
            last_growth = Instant::now();
        }
        for (seq, path) in &files {
            if *seq < max_seq && known.insert(*seq) {
                if let Ok(meta) = probe_segment(cfg, &state.paths, path, *seq).await {
                    let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(task) = tasks.get_mut(task_id) {
                        if !task.view.segments.iter().any(|s| s.seq == *seq) {
                            task.view.segments.push(meta);
                            task.view.segments.sort_by_key(|s| s.seq);
                            task.view.updated_at = Utc::now().timestamp();
                        }
                    }
                } else {
                    known.remove(seq);
                }
            }
        }
        if stop_requested.load(Ordering::SeqCst) && !send_stop {
            send_stop = true;
            super::log_manager::append_event(&state.paths.task_journal_dir(), task_id, "warn", "stop_signal", "收到停止请求，向 FFmpeg 发送中断信号");
            signal_int(Some(pid));
            signalled_at = Some(Instant::now());
        }
        if !send_stop {
            let free = fs2::available_space(task_dir).unwrap_or(0);
            let required_free = cfg.min_free_bytes.saturating_add(cfg.reserve_bytes);
            if free < required_free {
                let mut r = stop_reason.lock().unwrap_or_else(|e| e.into_inner());
                if r.is_none() {
                    *r = Some("disk_low".into());
                }
                drop(r);
                super::log_manager::append_event(&state.paths.task_journal_dir(), task_id, "warn", "disk_low", "磁盘剩余空间不足，停止录制");
                stop_requested.store(true, Ordering::SeqCst);
                continue;
            }
            if total_size == 0 && loop_count > 150 && last_growth.elapsed() > Duration::from_secs(45) {
                let mut r = stop_reason.lock().unwrap_or_else(|e| e.into_inner());
                *r = Some("startup_timeout".into());
                drop(r);
                super::log_manager::append_event(&state.paths.task_journal_dir(), task_id, "error", "startup_timeout", "FFmpeg 45 秒内未产生有效分段，停止任务");
                stop_requested.store(true, Ordering::SeqCst);
                continue;
            }
        }
        if let Ok(Some(st)) = child.try_wait() {
            exit_status = st;
            break;
        }
        if let Some(t) = signalled_at {
            if t.elapsed() >= Duration::from_secs(15) {
                #[cfg(unix)]
                unsafe { libc::kill(pid as i32, libc::SIGKILL); }
                let mut r = stop_reason.lock().unwrap_or_else(|e| e.into_inner());
                if r.as_deref() == Some("stopped") || r.is_none() {
                    *r = Some("forced_kill".into());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
    }

    let stderr_tail = crate::log_utils::tail_text(log_path, 20, 256 * 1024).0.join(" | ");
    for (seq, path) in list_segment_files(task_dir) {
        if known.insert(seq) {
            if let Ok(meta) = probe_segment(cfg, &state.paths, &path, seq).await {
                let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(task) = tasks.get_mut(task_id) {
                    if !task.view.segments.iter().any(|s| s.seq == seq) {
                        task.view.segments.push(meta);
                        task.view.segments.sort_by_key(|s| s.seq);
                    }
                }
            }
        }
    }
    let requested = stop_reason.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(reason) = requested {
        if reason == "ffmpeg_error" {
            let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(task) = tasks.get_mut(task_id) {
                task.view.last_error = if stderr_tail.is_empty() {
                    Some("FFmpeg 异常退出".into())
                } else {
                    Some(format!("FFmpeg 异常退出：{stderr_tail}"))
                };
            }
        }
        return Ok(reason);
    }
    let status = exit_status;
    if status.success() {
        Ok("natural".into())
    } else {
        {
            let mut r = stop_reason.lock().unwrap_or_else(|e| e.into_inner());
            *r = Some("ffmpeg_error".into());
        }
        let mut tasks = state.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = tasks.get_mut(task_id) {
            task.view.last_error = if stderr_tail.is_empty() {
                Some(format!("FFmpeg 异常退出（{}）", status.code().unwrap_or(-1)))
            } else {
                Some(format!("FFmpeg 异常退出：{stderr_tail}"))
            };
        }
        Ok("ffmpeg_error".into())
    }
}

pub fn build_agent_ffmpeg_args(req: &CreateTaskRequest, pattern: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "warning".into(),
        "-y".into(),
    ];
    let proto = req.protocol.to_ascii_lowercase();
    if proto == "hls" || proto == "flv" || req.stream_url.contains(".m3u8") {
        args.extend([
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
    let mut ua: Option<String> = None;
    let mut referer: Option<String> = None;
    let mut extra: Vec<String> = Vec::new();
    for (k, v) in &req.headers {
        let kl = k.to_ascii_lowercase();
        if kl == "user-agent" {
            ua = Some(v.clone());
        } else if kl == "referer" {
            referer = Some(v.clone());
        } else if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
            continue;
        } else {
            extra.push(format!("{k}: {v}"));
        }
    }
    if let Some(v) = ua {
        args.extend(["-user_agent".into(), v]);
    }
    if let Some(v) = referer {
        args.extend(["-referer".into(), v]);
    }
    if !extra.is_empty() {
        args.extend(["-headers".into(), format!("{}\r\n", extra.join("\r\n"))]);
    }
    args.extend(["-i".into(), req.stream_url.clone()]);
    args.extend([
        "-map".into(),
        "0:v?".into(),
        "-map".into(),
        "0:a?".into(),
        "-c".into(),
        "copy".into(),
        "-f".into(),
        "segment".into(),
        "-segment_time".into(),
        req.segment_secs.to_string(),
        "-segment_format".into(),
        "mpegts".into(),
        "-segment_start_number".into(),
        "1".into(),
        pattern.display().to_string(),
    ]);
    args
}

fn list_segment_files(dir: &Path) -> Vec<(u32, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else { return out };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("seg_").and_then(|s| s.strip_suffix(".ts")) else { continue };
        if rest.len() != 6 || !rest.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(seq) = rest.parse::<u32>() else { continue };
        let path = entry.path();
        if path.is_file() && fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
            out.push((seq, path));
        }
    }
    out.sort_by_key(|(s, _)| *s);
    out
}

async fn probe_segment(
    cfg: &AgentFileConfig,
    paths: &AgentPaths,
    path: &Path,
    seq: u32,
) -> Result<SegmentMeta, String> {
    let ffprobe = cfg
        .ffprobe_path
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.bin.join("ffprobe"));
    let mut last_err = String::new();
    for _ in 0..4 {
        let output = Command::new(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration:stream=codec_type,codec_name,profile,width,height,pix_fmt,sample_rate,channels",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .await;
        match output {
            Ok(out) if out.status.success() => {
                let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe JSON 无效：{e}"))?;
                let duration = v
                    .pointer("/format/duration")
                    .and_then(|x| x.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let mut fp = StreamFingerprint::default();
                if let Some(streams) = v.get("streams").and_then(|s| s.as_array()) {
                    for st in streams {
                        let ty = st.get("codec_type").and_then(|x| x.as_str()).unwrap_or("");
                        if ty == "video" && fp.video_codec.is_empty() {
                            fp.video_codec = strval(st, "codec_name");
                            fp.video_profile = strval(st, "profile");
                            fp.width = st.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                            fp.height = st.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                            fp.pix_fmt = strval(st, "pix_fmt");
                        } else if ty == "audio" && fp.audio_codec.is_empty() {
                            fp.audio_codec = strval(st, "codec_name");
                            fp.audio_profile = strval(st, "profile");
                            fp.sample_rate = st
                                .get("sample_rate")
                                .map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))
                                .unwrap_or_default();
                            fp.channels = st.get("channels").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                        }
                    }
                }
                if duration <= 0.0 {
                    last_err = "分段时长为 0".into();
                } else if !fp.is_usable() {
                    last_err = "分段不包含可识别的音视频流".into();
                } else {
                    // Hash only a stable, closed file. Capture size/mtime before and
                    // after hashing: if the writer changed the file meanwhile, discard
                    // this observation and retry later instead of recording a torn
                    // mid-write size together with a hash of other bytes.
                    let before = fs::metadata(path).ok();
                    let sha256 = sha256_file(path).await?;
                    let after = fs::metadata(path).ok();
                    let stable = match (before.as_ref(), after.as_ref()) {
                        (Some(b), Some(a)) => b.len() > 0 && b.len() == a.len() && b.modified().ok() == a.modified().ok(),
                        _ => false,
                    };
                    if !stable {
                        last_err = "分段仍在写入（文件大小或修改时间发生变化）".into();
                    } else {
                        let size_bytes = after.map(|m| m.len()).unwrap_or(0);
                        return Ok(SegmentMeta {
                            seq,
                            size_bytes,
                            sha256,
                            duration_sec: duration,
                            fingerprint: fp,
                            created_at: Utc::now().timestamp(),
                            acked: false,
                            destroyed: false,
                            destroy_reason: None,
                            quarantine: None,
                        });
                    }
                }
            }
            Ok(out) => {
                last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            }
            Err(e) => last_err = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Err(format!("分段探测失败：{last_err}"))
}

fn strval(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

async fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = tokio::fs::File::open(path).await.map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 256];
    loop {
        let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
#[cfg(all(test, unix))]
mod takeover_tests {
    use super::*;
    use crate::remote::protocol::AgentHysteriaConfig as ProtoHysteria;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const PROBE_JSON: &str = r#"{"format":{"duration":"2.0"},"streams":[{"codec_type":"video","codec_name":"h264","profile":"High","width":1920,"height":1080,"pix_fmt":"yuv420p"},{"codec_type":"audio","codec_name":"aac","profile":"LC","sample_rate":"44100","channels":2}]}"#;

    fn test_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("lr-agent-{tag}-{}", Utc::now().timestamp_nanos_opt().unwrap_or_default()))
    }

    fn write_config_and_tools(paths: &AgentPaths) -> AgentFileConfig {
        for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] {
            fs::create_dir_all(d).unwrap();
        }
        let ffmpeg = paths.bin.join("ffmpeg");
        let ffprobe = paths.bin.join("ffprobe");
        symlink("/bin/sh", &ffmpeg).unwrap();
        fs::write(&ffprobe, format!("#!/bin/sh\ncat <<'JSON'\n{}\nJSON\n", PROBE_JSON)).unwrap();
        fs::set_permissions(&ffprobe, fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = AgentFileConfig {
            root_dir: paths.root.display().to_string(), bind_addr: "127.0.0.1:0".into(), agent_token: "t".into(),
            hysteria: ProtoHysteria { listen_port: 24443, hop_start: 30000, hop_end: 30100, hop_interval_secs: 30, brutal_mbps: 50, salamander_password: "s".into(), hysteria_auth: "h".into() },
            min_free_bytes: 0, reserve_bytes: 0, max_recordings: 4, config_revision: 1, unacked_ttl_days: 1,
            ffmpeg_path: Some(ffmpeg.display().to_string()), ffprobe_path: Some(ffprobe.display().to_string()),
            skip_firewall: true, hysteria_service: String::new(), agent_service: String::new(),
        };
        fs::write(paths.agent_config_file(), serde_json::to_vec(&cfg).unwrap()).unwrap();
        cfg
    }

    fn recording_task(id: &str, pid: Option<u32>, ticks: Option<u64>) -> AgentTaskView {
        let now = Utc::now().timestamp();
        AgentTaskView {
            id: id.into(), status: "recording".into(), stop_reason: None, last_error: None,
            segment_secs: 2, started_at: now - 10, ended_at: None, updated_at: now, segments: vec![],
            expired_at: None, expiry_reason: None, expired_segments: 0, expired_bytes: 0,
            ffmpeg_pid: pid, ffmpeg_start_ticks: ticks,
            room_id: String::new(), platform: String::new(), room_key: String::new(), anchor_name: String::new(), display_name: String::new(),
        }
    }

    async fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if check() { return true; }
            if Instant::now() >= deadline { return false; }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    fn spawn_fake(path: &Path, script: &str, pattern: &str) -> tokio::process::Child {
        Command::new(path)
            .args(["-c", script, "fake-ffmpeg", pattern])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().unwrap()
    }

    #[tokio::test]
    async fn adopted_recording_keeps_running_and_registers_only_closed_segments() {
        let root = test_root("adopt");
        let paths = AgentPaths::from_root(&root);
        let _cfg = write_config_and_tools(&paths);
        let id = "adopt-task";
        let task_dir = paths.recordings.join(id);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("seg_000001.ts"), b"CLOSED-ONE").unwrap();
        fs::write(task_dir.join("seg_000002.ts"), b"CCCC").unwrap();
        let pattern = task_dir.join("seg_%06d.ts");
        let script = r#"DIR=$(dirname "$1"); sleep 0.8; printf 'MORE' >> "$DIR/seg_000002.ts"; sleep 0.8; printf 'DD' > "$DIR/seg_000003.ts"; trap 'exit 0' INT; while :; do sleep 0.1; done"#;
        let mut child = spawn_fake(&paths.bin.join("ffmpeg"), script, &pattern.display().to_string());
        let pid = child.id().unwrap();
        let ticks = wait_until(Duration::from_secs(2), || proc_start_ticks(pid).is_some()).await;
        assert!(ticks, "fake ffmpeg process must expose /proc start ticks");
        let ticks = proc_start_ticks(pid).unwrap();
        fs::write(paths.tasks_file(), serde_json::to_vec(&PersistedTasks { tasks: vec![recording_task(id, Some(pid), Some(ticks))] }).unwrap()).unwrap();

        let state = AgentState::init(paths.clone()).await.unwrap();
        let view = state.get_task(id).unwrap();
        assert_eq!(view.status, "recording", "adopted task must keep recording");
        assert!(view.stop_reason.is_none(), "adopted task must not carry agent_restart stop reason");
        assert_eq!(view.segments.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![1], "closed #1 may be recovered, active #2 must be skipped");
        {
            let tasks = state.tasks.lock().unwrap();
            let task = tasks.get(id).unwrap();
            assert!(!task.stop_requested.load(Ordering::SeqCst), "adoption must not pre-arm stop_requested");
            assert!(task.stop_reason.lock().unwrap().is_none());
        }
        assert!(wait_until(Duration::from_secs(6), || {
            state.get_task(id).ok().and_then(|v| v.segments.into_iter().find(|s| s.seq == 2)).map(|s| s.size_bytes == 8).unwrap_or(false)
        }).await, "closed #2 must be registered once with its final size after #3 appears");
        let view = state.get_task(id).unwrap();
        assert_eq!(view.status, "recording");
        assert!(view.segments.iter().all(|s| s.seq != 3), "active #3 must not be registered while FFmpeg is still writing");

        // A real stop request must still be honored after adoption.
        {
            let tasks = state.tasks.lock().unwrap();
            let task = tasks.get(id).unwrap();
            task.stop_requested.store(true, Ordering::SeqCst);
            *task.stop_reason.lock().unwrap() = Some("user_stop".into());
        }
        assert!(wait_until(Duration::from_secs(5), || {
            state.get_task(id).ok().map(|v| v.status == "ended" && v.stop_reason.as_deref() == Some("user_stop") && v.segments.iter().any(|s| s.seq == 3 && s.size_bytes == 2)).unwrap_or(false)
        }).await, "user stop must terminate adopted task and finalize the last segment with its final bytes");
        let _ = child.kill().await;
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn fallback_adoption_skips_task_log_keeper_and_finds_real_ffmpeg() {
        let root = test_root("fallback");
        let paths = AgentPaths::from_root(&root);
        let _cfg = write_config_and_tools(&paths);
        let id = "fallback-task";
        let task_dir = paths.recordings.join(id);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("seg_000001.ts"), b"ACTIVE").unwrap();
        let pattern = task_dir.join("seg_%06d.ts");
        let helper_path = paths.bin.join("liverecsync-agent");
        symlink("/bin/sh", &helper_path).unwrap();
        let helper_script = r#"trap 'exit 0' INT; while :; do sleep 0.1; done"#;
        let mut helper = Command::new(&helper_path)
            .args(["-c", helper_script, "helper", "__task-log", "/tmp/ignored.log", "--", &paths.bin.join("ffmpeg").display().to_string(), &pattern.display().to_string()])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let real_script = r#"trap 'exit 0' INT; while :; do sleep 0.1; done"#;
        let mut real = spawn_fake(&paths.bin.join("ffmpeg"), real_script, &pattern.display().to_string());
        let real_pid = real.id().unwrap();
        assert!(wait_until(Duration::from_secs(2), || proc_start_ticks(real_pid).is_some()).await);
        fs::write(paths.tasks_file(), serde_json::to_vec(&PersistedTasks { tasks: vec![recording_task(id, None, None)] }).unwrap()).unwrap();

        let state = AgentState::init(paths.clone()).await.unwrap();
        let view = state.get_task(id).unwrap();
        assert_eq!(view.status, "recording", "fallback must adopt the real FFmpeg");
        assert_eq!(view.ffmpeg_pid, Some(real_pid), "must not adopt the __task-log keeper process");
        {
            let tasks = state.tasks.lock().unwrap();
            let task = tasks.get(id).unwrap();
            assert!(!task.stop_requested.load(Ordering::SeqCst));
        }
        let _ = helper.kill().await;
        let _ = real.kill().await;
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ffmpeg_process_matcher_requires_real_ffmpeg_argv0() {
        let dir = Path::new("/opt/liverecsync/recordings/task-1");
        let pattern = "/opt/liverecsync/recordings/task-1/seg_%06d.ts";
        assert!(is_task_ffmpeg_args(&["/opt/liverecsync/bin/ffmpeg".into(), "-i".into(), "url".into(), pattern.into()], dir));
        assert!(!is_task_ffmpeg_args(&["/opt/liverecsync/bin/liverecsync-agent".into(), "__task-log".into(), "/tmp/task.log".into(), "--".into(), "/opt/liverecsync/bin/ffmpeg".into(), pattern.into()], dir));
        assert!(!is_task_ffmpeg_args(&["/opt/liverecsync/bin/ffmpeg".into(), "-i".into(), "url".into(), "/tmp/other/seg_%06d.ts".into()], dir));
    }
}

#[cfg(test)]
mod expiry_tests {
    use super::*;
    use crate::remote::protocol::{AgentHysteriaConfig as ProtoHysteria, SegmentMeta};

    fn terminal_task(id: &str, ended_at: i64, size: u64) -> AgentTaskView {
        AgentTaskView {
            id: id.into(), status: "ended".into(), stop_reason: Some("natural".into()), last_error: None,
            segment_secs: 2, started_at: ended_at - 10, ended_at: Some(ended_at), updated_at: ended_at,
            segments: vec![SegmentMeta {
                seq: 1, size_bytes: size, sha256: "a".repeat(64), duration_sec: 2.0,
                fingerprint: StreamFingerprint::default(), created_at: ended_at - 10,
                acked: false, destroyed: false, destroy_reason: None,
                quarantine: None,
            }],
            expired_at: None, expiry_reason: None, expired_segments: 0, expired_bytes: 0,
            ffmpeg_pid: None, ffmpeg_start_ticks: None,
            room_id: String::new(), platform: String::new(), room_key: String::new(), anchor_name: String::new(), display_name: String::new(),
        }
    }

    #[tokio::test]
    async fn auto_expiry_and_user_destroy_are_audited() {
        let root = std::env::temp_dir().join(format!("lr-agent-expiry-{}", Utc::now().timestamp_nanos_opt().unwrap_or_default()));
        let paths = AgentPaths::from_root(&root);
        for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] {
            fs::create_dir_all(d).unwrap();
        }
        let cfg = AgentFileConfig {
            root_dir: root.display().to_string(), bind_addr: "127.0.0.1:0".into(), agent_token: "t".into(),
            hysteria: ProtoHysteria { listen_port: 24443, hop_start: 30000, hop_end: 30100, hop_interval_secs: 30, brutal_mbps: 50, salamander_password: "s".into(), hysteria_auth: "h".into() },
            min_free_bytes: 0, reserve_bytes: 0, max_recordings: 2, config_revision: 1, unacked_ttl_days: 1,
            ffmpeg_path: None, ffprobe_path: None, skip_firewall: true, hysteria_service: String::new(), agent_service: String::new(),
        };
        fs::write(paths.agent_config_file(), serde_json::to_vec(&cfg).unwrap()).unwrap();
        let now = Utc::now().timestamp();
        let auto = terminal_task("auto-task", now - 2 * 86400, 123);
        let user = terminal_task("user-task", now, 456);
        for id in ["auto-task", "user-task"] {
            let dir = paths.recordings.join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("seg_000001.ts"), b"dummy").unwrap();
        }
        fs::write(paths.tasks_file(), serde_json::to_vec(&PersistedTasks { tasks: vec![auto, user] }).unwrap()).unwrap();
        let state = AgentState::init(paths.clone()).await.unwrap();
        state.expiry_scan().await;
        let auto_view = state.get_task("auto-task").unwrap();
        assert_eq!(auto_view.expiry_reason.as_deref(), Some("auto_expired"));
        assert_eq!(auto_view.expired_segments, 1);
        assert!(auto_view.segments[0].destroyed);
        assert!(!paths.recordings.join("auto-task").join("seg_000001.ts").exists());
        let stale = state.stale_files_view();
        assert!(stale.tasks.iter().any(|t| t.task_id == "auto-task" && t.expired));
        let resp = state.destroy_task("user-task", "user_destroyed").await.unwrap();
        assert!(resp.ok);
        let user_view = state.get_task("user-task").unwrap();
        assert_eq!(user_view.expiry_reason.as_deref(), Some("user_destroyed"));
        let audit = fs::read_to_string(paths.logs.join("audit.log")).unwrap_or_default();
        assert!(audit.contains("AUTO_EXPIRED"));
        assert!(audit.contains("USER_DESTROYED"));
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn interrupted_component_update_is_recovered_as_failed() {
        let root = std::env::temp_dir().join(format!("lr-agent-update-recovery-{}", Utc::now().timestamp_nanos_opt().unwrap_or_default()));
        let paths = AgentPaths::from_root(&root);
        for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] {
            fs::create_dir_all(d).unwrap();
        }
        let cfg = AgentFileConfig {
            root_dir: root.display().to_string(), bind_addr: "127.0.0.1:0".into(), agent_token: "t".into(),
            hysteria: ProtoHysteria { listen_port: 24443, hop_start: 30000, hop_end: 30100, hop_interval_secs: 30, brutal_mbps: 50, salamander_password: "s".into(), hysteria_auth: "h".into() },
            min_free_bytes: 0, reserve_bytes: 0, max_recordings: 2, config_revision: 1, unacked_ttl_days: 1,
            ffmpeg_path: None, ffprobe_path: None, skip_firewall: true, hysteria_service: String::new(), agent_service: String::new(),
        };
        fs::write(paths.agent_config_file(), serde_json::to_vec(&cfg).unwrap()).unwrap();
        let status = AgentComponentUpdateStatus {
            state: "downloading".into(), progress: 42, message: Some("interrupted".into()),
            current_component: Some("ffmpeg".into()), remaining_components: vec!["ffmpeg".into()],
            ..Default::default()
        };
        fs::write(paths.components_update_file(), serde_json::to_vec(&status).unwrap()).unwrap();
        let state = AgentState::init(paths.clone()).await.unwrap();
        let recovered = state.component_update_status();
        assert_eq!(recovered.state, "failed");
        assert_eq!(recovered.current_component.as_deref(), Some("ffmpeg"));
        assert!(recovered.error.as_deref().unwrap_or("").contains("重启中断"));
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn quarantine_report_is_idempotent_protected_and_expires_only_its_segment() {
        let root = std::env::temp_dir().join(format!("lr-agent-quarantine-{}", Utc::now().timestamp_nanos_opt().unwrap_or_default()));
        let paths = AgentPaths::from_root(&root);
        for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] { fs::create_dir_all(d).unwrap(); }
        let cfg = AgentFileConfig {
            root_dir: root.display().to_string(), bind_addr: "127.0.0.1:0".into(), agent_token: "t".into(),
            hysteria: ProtoHysteria { listen_port: 24443, hop_start: 30000, hop_end: 30100, hop_interval_secs: 30, brutal_mbps: 50, salamander_password: "s".into(), hysteria_auth: "h".into() },
            min_free_bytes: 0, reserve_bytes: 0, max_recordings: 2, config_revision: 1, unacked_ttl_days: 1,
            ffmpeg_path: None, ffprobe_path: None, skip_firewall: true, hysteria_service: String::new(), agent_service: String::new(),
        };
        fs::write(paths.agent_config_file(), serde_json::to_vec(&cfg).unwrap()).unwrap();
        let state = AgentState::init(paths.clone()).await.unwrap();
        let now = Utc::now().timestamp();
        let mut view = terminal_task("quarantine-task", now - 2 * 86400, 1234);
        view.segments[0].acked = false;
        let dir = paths.recordings.join(&view.id); fs::create_dir_all(&dir).unwrap(); fs::write(dir.join("seg_000001.ts"), b"important-source").unwrap();
        state.tasks.lock().unwrap().insert(view.id.clone(), LiveTask { view, stop_requested: Arc::new(AtomicBool::new(false)), stop_reason: Arc::new(StdMutex::new(None)) });
        state.persist_tasks().await.unwrap();
        let first = state.report_segment_quarantine(&"quarantine-task".to_string(), 1, "integrity_failed", "3 failures token=secret", 5, 3, 0).await.unwrap();
        assert_eq!(first.deadline, first.reported_at + 7 * 86400);
        assert!(!first.message.contains("secret"));
        // Repeated report is idempotent and cannot extend the retention deadline.
        let second = state.report_segment_quarantine("quarantine-task", 1, "integrity_failed", "again", 6, 4, 0).await.unwrap();
        assert_eq!(first.deadline, second.deadline);
        assert_eq!(second.auto_attempts, 5);
        // The task is old enough for generic TTL, but pending review protects its source.
        state.expiry_scan().await;
        assert!(dir.join("seg_000001.ts").exists(), "quarantine source must survive generic TTL");
        {
            let mut tasks = state.tasks.lock().unwrap();
            let seg = &mut tasks.get_mut("quarantine-task").unwrap().view.segments[0];
            assert!(!seg.destroyed && !seg.acked);
            seg.quarantine.as_mut().unwrap().deadline = now - 1;
        }
        state.expiry_scan().await;
        {
            let tasks = state.tasks.lock().unwrap();
            let seg = &tasks.get("quarantine-task").unwrap().view.segments[0];
            assert!(seg.destroyed && !seg.acked, "expired quarantine is distinct from delivery ACK");
            assert_eq!(seg.destroy_reason.as_deref(), Some("quarantine_review_expired"));
            assert_eq!(seg.quarantine.as_ref().unwrap().resolution.as_deref(), Some("quarantine_review_expired"));
        }
        assert!(!dir.join("seg_000001.ts").exists());
        let journal = paths.task_journal_dir().join("quarantine-task.jsonl");
        assert!(journal.exists(), "both App report and expiry release must remain in independent structured journal");
        let _ = fs::remove_dir_all(&root);
    }
}

pub fn redact(s: &str) -> String {
    let mut out = s.to_string();
    for scheme in ["http://", "https://"] {
        let mut from = 0;
        while let Some(pos) = out[from..].find(scheme) {
            let start = from + pos;
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .map(|i| start + i)
                .unwrap_or(out.len());
            let raw = &out[start..end];
            let clean = raw.split('?').next().unwrap_or(raw).to_string();
            out.replace_range(start..end, &format!("{clean}?<redacted>"));
            from = start + clean.len() + 12;
            if from >= out.len() {
                break;
            }
        }
    }
    out.chars().take(1200).collect()
}

fn validate_task_id(id: &str) -> Result<(), AgentError> {
    validate_task_id_str(id).map_err(|e| e)
}

fn validate_task_id_str(id: &str) -> Result<(), AgentError> {
    if id.is_empty()
        || id.len() > 80
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(AgentError::new(400, "bad_request", "任务 ID 非法"));
    }
    Ok(())
}

fn scrub_view(v: &AgentTaskView) -> AgentTaskView {
    v.clone()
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

async fn binary_version(path: &Path) -> String {
    let is_hysteria = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.contains("hysteria"))
        .unwrap_or(false);
    let out = Command::new(path)
        .arg(if is_hysteria { "version" } else { "-version" })
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            for line in text.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("Version:") {
                    if let Some(v) = rest.split_whitespace().next() {
                        return normalize_version(v, 3);
                    }
                }
                if line.starts_with("ffmpeg version ") || line.starts_with("ffprobe version ") {
                    if let Some(v) = line.split_whitespace().nth(2) {
                        return normalize_ffmpeg_version(v);
                    }
                }
            }
            for token in text.split_whitespace() {
                let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
                if token.chars().any(|c| c.is_ascii_digit()) && token.contains('.') {
                    return normalize_version(token, if is_hysteria { 3 } else { 2 });
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

async fn restart_service(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Ok(());
    }
    let output = Command::new("systemctl")
        .args(["restart", name])
        .output()
        .await
        .map_err(|e| format!("调用 systemctl 失败：{e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_segment_args_with_headers_and_reset() {
        let req = CreateTaskRequest {
            task_id: "t1".into(),
            stream_url: "https://example.com/live.m3u8?token=x".into(),
            protocol: "hls".into(),
            headers: vec![("Referer".into(), "https://example.com/".into())],
            segment_secs: 300,
            min_free_bytes: 0,
            reserve_bytes: 0,
            room_id: String::new(), platform: String::new(), room_key: String::new(), anchor_name: String::new(), display_name: String::new(),
        };
        let a = build_agent_ffmpeg_args(&req, Path::new("/tmp/seg_%06d.ts"));
        assert!(a.windows(2).any(|w| w == ["-segment_time", "300"]));
        assert!(a.windows(2).any(|w| w == ["-segment_format", "mpegts"]));
        assert!(a.windows(2).any(|w| w == ["-referer", "https://example.com/"]));
    }

    #[test]
    fn redacts_url_queries() {
        let s = redact("failed https://cdn.example/a.m3u8?token=secret next");
        assert!(!s.contains("secret"));
    }
}
