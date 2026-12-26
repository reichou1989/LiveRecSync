//! Independent App notification service.
//!
//! Components publish semantic events through `publish`; this module owns
//! priority policy, deduplication, lifecycle, persistence and rendering data.
//! Low-priority notifications are ephemeral (memory only). High and medium
//! notifications survive restarts and are resolved explicitly or by the
//! central App state reconciler.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::AppState;
use crate::models::HealthView;
use crate::remote::models::{HostRuntimeState, RemoteHostUi, SessionStatus};

pub const NOTIFICATION_SCHEMA: u32 = 1;
pub const HISTORY_RETENTION_DAYS: i64 = 30;
pub const HISTORY_MAX_RECORDS: usize = 500;
const LOW_RETENTION_SECS: i64 = 30;
const LOW_MAX_ITEMS: usize = 100;

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct NotificationAction {
    pub label: String,
    pub route: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub room_id: Option<u64>,
    #[serde(default)]
    pub task_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct NotificationRecord {
    pub id: String,
    pub key: String,
    /// Machine source id, e.g. recorder / remote / rooms / test-lab.
    pub source: String,
    /// User-facing component name.
    pub component: String,
    pub kind: String,
    /// high | medium
    pub priority: String,
    pub title: String,
    pub message: String,
    #[serde(default)]
    pub action: Option<NotificationAction>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_event_at: i64,
    #[serde(default)]
    pub read_at: Option<i64>,
    #[serde(default)]
    pub acknowledged_at: Option<i64>,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default = "default_one")]
    pub occurrence_count: u32,
    #[serde(default)]
    pub acknowledgeable: bool,
    #[serde(default)]
    pub test: bool,
}

