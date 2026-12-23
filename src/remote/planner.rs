//! Pure scheduling, host-liveness and merge-group planning helpers.

use std::cmp::Ordering;

use super::models::{
    HostRuntimeState, StreamFingerprint, DEFAULT_REMOTE_FALLBACK_AFTER_SECS,
    DEFAULT_REMOTE_HEARTBEAT_SECS, DEFAULT_REMOTE_OFFLINE_FAILURES,
};

#[derive(Clone, Debug)]
pub struct HostSnapshot {
    pub id: String,
    pub enabled: bool,
    pub state: HostRuntimeState,
    pub active_recordings: u32,
    pub max_recordings: u32,
    pub disk_ok: bool,
    /// Monotonic/Unix millisecond timestamp of the last assignment; 0 means never.
    pub last_assigned_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleDecision {
    Assign(String),
    WaitForJudgment,
    NoHost,
}

/// Choose the eligible host with the smallest `active / max` occupancy.
/// Ties are broken by the least recently assigned host, then by id for determinism.
pub fn choose_host(hosts: &[HostSnapshot]) -> ScheduleDecision {
    let judging = hosts
        .iter()
        .any(|h| h.enabled && h.state == HostRuntimeState::Judging);
    if judging {
        return ScheduleDecision::WaitForJudgment;
    }
    let mut eligible: Vec<&HostSnapshot> = hosts
        .iter()
        .filter(|h| {
            h.enabled
                && h.state == HostRuntimeState::Online
                && h.active_recordings < h.max_recordings
                && h.disk_ok
        })
        .collect();
    eligible.sort_by(|a, b| {
        // a.active/a.max vs b.active/b.max without floating point.
        let left = (a.active_recordings as u64) * (b.max_recordings.max(1) as u64);
        let right = (b.active_recordings as u64) * (a.max_recordings.max(1) as u64);
        left.cmp(&right)
            .then_with(|| {
                let ta = if a.last_assigned_at <= 0 { i64::MIN } else { a.last_assigned_at };
                let tb = if b.last_assigned_at <= 0 { i64::MIN } else { b.last_assigned_at };
                ta.cmp(&tb)
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    match eligible.first() {
        Some(h) => ScheduleDecision::Assign(h.id.clone()),
        None => ScheduleDecision::NoHost,
    }
}

#[derive(Clone, Debug)]
pub struct HeartbeatTracker {
    pub consecutive_failures: u32,
    pub last_success_at: Option<i64>,
    pub last_failure_at: Option<i64>,
    pub offline_marked_at: Option<i64>,
}

impl Default for HeartbeatTracker {
    fn default() -> Self {
        Self {
            consecutive_failures: 0,
            last_success_at: None,
            last_failure_at: None,
            offline_marked_at: None,
        }
    }
}

impl HeartbeatTracker {
    pub fn success(&mut self, now: i64) {
        self.consecutive_failures = 0;
        self.last_success_at = Some(now);
        self.offline_marked_at = None;
    }

    /// Record one failed heartbeat. Returns true when the host crossed into offline state.
    pub fn failure(&mut self, now: i64, threshold: u32) -> bool {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_failure_at = Some(now);
        let was_offline = self.offline_marked_at.is_some();
        if self.consecutive_failures >= threshold.max(1) {
            if !was_offline {
                self.offline_marked_at = Some(now);
            }
            true
        } else {
            false
        }
    }

    pub fn is_judging(&self, threshold: u32) -> bool {
        self.consecutive_failures > 0 && self.consecutive_failures < threshold.max(1)
    }

    pub fn fallback_due(&self, now: i64, fallback_after_secs: u64) -> bool {
        let Some(last) = self.last_success_at else { return self.offline_marked_at.is_some() };
        now.saturating_sub(last) >= fallback_after_secs as i64
    }
}

#[derive(Clone, Debug)]
pub struct LivenessTiming {
    pub heartbeat_secs: u64,
    pub offline_failures: u32,
    pub fallback_after_secs: u64,
}

impl LivenessTiming {
    pub fn normalized(&self) -> Self {
        let heartbeat = self.heartbeat_secs.clamp(1, 60);
        let failures = self.offline_failures.clamp(2, 60);
        let detect = heartbeat.saturating_mul(failures as u64);
        Self {
            heartbeat_secs: heartbeat,
            offline_failures: failures,
            fallback_after_secs: self.fallback_after_secs.clamp(detect.max(30), 600),
        }
    }

    pub fn from_settings(heartbeat: u64, failures: u32, fallback: u64) -> Self {
        let raw = Self {
            heartbeat_secs: heartbeat,
            offline_failures: failures,
            fallback_after_secs: fallback,
        };
        // Keep defaults stable even if a corrupted legacy value is present.
        if heartbeat == 0 || failures == 0 || fallback == 0 {
            Self {
                heartbeat_secs: heartbeat.max(1),
                offline_failures: failures.max(2),
                fallback_after_secs: fallback.max(DEFAULT_REMOTE_FALLBACK_AFTER_SECS),
            }
        } else {
            raw.normalized()
        }
    }
}

impl Default for LivenessTiming {
    fn default() -> Self {
        Self {
            heartbeat_secs: DEFAULT_REMOTE_HEARTBEAT_SECS,
            offline_failures: DEFAULT_REMOTE_OFFLINE_FAILURES,
            fallback_after_secs: DEFAULT_REMOTE_FALLBACK_AFTER_SECS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendPlan {
    /// Current group is empty, start a fresh group with the segment.
    Start,
    /// Current group can accept the segment.
    Append,
    /// Current group is full or its fingerprint differs; merge it first, then start a new group.
    CloseThenStart,
}

pub fn plan_append(
    current_group_empty: bool,
    current_fingerprint: Option<&StreamFingerprint>,
    current_duration: f64,
    new_fingerprint: &StreamFingerprint,
    merge_threshold_secs: u64,
) -> AppendPlan {
    if current_group_empty {
        return AppendPlan::Start;
    }
    let full = current_duration + 0.001 >= merge_threshold_secs as f64;
    let differs = current_fingerprint
        .map(|fp| fp != new_fingerprint)
        .unwrap_or(false);
    if full || differs {
        AppendPlan::CloseThenStart
    } else {
        AppendPlan::Append
    }
}

pub fn compare_occupancy(a_active: u32, a_max: u32, b_active: u32, b_max: u32) -> Ordering {
    let left = (a_active as u64) * (b_max.max(1) as u64);
    let right = (b_active as u64) * (a_max.max(1) as u64);
    left.cmp(&right)
}

/// A host is disk-eligible whenever its free space is above the configured floor.
/// The floor itself is the safety buffer (the Agent stops a recording segment if free space
/// falls below it), so it must not be raised silently by another fixed reserve.
pub fn disk_eligible(free_bytes: u64, min_free_bytes: u64) -> bool {
    free_bytes > min_free_bytes
}

/// Whole-segment grouping: never split a TS to hit the exact target. The segment that pushes
/// the accumulated media duration to/past the configured target is included in full, even if
/// the result overshoots the target.
pub fn merge_duration_reached(group_duration_sec: f64, merge_secs: u64) -> bool {
    group_duration_sec + 0.001 >= merge_secs as f64
}

pub fn validate_hysteria_network(
    listen_port: u16,
    hop_start: u16,
    hop_end: u16,
    hop_interval_secs: u64,
) -> Result<(), String> {
    if listen_port < 1024 {
        return Err("Hysteria 监听端口必须在 1024–65535 之间".into());
    }
    if hop_start < 1024 || hop_end < hop_start {
        return Err("端口跳跃范围无效，起始端口必须不小于 1024 且不大于结束端口".into());
    }
    let span = hop_end as u32 - hop_start as u32 + 1;
    if span > 1024 {
        return Err("端口跳跃范围最多 1024 个端口".into());
    }
    if listen_port >= hop_start && listen_port <= hop_end {
        return Err("Hysteria 监听端口不能落在端口跳跃范围内".into());
    }
    if !(5..=300).contains(&hop_interval_secs) {
        return Err("端口跳跃间隔必须在 5–300 秒之间".into());
    }
    Ok(())
}

pub fn validate_remote_defaults(
    segment_minutes: u64,
    merge_minutes: u64,
    heartbeat_secs: u64,
    offline_failures: u32,
    fallback_after_secs: u64,
) -> Result<(), String> {
    if !(1..=60).contains(&segment_minutes) {
        return Err("远程分段时长必须在 1–60 分钟之间".into());
    }
    if !(1..=1440).contains(&merge_minutes) {
        return Err("远程合并时长必须在 1–1440 分钟之间".into());
    }
    if merge_minutes < segment_minutes {
        return Err("远程合并时长不能小于分段时长".into());
    }
    if !(1..=60).contains(&heartbeat_secs) {
        return Err("心跳间隔必须在 1–60 秒之间".into());
    }
    if !(2..=60).contains(&offline_failures) {
        return Err("连续失败离线阈值必须在 2–60 次之间".into());
    }
    let detect = heartbeat_secs.saturating_mul(offline_failures as u64);
    if !(30..=600).contains(&fallback_after_secs) {
        return Err("失联兜底等待必须在 30–600 秒之间".into());
    }
    if fallback_after_secs < detect {
        return Err(format!(
            "失联兜底等待不能小于离线判定周期（{} 秒）",
            detect
        ));
    }
    Ok(())
}

pub fn validate_host_numbers(
    max_recordings: u32,
    min_free_gb: f64,
    brutal_mbps: u64,
) -> Result<(), String> {
    if !(1..=100).contains(&max_recordings) {
        return Err("最大并发录制数必须在 1–100 之间".into());
    }
    if !(0.5..=1000.0).contains(&min_free_gb) || !min_free_gb.is_finite() {
        return Err("最低剩余空间必须在 0.5–1000 GB 之间".into());
    }
    if !(1..=10000).contains(&brutal_mbps) {
        return Err("Brutal 带宽必须在 1–10000 Mbps 之间".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(id: &str, state: HostRuntimeState, active: u32, max: u32, last: i64) -> HostSnapshot {
        HostSnapshot {
            id: id.into(),
            enabled: true,
            state,
            active_recordings: active,
            max_recordings: max,
            disk_ok: true,
            last_assigned_at: last,
        }
    }

    #[test]
    fn chooses_lowest_occupancy_ratio() {
        let hosts = vec![
            host("a", HostRuntimeState::Online, 1, 2, 0),
            host("b", HostRuntimeState::Online, 1, 4, 10),
            host("c", HostRuntimeState::Online, 2, 2, 0),
        ];
        assert_eq!(choose_host(&hosts), ScheduleDecision::Assign("b".into()));
    }

    #[test]
    fn tie_breaks_by_least_recently_assigned() {
        let hosts = vec![
            host("a", HostRuntimeState::Online, 0, 2, 50),
            host("b", HostRuntimeState::Online, 0, 2, 10),
        ];
        assert_eq!(choose_host(&hosts), ScheduleDecision::Assign("b".into()));
    }

    #[test]
    fn any_judging_host_makes_new_tasks_wait() {
        let hosts = vec![
            host("a", HostRuntimeState::Online, 0, 2, 0),
            host("b", HostRuntimeState::Judging, 0, 2, 0),
        ];
        assert_eq!(choose_host(&hosts), ScheduleDecision::WaitForJudgment);
    }

    #[test]
    fn full_or_disabled_hosts_are_ignored() {
        let mut hosts = vec![host("a", HostRuntimeState::Online, 2, 2, 0)];
        assert_eq!(choose_host(&hosts), ScheduleDecision::NoHost);
        hosts[0].active_recordings = 0;
        hosts[0].enabled = false;
        assert_eq!(choose_host(&hosts), ScheduleDecision::NoHost);
    }

    #[test]
    fn heartbeat_threshold_and_fallback_window() {
        let mut t = HeartbeatTracker::default();
        t.success(100);
        for _ in 0..5 {
            assert!(!t.failure(105, 6));
            assert!(t.is_judging(6));
        }
        assert!(t.failure(130, 6));
        assert_eq!(t.offline_marked_at, Some(130));
        assert!(t.fallback_due(160, 60));
        assert!(!t.fallback_due(159, 60));
        t.success(165);
        assert!(!t.is_judging(6));
    }

    #[test]
    fn group_append_respects_threshold_and_codec_change() {
        let mut fp = StreamFingerprint::default();
        fp.video_codec = "h264".into();
        let mut other = fp.clone();
        other.video_codec = "hevc".into();
        assert_eq!(plan_append(true, None, 0.0, &fp, 1800), AppendPlan::Start);
        assert_eq!(plan_append(false, Some(&fp), 300.0, &fp, 1800), AppendPlan::Append);
        assert_eq!(plan_append(false, Some(&fp), 1800.0, &fp, 1800), AppendPlan::CloseThenStart);
        assert_eq!(plan_append(false, Some(&fp), 300.0, &other, 1800), AppendPlan::CloseThenStart);
    }

    #[test]
    fn validates_network_and_timing() {
        assert!(validate_hysteria_network(24443, 30000, 30100, 30).is_ok());
        assert!(validate_hysteria_network(30050, 30000, 30100, 30).is_err());
        assert!(validate_hysteria_network(24443, 30000, 31100, 30).is_err());
        assert!(validate_remote_defaults(5, 30, 5, 6, 60).is_ok());
        assert!(validate_remote_defaults(5, 30, 10, 6, 30).is_err());
        assert!(disk_eligible(5_676_998_656, 5 * 1024 * 1024 * 1024));
        assert!(!disk_eligible(4_900_000_000, 5 * 1024 * 1024 * 1024));
        // Never split the segment crossing the target: strict threshold, then whole-segment
        // overshoot is accepted.
        assert!(!merge_duration_reached(1794.0, 1800));
        assert!(merge_duration_reached(1800.0, 1800));
        assert!(merge_duration_reached(2094.0, 1800));
        assert!(!merge_duration_reached(1760.0, 1800));
        assert!(!merge_duration_reached(1500.0, 1800));
    }
}
