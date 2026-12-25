//! Remote host, tunnel, recording session, pull and merge orchestration.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use tokio::sync::{watch, Mutex as AsyncMutex, Notify, RwLock};
use tokio::task::JoinHandle;

use crate::config::AppPaths;
use crate::engine::{AppState, RoomControl};
use crate::logging::append_room_log;
use crate::version_utils::{normalize_ffmpeg_version, normalize_version, version_lt};
use crate::models::{
    RecordMode, Recording, RecordingFile, RecordingSource, RecordingStatus, Room,
    RoomPhase,
};
use crate::platform::{RoomResolution, StreamProtocol};
use crate::recorder::{make_session_file_prefix, sanitize_component};

use super::certs::{ca_fingerprint_from_pem, generate_host_certs, random_secret_hex};
use super::client::{AgentCallError, AgentClient};
use super::merge::{merge_group, probe_media, verify_ts, MergeSegment, MergedGroup};
use super::models::*;
use super::planner::{
    choose_host, merge_duration_reached, validate_host_numbers, validate_hysteria_network,
    HeartbeatTracker, HostSnapshot, LivenessTiming, ScheduleDecision,
};
use super::protocol::{AgentConfigApply, CreateTaskRequest};
use super::store::RemoteStore;
use super::tunnel;


mod diagnostics;
mod hosts;
mod maintenance;
mod merge_flow;
mod pull;
mod quarantine;
mod runtime;
mod self_check;
mod sessions;
mod upgrades;
mod views;

use self::upgrades::{default_assets_dir, LatestComponents};

#[derive(Clone, Debug, Default)]
struct HostRuntime {
    tracker: HeartbeatTracker,
    metrics: HostSystemMetrics,
    history: VecDeque<HostSystemMetrics>,
    agent_version: String,
    hysteria_version: String,
    ffmpeg_version: String,
    config_revision_seen: u64,
    tunnel_state: String,
    tunnel_port: Option<u16>,
    last_error: Option<String>,
    last_assign_ms: i64,
    disk_low_blocked: bool,
    last_reconcile_ms: i64,
    reconcile_warned: HashSet<String>,
}

struct TunnelProc {
    child: tokio::process::Child,
    local_port: u16,
}

#[derive(Clone, Debug)]
struct FallbackRoom {
    session_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteRoomOutcome {
    Handled,
    Fallback,
}

pub struct RemoteManager {
    pub store: RemoteStore,
    pub hosts: RwLock<Vec<RemoteHost>>,
    pub sessions: RwLock<Vec<RemoteSession>>,
    runtime: RwLock<HashMap<String, HostRuntime>>,
    tunnels: StdMutex<HashMap<String, TunnelProc>>,
    host_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    session_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    hosts_persist_lock: AsyncMutex<()>,
    config_updating: StdMutex<HashSet<String>>,
    fallback_rooms: RwLock<HashMap<u64, FallbackRoom>>,
    quarantine_reviews: RwLock<Vec<QuarantineReview>>,
    /// In-flight background quarantine jobs ("notify:<key>" / "ack:<key>"), so the
    /// maintenance loop never spawns duplicate Agent calls for the same review.
    quarantine_inflight: StdMutex<HashSet<String>>,
    /// Weak handle to self so `&self` methods (e.g. register_quarantine) can spawn
    /// non-blocking background work without changing every caller to `&Arc<Self>`.
    self_weak: OnceLock<Weak<Self>>,
    self_check_guard: StdMutex<self_check::SelfCheckGuard>,
    state: OnceLock<Weak<AppState>>,
    shutdown: AtomicBool,
    assets_dir: PathBuf,
    host_notify: Notify,
    session_notify: Notify,
    handles: StdMutex<Vec<JoinHandle<()>>>,
    expired_audited: StdMutex<HashSet<String>>,
    upgrades: StdMutex<HashMap<String, HostUpgradeStatus>>,
    latest_agent_release: StdMutex<Option<(String, String)>>,
    latest_components: StdMutex<LatestComponents>,
    components: crate::remote::components::ComponentCache,
    local_hysteria_path: StdMutex<Option<PathBuf>>,
    local_hysteria_status: StdMutex<HostUpgradeStatus>,
    local_hysteria_version: StdMutex<String>,
    pub state_revision: std::sync::atomic::AtomicU64,
}

fn now_ts() -> i64 {
    Utc::now().timestamp()
}

/// Agents before this version do not expose the tunnel upgrade upload endpoint.

fn gb_to_bytes(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else {
        (v * 1024.0 * 1024.0 * 1024.0) as u64
    }
}

fn state_for(host: &RemoteHost, rt: &HostRuntime, timing: &LivenessTiming) -> HostRuntimeState {
    if host.deletion_requested {
        return HostRuntimeState::Terminating;
    }
    if !host.enabled {
        return HostRuntimeState::Disabled;
    }
    if host.deploy_state == HostDeployState::Pending {
        return HostRuntimeState::PendingDeploy;
    }
    if rt.tracker.consecutive_failures == 0 && rt.tracker.last_success_at.is_some() {
        HostRuntimeState::Online
    } else if rt.tracker.consecutive_failures > 0
        && rt.tracker.consecutive_failures < timing.offline_failures.max(1)
    {
        HostRuntimeState::Judging
    } else if rt.tracker.consecutive_failures >= timing.offline_failures.max(1) {
        HostRuntimeState::Offline
    } else {
        HostRuntimeState::Connecting
    }
}

fn state_label(s: HostRuntimeState) -> &'static str {
    match s {
        HostRuntimeState::PendingDeploy => "待部署",
        HostRuntimeState::Connecting => "连接中",
        HostRuntimeState::Online => "在线",
        HostRuntimeState::Judging => "判定期",
        HostRuntimeState::Offline => "离线",
        HostRuntimeState::Disabled => "已停用",
        HostRuntimeState::Terminating => "收尾中",
    }
}