fn default_one() -> u32 { 1 }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EphemeralNotification {
    pub seq: u64,
    pub id: String,
    pub source: String,
    pub component: String,
    pub kind: String,
    pub priority: String,
    pub title: String,
    pub message: String,
    pub created_at: i64,
    #[serde(default)]
    pub test: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct PublishInput {
    #[serde(default)]
    pub source: Option<String>,
    pub kind: String,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub action: Option<NotificationAction>,
    #[serde(default)]
    pub acknowledgeable: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublishOutcome {
    pub ok: bool,
    pub persistent: bool,
    /// High/medium record, or a low-priority ephemeral item projected into the
    /// same shape for callers/tests.
    pub notification: Value,
}

#[derive(Clone, Debug, Serialize)]
pub struct NotificationSummary {
    pub high: usize,
    pub medium: usize,
    pub active: usize,
    pub unread: usize,
    pub highest: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct NotificationSnapshot {
    pub ok: bool,
    pub now: i64,
    pub active: Vec<NotificationRecord>,
    pub history: Vec<NotificationRecord>,
    pub summary: NotificationSummary,
    pub lows: Vec<EphemeralNotification>,
    pub low_seq: u64,
    /// Identifies one App process lifetime for the in-memory low-priority queue.
    /// A restart resets `low_seq`, so clients must reset their low cursor when this changes.
    pub low_epoch: String,
    pub history_retention_days: i64,
    pub history_max_records: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CatalogEvent {
    pub kind: String,
    pub priority: String,
    pub source: String,
    pub component: String,
    pub title: String,
    pub message: String,
    pub action_label: Option<String>,
    pub route: Option<String>,
    pub acknowledgeable: bool,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CatalogGroup {
    pub source: String,
    pub component: String,
    pub events: Vec<CatalogEvent>,
}

#[derive(Clone, Copy)]
struct EventPolicy {
    kind: &'static str,
    source: &'static str,
    component: &'static str,
    priority: &'static str,
    title: &'static str,
    message: &'static str,
    action_label: Option<&'static str>,
    route: Option<&'static str>,
    acknowledgeable: bool,
    one_shot: bool,
    managed_state: bool,
    note: &'static str,
}

macro_rules! policy {
    ($kind:expr,$source:expr,$component:expr,$priority:expr,$title:expr,$message:expr,$label:expr,$route:expr,$ack:expr,$one:expr,$state:expr,$note:expr) => {
        EventPolicy { kind: $kind, source: $source, component: $component, priority: $priority, title: $title, message: $message,
            action_label: $label, route: $route, acknowledgeable: $ack, one_shot: $one, managed_state: $state, note: $note }
    };
}

const POLICIES: &[EventPolicy] = &[
    policy!("test.high", "test-lab", "通知测试", "high", "高优先级测试通知",
        "这是一条高优先级测试通知：固定在 App 顶部横幅，问题未解决或测试页清除前持续保留。",
        Some("打开通知中心"), Some("notifications"), false, false, false, "顶部置顶横幅；可暂时收起，仍计入铃铛；测试页可清除。"),
    policy!("test.medium", "test-lab", "通知测试", "medium", "中优先级测试通知",
        "这是一条中优先级测试通知：先在右上角显示约 3 秒并可点“知道了”，同时进入顶部铃铛和通知抽屉；刷新或重启后仍保留，确认后移入历史。",
        Some("打开通知中心"), Some("notifications"), true, false, false, "持久保存；可点“知道了”归档，测试页也可清除。"),
    policy!("test.low", "test-lab", "通知测试", "low", "低优先级测试通知",
        "这是一条低优先级测试通知：在 App 右上角显示约 3 秒后自动消失，不进入铃铛、不保存历史。",
        None, None, false, false, false, "仅右上角轻提示，3 秒左右自动消失，无记录。"),
    policy!("recorder.engine_unavailable", "recorder", "录制引擎", "high", "录制值守异常未就绪",
        "录制值守未正常运行，自动检测与新录制暂不可用。请打开概览检查引擎状态；用户主动停止值守不会触发本条。",
        Some("查看概览"), Some("home"), false, false, true, "仅引擎异常未运行且不是用户主动暂停时发布；恢复后自动结束。"),
    policy!("recorder.ffmpeg_missing", "recorder", "录制引擎", "high", "FFmpeg 不可用",
        "未找到可用的 FFmpeg，新录制无法启动。请检查应用运行环境。",
        Some("查看概览"), Some("home"), false, false, true, "FFmpeg 恢复可用后自动结束。"),
    policy!("storage.disk_low", "storage", "录制存储", "high", "录像磁盘空间不足",
        "录像磁盘剩余空间低于保护阈值，录制已停止。请释放磁盘空间，恢复后系统会继续值守。",
        Some("查看录像"), Some("files"), false, false, true, "磁盘空间恢复后自动结束。"),
    policy!("recording.lost", "recorder", "录制引擎", "high", "录制异常中断且无法自动恢复",
        "有直播间在录制中发生致命错误，自动重连未能恢复。请到直播间查看错误详情并处理。",
        Some("查看直播间"), Some("rooms"), false, false, true, "直播间进入 fatal 录制错误时发布；状态恢复后自动结束。"),
    policy!("remote.quarantine_pending", "remote", "远程主机", "medium", "隔离文件待确认",
        "远程主机有隔离分段等待确认，请在保留期内选择拉回并留存 .ts 或销毁远端文件。",
        Some("查看待确认文件"), Some("remote_quarantine"), false, false, true, "按主机聚合待确认隔离分段；处理完或到期后自动结束。"),
    policy!("remote.host_offline", "remote", "远程主机", "medium", "远程主机离线",
        "远程主机无法连接。请打开健康与自检查看连接链路与 Agent 状态；已切本机兜底时录制仍在继续。",
        Some("健康与自检"), Some("remote_selfcheck"), false, false, true, "主机离线时按主机发布；重新上线后自动结束。"),
    policy!("remote.agent_update_available", "remote", "远程主机", "medium", "远程主机 Agent 有新版本可更新",
        "远程主机的 Agent 有新版本可用。请查看当前与最新版本，在合适时段打开组件更新；同一主机持续可更新期间只保留一条，更新完成后自动结束。",
        Some("查看并更新组件"), Some("remote_upgrade"), false, false, true, "按主机检测 Agent 版本落后；更新完成后自动移除。"),
    policy!("remote.components_update_available", "remote", "远程主机", "medium", "远程主机组件有新版本可更新",
        "远程主机的 Hysteria 2、FFmpeg / ffprobe 等组件有新版本可用。请在主机空闲时查看并更新组件；同一主机持续可更新期间只保留一条，更新完成后自动结束。",
        Some("查看并更新组件"), Some("remote_upgrade"), false, false, true, "按主机聚合非 Agent 组件可更新项；更新完成后自动移除。"),
    policy!("remote.old_files", "remote", "远程主机", "medium", "旧文件超过 24 小时未拉回",
        "有旧任务尚未拉回，请尽快查看并处理；到期后 Agent 会自动销毁这些源分段。",
        Some("查看旧文件"), Some("remote_oldfiles"), false, false, true, "按主机聚合超 24 小时未拉回分段；处理完自动结束。"),
    policy!("remote.task_incomplete", "remote", "远程主机", "medium", "远程录制不完整",
        "一场远程录制已结束，但存在缺失分段，生成的录像已标记为不完整。请查看任务或录像详情。",
        Some("查看远程主机"), Some("remote"), true, true, false, "远程会话结束且不完整时生成一次；确认后归档，同一会话不重复。"),
    policy!("remote.component_update_failed", "remote", "远程主机", "medium", "远程组件更新失败",
        "远程主机组件更新未成功。请查看失败原因，在主机空闲时重试。",
        Some("查看远程主机"), Some("remote_upgrade"), true, true, false, "组件更新失败时生成；确认后可归档，同一轮失败不重复。"),
    policy!("rooms.auth_failed", "rooms", "直播间", "medium", "直播间需要重新登录",
        "直播间认证失败，Cookie 或登录凭据可能已失效。请更新凭据，否则开播时无法自动录制。",
        Some("查看直播间"), Some("rooms"), false, false, true, "按平台聚合持续认证失败的直播间；恢复后自动结束。"),
    policy!("rooms.detection_error", "rooms", "直播间", "medium", "直播间检测或解析异常",
        "一个或多个启用中的直播间处于异常状态，暂时无法正常获取开播或直播流信息。请打开直播间查看错误详情；恢复后提醒自动结束。",
        Some("查看直播间"), Some("rooms"), false, false, true, "按平台聚合非认证、非致命录制类的直播间异常；恢复后自动结束。"),
    policy!("ui.action_success", "ui", "通用操作", "low", "操作完成",
        "设置已保存并生效。", None, None, false, false, false, "低优先级：保存、复制、删除等成功反馈，仅右上角短暂提示。"),
    policy!("recorder.engine_action", "recorder", "录制引擎", "low", "录制引擎操作完成",
        "录制引擎已按请求启动、停止或重启。", None, None, false, false, false, "用户主动操作引擎后的成功反馈；主动停止不是故障。"),
    policy!("rooms.updated", "rooms", "直播间", "low", "直播间配置已更新",
        "直播间的画质、备注或启用状态已更新。", None, None, false, false, false, "直播间配置操作成功的轻提示。"),
    policy!("remote.host_recovered", "remote", "远程主机", "low", "远程主机已恢复",
        "远程主机重新上线并恢复正常连接，本机兜底已结束。", None, None, false, false, false, "恢复类中性信息；原中优先级通知同时自动进入历史。"),
    policy!("logs.saved", "logs", "日志与保存", "low", "日志已保存",
        "日志包已脱敏并保存到录像目录的 Logs 文件夹。", None, None, false, false, false, "日志保存或清理成功反馈，不进入通知中心。"),
    policy!("components.updated", "remote", "远程主机", "low", "组件更新完成",
        "远程主机组件已更新完成。", None, None, false, false, false, "更新成功的瞬时反馈；更新失败属于中优先级。"),
];

fn policy(kind: &str) -> Option<&'static EventPolicy> {
    POLICIES.iter().find(|p| p.kind == kind)
}

fn allowed_route(route: &str) -> bool {
    matches!(route,
        "home" | "rooms" | "remote" | "files" | "settings" | "settings_logs" | "logs" | "notifications"
        | "remote_quarantine" | "remote_selfcheck" | "remote_oldfiles" | "remote_upgrade")
}

fn now_ts() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn short_text(raw: &str, max: usize) -> String {
    let cleaned = crate::logging::redact(raw).replace('\r', " ").replace('\n', " ").replace('\t', " ");
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max { cleaned } else { format!("{}…", cleaned.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

fn safe_id(raw: &str, fallback: &str) -> String {
    let s: String = raw.trim().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' }).take(64).collect();
    if s.is_empty() { fallback.to_string() } else { s }
}

fn safe_key(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 180 || !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')) {
        return Err("通知事由编号无效".into());
    }
    Ok(s.to_string())
}

#[derive(Clone, Debug)]
struct Draft {
    key: String,
    source: String,
    component: String,
    kind: String,
    priority: String,
    title: String,
    message: String,
    action: Option<NotificationAction>,
    acknowledgeable: bool,
    test: bool,
}

fn normalize(input: PublishInput) -> Result<Draft, String> {
    let kind = input.kind.trim().to_string();
    if kind.is_empty() || kind.len() > 96 || !kind.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return Err("通知事件类型无效".into());
    }
    let known = policy(&kind);
    let inferred_source = input.source.clone().unwrap_or_default();
    let source = known.map(|p| p.source.to_string()).unwrap_or_else(|| safe_id(&inferred_source, "external"));
    let component = known.map(|p| p.component.to_string()).unwrap_or_else(|| safe_id(&inferred_source, "外部组件").chars().take(64).collect());
    // Test-lab may publish any registered component event for manual style
    // checks; keep its real component/source but mark the record so the test
    // page can clear all synthetic records without touching real alerts.
    let is_test = inferred_source == "test-lab" || source == "test-lab" || kind.starts_with("test.");
    let (priority, default_ack, default_title, default_message, default_label, default_route) = if let Some(p) = known {
        (p.priority.to_string(), p.acknowledgeable, p.title, p.message, p.action_label, p.route)
    } else {
        let hint = input.priority.as_deref().unwrap_or("medium").trim().to_ascii_lowercase();
        let pri = if hint == "low" { "low" } else { "medium" };
        (pri.to_string(), pri == "medium", "", "", None, None)
    };
    let title = short_text(input.title.as_deref().unwrap_or(default_title), 120);
    let message = short_text(input.message.as_deref().unwrap_or(default_message), 600);
    if title.is_empty() || message.is_empty() { return Err("通知标题和内容不能为空".into()); }
    let key_raw = input.key.filter(|k| !k.trim().is_empty()).unwrap_or_else(|| format!("{}:{}:{}", source, kind, title));
    let key = safe_key(&key_raw)?;
    let mut action = input.action.or_else(|| {
        if priority == "low" { return None; }
        match (default_label, default_route) {
            (Some(label), Some(route)) => Some(NotificationAction { label: label.into(), route: route.into(), host_id: None, room_id: None, task_id: None }),
            _ => None,
        }
    });
    if priority == "low" { action = None; }
    if let Some(a) = action.as_mut() {
        a.route = a.route.trim().to_string();
        if !allowed_route(&a.route) { return Err("通知跳转目标不在允许范围".into()); }
        if a.label.trim().is_empty() {
            if let Some(label) = default_label { a.label = label.into(); } else { a.label = "查看".into(); }
        }
        a.label = short_text(&a.label, 40);
        if let Some(id) = a.host_id.take() { a.host_id = Some(safe_id(&id, "")); }
        if let Some(id) = a.task_id.take() { a.task_id = Some(safe_id(&id, "")); }
    } else if priority != "low" {
        action = None;
    }
    // 所有中优先级通知均可由用户点击“知道了”从待处理移入历史；
    // 条件仍存在时由 ack_suppressed 抑制重复提醒，条件恢复后释放。
    let _ = (default_ack, input.acknowledgeable);
    let acknowledgeable = priority == "medium";
    Ok(Draft { key, source, component, kind, priority, title, message, action, acknowledgeable, test: is_test })
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct PersistedState {
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    initialized_at: i64,
    #[serde(default)]
    records: Vec<NotificationRecord>,
    #[serde(default)]
    ack_suppressed: HashSet<String>,
}

struct LowEntry {
    seq: u64,
    item: EphemeralNotification,
}

struct Inner {
    initialized_at: i64,
    records: Vec<NotificationRecord>,
    ack_suppressed: HashSet<String>,
    low_seq: u64,
    lows: Vec<LowEntry>,
}

pub struct NotificationService {
    file: PathBuf,
    low_epoch: String,
    inner: StdMutex<Inner>,
}

impl NotificationService {
    pub fn load_or_create(data_dir: &Path) -> Result<Arc<Self>, String> {
        let dir = data_dir.join("notifications");
        fs::create_dir_all(&dir).map_err(|e| format!("创建通知数据目录失败：{e}"))?;
        let file = dir.join("notifications.json");
        let mut persisted: PersistedState = fs::read_to_string(&file).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let now = now_ts();
        if persisted.initialized_at <= 0 { persisted.initialized_at = now; persisted.schema = NOTIFICATION_SCHEMA; }
        // Earlier experimental builds marked synthetic records only by their test: key prefix.
        // Normalise them on load so the temporary lab can always clear its own records.
        for rec in persisted.records.iter_mut() {
            if !rec.test && rec.key.starts_with("test:") { rec.test = true; }
            if rec.priority == "medium" { rec.acknowledgeable = true; }
        }
        let service = Arc::new(Self {
            file,
            low_epoch: uuid::Uuid::new_v4().simple().to_string(),
            inner: StdMutex::new(Inner { initialized_at: persisted.initialized_at, records: persisted.records, ack_suppressed: persisted.ack_suppressed, low_seq: 0, lows: Vec::new() }),
        });
        service.lock_housekeep(now);
        let _ = service.persist_locked();
        Ok(service)
    }

    fn save_locked(&self, inner: &Inner) -> Result<(), String> {
        if let Some(parent) = self.file.parent() { fs::create_dir_all(parent).map_err(|e| format!("创建通知目录失败：{e}"))?; }
        let persisted = PersistedState { schema: NOTIFICATION_SCHEMA, initialized_at: inner.initialized_at, records: inner.records.clone(), ack_suppressed: inner.ack_suppressed.clone() };
        crate::remote::store::write_json_atomic(&self.file, &persisted).map_err(|e| format!("保存通知失败：{e}"))
    }

    fn persist_locked(&self) -> Result<(), String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.save_locked(&inner)
    }

    fn lock_housekeep(&self, now: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::housekeep(&mut inner, now);
    }

    fn housekeep(inner: &mut Inner, now: i64) {
        let cutoff = now.saturating_sub(HISTORY_RETENTION_DAYS.saturating_mul(86_400));
        inner.records.retain(|r| r.resolved_at.is_none() || r.resolved_at.unwrap_or(0) >= cutoff);
        // Bound total history; active records are always retained.
        let mut history_indices: Vec<usize> = inner.records.iter().enumerate().filter(|(_, r)| r.resolved_at.is_some()).map(|(i, _)| i).collect();
        history_indices.sort_by_key(|&i| inner.records[i].resolved_at.unwrap_or(0));
        let active_count = inner.records.len().saturating_sub(history_indices.len());
        let allowed_history = HISTORY_MAX_RECORDS.saturating_sub(active_count.min(HISTORY_MAX_RECORDS));
        if history_indices.len() > allowed_history {
            let remove_count = history_indices.len() - allowed_history;
            let remove: HashSet<usize> = history_indices.into_iter().take(remove_count).collect();
            let mut idx = 0usize;
            inner.records.retain(|_| { let keep = !remove.contains(&idx); idx += 1; keep });
        }
        let low_cutoff = now.saturating_sub(LOW_RETENTION_SECS);
        inner.lows.retain(|l| l.item.created_at >= low_cutoff);
        if inner.lows.len() > LOW_MAX_ITEMS { let drop = inner.lows.len() - LOW_MAX_ITEMS; inner.lows.drain(0..drop); }
    }

    pub fn publish(&self, input: PublishInput) -> Result<PublishOutcome, String> {
        let draft = normalize(input)?;
        if draft.priority == "low" {
            let now = now_ts();
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::housekeep(&mut inner, now);
            inner.low_seq = inner.low_seq.saturating_add(1);
            let seq = inner.low_seq;
            let item = EphemeralNotification { seq, id: format!("low-{seq}"), source: draft.source, component: draft.component, kind: draft.kind,
                priority: "low".into(), title: draft.title, message: draft.message, created_at: now, test: draft.test };
            inner.lows.push(LowEntry { seq, item: item.clone() });
            let v = serde_json::to_value(&item).unwrap_or_default();
            return Ok(PublishOutcome { ok: true, persistent: false, notification: v });
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ts();
        inner.ack_suppressed.remove(&draft.key);
        let Some(rec) = Self::upsert_locked(&mut inner, &draft, true, now) else { return Err("通知未发布".into()); };
        Self::housekeep(&mut inner, now);
        let v = serde_json::to_value(&rec).unwrap_or_default();
        self.save_locked(&inner)?;
        Ok(PublishOutcome { ok: true, persistent: true, notification: v })
    }

    fn upsert_locked(inner: &mut Inner, d: &Draft, is_event: bool, now: i64) -> Option<NotificationRecord> {
        if let Some(idx) = inner.records.iter().position(|r| r.key == d.key && r.resolved_at.is_none()) {
            let rec = &mut inner.records[idx];
            let mut changed = false;
            if rec.kind != d.kind { rec.kind = d.kind.clone(); changed = true; }
            if rec.source != d.source { rec.source = d.source.clone(); changed = true; }
            if rec.component != d.component { rec.component = d.component.clone(); changed = true; }
            if rec.priority != d.priority { rec.priority = d.priority.clone(); changed = true; }
            if rec.title != d.title { rec.title = d.title.clone(); changed = true; }
            if rec.message != d.message { rec.message = d.message.clone(); changed = true; }
            if rec.action != d.action { rec.action = d.action.clone(); changed = true; }
            if rec.acknowledgeable != d.acknowledgeable { rec.acknowledgeable = d.acknowledgeable; changed = true; }
            if rec.test != d.test { rec.test = d.test; }
            if is_event {
                rec.last_event_at = now;
                rec.updated_at = now;
                rec.occurrence_count = rec.occurrence_count.saturating_add(1);
                rec.read_at = None;
            } else if changed {
                rec.last_event_at = now;
                rec.updated_at = now;
            }
            return Some(rec.clone());
        }
        if !is_event {
            if let Some(p) = policy(&d.kind) {
                if p.one_shot && inner.records.iter().any(|r| r.key == d.key) { return None; }
            }
        }
        let rec = NotificationRecord {
            id: uuid::Uuid::new_v4().simple().to_string(), key: d.key.clone(), source: d.source.clone(), component: d.component.clone(), kind: d.kind.clone(),
            priority: d.priority.clone(), title: d.title.clone(), message: d.message.clone(), action: d.action.clone(),
            created_at: now, updated_at: now, last_event_at: now, read_at: None, acknowledged_at: None, resolved_at: None, resolution: None,
            occurrence_count: 1, acknowledgeable: d.acknowledgeable, test: d.test,
        };
        inner.records.push(rec.clone());
        Some(rec)
    }

    pub fn mark_read(&self, id: &str) -> Result<NotificationRecord, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rec = inner.records.iter_mut().find(|r| r.id == id).ok_or_else(|| "通知不存在".to_string())?;
        if rec.read_at.is_none() && rec.resolved_at.is_none() { rec.read_at = Some(now_ts()); let out = rec.clone(); drop(inner); self.persist_locked()?; return Ok(out); }
        let out = rec.clone();
        Ok(out)
    }

    pub fn acknowledge(&self, id: &str) -> Result<NotificationRecord, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = inner.records.iter().position(|r| r.id == id).ok_or_else(|| "通知不存在".to_string())?;
        let rec = &mut inner.records[idx];
        if rec.resolved_at.is_some() { return Ok(rec.clone()); }
        if rec.priority != "medium" { return Err("高优先级通知需要等待问题解决，不能直接归档".into()); }
        let now = now_ts();
        rec.acknowledged_at = Some(now); rec.resolved_at = Some(now); rec.resolution = Some("acknowledged".into()); rec.updated_at = now;
        let out = rec.clone();
        // Remember that the user acknowledged this condition. The reconciler
        // will not pop it again while the same condition remains true; once
        // the condition clears, suppression is released so a later recurrence
        // produces a fresh notification.
        inner.ack_suppressed.insert(out.key.clone());
        drop(inner); self.persist_locked()?; Ok(out)
    }

    /// Manual test pages may resolve only their own synthetic notifications.
    pub fn resolve_test_by_key(&self, key: &str) -> Result<bool, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ts(); let mut changed = false;
        let is_test_key = key.starts_with("test:");
        for rec in inner.records.iter_mut().filter(|r| r.key == key && (r.test || is_test_key) && r.resolved_at.is_none()) {
            rec.resolved_at = Some(now); rec.resolution = Some("test_resolved".into()); rec.updated_at = now; changed = true;
        }
        if changed { inner.ack_suppressed.remove(key); }
        if changed { drop(inner); self.persist_locked()?; }
        Ok(changed)
    }

    pub fn clear_test(&self) -> Result<usize, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.records.len();
        inner.records.retain(|r| !r.test && !r.key.starts_with("test:"));
        inner.lows.retain(|l| l.item.source != "test-lab" && !l.item.kind.starts_with("test."));
        inner.ack_suppressed.retain(|k| !k.starts_with("test:"));
        let removed = before.saturating_sub(inner.records.len());
        drop(inner); self.persist_locked()?; Ok(removed)
    }

    pub fn snapshot(&self, after_low: Option<u64>) -> NotificationSnapshot {
        let now = now_ts();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::housekeep(&mut inner, now);
        let mut active: Vec<_> = inner.records.iter().filter(|r| r.resolved_at.is_none()).cloned().collect();
        active.sort_by(|a, b| priority_rank(&b.priority).cmp(&priority_rank(&a.priority)).then(b.updated_at.cmp(&a.updated_at)).then(b.created_at.cmp(&a.created_at)));
        let mut history: Vec<_> = inner.records.iter().filter(|r| r.resolved_at.is_some()).cloned().collect();
        history.sort_by(|a, b| b.resolved_at.unwrap_or(0).cmp(&a.resolved_at.unwrap_or(0)));
        let highs = active.iter().filter(|r| r.priority == "high").count();
        let mediums = active.iter().filter(|r| r.priority == "medium").count();
        let unread = active.iter().filter(|r| r.read_at.is_none()).count();
        let highest = if highs > 0 { Some("high".into()) } else if mediums > 0 { Some("medium".into()) } else { None };
        let lows = match after_low {
            Some(cursor) => inner.lows.iter().filter(|l| l.seq > cursor).map(|l| l.item.clone()).collect(),
            None => Vec::new(),
        };
        NotificationSnapshot { ok: true, now, active, history, summary: NotificationSummary { high: highs, medium: mediums, active: highs + mediums, unread, highest }, lows, low_seq: inner.low_seq, low_epoch: self.low_epoch.clone(),
            history_retention_days: HISTORY_RETENTION_DAYS, history_max_records: HISTORY_MAX_RECORDS }
    }

    pub fn catalog() -> Vec<CatalogGroup> {
        let mut order: Vec<&str> = Vec::new();
        let mut map: HashMap<&str, Vec<CatalogEvent>> = HashMap::new();
        for p in POLICIES {
            if !order.contains(&p.source) { order.push(p.source); }
            map.entry(p.source).or_default().push(CatalogEvent {
                kind: p.kind.into(), priority: p.priority.into(), source: p.source.into(), component: p.component.into(),
                title: p.title.into(), message: p.message.into(), action_label: p.action_label.map(str::to_string), route: p.route.map(str::to_string),
                acknowledgeable: p.priority == "medium" || p.acknowledgeable, note: p.note.into(),
            });
        }
        order.into_iter().map(|source| {
            let events = map.remove(source).unwrap_or_default();
            let component = events.first().map(|e| e.component.clone()).unwrap_or_else(|| source.into());
            CatalogGroup { source: source.into(), component, events }
        }).collect()
    }

    fn format_local_ts(ts: i64) -> String {
        if ts <= 0 { return "未获取".into(); }
        DateTime::from_timestamp(ts, 0)
            .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "未获取".into())
    }

    fn gb(bytes: u64, decimals: usize) -> String {
        format!("{:.*}", decimals, bytes as f64 / 1_073_741_824.0)
    }

    fn trim_end_punct(raw: &str) -> &str {
        raw.trim().trim_end_matches(|c: char| matches!(c, '。' | '.' | '！' | '!' | '；' | ';' | '，' | ',' | ' '))
    }

    /// High: include the actual engine state observed by the health snapshot.
    fn engine_unavailable_message(h: &HealthView) -> String {
        let e = &h.engine;
        let paused = if e.paused { "是" } else { "否" };
        let ffmpeg = if e.ffmpeg.available {
            let ver = e.ffmpeg.version.trim();
            if ver.is_empty() { "可用，版本未获取".into() } else { format!("可用（{}）", short_text(ver, 48)) }
        } else {
            "不可用".into()
        };
        format!("录制值守未正常运行：录制引擎当前未运行，用户主动暂停：{paused}；FFmpeg：{ffmpeg}。自动检测与新录制暂不可用，请打开概览检查并尝试重新启动引擎。")
    }

    /// High: report the actual configured/checked FFmpeg path, version and probe state.
    fn ffmpeg_missing_message(h: &HealthView) -> String {
        let f = &h.engine.ffmpeg;
        let path = if f.path.trim().is_empty() { "检查路径未获取".into() } else { format!("检查路径：{}", short_text(&f.path, 160)) };
        let version = if f.version.trim().is_empty() { "版本未能读取".into() } else { format!("版本 {}", short_text(&f.version, 56)) };
        let probe: String = if f.ffprobe_available { "ffprobe 可用".into() } else { "ffprobe 不可用".into() };
        format!("FFmpeg 当前不可用（可用性检查：{}；{path}；{version}；{probe}）。新录制无法启动，请检查应用运行环境；FFmpeg 恢复可用后提醒自动结束。", if f.available { "可用" } else { "不可用" })
    }

    /// High: actual recording filesystem, free/total space, remaining percentage and protection threshold.
    fn disk_low_message(h: &HealthView) -> String {
        let d = &h.disk;
        let path = if d.path.trim().is_empty() { "录像目录（路径未获取）".into() } else { short_text(&d.path, 180) };
        format!("录像目录 {path} 当前可用 {} GB / 总量 {} GB（剩余 {:.1}%），低于保护阈值 {} GB。录制已因磁盘空间不足停止，请清理该磁盘空间；恢复后提醒自动结束。",
            Self::gb(d.free_bytes, 2), Self::gb(d.total_bytes, 2), d.percent_free, Self::gb(d.threshold_bytes, 2))
    }

    /// Medium: real heartbeat failure count, last successful heartbeat and active local fallback sessions.
    fn host_offline_message(name: &str, h: &RemoteHostUi, fallback: usize) -> String {
        let failures = if h.consecutive_failures > 0 { format!("连续 {} 次心跳失败", h.consecutive_failures) } else { "心跳检测失败".into() };
        let last = match h.last_success_at.filter(|ts| *ts > 0) {
            Some(ts) => format!("最后一次成功心跳：{}", Self::format_local_ts(ts)),
            None => "最后一次成功心跳时间未获取".into(),
        };
        let tail = if fallback > 0 { format!("已由本机兜底接管 {fallback} 个录制会话，录制仍在继续。") } else { "当前没有由该主机兜底的本地录制会话。".into() };
        format!("远程主机 {name} {failures}，{last}，已判定离线。{tail}请打开健康与自检查看连接链路与 Agent 状态。")
    }

    /// Medium: real current/latest Agent versions. Missing facts are stated explicitly rather than invented.
    fn agent_versions_phrase(current: &str, latest: &str) -> String {
        match (current.trim().is_empty(), latest.trim().is_empty()) {
            (false, false) => format!("当前版本为 {}，最新版本为 {}", short_text(current, 40), short_text(latest, 40)),
            (false, true) => format!("当前版本为 {}，最新版本暂未获取", short_text(current, 40)),
            (true, false) => format!("当前版本暂未获取，最新版本为 {}", short_text(latest, 40)),
            (true, true) => "当前版本与最新版本均暂未获取".into(),
        }
    }

    fn agent_update_message(name: &str, h: &RemoteHostUi) -> String {
        let comp = h.components.iter().find(|c| c.id == "agent");
        let current = comp.map(|c| c.current.trim()).filter(|s| !s.is_empty()).unwrap_or_else(|| h.agent_version.trim());
        let latest = comp.map(|c| c.latest.trim()).filter(|s| !s.is_empty()).unwrap_or_else(|| h.latest_agent_version.trim());
        let versions = Self::agent_versions_phrase(current, latest);
        format!("检测到远程主机 {name} 的 Agent 有可用更新：{versions}，请在合适时段更新 Agent。Agent 热更新不会中断正在进行的录制任务。")
    }

    /// Medium: concrete outdated non-Agent components and their observed version transitions.
    fn components_update_message(name: &str, h: &RemoteHostUi) -> Option<String> {
        let outdated: Vec<_> = h.components.iter().filter(|c| c.id != "agent" && c.outdated).collect();
        if outdated.is_empty() { return None; }
        let updates = outdated.iter().map(|c| {
            let current = if c.current.trim().is_empty() { "未获取" } else { c.current.trim() };
            let latest = if c.latest.trim().is_empty() { "未获取" } else { c.latest.trim() };
            format!("{} {} → {}", if c.label.trim().is_empty() { c.id.as_str() } else { c.label.as_str() }, current, latest)
        }).collect::<Vec<_>>().join("；");
        Some(format!("检测到远程主机 {name} 有 {} 项组件可更新：{updates}。请在主机空闲时打开组件更新；更新失败或仍可更新时会继续在通知中心保留提醒。", outdated.len()))
    }

    /// Medium: actual failure reason/target version/time from the latest upgrade round.
    fn component_update_failed_message(name: &str, h: &RemoteHostUi) -> String {
        let reason = Self::trim_end_punct(h.upgrade_message.as_deref().unwrap_or("失败原因未提供"));
        let target = h.upgrade_target_version.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .map(|v| format!("；目标版本：{}", short_text(v, 40))).unwrap_or_default();
        let when = h.upgrade_updated_at.filter(|ts| *ts > 0).map(|ts| format!("；失败时间：{}", Self::format_local_ts(ts))).unwrap_or_default();
        format!("远程主机 {name} 的组件更新失败：{reason}{target}{when}。请查看失败原因，在主机空闲时重试。")
    }

    /// App-side detectors. State notifications are opened while their
    /// condition exists and auto-resolved when it clears; terminal reminders
    /// are one-shot until acknowledged. All use the same policy registry and
    /// notification store as explicit publishers.
    pub async fn reconcile_app(self: &Arc<Self>, state: &Arc<AppState>) {
        let health = state.health().await;
        let rooms = state.rooms_view().await;
        let hosts = state.remote.hosts_view().await;
        let sessions = state.remote.sessions.read().await.clone();
        let initialized_at = self.inner.lock().unwrap_or_else(|e| e.into_inner()).initialized_at;
        let now = now_ts();
        let mut drafts: Vec<Draft> = Vec::new();
        let mut push = |kind: &str, key: String, title: Option<String>, message: Option<String>, mut action: Option<NotificationAction>| {
            let Some(p) = policy(kind) else { return; };
            if action.is_none() && p.priority != "low" {
                if let (Some(label), Some(route)) = (p.action_label, p.route) {
                    action = Some(NotificationAction { label: label.into(), route: route.into(), host_id: None, room_id: None, task_id: None });
                }
            }
            let title = short_text(&title.unwrap_or_else(|| p.title.into()), 120);
            let message = short_text(&message.unwrap_or_else(|| p.message.into()), 600);
            drafts.push(Draft { key, source: p.source.into(), component: p.component.into(), kind: p.kind.into(), priority: p.priority.into(),
                title, message, action,
                acknowledgeable: p.acknowledgeable, test: false });
        };
        if !health.engine.running && !health.engine.paused {
            push("recorder.engine_unavailable", "system:recorder:engine_unavailable".into(), None, Some(Self::engine_unavailable_message(&health)), None);
        }
        if !health.engine.ffmpeg.available || health.flags.ffmpeg_missing {
            push("recorder.ffmpeg_missing", "system:recorder:ffmpeg_missing".into(), None, Some(Self::ffmpeg_missing_message(&health)), None);
        }
        if health.disk.low || health.flags.disk_low {
            push("storage.disk_low", "system:storage:disk_low".into(), None, Some(Self::disk_low_message(&health)), None);
        }
        let mut auth_groups: HashMap<String, Vec<String>> = HashMap::new();
        let mut detection_groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for rv in &rooms {
            if !rv.room.enabled || rv.runtime.status != "error" { continue; }
            let code = rv.runtime.error_code.as_deref().unwrap_or("");
            if matches!(code, "recording_failed" | "recording_interrupted" | "ffmpeg_failed") {
                let name = if !rv.room.alias.trim().is_empty() { rv.room.alias.clone() } else if !rv.room.anchor_name.trim().is_empty() { rv.room.anchor_name.clone() } else { format!("直播间 #{}", rv.room.id) };
                let detail = rv.runtime.last_error.as_deref().unwrap_or("录制异常中断，自动重连未能恢复");
                push("recording.lost", format!("room:{}:recording_lost", rv.room.id), Some(format!("录制异常中断：{name}")),
                    Some(format!("{name}（{} · 直播间 #{}）录制异常中断：{}。请到直播间查看并处理。", rv.room.platform.display_name(), rv.room.id, Self::trim_end_punct(detail))),
                    Some(NotificationAction { label: "查看直播间".into(), route: "rooms".into(), host_id: None, room_id: Some(rv.room.id), task_id: None }));
            } else if code == "auth_required" {
                let name = if !rv.room.alias.trim().is_empty() { rv.room.alias.clone() } else if !rv.room.anchor_name.trim().is_empty() { rv.room.anchor_name.clone() } else { format!("直播间 #{}", rv.room.id) };
                auth_groups.entry(rv.room.platform.display_name().to_string()).or_default().push(name);
            } else if code != "disk_low" {
                // 其他检测/解析/平台错误按平台聚合为中级待处理；认证和致命录制错误已单独高/中级处理。
                let name = if !rv.room.alias.trim().is_empty() { rv.room.alias.clone() } else if !rv.room.anchor_name.trim().is_empty() { rv.room.anchor_name.clone() } else { format!("直播间 #{}", rv.room.id) };
                let detail = rv.runtime.last_error.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("直播状态检测异常（{}）", if code.is_empty() { "未知原因" } else { code }));
                detection_groups.entry(rv.room.platform.display_name().to_string()).or_default().push((name, detail));
            }
        }
        for (platform, names) in auth_groups {
            let key = format!("rooms:auth_failed:{}", safe_id(&platform, "platform"));
            let list: Vec<String> = names.iter().take(6).cloned().collect();
            let more = if names.len() > 6 { format!(" 等 {} 个直播间", names.len()) } else { String::new() };
            push("rooms.auth_failed", key, Some(format!("{platform} 直播间需要重新登录")),
                Some(format!("{} 个直播间认证失败，可能 Cookie 或登录凭据已失效：{}{}。请更新凭据，否则开播时无法自动录制。", names.len(), list.join("、"), more)), None);
        }
        for (platform, entries) in detection_groups {
            let key = format!("rooms:detection_error:{}", safe_id(&platform, "platform"));
            let names: Vec<String> = entries.iter().take(6).map(|(n, _)| n.clone()).collect();
            let more = if entries.len() > 6 { format!(" 等 {} 个直播间", entries.len()) } else { String::new() };
            let detail = entries.first().map(|(_, d)| d.clone()).unwrap_or_else(|| "检测异常".into());
            push("rooms.detection_error", key, Some(format!("{platform} 直播间检测异常")),
                Some(format!("{} 个启用中的直播间暂时无法正常检测或解析：{}{}。例如：{}。请打开直播间查看错误详情；恢复后提醒自动结束。", entries.len(), names.join("、"), more, detail)), None);
        }
        for h in &hosts.hosts {
            let id = &h.host.id; let name = if h.host.name.trim().is_empty() { id.clone() } else { h.host.name.clone() };
            let host_action = |route: &str, label: &str| Some(NotificationAction { label: label.into(), route: route.into(), host_id: Some(id.clone()), room_id: None, task_id: None });
            if h.quarantine_pending_count > 0 {
                let deadline = if h.quarantine_earliest_deadline > 0 { format!("最早到期时间 {}", Self::format_local_ts(h.quarantine_earliest_deadline)) } else { "最早到期时间未获取".into() };
                push("remote.quarantine_pending", format!("host:{id}:quarantine"), Some(format!("隔离文件待确认 · {name}")),
                    Some(format!("{name} 有 {} 个隔离分段（{:.1} MB）等待确认，{deadline}。请选择拉回并留存 .ts 或销毁远端文件；处理完或到期后提醒自动结束。", h.quarantine_pending_count, h.quarantine_pending_bytes as f64 / 1_048_576.0)),
                    host_action("remote_quarantine", "查看待确认文件"));
            }
            if h.host.enabled && !h.deleting && h.status == HostRuntimeState::Offline {
                let fallback = sessions.iter().filter(|s| s.local_fallback_active && s.attempts.iter().any(|a| a.host_id == *id)).count();
                push("remote.host_offline", format!("host:{id}:offline"), Some(format!("远程主机离线 · {name}")), Some(Self::host_offline_message(&name, h, fallback)), host_action("remote_selfcheck", "健康与自检"));
            }
            if h.old_files_tasks > 0 {
                push("remote.old_files", format!("host:{id}:old_files"), Some(format!("旧文件超过 24 小时未拉回 · {name}")),
                    Some(format!("远程主机 {name} 有 {} 个旧任务、共 {} 个分段（{:.1} MB）已超过 24 小时仍未拉回。请在保留期内处理，到期后 Agent 会自动销毁。", h.old_files_tasks, h.old_files_segments, h.old_files_bytes as f64 / 1_048_576.0)),
                    host_action("remote_oldfiles", "查看旧文件"));
            }
            let agent_outdated = h.agent_outdated || h.components.iter().any(|c| c.id == "agent" && c.outdated);
            if agent_outdated {
                push("remote.agent_update_available", format!("host:{id}:agent_update"), Some(format!("远程主机 Agent 可更新 · {name}")),
                    Some(Self::agent_update_message(&name, h)),
                    host_action("remote_upgrade", "查看并更新组件"));
            }
            if let Some(message) = Self::components_update_message(&name, h) {
                push("remote.components_update_available", format!("host:{id}:components_update"), Some(format!("远程主机组件可更新 · {name}")),
                    Some(message),
                    host_action("remote_upgrade", "查看并更新组件"));
            }
            if h.upgrade_state == "failed" {
                let stamp = h.upgrade_updated_at.unwrap_or(0);
                push("remote.component_update_failed", format!("host:{id}:upgrade_failed:{stamp}"), Some(format!("远程组件更新失败 · {name}")),
                    Some(Self::component_update_failed_message(&name, h)), host_action("remote_upgrade", "查看远程主机"));
            }
        }
        for s in &sessions {
            if !s.incomplete || !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) { continue; }
            if s.ended_at.unwrap_or(0) < initialized_at { continue; }
            let name = if !s.anchor_name.trim().is_empty() { s.anchor_name.clone() } else { format!("直播间 #{}", s.room_id) };
            let host_id = s.last_host_id.clone().or_else(|| s.attempts.last().map(|a| a.host_id.clone()));
            let missing = s.missing_segments.len();
            let action = Some(NotificationAction { label: "查看远程主机".into(), route: "remote".into(), host_id, room_id: Some(s.room_id), task_id: s.attempts.last().map(|a| a.task_id.clone()) });
            push("remote.task_incomplete", format!("session:{}:incomplete", s.id), Some(format!("远程录制不完整 · {name}")),
                Some(format!("{} 的远程录制会话已结束（{}），但有 {} 个缺失分段，已生成的录像被标记为不完整。请查看任务或录像详情。", name, s.platform.display_name(), missing)), action);
        }
        let desired: HashSet<String> = drafts.iter().map(|d| d.key.clone()).collect();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let suppressed_before = inner.ack_suppressed.len();
        inner.ack_suppressed.retain(|k| desired.contains(k));
        let mut changed = inner.ack_suppressed.len() != suppressed_before;
        for d in drafts {
            if inner.ack_suppressed.contains(&d.key) { continue; }
            let before = inner.records.iter().find(|r| r.key == d.key && r.resolved_at.is_none()).cloned();
            let Some(after) = Self::upsert_locked(&mut inner, &d, false, now) else { continue; };
            if before.as_ref() != Some(&after) { changed = true; }
        }
        let auto_keys: Vec<String> = inner.records.iter().filter(|r| r.resolved_at.is_none() && r.test == false && policy(&r.kind).map(|p| p.managed_state).unwrap_or(false) && !desired.contains(&r.key)).map(|r| r.key.clone()).collect();
        let mut recovered_hosts: Vec<String> = Vec::new();
        for key in auto_keys {
            if let Some(idx) = inner.records.iter().position(|r| r.key == key && r.resolved_at.is_none()) {
                let is_offline = inner.records[idx].kind == "remote.host_offline";
                let offline_name = inner.records[idx].title.strip_prefix("远程主机离线 · ").unwrap_or("远程主机").to_string();
                let rec = &mut inner.records[idx];
                rec.resolved_at = Some(now); rec.resolution = Some("auto_resolved".into()); rec.updated_at = now; changed = true;
                if is_offline { recovered_hosts.push(offline_name); }
            }
        }
        if changed { Self::housekeep(&mut inner, now); let _ = self.save_locked(&inner); }
        drop(inner);
        // 主机离线提醒自动恢复时，按统一低优先级发布一条短暂恢复提示；不落盘、不计入铃铛。
        for (idx, name) in recovered_hosts.into_iter().enumerate() {
            let _ = self.publish(PublishInput {
                source: Some("remote".into()), kind: "remote.host_recovered".into(), key: Some(format!("low:recovered:{now}:{idx}")),
                title: Some(format!("远程主机已恢复 · {name}")),
                message: Some(format!("远程主机 {name} 已重新上线，相关离线提醒已自动移入历史。")),
                ..Default::default()
            });
        }
    }
}

fn priority_rank(p: &str) -> u8 {
    match p { "high" => 3, "medium" => 2, _ => 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(name: &str) -> (Arc<NotificationService>, PathBuf) {
        let root = std::env::temp_dir().join(format!("lr-notify-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&root).unwrap();
        (NotificationService::load_or_create(&root).unwrap(), root)
    }

    fn input(kind: &str, key: &str) -> PublishInput {
        PublishInput { source: Some("test-lab".into()), kind: kind.into(), key: Some(key.into()), ..Default::default() }
    }

    #[test]
    fn policy_levels_and_external_priority_clamp() {
        assert_eq!(normalize(input("test.high", "test:1")).unwrap().priority, "high");
        assert_eq!(normalize(input("test.medium", "test:2")).unwrap().priority, "medium");
        assert_eq!(normalize(input("test.low", "test:3")).unwrap().priority, "low");
        let h = normalize(PublishInput { source: Some("external.plugin".into()), kind: "plugin.emergency".into(), key: Some("plugin:1".into()), priority: Some("high".into()), title: Some("外部求助".into()), message: Some("外部模块请求".into()), ..Default::default() }).unwrap();
        assert_eq!(h.priority, "medium");
    }

    #[test]
    fn low_is_ephemeral_and_not_persisted() {
        let (svc, root) = service("low");
        let out = svc.publish(input("test.low", "test:low:1")).unwrap();
        assert!(!out.persistent);
        let first = svc.snapshot(None);
        assert!(first.active.is_empty() && first.history.is_empty() && first.lows.is_empty());
        let second = svc.snapshot(Some(0));
        assert_eq!(second.lows.len(), 1);
        assert_eq!(second.lows[0].priority, "low");
        let reloaded = NotificationService::load_or_create(&root).unwrap();
        let after = reloaded.snapshot(Some(0));
        assert!(after.active.is_empty() && after.history.is_empty() && after.lows.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn medium_dedupes_reads_acknowledges_and_survives_restart() {
        let (svc, root) = service("medium");
        let a = svc.publish(input("test.medium", "test:same")).unwrap();
        let b = svc.publish(input("test.medium", "test:same")).unwrap();
        assert_eq!(a.notification["id"], b.notification["id"]);
        let snap = svc.snapshot(None);
        assert_eq!(snap.active.len(), 1);
        assert_eq!(snap.active[0].occurrence_count, 2);
        let id = snap.active[0].id.clone();
        let read = svc.mark_read(&id).unwrap();
        assert!(read.read_at.is_some());
        let reloaded = NotificationService::load_or_create(&root).unwrap();
        assert_eq!(reloaded.snapshot(None).active.len(), 1, "medium must survive restart");
        let ack = reloaded.acknowledge(&id).unwrap();
        assert_eq!(ack.resolution.as_deref(), Some("acknowledged"));
        let end = reloaded.snapshot(None);
        assert!(end.active.is_empty());
        assert_eq!(end.history.len(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn all_medium_events_acknowledge_and_suppress_until_new_occurrence() {
        let (svc, root) = service("medium-suppress");
        for kind in ["remote.quarantine_pending", "remote.host_offline", "rooms.auth_failed", "test.medium",
            "remote.agent_update_available", "remote.components_update_available", "rooms.detection_error"] {
            let draft = normalize(input(kind, &format!("test:{kind}"))).unwrap();
            assert_eq!(draft.priority, "medium");
            assert!(draft.acknowledgeable, "{kind} must be acknowledgeable");
            let out = svc.publish(input(kind, &format!("test:{kind}"))).unwrap();
            let id = out.notification["id"].as_str().unwrap().to_string();
            let ack = svc.acknowledge(&id).unwrap();
            assert_eq!(ack.resolution.as_deref(), Some("acknowledged"));
            assert!(svc.inner.lock().unwrap().ack_suppressed.contains(&format!("test:{kind}")));
            // A new explicit occurrence clears suppression and opens a fresh pending record.
            let again = svc.publish(input(kind, &format!("test:{kind}"))).unwrap();
            assert_ne!(again.notification["id"], out.notification["id"]);
            assert!(!svc.inner.lock().unwrap().ack_suppressed.contains(&format!("test:{kind}")));
            let _ = svc.clear_test();
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn high_cannot_be_archived_but_test_clear_removes_only_test_records() {
        let (svc, root) = service("high");
        let h = svc.publish(input("test.high", "test:high:1")).unwrap();
        let id = h.notification["id"].as_str().unwrap().to_string();
        assert!(svc.acknowledge(&id).is_err());
        let non_test = svc.publish(PublishInput { source: Some("external.plugin".into()), kind: "plugin.info".into(), key: Some("plugin:1".into()), priority: Some("medium".into()), title: Some("插件通知".into()), message: Some("token=secret-value should not leak".into()), ..Default::default() }).unwrap();
        let snap = svc.snapshot(None);
        assert_eq!(snap.summary.high, 1);
        assert_eq!(snap.summary.medium, 1);
        assert!(!snap.active.iter().find(|r| r.kind == "plugin.info").unwrap().message.contains("secret-value"));
        assert_eq!(svc.clear_test().unwrap(), 1);
        let after = svc.snapshot(None);
        assert_eq!(after.summary.high, 0);
        assert_eq!(after.summary.medium, 1);
        assert_eq!(after.active[0].kind, "plugin.info");
        let _ = non_test;
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn catalog_covers_all_priorities_and_components() {
        let groups = NotificationService::catalog();
        assert!(groups.len() >= 7);
        let events: Vec<&CatalogEvent> = groups.iter().flat_map(|g| g.events.iter()).collect();
        assert_eq!(events.len(), 22);
        assert!(events.iter().any(|e| e.kind == "test.high" && e.priority == "high"));
        assert!(events.iter().any(|e| e.kind == "test.medium" && e.priority == "medium"));
        assert!(events.iter().any(|e| e.kind == "test.low" && e.priority == "low"));
        for kind in ["remote.quarantine_pending", "remote.host_offline", "remote.agent_update_available", "remote.components_update_available", "remote.old_files", "recorder.ffmpeg_missing", "storage.disk_low", "rooms.auth_failed", "rooms.detection_error"] {
            assert!(events.iter().any(|e| e.kind == kind), "missing {kind}");
        }
        for kind in ["remote.agent_update_available", "remote.components_update_available", "rooms.detection_error"] {
            let e = events.iter().find(|e| e.kind == kind).unwrap();
            assert_eq!(e.priority, "medium");
            assert!(e.acknowledgeable);
            assert!(e.action_label.is_some() && e.route.is_some());
        }
    }

    #[test]
    fn test_lab_component_events_are_marked_test_and_clearable() {
        let (svc, root) = service("lab-component");
        let mut ev = input("remote.quarantine_pending", "test:remote:quarantine:1");
        ev.source = Some("test-lab".into());
        ev.action = Some(NotificationAction { label: "查看待确认文件".into(), route: "remote_quarantine".into(), host_id: Some("demo-host".into()), ..Default::default() });
        let out = svc.publish(ev).unwrap();
        let rec = out.notification;
        assert_eq!(rec["priority"], "medium");
        assert_eq!(rec["source"], "remote");
        assert_eq!(rec["component"], "远程主机");
        assert_eq!(rec["test"], true);
        assert_eq!(rec["action"]["host_id"], "demo-host");
        assert_eq!(svc.snapshot(None).summary.medium, 1);
        assert_eq!(svc.clear_test().unwrap(), 1);
        assert_eq!(svc.snapshot(None).summary.active, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn real_content_builders_include_actual_health_and_version_facts() {
        use crate::models::{DiskHealth, EngineHealth, FfmpegHealth, HealthFlags, HealthView, RoomStats};
        const GIB: u64 = 1_073_741_824;
        let health = HealthView {
            ok: true, version: "test".into(), now: 1, uptime_s: 1,
            engine: EngineHealth {
                running: false, paused: false,
                ffmpeg: FfmpegHealth { available: true, path: "/opt/liverecsync/bin/ffmpeg".into(), version: "7.1-demo".into(), ffprobe_available: true },
                data_dir: "/vol1/@appdata/liverecsync".into(), recordings_dir: "/vol1/1000/LiveVod".into(), default_recordings_dir: "/vol1/1000/LiveVod".into(),
            },
            rooms: RoomStats::default(),
            disk: DiskHealth { path: "/vol1/1000/LiveVod".into(), total_bytes: 16 * GIB, free_bytes: (0.75 * GIB as f64) as u64, threshold_bytes: GIB, low: true, percent_free: 4.7 },
            recording: Vec::new(), history: Vec::new(), history_total: 0,
            flags: HealthFlags { disk_low: true, engine_paused: false, ffmpeg_missing: false, has_errors: true },
            state_revision: 0,
        };
        let engine = NotificationService::engine_unavailable_message(&health);
        assert!(engine.contains("录制引擎当前未运行"), "{engine}");
        assert!(engine.contains("用户主动暂停：否"), "{engine}");
        assert!(engine.contains("FFmpeg：可用（7.1-demo）"), "{engine}");
        let disk = NotificationService::disk_low_message(&health);
        for fact in ["/vol1/1000/LiveVod", "0.75 GB", "16.00 GB", "4.7%", "1.00 GB"] {
            assert!(disk.contains(fact), "disk message missing {fact}: {disk}");
        }
        let mut no_ffmpeg = health.clone();
        no_ffmpeg.engine.ffmpeg = FfmpegHealth { available: false, path: "/custom/bin/ffmpeg".into(), version: String::new(), ffprobe_available: false };
        let ff = NotificationService::ffmpeg_missing_message(&no_ffmpeg);
        assert!(ff.contains("可用性检查：不可用"), "{ff}");
        assert!(ff.contains("检查路径：/custom/bin/ffmpeg"), "{ff}");
        assert!(ff.contains("版本未能读取"), "{ff}");
        assert!(ff.contains("ffprobe 不可用"), "{ff}");

        assert_eq!(NotificationService::agent_versions_phrase("1.2.0", "1.3.0"), "当前版本为 1.2.0，最新版本为 1.3.0");
        assert_eq!(NotificationService::agent_versions_phrase("1.2.0", ""), "当前版本为 1.2.0，最新版本暂未获取");
        assert_eq!(NotificationService::agent_versions_phrase("", "1.3.0"), "当前版本暂未获取，最新版本为 1.3.0");
        assert_eq!(NotificationService::agent_versions_phrase("", ""), "当前版本与最新版本均暂未获取");
        assert_eq!(NotificationService::trim_end_punct("更新失败：超时。"), "更新失败：超时");
        assert_eq!(NotificationService::format_local_ts(0), "未获取");
    }

    #[test]
    fn invalid_routes_keys_and_empty_content_are_rejected() {
        let (svc, root) = service("invalid");
        let mut bad = input("test.medium", "test:bad-route");
        bad.action = Some(NotificationAction { label: "坏链接".into(), route: "javascript:alert(1)".into(), ..Default::default() });
        assert!(svc.publish(bad).is_err());
        assert!(svc.publish(input("test.medium", "bad key with spaces")).is_err());
        let mut empty = input("plugin.empty", "plugin:empty");
        empty.source = Some("external.plugin".into()); empty.title = Some(" ".into()); empty.message = Some(" ".into());
        assert!(svc.publish(empty).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn state_refresh_updates_content_without_raising_occurrence_count() {
        let (svc, root) = service("state-vs-event");
        let mut first = normalize(input("remote.host_offline", "host:h1:offline")).unwrap();
        first.message = "连续 1 次心跳失败".into();
        let mut second = first.clone();
        second.message = "连续 2 次心跳失败".into();
        let mut inner = svc.inner.lock().unwrap();
        let created = NotificationService::upsert_locked(&mut inner, &first, false, 100).unwrap();
        assert_eq!(created.occurrence_count, 1);
        let updated = NotificationService::upsert_locked(&mut inner, &second, false, 200).unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.message, "连续 2 次心跳失败");
        assert_eq!(updated.occurrence_count, 1, "state refresh must stay silent for medium toasts");
        assert_eq!(updated.updated_at, 200);
        let explicit = NotificationService::upsert_locked(&mut inner, &second, true, 300).unwrap();
        assert_eq!(explicit.occurrence_count, 2, "explicit event occurrence must re-alert once");
        drop(inner);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn low_epoch_changes_on_restart_and_upgrade_success_is_ephemeral_low() {
        let (svc, root) = service("low-epoch");
        let first_epoch = svc.snapshot(None).low_epoch;
        assert!(!first_epoch.is_empty());
        let reloaded = NotificationService::load_or_create(&root).unwrap();
        let second_epoch = reloaded.snapshot(None).low_epoch;
        assert_ne!(first_epoch, second_epoch, "restart must invalidate old low-priority cursors");

        let out = reloaded.publish(PublishInput {
            source: Some("remote".into()), kind: "components.updated".into(), key: Some("low:upgrade-success:demo:1".into()),
            title: Some("远程主机组件已更新 · 演示主机".into()),
            message: Some("远程主机「演示主机」组件更新完成：Agent 已成功升级到 1.3.1".into()),
            ..Default::default()
        }).unwrap();
        assert!(!out.persistent);
        assert_eq!(out.notification["priority"], "low");
        assert_eq!(out.notification["component"], "远程主机");
        let snap = reloaded.snapshot(Some(0));
        assert_eq!(snap.lows.len(), 1);
        assert!(snap.active.is_empty() && snap.history.is_empty(), "success feedback must not enter the notification center");
        let _ = fs::remove_dir_all(root);
    }
}