fn validate_public_host(s: &str) -> Result<String, String> {
    let v = s.trim();
    if v.is_empty() || v.len() > 253 {
        return Err("公网地址不能为空且长度不能超过 253".into());
    }
    if v.contains("://") || v.contains('/') || v.contains(':') || v.contains(char::is_whitespace) {
        return Err("公网地址只填写 IPv4 或域名，不要包含协议、端口、路径或 IPv6 冒号".into());
    }
    if !v
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
    {
        return Err("公网地址包含非法字符".into());
    }
    Ok(v.to_string())
}


impl RemoteManager {
    pub fn new(paths: &AppPaths) -> Result<Arc<Self>, String> {
        let store = RemoteStore::load_or_create(paths).map_err(|e| e.to_string())?;
        let hosts = store.load_hosts();
        let mut sessions = store.load_sessions();
        for s in sessions.iter_mut() {
            if matches!(s.status, SessionStatus::Reconnecting | SessionStatus::FallbackWait) {
                s.status = SessionStatus::Active;
            }
            if s.ending && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                s.status = SessionStatus::Draining;
            }
        }
        let mut runtime = HashMap::new();
        for h in &hosts {
            runtime.insert(h.id.clone(), HostRuntime::default());
        }
        let mut quarantine_reviews = store.load_quarantine_reviews();
        // A `recovering` review means a manual pull task was running in the previous
        // process; it cannot survive a restart. Reset it so the user can retry instead
        // of being stuck forever behind "正在手动拉回".
        let mut repaired_recovering = false;
        for r in quarantine_reviews.iter_mut() {
            if r.status == "recovering" {
                r.status = "pending".into();
                r.last_error = Some("App 重启时手动拉回中断，可重新发起".into());
                repaired_recovering = true;
            }
        }
        if repaired_recovering {
            if let Err(e) = store.save_quarantine_reviews(&quarantine_reviews) {
                tracing::error!(error = %e, "保存隔离待确认记录失败");
            }
        }
        let components_dir = store.components_dir.clone();
        let manager = Arc::new(Self {
            store,
            hosts: RwLock::new(hosts),
            sessions: RwLock::new(sessions),
            runtime: RwLock::new(runtime),
            tunnels: StdMutex::new(HashMap::new()),
            host_locks: StdMutex::new(HashMap::new()),
            session_locks: StdMutex::new(HashMap::new()),
            hosts_persist_lock: AsyncMutex::new(()),
            config_updating: StdMutex::new(HashSet::new()),
            fallback_rooms: RwLock::new(HashMap::new()),
            quarantine_reviews: RwLock::new(quarantine_reviews),
            quarantine_inflight: StdMutex::new(HashSet::new()),
            self_weak: OnceLock::new(),
            self_check_guard: StdMutex::new(self_check::SelfCheckGuard::default()),
            state: OnceLock::new(),
            shutdown: AtomicBool::new(false),
            assets_dir: default_assets_dir(),
            host_notify: Notify::new(),
            session_notify: Notify::new(),
            handles: StdMutex::new(Vec::new()),
            expired_audited: StdMutex::new(HashSet::new()),
            upgrades: StdMutex::new(HashMap::new()),
            latest_agent_release: StdMutex::new(None),
            latest_components: StdMutex::new(LatestComponents::default()),
            components: crate::remote::components::ComponentCache::new(components_dir),
            local_hysteria_path: StdMutex::new(None),
            local_hysteria_status: StdMutex::new(HostUpgradeStatus::default()),
            local_hysteria_version: StdMutex::new(String::new()),
            state_revision: std::sync::atomic::AtomicU64::new(1),
        });
        let _ = manager.self_weak.set(Arc::downgrade(&manager));
        Ok(manager)
    }

    pub async fn attach(self: &Arc<Self>, state: Arc<AppState>) -> Result<(), String> {
        let _ = self.state.set(Arc::downgrade(&state));
        {
            let sessions = self.sessions.read().await;
            let mut fb = self.fallback_rooms.write().await;
            for s in sessions.iter() {
                // Remote completion is independent from local fallback ownership.
                // A handed-over session may already be Completed/Failed remotely
                // while its local fallback recording still owns the room.
                if s.local_fallback_active && s.handed_over {
                    fb.insert(s.room_id, FallbackRoom { session_id: s.id.clone() });
                }
            }
        }
        self.cleanup_local_staging(&state).await;
        // Recovered workers do not keep an old per-room stop flag. Reconcile from persisted
        // sessions before any API snapshot can show a stale "stopping" after an upgrade.
        let pending_rooms: HashSet<u64> = self.sessions.read().await.iter()
            .filter(|s| !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed))
            .map(|s| s.room_id).collect();
        for room_id in pending_rooms {
            self.reconcile_room_ui(room_id).await;
        }
        let weak_h = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(m) = weak_h.upgrade() else { return };
            match m.ensure_local_hysteria().await {
                Ok(p) => tracing::info!(target: "liverecsync::remote", "local hysteria ready path={}", p.display()),
                Err(e) => tracing::warn!(target: "liverecsync::remote", "local hysteria unavailable: {e}"),
            }
        });
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(m) = weak.upgrade() else { break };
                m.refresh_latest_components().await;
                m.refresh_latest_agent_release().await;
                drop(m);
                tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
            }
        });
        let host_ids: Vec<String> = self.hosts.read().await.iter().map(|h| h.id.clone()).collect();
        for id in host_ids {
            self.spawn_host_loop(id);
        }
        let manager = self.clone();
        let handle = tokio::spawn(async move {
            manager.maintenance_loop().await;
        });
        self.handles.lock().unwrap_or_else(|e| e.into_inner()).push(handle);
        Ok(())
    }

    pub async fn shutdown(self: &Arc<Self>) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.host_notify.notify_waiters();
        self.session_notify.notify_waiters();
        let ids: Vec<String> = self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        for id in ids {
            self.stop_tunnel(&id).await;
        }
        let handles: Vec<JoinHandle<()>> = self.handles.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        for h in handles {
            h.abort();
        }
    }

    pub async fn notify_settings_changed(&self) {
        self.state_revision.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.host_notify.notify_waiters();
        self.session_notify.notify_waiters();
    }

    pub fn bump_state_revision(&self) -> u64 {
        self.state_revision.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    pub(crate) fn state_ref(&self) -> Option<Arc<AppState>> {
        self.state.get().and_then(|w| w.upgrade())
    }

    /// Weak upgrade to the owning `Arc<RemoteManager>` for spawning background work
    /// from `&self` methods. Every manager is created through `new()` as an `Arc`.
    fn arc_self(&self) -> Option<Arc<Self>> {
        self.self_weak.get().and_then(|w| w.upgrade())
    }

    pub(crate) fn host_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.host_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub(crate) fn session_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub async fn liveness(&self) -> LivenessTiming {
        let Some(state) = self.state_ref() else { return LivenessTiming::default() };
        let s = state.settings.read().await;
        LivenessTiming::from_settings(
            s.remote_heartbeat_secs,
            s.remote_offline_failures,
            s.remote_fallback_after_secs,
        )
    }

    pub(crate) async fn persist_hosts(&self) {
        let _guard = self.hosts_persist_lock.lock().await;
        let hosts = self.hosts.read().await.clone();
        if let Err(e) = self.store.save_hosts(&hosts) {
            tracing::error!(error = %e, "保存远程主机失败");
        }
    }

    pub(crate) fn is_config_updating(&self, host_id: &str) -> bool {
        self.config_updating
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(host_id)
    }

    pub(crate) async fn persist_sessions(&self) {
        let sessions = self.sessions.write().await;
        if let Err(e) = self.store.save_sessions(&sessions) {
            tracing::error!(error = %e, "保存远程会话失败");
        }
    }

    pub(crate) async fn host_by_id(&self, id: &str) -> Option<RemoteHost> {
        self.hosts.read().await.iter().find(|h| h.id == id).cloned()
    }

    pub(crate) async fn session_by_id(&self, id: &str) -> Option<RemoteSession> {
        self.sessions.read().await.iter().find(|s| s.id == id).cloned()
    }

    async fn host_runtime(&self, id: &str) -> HostRuntime {
        self.runtime
            .read()
            .await
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    async fn update_runtime<F: FnOnce(&mut HostRuntime)>(&self, id: &str, f: F) {
        let mut map = self.runtime.write().await;
        let rt = map.entry(id.to_string()).or_default();
        f(rt);
    }

    /// Apply a mutation to a persisted session under its write lock, preventing stale overwrites
    /// from the supervisor and background puller.
    pub(crate) async fn mutate_session<F, R>(&self, id: &str, f: F) -> Option<R>
    where
        F: FnOnce(&mut RemoteSession) -> R,
    {
        let mut sessions = self.sessions.write().await;
        let sess = sessions.iter_mut().find(|s| s.id == id)?;
        let out = f(sess);
        let room_id = sess.room_id;
        // Persist while still holding the write lock: concurrent mutations must never race on
        // the same atomic temp file or overwrite a newer snapshot with an older clone.
        if let Err(e) = self.store.save_sessions(&sessions) {
            tracing::error!(session_id = id, error = %e, "保存远程会话失败");
        }
        drop(sessions);
        self.reconcile_room_ui(room_id).await;
        Some(out)
    }

    /// Mutate in-memory session state without forcing a full JSON save unless the closure
    /// reports a meaningful persisted change.
    pub(crate) async fn mutate_session_dirty<F, R>(&self, id: &str, f: F) -> Option<R>
    where
        F: FnOnce(&mut RemoteSession) -> (R, bool),
    {
        let mut sessions = self.sessions.write().await;
        let sess = sessions.iter_mut().find(|s| s.id == id)?;
        let (out, dirty) = f(sess);
        let room_id = sess.room_id;
        if dirty {
            if let Err(e) = self.store.save_sessions(&sessions) {
                tracing::error!(session_id = id, error = %e, "保存远程会话失败");
            }
        }
        drop(sessions);
        if dirty {
            self.reconcile_room_ui(room_id).await;
        }
        Some(out)
    }
}

pub struct SettingsDefaults {
    pub max_recordings: u32,
    pub min_free_gb: f64,
    pub brutal_mbps: u64,
    pub listen_port: u16,
    pub hop_start: u16,
    pub hop_end: u16,
    pub hop_interval_secs: u64,
}


#[cfg(test)]
mod tests;

#[cfg(test)]
mod quarantine_tests;
