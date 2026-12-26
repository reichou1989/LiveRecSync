//! Focused controller-side tests for the "quarantine / remote failed files / 7-day
//! protection" batch. They drive the real controller manager against either a real
//! loopback Agent router (real report/download/ACK/expiry) or a tiny fault-injection
//! proxy / fake old Agent, with real tiny MPEG-TS fixtures probed by real ffprobe.
use super::*;
use crate::config::AppPaths;
use crate::models::{Platform, Quality};
use crate::remote::merge::{probe_media, sha256_file};
use crate::remote::models::QuarantineReview;
use crate::remote::protocol::{
    AgentFileConfig, AgentHysteriaConfig, AgentTaskView, SegmentMeta, SegmentQuarantineInfo,
    QUARANTINE_REVIEW_DAYS,
};
use crate::remote::ui::{save_settings as save_agent_log_settings, AgentLogSettings};
use crate::remote_agent::api::router as agent_router;
use crate::remote_agent::record::{AgentPaths, AgentState};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Basic helpers (mirrors the existing manager integration test setup)
// ---------------------------------------------------------------------------

fn test_ffmpeg() -> String {
    std::env::var("LIVERECSYNC_TEST_FFMPEG").unwrap_or_else(|_| "ffmpeg".into())
}
fn test_ffprobe() -> String {
    std::env::var("LIVERECSYNC_TEST_FFPROBE").unwrap_or_else(|_| "ffprobe".into())
}
fn ffmpeg_ok() -> bool {
    Command::new(test_ffmpeg()).arg("-version").output().map(|o| o.status.success()).unwrap_or(false)
}
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn test_paths(base: &Path) -> AppPaths {
    let data = base.join("appdata");
    let rec = base.join("recordings");
    fs::create_dir_all(data.join("logs")).unwrap();
    fs::create_dir_all(data.join("covers")).unwrap();
    fs::create_dir_all(&rec).unwrap();
    AppPaths {
        key_file: data.join("secrets.key"),
        settings_file: data.join("settings.json"),
        secrets_file: data.join("secrets.json"),
        rooms_file: data.join("rooms.json"),
        recordings_file: data.join("recordings.json"),
        data_dir: data.clone(),
        recordings_dir: rec.clone(),
        work_dir: PathBuf::new(),
        logs_dir: data.join("logs"),
        covers_dir: data.join("covers"),
        ffmpeg: PathBuf::from(test_ffmpeg()),
        ffprobe: PathBuf::from(test_ffprobe()),
        socket_path: None,
        tcp_addr: None,
        dev_bypass_auth: true,
        gateway_prefix: "/app/liverecsync".into(),
    }
}

async fn wait_for<F, Fut>(timeout: Duration, mut cond: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if cond().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn review_key(host_id: &str, task_id: &str, seq: u32) -> String {
    format!("{host_id}:{task_id}:{seq}")
}

async fn get_review(manager: &Arc<RemoteManager>, key: &str) -> Option<QuarantineReview> {
    manager.quarantine_reviews().await.into_iter().find(|r| r.key == key)
}

fn read_journal(manager: &Arc<RemoteManager>, task_id: &str) -> Vec<serde_json::Value> {
    fs::read_to_string(manager.store.root.join("task-journal").join(format!("{task_id}.jsonl")))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect()
}

fn journal_has_stage(manager: &Arc<RemoteManager>, task_id: &str, stage: &str) -> bool {
    read_journal(manager, task_id).iter().any(|v| v.get("stage").and_then(|s| s.as_str()) == Some(stage))
}

fn read_audit(manager: &Arc<RemoteManager>) -> Vec<serde_json::Value> {
    fs::read_to_string(manager.store.audit_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect()
}

fn audit_has_event(manager: &Arc<RemoteManager>, event: &str) -> bool {
    read_audit(manager).iter().any(|v| v.get("event").and_then(|s| s.as_str()) == Some(event))
}

// ---------------------------------------------------------------------------
// Tiny real MPEG-TS fixture (mpeg2video + mp2; real ffprobe metadata)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TsFixture {
    bytes: Vec<u8>,
    sha256: String,
    duration_sec: f64,
    fingerprint: StreamFingerprint,
}

async fn tiny_ts(base: &Path, name: &str) -> TsFixture {
    let dir = base.join("fixtures");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.ts"));
    let out = Command::new(test_ffmpeg())
        .args([
            "-hide_banner", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=96x54:rate=10",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
            "-t", "1.2",
            "-c:v", "mpeg2video", "-q:v", "5",
            "-c:a", "mp2", "-b:a", "64k",
            "-f", "mpegts",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(out.status.success(), "tiny TS generation failed: {}", String::from_utf8_lossy(&out.stderr));
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.len() > 1024, "tiny TS should contain real media bytes");
    let sha256 = sha256_file(&path).await.unwrap();
    let info = probe_media(Path::new(&test_ffprobe()), &path).await.unwrap();
    TsFixture { bytes, sha256, duration_sec: info.duration_sec, fingerprint: info.fingerprint }
}

// ---------------------------------------------------------------------------
// Real loopback Agent harness
// ---------------------------------------------------------------------------

struct AgentHarness {
    state: Arc<AgentState>,
    paths: AgentPaths,
    port: u16,
    handle: JoinHandle<()>,
}

fn agent_file_config(root: &Path, port: u16, token: &str, ttl_days: u64) -> AgentFileConfig {
    AgentFileConfig {
        root_dir: root.display().to_string(),
        bind_addr: format!("127.0.0.1:{port}"),
        agent_token: token.into(),
        hysteria: AgentHysteriaConfig {
            listen_port: DEFAULT_HYSTERIA_LISTEN_PORT,
            hop_start: DEFAULT_HOP_START,
            hop_end: DEFAULT_HOP_END,
            hop_interval_secs: 30,
            brutal_mbps: 50,
            salamander_password: "obfs".into(),
            hysteria_auth: "auth".into(),
        },
        min_free_bytes: 0,
        reserve_bytes: 0,
        max_recordings: 4,
        config_revision: 1,
        unacked_ttl_days: ttl_days,
        ffmpeg_path: Some(test_ffmpeg()),
        ffprobe_path: Some(test_ffprobe()),
        skip_firewall: true,
        hysteria_service: String::new(),
        agent_service: String::new(),
    }
}

/// Start a real Agent router on loopback with pre-persisted tasks/segment files.
/// Writing `data/tasks.json` before `AgentState::init` is the same persisted shape
/// the Agent uses after a restart; `recover_segments` keeps known segment seqs as-is.
async fn start_agent(base: &Path, token: &str, ttl_days: u64, tasks: Vec<AgentTaskView>, files: &[(&str, u32, &[u8])]) -> AgentHarness {
    let root = base.join("agent");
    let paths = AgentPaths::from_root(&root);
    for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] {
        fs::create_dir_all(d).unwrap();
    }
    let port = free_port();
    let cfg = agent_file_config(&root, port, token, ttl_days);
    fs::write(paths.agent_config_file(), serde_json::to_vec(&cfg).unwrap()).unwrap();
    for (task, seq, bytes) in files {
        let dir = paths.recordings.join(task);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("seg_{seq:06}.ts")), bytes).unwrap();
    }
    if !tasks.is_empty() {
        fs::write(paths.tasks_file(), serde_json::to_vec(&serde_json::json!({"tasks": tasks})).unwrap()).unwrap();
    }
    let state = AgentState::init(paths.clone()).await.unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let router = agent_router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    AgentHarness { state, paths, port, handle }
}

async fn agent_view(h: &AgentHarness, task_id: &str) -> AgentTaskView {
    h.state.get_task(task_id).unwrap()
}

fn agent_source_path(h: &AgentHarness, task_id: &str, seq: u32) -> PathBuf {
    h.paths.recordings.join(task_id).join(format!("seg_{seq:06}.ts"))
}

// ---------------------------------------------------------------------------
// Controller harness
// ---------------------------------------------------------------------------

async fn controller(base: &Path) -> Arc<AppState> {
    let state = AppState::init(test_paths(base)).await.unwrap();
    // The tests drive pull/maintenance explicitly; stop the background maintenance loop
    // (and host loops) so state transitions are deterministic. `state_ref` remains valid
    // for manual recovery.
    state.remote.shutdown().await;
    state
}

async fn attach_host(manager: &Arc<RemoteManager>, host_id: &str, token: &str, port: u16) {
    let mut secrets = generate_host_certs(host_id, "127.0.0.1").unwrap();
    secrets.agent_token = token.into();
    manager.store.save_host_secrets(host_id, &secrets).unwrap();
    let now = now_ts();
    let host = RemoteHost {
        id: host_id.into(),
        name: "test-host".into(),
        public_host: "127.0.0.1".into(),
        enabled: true,
        max_recordings: 4,
        deploy_state: HostDeployState::Paired,
        deployed_at: Some(now),
        min_free_gb: 0.5,
        brutal_mbps: 50,
        listen_port: 24443,
        hop_start: 30000,
        hop_end: 30100,
        hop_interval_secs: 30,
        unacked_ttl_days: 7,
        config_revision: 1,
        ca_cert_pem: secrets.ca_cert_pem.clone(),
        ca_fingerprint: String::new(),
        created_at: now,
        updated_at: now,
        disabled_at: None,
        deletion_requested: false,
        deletion_requested_at: None,
        last_error: None,
    };
    manager.hosts.write().await.push(host);
    let mut rt = manager.runtime.write().await;
    let entry = rt.entry(host_id.into()).or_default();
    entry.tracker.success(now);
    entry.tunnel_port = Some(port);
    entry.tunnel_state = "connected".into();
    entry.config_revision_seen = 1;
    entry.metrics.disk_free_bytes = 100 * 1024 * 1024 * 1024;
    entry.metrics.disk_total_bytes = 200 * 1024 * 1024 * 1024;
}

fn session_fixture(id: &str, task_id: &str, host_id: &str, base: &Path, started_at: i64, segments: Vec<RemoteSegmentState>) -> RemoteSession {
    let mut map = BTreeMap::new();
    for seg in segments {
        map.insert(seg.global_seq, seg);
    }
    RemoteSession {
        id: id.into(),
        room_id: 777,
        platform: Platform::Bilibili,
        anchor_name: "隔离测试主播".into(),
        title: "隔离测试直播".into(),
        title_translated: String::new(),
        quality: Quality::Origin,
        root_dir: base.join("recordings").display().to_string(),
        archive_dir: base.join("recordings").join("archive").display().to_string(),
        staging_dir: base.join("staging").display().to_string(),
        file_prefix: "隔离测试".into(),
        started_at,
        ended_at: None,
        status: SessionStatus::Active,
        next_seq: 3,
        next_part: 1,
        attempts: vec![TaskAttempt {
            task_id: task_id.into(),
            host_id: host_id.into(),
            host_name: "test-host".into(),
            base_seq: 1,
            status: AttemptStatus::Ended,
            started_at,
            ended_at: Some(started_at + 10),
            last_seen_at: started_at + 10,
            stop_reason: Some("natural".into()),
            last_error: None,
            last_remote_seq: 2,
            final_seq_known: true,
            last_agent_status: "ended".into(),
            stop_sent: false,
        }],
        segments: map,
        current_group: vec![],
        current_group_duration: 0.0,
        current_group_fingerprint: None,
        hosts_used: vec![],
        last_host_id: None,
        last_host_name: None,
        local_fallback_active: false,
        handed_over: false,
        ending: false,
        end_reason: None,
        last_error: None,
        stats: Default::default(),
        created_remote_recording_ids: vec![],
        updating_room_runtime: false,
        last_merge_attempt_at: 0,
        incomplete: false,
        missing_segments: vec![],
    }
}

#[allow(clippy::too_many_arguments)]
fn remote_segment(
    global_seq: u32,
    task_id: &str,
    agent_seq: u32,
    host_id: &str,
    size_bytes: u64,
    sha256: &str,
    duration_sec: f64,
    fingerprint: StreamFingerprint,
    state: SegmentSyncState,
) -> RemoteSegmentState {
    RemoteSegmentState {
        global_seq,
        task_id: task_id.into(),
        agent_seq,
        host_id: host_id.into(),
        host_name: "test-host".into(),
        size_bytes,
        sha256: sha256.into(),
        duration_sec,
        fingerprint,
        state,
        local_path: None,
        remote_acked: state == SegmentSyncState::MergeFailed,
        downloaded_at: None,
        attempts: if state == SegmentSyncState::MergeFailed { 3 } else { 0 },
        last_error: None,
        missing_reason: if state == SegmentSyncState::MergeFailed { Some("integrity_failed".into()) } else { None },
        integrity_failures: if state == SegmentSyncState::MergeFailed { 3 } else { 0 },
        no_progress_failures: 0,
        next_retry_at: None,
    }
}

fn fx_segment(global_seq: u32, task_id: &str, agent_seq: u32, host_id: &str, fx: &TsFixture, state: SegmentSyncState) -> RemoteSegmentState {
    remote_segment(global_seq, task_id, agent_seq, host_id, fx.bytes.len() as u64, &fx.sha256, fx.duration_sec, fx.fingerprint.clone(), state)
}

fn dummy_segment(global_seq: u32, task_id: &str, agent_seq: u32, host_id: &str, bytes: &[u8], state: SegmentSyncState) -> RemoteSegmentState {
    remote_segment(global_seq, task_id, agent_seq, host_id, bytes.len() as u64, &"a".repeat(64), 1.0, StreamFingerprint::default(), state)
}

fn ts_meta(seq: u32, fx: &TsFixture, created_at: i64) -> SegmentMeta {
    SegmentMeta {
        seq,
        size_bytes: fx.bytes.len() as u64,
        sha256: fx.sha256.clone(),
        duration_sec: fx.duration_sec,
        fingerprint: fx.fingerprint.clone(),
        created_at,
        acked: false,
        destroyed: false,
        destroy_reason: None,
        quarantine: None,
    }
}

fn dummy_meta(seq: u32, bytes: &[u8], created_at: i64) -> SegmentMeta {
    SegmentMeta {
        seq,
        size_bytes: bytes.len() as u64,
        sha256: "a".repeat(64),
        duration_sec: 1.0,
        fingerprint: StreamFingerprint::default(),
        created_at,
        acked: false,
        destroyed: false,
        destroy_reason: None,
        quarantine: None,
    }
}

fn ended_task(id: &str, ended_at: i64, segments: Vec<SegmentMeta>) -> AgentTaskView {
    AgentTaskView {
        id: id.into(),
        status: "ended".into(),
        stop_reason: Some("natural".into()),
        last_error: None,
        segment_secs: 2,
        started_at: ended_at - 10,
        ended_at: Some(ended_at),
        updated_at: ended_at,
        segments,
        expired_at: None,
        expiry_reason: None,
        expired_segments: 0,
        expired_bytes: 0,
        ffmpeg_pid: None,
        ffmpeg_start_ticks: None,
        room_id: String::new(),
        platform: String::new(),
        room_key: String::new(),
        anchor_name: String::new(),
        display_name: String::new(),
    }
}

fn sample_review(host_id: &str, task_id: &str, seq: u32, status: &str, now: i64) -> QuarantineReview {
    QuarantineReview {
        key: review_key(host_id, task_id, seq),
        host_id: host_id.into(),
        host_name: "test-host".into(),
        session_id: "synthetic-session".into(),
        room_id: 777,
        platform: Platform::Bilibili.display_name().to_string(),
        anchor_name: "隔离测试主播".into(),
        display_name: "隔离测试直播".into(),
        task_id: task_id.into(),
        agent_seq: seq,
        global_seq: seq,
        size_bytes: 10,
        duration_sec: 1.0,
        sha256: "a".repeat(64),
        fingerprint: StreamFingerprint::default(),
        started_at: now,
        file_prefix: "隔离测试".into(),
        reason: "integrity_failed".into(),
        message: "synthetic".into(),
        auto_attempts: 3,
        integrity_failures: 3,
        no_progress_failures: 0,
        quarantined_at: now,
        notify_state: "confirmed".into(),
        notified_at: Some(now),
        last_notify_attempt_at: now,
        deadline: now + QUARANTINE_REVIEW_DAYS * 86_400,
        status: status.into(),
        local_bad_path: None,
        manual_attempts: 0,
        last_manual_attempt_at: None,
        last_error: None,
        recovered_path: None,
        resolved_at: None,
        source_cleanup_pending: false,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Raw HTTP helpers + fault-injection proxy / fake old Agent
// ---------------------------------------------------------------------------

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Option<(String, Vec<u8>, String)>> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 256 * 1024 {
            return Ok(None);
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let target = head.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_string();
    let content_length = head
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
        })
        .next()
        .unwrap_or(0);
    while buf.len() < head_end + content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf[head_end..].to_vec();
    Ok(Some((head, body, target)))
}

async fn write_http(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.shutdown().await
}

/// HTTP proxy in front of the real loopback Agent that can delay/fail the quarantine
/// report and fail the post-recovery ACK while forwarding every other request untouched.
struct FaultProxyControl {
    fail_report: AtomicBool,
    report_delay_ms: AtomicU64,
    fail_ack: AtomicBool,
    fail_download: AtomicBool,
    report_calls: AtomicU64,
    ack_calls: AtomicU64,
}

impl FaultProxyControl {
    fn new() -> Self {
        Self {
            fail_report: AtomicBool::new(false),
            report_delay_ms: AtomicU64::new(0),
            fail_ack: AtomicBool::new(false),
            fail_download: AtomicBool::new(false),
            report_calls: AtomicU64::new(0),
            ack_calls: AtomicU64::new(0),
        }
    }
}

async fn start_fault_proxy(upstream: u16) -> (u16, Arc<FaultProxyControl>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let ctl = Arc::new(FaultProxyControl::new());
    let ctl_task = ctl.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else { break };
            let ctl = ctl_task.clone();
            tokio::spawn(async move {
                let _ = proxy_connection(&mut client, upstream, &ctl).await;
            });
        }
    });
    (port, ctl, handle)
}

async fn proxy_connection(client: &mut TcpStream, upstream: u16, ctl: &FaultProxyControl) -> std::io::Result<()> {
    let Some((head, body, target)) = read_http_request(client).await? else { return Ok(()) };
    let request_line = head.lines().next().unwrap_or("").to_string();
    let method = request_line.split_whitespace().next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    if method == "POST" && path.ends_with("/quarantine") {
        ctl.report_calls.fetch_add(1, Ordering::SeqCst);
        let delay = ctl.report_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if ctl.fail_report.load(Ordering::SeqCst) {
            return write_http(client, 503, "Service Unavailable", "application/json", r#"{"ok":false,"error":"simulated report failure","code":"unavailable"}"#).await;
        }
    }
    if method == "POST" && path.ends_with("/ack") {
        ctl.ack_calls.fetch_add(1, Ordering::SeqCst);
        if ctl.fail_ack.load(Ordering::SeqCst) {
            return write_http(client, 503, "Service Unavailable", "application/json", r#"{"ok":false,"error":"simulated ack failure","code":"unavailable"}"#).await;
        }
    }
    if method == "GET" && path.contains("/segments/") && ctl.fail_download.load(Ordering::SeqCst) {
        return write_http(client, 503, "Service Unavailable", "application/json", r#"{"ok":false,"error":"simulated download failure","code":"unavailable"}"#).await;
    }
    // Force `Connection: close` so reqwest cannot reuse a keep-alive connection and
    // bypass inspection of the next request (e.g. the post-recovery ACK).
    let mut rebuilt = String::new();
    for (i, line) in head.split("\r\n").enumerate() {
        if line.is_empty() {
            continue;
        }
        if i > 0 && line.to_ascii_lowercase().starts_with("connection:") {
            continue;
        }
        rebuilt.push_str(line);
        rebuilt.push_str("\r\n");
    }
    rebuilt.push_str("Connection: close\r\n\r\n");
    let mut upstream_stream = TcpStream::connect(("127.0.0.1", upstream)).await?;
    upstream_stream.write_all(rebuilt.as_bytes()).await?;
    if !body.is_empty() {
        upstream_stream.write_all(&body).await?;
    }
    let _ = tokio::io::copy_bidirectional(client, &mut upstream_stream).await;
    Ok(())
}

#[derive(Clone, Copy)]
enum FakeBehavior {
    /// Old Agent: report route answers 405, everything else plain 404.
    OldAgent405,
    /// New-looking report response whose Agent-side deadline is already in the past.
    ReportPastDeadline(i64),
}

#[derive(Clone)]
struct FakeCounters {
    reports: Arc<AtomicU64>,
    destroys: Arc<AtomicU64>,
    acks: Arc<AtomicU64>,
}

struct FakeAgent {
    port: u16,
    handle: JoinHandle<()>,
    counters: FakeCounters,
}

async fn spawn_fake_agent(behavior: FakeBehavior) -> FakeAgent {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let counters = FakeCounters {
        reports: Arc::new(AtomicU64::new(0)),
        destroys: Arc::new(AtomicU64::new(0)),
        acks: Arc::new(AtomicU64::new(0)),
    };
    let c = counters.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let c = c.clone();
            tokio::spawn(async move {
                let _ = fake_connection(&mut socket, behavior, &c).await;
            });
        }
    });
    FakeAgent { port, handle, counters }
}

async fn fake_connection(socket: &mut TcpStream, behavior: FakeBehavior, counters: &FakeCounters) -> std::io::Result<()> {
    let Some((head, _body, target)) = read_http_request(socket).await? else { return Ok(()) };
    let method = head.lines().next().unwrap_or("").split_whitespace().next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    if method == "POST" && path.ends_with("/quarantine") {
        counters.reports.fetch_add(1, Ordering::SeqCst);
        return match behavior {
            FakeBehavior::OldAgent405 => write_http(socket, 405, "Method Not Allowed", "text/plain", "").await,
            FakeBehavior::ReportPastDeadline(deadline) => {
                let body = serde_json::json!({
                    "ok": true, "segment": 1,
                    "quarantine": {
                        "state": "pending_review", "reason": "integrity_failed", "message": "",
                        "reported_at": deadline - QUARANTINE_REVIEW_DAYS * 86_400, "deadline": deadline,
                        "auto_attempts": 3, "integrity_failures": 3, "no_progress_failures": 0,
                    }
                })
                .to_string();
                write_http(socket, 200, "OK", "application/json", &body).await
            }
        };
    }
    if method == "POST" && path.ends_with("/quarantine/destroy") {
        counters.destroys.fetch_add(1, Ordering::SeqCst);
    } else if method == "POST" && path.ends_with("/ack") {
        counters.acks.fetch_add(1, Ordering::SeqCst);
    }
    write_http(socket, 404, "Not Found", "text/plain", "").await
}

// ===========================================================================
// 1. Notification lifecycle: confirmed deadline + idempotent register/notify
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_confirmed_tracks_agent_deadline_and_repeat_register_notify_is_idempotent() {
    let base = std::env::temp_dir().join(format!("lr-q-notify-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-notify-1";
    let now = now_ts();
    let meta = dummy_meta(1, b"dummy-source", now);
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![meta.clone()])], &[]).await;
    attach_host(&manager, host_id, token, h.port).await;

    let sid = "sess-notify-1";
    let seg = remote_segment(1, task_id, 1, host_id, meta.size_bytes, &meta.sha256, meta.duration_sec, meta.fingerprint.clone(), SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));

    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, b"bad-evidence-1").unwrap();
    let message = "连续 3 次校验失败 https://cdn.example/live.m3u8?token=TOP_SECRET_QUERY";
    manager.register_quarantine(sid, 1, "integrity_failed", message, Some(&evidence_src)).await;

    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await, "quarantine report should be confirmed by the real Agent");
    let r = get_review(&manager, &key).await.unwrap();
    let agent_seg = agent_view(&h, task_id).await.segments[0].clone();
    let q = agent_seg.quarantine.clone().expect("Agent must persist quarantine info");
    assert_eq!(q.state, "pending_review");
    assert_eq!(q.reason, "integrity_failed");
    assert_eq!(q.auto_attempts, 3);
    assert_eq!(q.integrity_failures, 3);
    assert_eq!(q.no_progress_failures, 0);
    assert_eq!(q.deadline, q.reported_at + QUARANTINE_REVIEW_DAYS * 86_400, "Agent protects for seven days from first report");
    assert_eq!(r.deadline, q.deadline, "controller deadline must follow the Agent-reported deadline");
    assert_eq!(r.status, "pending");
    assert_eq!(r.notify_state, "confirmed");
    assert!(r.notified_at.is_some());
    assert!(!r.message.contains("TOP_SECRET_QUERY"), "controller must redact query tokens in persisted quarantine message");
    assert!(r.message.contains("redacted"));
    // Evidence moved from the caller's source path into the controller evidence store.
    let bad_path = PathBuf::from(r.local_bad_path.clone().expect("bad evidence recorded"));
    assert!(bad_path.is_file());
    assert_eq!(fs::read(&bad_path).unwrap(), b"bad-evidence-1");
    assert!(!evidence_src.exists(), "evidence source should be moved into quarantine_evidence");
    assert!(bad_path.ends_with("quarantine_evidence/test-host-1_task-notify-1_1.bad"));

    // Before the deadline, maintenance keeps the pending review and the Agent source intact.
    manager.maintain_quarantine_reviews().await;
    h.state.expiry_scan().await;
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert!(bad_path.is_file(), "pending evidence must survive maintenance");
    assert!(!h.state.get_task(task_id).unwrap().segments[0].destroyed);

    // Repeated register (with a fresh evidence path) and repeated notify must be no-ops:
    // one review, same deadline, same notified_at, Agent report unchanged, second evidence untouched.
    let notified_before = r.notified_at;
    let deadline_before = r.deadline;
    let reported_before = q.reported_at;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let evidence_src2 = base.join("evidence-src-2.bad");
    fs::write(&evidence_src2, b"bad-evidence-2").unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "duplicate report", Some(&evidence_src2)).await;
    assert!(manager.try_notify_quarantine(&key).await, "confirmed notify is idempotently true");
    manager.maintain_quarantine_reviews().await;
    let reviews = manager.quarantine_reviews().await;
    assert_eq!(reviews.iter().filter(|x| x.task_id == task_id && x.agent_seq == 1).count(), 1, "duplicate register must not create a second review");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.deadline, deadline_before, "duplicate register/notify must not extend deadline");
    assert_eq!(r.notified_at, notified_before, "confirmed review must not re-notify Agent");
    assert_eq!(fs::read(&bad_path).unwrap(), b"bad-evidence-1", "existing evidence must not be overwritten");
    assert_eq!(fs::read(&evidence_src2).unwrap(), b"bad-evidence-2", "duplicate register must not consume a second evidence file");
    let q_after = agent_view(&h, task_id).await.segments[0].quarantine.clone().unwrap();
    assert_eq!(q_after.reported_at, reported_before, "Agent report is idempotent");
    assert_eq!(q_after.deadline, deadline_before);
    assert!(journal_has_stage(&manager, task_id, "quarantined"));
    assert!(journal_has_stage(&manager, task_id, "quarantine_notified"));
    assert!(audit_has_event(&manager, "segment_quarantined_pending_review"));
    assert!(h.paths.logs.join("audit.log").exists());
    assert!(fs::read_to_string(h.paths.logs.join("audit.log")).unwrap().contains("APP_QUARANTINED"));

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 2. Notify failure is non-blocking, cooldown-aware, retried by maintenance
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_failure_is_nonblocking_and_retried_by_maintenance() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-notify-retry-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-notify-retry";
    let now = now_ts();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![ts_meta(1, &fx, now), ts_meta(2, &fx, now)])], &[(task_id, 1, &fx.bytes), (task_id, 2, &fx.bytes)]).await;
    let (proxy_port, ctl, proxy_handle) = start_fault_proxy(h.port).await;
    ctl.fail_report.store(true, Ordering::SeqCst);
    ctl.report_delay_ms.store(1500, Ordering::SeqCst);
    attach_host(&manager, host_id, token, proxy_port).await;

    let sid = "sess-notify-retry";
    let seg1 = fx_segment(1, task_id, 1, host_id, &fx, SegmentSyncState::MergeFailed);
    let seg2 = fx_segment(2, task_id, 2, host_id, &fx, SegmentSyncState::Pending);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg1, seg2]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, &fx.bytes).unwrap();

    // Registration must return immediately even though the Agent report hangs for 1.5s.
    let t = Instant::now();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    assert!(t.elapsed() < Duration::from_millis(500), "register_quarantine must not await a slow Agent notification (took {:?})", t.elapsed());
    let key = review_key(host_id, task_id, 1);
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert!(matches!(r.notify_state.as_str(), "pending" | "failed"));

    // Maintenance must not block on the in-flight notification either.
    let t = Instant::now();
    manager.maintain_quarantine_reviews().await;
    assert!(t.elapsed() < Duration::from_millis(400), "maintenance must not await a hanging quarantine notify (took {:?})", t.elapsed());

    // While the notification is still hanging, the next segment is pulled, verified and ACKed.
    let t = Instant::now();
    manager.process_pull_session(sid).await;
    let pull_elapsed = t.elapsed();
    let s = manager.session_by_id(sid).await.unwrap();
    let seg2_state = s.segments.get(&2).unwrap();
    assert_eq!(seg2_state.state, SegmentSyncState::Verified, "later segment must still be pulled while notify hangs");
    assert!(seg2_state.remote_acked);
    assert!(pull_elapsed < Duration::from_millis(1200), "subsequent pull must not wait for the hanging quarantine notify (took {:?})", pull_elapsed);
    let view = agent_view(&h, task_id).await;
    assert!(view.segments.iter().find(|x| x.seq == 2).unwrap().acked, "later segment ACK must reach Agent");
    assert!(!agent_source_path(&h, task_id, 2).exists());
    assert!(!view.segments.iter().find(|x| x.seq == 1).unwrap().acked);
    assert!(agent_source_path(&h, task_id, 1).exists());

    // The delayed report finally fails with 503 -> notify_state failed, review still pending,
    // deadline still the controller's initial seven-day deadline, Agent has no quarantine yet.
    assert!(wait_for(Duration::from_secs(4), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "failed").unwrap_or(false) }).await, "delayed 503 should settle as failed");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert_eq!(r.notified_at, None);
    assert_eq!(r.deadline, r.quarantined_at + QUARANTINE_REVIEW_DAYS * 86_400);
    assert_eq!(ctl.report_calls.load(Ordering::SeqCst), 1, "in-flight guard prevents duplicate reports while one is pending");
    assert!(agent_view(&h, task_id).await.segments[0].quarantine.is_none());
    assert!(agent_source_path(&h, task_id, 1).exists());

    // Within the retry cooldown maintenance must not hammer the Agent again.
    ctl.fail_report.store(false, Ordering::SeqCst);
    ctl.report_delay_ms.store(0, Ordering::SeqCst);
    {
        let mut all = manager.quarantine_reviews.write().await;
        let x = all.iter_mut().find(|x| x.key == key).unwrap();
        x.last_notify_attempt_at = now_ts();
    }
    manager.maintain_quarantine_reviews().await;
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(ctl.report_calls.load(Ordering::SeqCst), 1, "failed notify must respect the retry cooldown");
    assert_eq!(get_review(&manager, &key).await.unwrap().notify_state, "failed");

    // A persisted pending/failed review whose last_notify_attempt_at is the initial 0 is
    // retried immediately by maintenance; once the Agent is reachable it becomes confirmed
    // and the controller adopts the Agent's original deadline.
    {
        let mut all = manager.quarantine_reviews.write().await;
        let x = all.iter_mut().find(|x| x.key == key).unwrap();
        x.last_notify_attempt_at = 0;
    }
    manager.maintain_quarantine_reviews().await;
    assert!(wait_for(Duration::from_secs(4), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await, "failed notification must be retried and confirmed by maintenance");
    let r = get_review(&manager, &key).await.unwrap();
    let q = agent_view(&h, task_id).await.segments[0].quarantine.clone().expect("retry report must protect source");
    assert_eq!(q.state, "pending_review");
    assert_eq!(r.deadline, q.deadline, "confirmed retry adopts Agent's non-extended deadline");
    assert!(r.notified_at.is_some());
    assert!(ctl.report_calls.load(Ordering::SeqCst) >= 2);

    proxy_handle.abort();
    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 19. In-flight pull protection: Agent upgrading / host judged offline does not
//     consume the no-progress failure budget and never mis-quarantines a segment.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrading_or_offline_host_pauses_no_progress_counting_and_resumes_after_recovery() {
    let base = std::env::temp_dir().join(format!("lr-q-upgrade-grace-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-upgrade-grace";
    let now = now_ts();
    let src = b"upgrade-grace-source".to_vec();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![dummy_meta(1, &src, now)])], &[(task_id, 1, &src)]).await;
    let (proxy_port, ctl, proxy_handle) = start_fault_proxy(h.port).await;
    ctl.fail_download.store(true, Ordering::SeqCst);
    attach_host(&manager, host_id, token, proxy_port).await;

    let sid = "sess-upgrade-grace";
    let mut sess = session_fixture(sid, task_id, host_id, &base, now - 100, vec![]);
    sess.attempts[0].status = AttemptStatus::Recording;
    sess.attempts[0].final_seq_known = false;
    sess.attempts[0].last_remote_seq = 0;
    manager.sessions.write().await.push(sess);

    // Phase 1: Agent upgrade is active (verifying). Many failed downloads must not
    // increment the streak, schedule short retries, or quarantine.
    {
        let mut ups = manager.upgrades.lock().unwrap();
        ups.insert(host_id.into(), crate::remote::models::HostUpgradeStatus {
            state: "verifying".into(), progress: 85, message: Some("等待新 Agent 上线".into()),
            target_version: Some("1.3.2".into()), updated_at: Some(now),
        });
    }
    for i in 0..7 {
        manager.process_pull_session(sid).await;
        let s = manager.session_by_id(sid).await.unwrap();
        let seg = s.segments.get(&1).cloned().expect("segment ingested");
        assert_eq!(seg.state, SegmentSyncState::Pending, "upgrade iteration {i}");
        assert_eq!(seg.no_progress_failures, 0, "upgrade window must not charge no-progress failures");
        assert!(seg.next_retry_at.is_some(), "short re-check must be scheduled during upgrade");
        assert!(manager.quarantine_reviews().await.is_empty(), "upgrade window must not quarantine");
        assert!(seg.last_error.as_deref().unwrap_or("").contains("升级") || seg.last_error.as_deref().unwrap_or("").contains("离线"));
        manager.mutate_session(sid, |s| { if let Some(x) = s.segments.get_mut(&1) { x.next_retry_at = None; } }).await;
    }
    assert!(journal_has_stage(&manager, task_id, "pull_retry"));
    let events = read_journal(&manager, task_id);
    assert!(events.iter().any(|e| e.get("stage").and_then(|v| v.as_str()) == Some("pull_retry")
        && e.pointer("/details/reason").and_then(|v| v.as_str()) == Some("host_upgrading_or_offline")), "temporary host retry should be identifiable in journal");

    // Phase 2: upgrade finished, but heartbeat has judged the host offline. Still no charge.
    manager.upgrades.lock().unwrap().remove(host_id);
    {
        let mut rt = manager.runtime.write().await;
        let entry = rt.get_mut(host_id).unwrap();
        entry.tracker.offline_marked_at = Some(now);
    }
    for i in 0..7 {
        manager.process_pull_session(sid).await;
        let s = manager.session_by_id(sid).await.unwrap();
        let seg = s.segments.get(&1).cloned().expect("segment ingested");
        assert_eq!(seg.state, SegmentSyncState::Pending, "offline iteration {i}");
        assert_eq!(seg.no_progress_failures, 0, "judged-offline host must not charge no-progress failures");
        assert!(manager.quarantine_reviews().await.is_empty(), "offline host must not quarantine segment as transfer_failed");
        manager.mutate_session(sid, |s| { if let Some(x) = s.segments.get_mut(&1) { x.next_retry_at = None; } }).await;
    }

    // Phase 3: host is online again. Normal no-progress accounting and final quarantine
    // behavior must be unchanged.
    {
        let mut rt = manager.runtime.write().await;
        let entry = rt.get_mut(host_id).unwrap();
        entry.tracker.success(now_ts());
        entry.tracker.offline_marked_at = None;
        entry.tunnel_state = "connected".into();
    }
    for i in 0..5 {
        manager.process_pull_session(sid).await;
        let s = manager.session_by_id(sid).await.unwrap();
        let seg = s.segments.get(&1).cloned().expect("segment ingested");
        if i < 4 {
            assert_eq!(seg.state, SegmentSyncState::Pending);
            assert_eq!(seg.no_progress_failures, i + 1, "online transfer failures resume normal accounting");
            manager.mutate_session(sid, |s| { if let Some(x) = s.segments.get_mut(&1) { x.next_retry_at = None; } }).await;
        }
    }
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.reason == "transfer_failed").unwrap_or(false) }).await, "after host is online again, real repeated no-progress failures still quarantine");
    let s = manager.session_by_id(sid).await.unwrap();
    assert_eq!(s.segments.get(&1).unwrap().state, SegmentSyncState::MergeFailed);
    assert_eq!(s.segments.get(&1).unwrap().no_progress_failures, 5);
    assert!(agent_source_path(&h, task_id, 1).is_file());

    proxy_handle.abort();
    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 3. Manual recovery after notify failure + ACK retry (source_cleanup_pending)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_recovery_after_notify_failure_completes_and_ack_retry_clears_pending() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-ack-retry-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-ack-retry";
    let now = now_ts();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![ts_meta(1, &fx, now)])], &[(task_id, 1, &fx.bytes)]).await;
    let (proxy_port, ctl, proxy_handle) = start_fault_proxy(h.port).await;
    ctl.fail_report.store(true, Ordering::SeqCst);
    ctl.fail_ack.store(true, Ordering::SeqCst);
    attach_host(&manager, host_id, token, proxy_port).await;

    let sid = "sess-ack-retry";
    let seg = fx_segment(1, task_id, 1, host_id, &fx, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, &fx.bytes).unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(4), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "failed").unwrap_or(false) }).await, "503 report settles as failed");

    // Notification is still failing, but the Agent source is downloadable: manual recovery
    // must not get stuck in `recovering` waiting for the quarantine report.
    let msg = manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap();
    assert!(msg.contains("已开始手动拉回"));
    assert!(wait_for(Duration::from_secs(10), || async { get_review(&manager, &key).await.map(|r| r.status == "recovered").unwrap_or(false) }).await, "manual recovery should complete even when notify failed");
    assert!(wait_for(Duration::from_secs(4), || async { ctl.ack_calls.load(Ordering::SeqCst) >= 1 }).await);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "recovered", "failed ACK must not revert a recovered review or leave it recovering");
    assert_eq!(r.manual_attempts, 1);
    assert!(r.recovered_path.as_deref().map(|p| Path::new(p).is_file()).unwrap_or(false));
    assert!(r.source_cleanup_pending, "ACK 503 must keep source_cleanup_pending for retry");
    assert!(matches!(r.notify_state.as_str(), "failed" | "unsupported"), "notify retry still failing while Agent source remains downloadable");
    let view = agent_view(&h, task_id).await;
    assert!(!view.segments[0].acked, "Agent source must not be marked acked while ACK fails");
    assert!(agent_source_path(&h, task_id, 1).is_file(), "Agent source remains until ACK succeeds");
    assert!(view.segments[0].quarantine.is_none(), "report never reached the Agent (503), so no quarantine record exists yet");

    // Maintenance retries the ACK in the background (still failing) without blocking.
    let t = Instant::now();
    manager.maintain_quarantine_reviews().await;
    assert!(t.elapsed() < Duration::from_millis(400), "maintenance ACK retry must not block the loop");
    assert!(wait_for(Duration::from_secs(3), || async { ctl.ack_calls.load(Ordering::SeqCst) >= 2 }).await, "maintenance should retry failed ACK");
    tokio::time::sleep(Duration::from_millis(120)).await;
    let r = get_review(&manager, &key).await.unwrap();
    assert!(r.source_cleanup_pending);
    assert!(agent_source_path(&h, task_id, 1).is_file());

    // Once the Agent accepts ACK, maintenance clears source_cleanup_pending and the source.
    ctl.fail_ack.store(false, Ordering::SeqCst);
    manager.maintain_quarantine_reviews().await;
    assert!(wait_for(Duration::from_secs(4), || async { get_review(&manager, &key).await.map(|r| !r.source_cleanup_pending).unwrap_or(false) }).await, "ACK retry success must clear source_cleanup_pending");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "recovered");
    assert!(!r.source_cleanup_pending);
    assert!(ctl.ack_calls.load(Ordering::SeqCst) >= 3);
    let view = agent_view(&h, task_id).await;
    assert!(view.segments[0].acked, "ACK must mark Agent segment delivered");
    assert!(!view.segments[0].destroyed);
    assert!(!agent_source_path(&h, task_id, 1).exists(), "ACK must delete Agent source");
    // Manual recovery + ACK also work when the Agent never stored a quarantine record:
    // the segment is simply delivered (acked) like a normal successful pull.
    assert!(view.segments[0].quarantine.is_none());
    // Sidecar is refreshed after ACK success and matches the durable review.
    let sidecar_path = Path::new(r.recovered_path.as_ref().unwrap()).with_extension("json");
    assert!(wait_for(Duration::from_secs(2), || async {
        fs::read(&sidecar_path).ok().and_then(|b| serde_json::from_slice::<QuarantineReview>(&b).ok()).map(|s| s == r).unwrap_or(false)
    }).await, "same-name .json sidecar must be refreshed to the final recovered review state");
    let sidecar: QuarantineReview = serde_json::from_slice(&fs::read(&sidecar_path).unwrap()).unwrap();
    assert_eq!(sidecar, r, "same-name .json sidecar must reflect final recovered review state");
    // Recovered reviews are terminal: no more report retries and no second manual attempt.
    let report_calls = ctl.report_calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(150)).await;
    manager.maintain_quarantine_reviews().await;
    assert_eq!(ctl.report_calls.load(Ordering::SeqCst), report_calls, "resolved review must not notify Agent again");
    assert!(manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));
    assert!(manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));

    proxy_handle.abort();
    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 4. Full pull pipeline: bounded integrity failures -> register_quarantine with .bad
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integrity_failures_quarantine_segment_with_bad_evidence_and_continue_next_segment() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-integrity-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let mut corrupt = fx.bytes.clone();
    corrupt[16] ^= 0xff; // same length, wrong SHA-256 -> integrity failure
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-integrity";
    let now = now_ts();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![ts_meta(1, &fx, now), ts_meta(2, &fx, now)])], &[(task_id, 1, &corrupt), (task_id, 2, &fx.bytes)]).await;
    attach_host(&manager, host_id, token, h.port).await;

    let sid = "sess-integrity";
    let mut sess = session_fixture(sid, task_id, host_id, &base, now - 100, vec![]);
    sess.attempts[0].status = AttemptStatus::Recording;
    sess.attempts[0].final_seq_known = false;
    sess.attempts[0].last_remote_seq = 0;
    manager.sessions.write().await.push(sess);

    for i in 0..3 {
        manager.process_pull_session(sid).await;
        let s = manager.session_by_id(sid).await.unwrap();
        let seg = s.segments.get(&1).cloned().expect("segment 1 ingested");
        if i < 2 {
            assert_eq!(seg.state, SegmentSyncState::Pending);
            assert_eq!(seg.integrity_failures, i + 1, "integrity failure streak increments");
            assert!(seg.next_retry_at.is_some(), "failed verification schedules a bounded retry");
            assert!(s.segments.contains_key(&2), "second segment is ingested for later pull");
            assert_eq!(s.stats.discarded_segments, 0, "not quarantined before final failure");
            assert!(manager.quarantine_reviews().await.is_empty());
            manager.mutate_session(sid, |s| {
                if let Some(x) = s.segments.get_mut(&1) { x.next_retry_at = None; }
            }).await;
        }
    }
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await, "auto quarantine must notify Agent");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert_eq!(r.reason, "integrity_failed");
    assert_eq!(r.auto_attempts, 3);
    assert_eq!(r.integrity_failures, 3);
    assert_eq!(r.no_progress_failures, 0);
    assert_eq!(r.global_seq, 1);
    assert_eq!(r.agent_seq, 1);
    assert_eq!(r.size_bytes, fx.bytes.len() as u64);
    assert_eq!(r.sha256, fx.sha256);
    assert_eq!(r.duration_sec, fx.duration_sec);
    assert_eq!(r.fingerprint, fx.fingerprint);
    assert!(!r.message.is_empty());
    assert!(r.notified_at.is_some());
    let bad_path = PathBuf::from(r.local_bad_path.clone().expect("bad evidence path recorded"));
    assert!(bad_path.is_file(), "corrupt downloaded bytes preserved as .bad evidence");
    assert_eq!(fs::read(&bad_path).unwrap(), corrupt, "evidence is the corrupt downloaded payload, not the Agent source");
    assert!(bad_path.ends_with("quarantine_evidence/test-host-1_task-integrity_1.bad"));
    assert!(!Path::new(&base).join("staging").join("segments").join("seg_000001.bad").exists(), "staging .bad moved to evidence store");
    assert!(!Path::new(&base).join("staging").join("segments").join("seg_000001.part").exists());

    let s = manager.session_by_id(sid).await.unwrap();
    let seg1 = s.segments.get(&1).unwrap();
    assert_eq!(seg1.state, SegmentSyncState::MergeFailed);
    assert!(seg1.remote_acked, "mark_missing marks remote_acked to stop normal ACK retry");
    assert_eq!(seg1.missing_reason.as_deref().map(|x| x.contains("integrity_failed")).unwrap_or(false), true);
    assert_eq!(seg1.integrity_failures, 3);
    assert_eq!(seg1.attempts, 3);
    assert!(s.incomplete);
    assert!(s.missing_segments.iter().any(|m| m.global_seq == 1 && m.reason.contains("integrity_failed")));
    assert_eq!(s.stats.discarded_segments, 1);
    assert_eq!(s.stats.downloaded_segments, 0);
    let seg2 = s.segments.get(&2).unwrap();
    assert_eq!(seg2.state, SegmentSyncState::Pending);
    assert!(!seg2.remote_acked);

    let view = agent_view(&h, task_id).await;
    let a1 = view.segments.iter().find(|x| x.seq == 1).unwrap();
    assert!(!a1.acked && !a1.destroyed, "quarantined Agent source must be preserved, not acked/destroyed");
    let q = a1.quarantine.clone().expect("Agent keeps quarantine info for segment 1");
    assert_eq!(q.state, "pending_review");
    assert_eq!(q.reason, "integrity_failed");
    assert_eq!(q.deadline, r.deadline);
    assert_eq!(q.auto_attempts, 3);
    assert_eq!(q.integrity_failures, 3);
    assert!(agent_source_path(&h, task_id, 1).is_file());
    assert_eq!(fs::read(agent_source_path(&h, task_id, 1)).unwrap(), corrupt);
    let a2 = view.segments.iter().find(|x| x.seq == 2).unwrap();
    assert!(!a2.acked && a2.quarantine.is_none());
    let health = h.state.health().await;
    assert_eq!(health.quarantine_pending_segments, 1);
    assert_eq!(health.quarantine_pending_bytes, fx.bytes.len() as u64);
    assert_eq!(health.quarantine_earliest_deadline, r.deadline);

    // Next pull continues with segment 2; segment 1 stays quarantined.
    manager.process_pull_session(sid).await;
    let s = manager.session_by_id(sid).await.unwrap();
    let seg2 = s.segments.get(&2).unwrap();
    assert_eq!(seg2.state, SegmentSyncState::Verified, "later segment continues after quarantine");
    assert!(seg2.remote_acked);
    assert_eq!(seg2.local_path.as_deref().map(|p| Path::new(p).is_file()).unwrap_or(false), true);
    assert_eq!(s.segments.get(&1).unwrap().state, SegmentSyncState::MergeFailed);
    assert_eq!(s.stats.downloaded_segments, 1);
    assert_eq!(s.stats.discarded_segments, 1);
    let view = agent_view(&h, task_id).await;
    assert!(view.segments.iter().find(|x| x.seq == 2).unwrap().acked);
    assert!(!agent_source_path(&h, task_id, 2).exists());
    assert!(agent_source_path(&h, task_id, 1).is_file(), "quarantined source survives later pull/ACK activity");
    assert_eq!(get_review(&manager, &key).await.unwrap().status, "pending");
    assert!(wait_for(Duration::from_secs(2), || async {
        journal_has_stage(&manager, task_id, "quarantined") && journal_has_stage(&manager, task_id, "quarantine_notified")
    }).await);
    assert!(audit_has_event(&manager, "segment_quarantined_pending_review"));

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 5. Manual recovery happy path: real download -> verify -> save + sidecar -> ACK deletes source
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_recovery_downloads_verifies_saves_sidecar_and_acks_source() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-manual-ok-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-manual-ok";
    let now = now_ts();
    let started_at = now - 2 * 86_400;
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![ts_meta(1, &fx, now)])], &[(task_id, 1, &fx.bytes)]).await;
    attach_host(&manager, host_id, token, h.port).await;

    let sid = "sess-manual-ok";
    let seg = fx_segment(1, task_id, 1, host_id, &fx, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, started_at, vec![seg]));
    let evidence_src = base.join("auto-evidence.bad");
    fs::write(&evidence_src, &fx.bytes).unwrap();
    let message = "连续 3 次校验失败 https://cdn.example/live.m3u8?token=SECRET_TOKEN_ABC";
    manager.register_quarantine(sid, 1, "integrity_failed", message, Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let before = get_review(&manager, &key).await.unwrap();
    let bad_path = PathBuf::from(before.local_bad_path.clone().unwrap());
    assert!(bad_path.is_file());
    assert!(!before.message.contains("SECRET_TOKEN_ABC"));
    assert!(before.message.contains("redacted"));

    let msg = manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap();
    assert!(msg.contains("已开始手动拉回"));
    assert!(wait_for(Duration::from_secs(15), || async { get_review(&manager, &key).await.map(|r| r.status == "recovered" && !r.source_cleanup_pending).unwrap_or(false) }).await, "manual recovery + ACK should finish");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "recovered");
    assert_eq!(r.manual_attempts, 1);
    assert!(r.last_manual_attempt_at.is_some());
    assert!(r.resolved_at.is_some());
    assert_eq!(r.last_error, None);
    assert!(!r.source_cleanup_pending);
    let recovered_path = PathBuf::from(r.recovered_path.clone().expect("recovered_path recorded"));
    assert!(recovered_path.is_file());
    assert_eq!(fs::read(&recovered_path).unwrap(), fx.bytes, "recovered TS must be the verified Agent source bytes");
    assert_eq!(recovered_path.file_name().and_then(|s| s.to_str()), Some("隔离测试_缺段001.ts"));
    let root = state.active_recordings_dir().await;
    let date = DateTime::from_timestamp(started_at, 0).unwrap().with_timezone(&Local).format("%Y-%m-%d").to_string();
    let expected_dir = root
        .join("远程失败文件")
        .join(sanitize_component("test-host", 48))
        .join(sanitize_component(Platform::Bilibili.display_name(), 32))
        .join(sanitize_component("隔离测试主播", 48))
        .join(&date);
    assert_eq!(recovered_path, expected_dir.join("隔离测试_缺段001.ts"), "recovered file must land under 远程失败文件/<host>/<platform>/<anchor>/<date>/");
    let sidecar_path = recovered_path.with_extension("json");
    assert!(sidecar_path.is_file(), "same-name .json sidecar must be written");
    assert!(wait_for(Duration::from_secs(2), || async {
        fs::read(&sidecar_path).ok().and_then(|b| serde_json::from_slice::<QuarantineReview>(&b).ok()).map(|s| s == r).unwrap_or(false)
    }).await, "sidecar should be refreshed after ACK success to match the durable review");
    let sidecar: QuarantineReview = serde_json::from_slice(&fs::read(&sidecar_path).unwrap()).unwrap();
    assert_eq!(sidecar, r, "sidecar content must match the final durable recovered review");
    assert_eq!(sidecar.recovered_path.as_deref(), Some(recovered_path.to_string_lossy().as_ref()));

    // Local evidence cleaned, work file moved, Agent source ACKed and deleted.
    assert!(!bad_path.exists(), "successful recovery must clean local .bad evidence");
    let safe = key.replace(':', "_");
    let part = state.paths.data_dir.join("remote").join("quarantine_work").join(format!("{safe}.part"));
    assert!(!part.exists(), "quarantine work .part must be moved to recovery directory");
    assert!(!agent_source_path(&h, task_id, 1).exists(), "ACK must delete Agent source after recovery");
    let view = agent_view(&h, task_id).await;
    let a1 = &view.segments[0];
    assert!(a1.acked);
    assert!(!a1.destroyed);
    let q = a1.quarantine.clone().unwrap();
    assert_eq!(q.state, "resolved");
    assert_eq!(q.resolution.as_deref(), Some("manual_recovery_acked"));
    assert_eq!(view.segments.len(), 1);
    assert!(h.paths.logs.join("audit.log").exists());
    assert!(fs::read_to_string(h.paths.logs.join("audit.log")).unwrap().contains("APP_QUARANTINED"));

    assert!(journal_has_stage(&manager, task_id, "manual_recovery_started"));
    assert!(journal_has_stage(&manager, task_id, "manual_recovery_saved"));
    assert!(audit_has_event(&manager, "segment_quarantined_pending_review"));
    // Terminal after recovery.
    assert!(manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));
    assert!(manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));
    assert_eq!(get_review(&manager, &key).await.unwrap().status, "recovered");

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 6. Manual raw rescue: evidence-matched corrupt original is saved unverified,
//    source/evidence are retained until explicit cleanup confirmation.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_raw_evidence_matched_saves_unverified_and_waits_for_cleanup_confirmation() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-manual-raw-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let mut corrupt = fx.bytes.clone();
    corrupt[32] ^= 0xff; // metadata expects the good TS, but the quarantined original is corrupt
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-manual-raw";
    let now = now_ts();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![ts_meta(1, &fx, now)])], &[(task_id, 1, &corrupt)]).await;
    attach_host(&manager, host_id, token, h.port).await;

    let sid = "sess-manual-raw";
    let seg = fx_segment(1, task_id, 1, host_id, &fx, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    let evidence_src = base.join("auto-evidence.bad");
    fs::write(&evidence_src, &corrupt).unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let before = get_review(&manager, &key).await.unwrap();
    let bad_path = PathBuf::from(before.local_bad_path.clone().unwrap());
    let corrupt_sha = crate::remote::merge::sha256_file(&bad_path).await.unwrap();
    assert_eq!(before.evidence_sha256.as_deref(), Some(corrupt_sha.as_str()), "quarantine must store the actual .bad SHA-256");
    assert_eq!(before.evidence_size, Some(corrupt.len() as u64));

    manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap();
    assert!(wait_for(Duration::from_secs(15), || async {
        get_review(&manager, &key).await.map(|r| r.status == "recovered" && r.cleanup_awaiting_confirm).unwrap_or(false)
    }).await, "manual raw recovery should save even though strict Agent metadata verification fails");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.recovery_mode.as_deref(), Some("manual_raw_evidence_matched"));
    assert!(r.raw_unverified);
    assert_eq!(r.evidence_matches, Some(true));
    assert!(r.cleanup_awaiting_confirm);
    assert!(!r.source_cleanup_pending, "raw save must wait for confirmation instead of auto ACK");
    assert_eq!(r.evidence_sha256.as_deref(), Some(corrupt_sha.as_str()));
    assert_eq!(r.recovered_sha256.as_deref(), Some(corrupt_sha.as_str()));
    assert_eq!(r.recovered_size, Some(corrupt.len() as u64));
    let recovered_path = PathBuf::from(r.recovered_path.clone().unwrap());
    assert_eq!(fs::read(&recovered_path).unwrap(), corrupt, "raw rescue must save the original downloaded bytes");
    let sidecar_path = recovered_path.with_extension("json");
    assert!(wait_for(Duration::from_secs(2), || async {
        fs::read(&sidecar_path).ok().and_then(|b| serde_json::from_slice::<QuarantineReview>(&b).ok()).map(|s| s == r).unwrap_or(false)
    }).await, "sidecar must describe raw unverified retention and pending cleanup");
    assert!(bad_path.is_file(), "original .bad evidence must remain after raw save");
    assert_eq!(fs::read(&bad_path).unwrap(), corrupt);
    let view = agent_view(&h, task_id).await;
    assert!(!view.segments[0].acked, "raw save must not ACK/delete Agent source before cleanup confirmation");
    assert_eq!(view.segments[0].quarantine.as_ref().unwrap().state, "pending_review");
    assert!(agent_source_path(&h, task_id, 1).is_file());
    assert!(journal_has_stage(&manager, task_id, "manual_recovery_saved"));
    assert!(!journal_has_stage(&manager, task_id, "manual_recovery_failed"));
    assert!(manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));

    // Not yet due: maintenance must not silently clean before confirmation/deadline.
    manager.maintain_quarantine_reviews().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(agent_source_path(&h, task_id, 1).is_file());
    assert!(bad_path.is_file());

    let msg = manager.confirm_quarantine_cleanup(host_id, task_id, 1).await.unwrap();
    assert!(msg.contains("确认清理"));
    assert!(wait_for(Duration::from_secs(8), || async {
        get_review(&manager, &key).await.map(|r| r.status == "recovered" && !r.cleanup_awaiting_confirm && !r.source_cleanup_pending).unwrap_or(false) && !bad_path.exists()
    }).await, "confirmed cleanup must ACK Agent and finish");
    let r = get_review(&manager, &key).await.unwrap();
    assert!(r.cleanup_confirmed_at.is_some());
    assert!(!bad_path.exists(), "confirmed cleanup removes .bad evidence after ACK succeeds");
    assert!(recovered_path.is_file(), "saved raw .ts must never be deleted by cleanup");
    assert_eq!(fs::read(&recovered_path).unwrap(), corrupt);
    let view = agent_view(&h, task_id).await;
    assert!(view.segments[0].acked);
    assert!(!agent_source_path(&h, task_id, 1).exists());
    assert_eq!(view.segments[0].quarantine.as_ref().unwrap().resolution.as_deref(), Some("manual_recovery_acked"));
    assert!(wait_for(Duration::from_secs(2), || async {
        fs::read(&sidecar_path).ok().and_then(|b| serde_json::from_slice::<QuarantineReview>(&b).ok()).map(|s| s == r).unwrap_or(false)
    }).await, "sidecar must be refreshed after confirmed cleanup");
    assert!(journal_has_stage(&manager, task_id, "manual_raw_cleanup_confirmed"));

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 6b. Evidence mismatch is blocked by default, original evidence is preserved,
//     and an explicit override can save the current download as forced raw.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_raw_mismatch_blocks_by_default_and_explicit_override_saves_current_download() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-manual-mismatch-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let current = b"current-agent-source-different-from-old-evidence".to_vec();
    let old_evidence = b"old-isolated-evidence-bytes".to_vec();
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-manual-mismatch";
    let now = now_ts();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![ts_meta(1, &fx, now)])], &[(task_id, 1, &current)]).await;
    attach_host(&manager, host_id, token, h.port).await;
    let sid = "sess-manual-mismatch";
    let seg = fx_segment(1, task_id, 1, host_id, &fx, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    let evidence_src = base.join("auto-evidence.bad");
    fs::write(&evidence_src, &old_evidence).unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let bad_path = PathBuf::from(get_review(&manager, &key).await.unwrap().local_bad_path.unwrap());
    let old_sha = crate::remote::merge::sha256_file(&bad_path).await.unwrap();
    let current_sha = {
        let p = base.join("current-sha.bin"); fs::write(&p, &current).unwrap();
        crate::remote::merge::sha256_file(&p).await.unwrap()
    };

    manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap();
    assert!(wait_for(Duration::from_secs(10), || async {
        get_review(&manager, &key).await.map(|r| r.status == "pending" && r.raw_download_matches_evidence == Some(false) && r.raw_download_path.is_some()).unwrap_or(false)
    }).await, "mismatching evidence must return to pending with a retained candidate download");
    let r = get_review(&manager, &key).await.unwrap();
    assert!(r.last_error.as_deref().unwrap_or("").contains("SHA-256 不一致"), "last_error: {:?}", r.last_error);
    assert_eq!(r.recovered_path, None);
    assert_eq!(r.resolved_at, None);
    assert!(!r.cleanup_awaiting_confirm);
    assert!(!r.source_cleanup_pending);
    assert_eq!(r.raw_download_sha256.as_deref(), Some(current_sha.as_str()));
    assert_eq!(r.raw_download_size, Some(current.len() as u64));
    let raw_path = PathBuf::from(r.raw_download_path.clone().unwrap());
    assert!(raw_path.is_file());
    assert_eq!(fs::read(&raw_path).unwrap(), current);
    assert_eq!(fs::read(&bad_path).unwrap(), old_evidence, "default mismatch must never overwrite original evidence");
    assert_eq!(r.evidence_sha256.as_deref(), Some(old_sha.as_str()));
    assert_eq!(r.local_bad_path.as_deref(), Some(bad_path.to_string_lossy().as_ref()));
    assert!(!journal_has_stage(&manager, task_id, "manual_recovery_saved"));
    let view = agent_view(&h, task_id).await;
    assert!(!view.segments[0].acked);
    assert!(agent_source_path(&h, task_id, 1).is_file());

    let msg = manager.force_save_manual_raw(host_id, task_id, 1).await.unwrap();
    assert!(msg.contains("强制") || msg.contains("原始"));
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "recovered");
    assert_eq!(r.recovery_mode.as_deref(), Some("manual_raw_forced"));
    assert!(r.raw_unverified);
    assert_eq!(r.evidence_matches, Some(false));
    assert!(r.cleanup_awaiting_confirm);
    assert!(!r.source_cleanup_pending);
    assert_eq!(r.recovered_sha256.as_deref(), Some(current_sha.as_str()));
    let recovered_path = PathBuf::from(r.recovered_path.clone().unwrap());
    assert_eq!(fs::read(&recovered_path).unwrap(), current, "forced save stores the current download, not old evidence");
    assert!(!raw_path.exists(), "candidate work file moves to final raw target");
    assert!(bad_path.is_file(), "old evidence remains after forced save until cleanup");
    assert_eq!(fs::read(&bad_path).unwrap(), old_evidence);
    let sidecar: QuarantineReview = serde_json::from_slice(&fs::read(recovered_path.with_extension("json")).unwrap()).unwrap();
    assert_eq!(sidecar, r);
    let view = agent_view(&h, task_id).await;
    assert!(!view.segments[0].acked);
    assert!(agent_source_path(&h, task_id, 1).is_file());

    manager.confirm_quarantine_cleanup(host_id, task_id, 1).await.unwrap();
    assert!(wait_for(Duration::from_secs(8), || async {
        get_review(&manager, &key).await.map(|r| r.status == "recovered" && !r.cleanup_awaiting_confirm && !r.source_cleanup_pending).unwrap_or(false) && !bad_path.exists()
    }).await);
    assert!(!bad_path.exists());
    assert!(recovered_path.is_file());
    assert!(!agent_source_path(&h, task_id, 1).exists());

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 6c. No .bad evidence: raw save is allowed with explicit unverified marker;
//     if the user never confirms cleanup, the original deadline triggers auto cleanup.
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_raw_without_evidence_is_marked_and_falls_back_to_auto_cleanup_at_deadline() {
    let base = std::env::temp_dir().join(format!("lr-q-manual-noevidence-{}", uuid::Uuid::new_v4().simple()));
    let source = b"raw-bytes-without-evidence".to_vec();
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-manual-noevidence";
    let now = now_ts();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![dummy_meta(1, &source, now)])], &[(task_id, 1, &source)]).await;
    attach_host(&manager, host_id, token, h.port).await;
    let sid = "sess-manual-noevidence";
    let seg = dummy_segment(1, task_id, 1, host_id, &source, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    manager.register_quarantine(sid, 1, "transfer_failed", "no progress", None).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let before = get_review(&manager, &key).await.unwrap();
    assert_eq!(before.local_bad_path, None);
    assert_eq!(before.evidence_sha256, None);

    manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap();
    assert!(wait_for(Duration::from_secs(10), || async {
        get_review(&manager, &key).await.map(|r| r.status == "recovered" && r.cleanup_awaiting_confirm).unwrap_or(false)
    }).await);
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.recovery_mode.as_deref(), Some("manual_raw_no_evidence"));
    assert!(r.raw_unverified);
    assert_eq!(r.evidence_matches, None);
    assert_eq!(r.evidence_sha256, None);
    assert!(r.recovered_sha256.is_some());
    assert_eq!(r.recovered_size, Some(source.len() as u64));
    let recovered_path = PathBuf::from(r.recovered_path.clone().unwrap());
    assert_eq!(fs::read(&recovered_path).unwrap(), source);
    assert!(!r.source_cleanup_pending);
    assert!(agent_source_path(&h, task_id, 1).is_file(), "source must be kept until confirmation/deadline");
    let view = agent_view(&h, task_id).await;
    assert!(!view.segments[0].acked);

    // Simulate the original quarantine retention deadline passing without user confirmation.
    {
        let mut all = manager.quarantine_reviews.write().await;
        let item = all.iter_mut().find(|x| x.key == key).unwrap();
        item.deadline = now_ts() - 1;
        let snap = all.clone(); drop(all);
        manager.store.save_quarantine_reviews(&snap).unwrap();
    }
    manager.maintain_quarantine_reviews().await;
    assert!(wait_for(Duration::from_secs(8), || async {
        get_review(&manager, &key).await.map(|r| r.status == "recovered" && !r.cleanup_awaiting_confirm && !r.source_cleanup_pending).unwrap_or(false)
    }).await, "deadline fallback must clean source and evidence when user never confirms");
    let r = get_review(&manager, &key).await.unwrap();
    assert!(r.cleanup_confirmed_at.is_some());
    assert!(recovered_path.is_file(), "saved raw file must remain after automatic cleanup");
    let view = agent_view(&h, task_id).await;
    assert!(view.segments[0].acked);
    assert!(!agent_source_path(&h, task_id, 1).exists());
    assert!(journal_has_stage(&manager, task_id, "manual_raw_cleanup_auto_due"));

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 7. User destroy: only selected segment, sibling kept, local .bad cleaned
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn destroy_only_selected_quarantined_segment_cleans_bad_and_keeps_sibling_source() {
    let base = std::env::temp_dir().join(format!("lr-q-destroy-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-destroy";
    let now = now_ts();
    let src1 = b"segment-one-source".to_vec();
    let src2 = b"segment-two-source".to_vec();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![dummy_meta(1, &src1, now), dummy_meta(2, &src2, now)])], &[(task_id, 1, &src1), (task_id, 2, &src2)]).await;
    attach_host(&manager, host_id, token, h.port).await;

    let sid = "sess-destroy";
    let seg1 = dummy_segment(1, task_id, 1, host_id, &src1, SegmentSyncState::MergeFailed);
    let seg2 = dummy_segment(2, task_id, 2, host_id, &src2, SegmentSyncState::Pending);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg1, seg2]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, b"bad-evidence-for-destroy").unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let bad_path = PathBuf::from(get_review(&manager, &key).await.unwrap().local_bad_path.unwrap());
    assert!(bad_path.is_file());

    let msg = manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap();
    assert!(msg.contains("已销毁隔离分段 #1"), "message: {msg}");
    assert!(msg.contains(&format!("释放 {} 字节", src1.len())), "message: {msg}");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "destroyed");
    assert!(r.resolved_at.is_some());
    assert!(!r.source_cleanup_pending);
    assert!(!bad_path.exists(), "successful destroy must clean local .bad evidence");

    let view = agent_view(&h, task_id).await;
    let a1 = view.segments.iter().find(|x| x.seq == 1).unwrap();
    assert!(a1.destroyed, "selected Agent segment must be destroyed");
    assert!(!a1.acked, "destroy must never masquerade as delivery ACK");
    assert_eq!(a1.destroy_reason.as_deref(), Some("user_quarantine_destroy"));
    let q = a1.quarantine.clone().unwrap();
    assert_eq!(q.state, "resolved");
    assert_eq!(q.resolution.as_deref(), Some("user_quarantine_destroy"));
    assert!(!agent_source_path(&h, task_id, 1).exists(), "destroyed segment source removed");
    let a2 = view.segments.iter().find(|x| x.seq == 2).unwrap();
    assert!(!a2.destroyed && !a2.acked, "sibling segment must be preserved");
    assert!(a2.quarantine.is_none());
    assert_eq!(fs::read(agent_source_path(&h, task_id, 2)).unwrap(), src2, "sibling Agent source bytes untouched");

    let s = manager.session_by_id(sid).await.unwrap();
    let s1 = s.segments.get(&1).unwrap();
    assert_eq!(s1.state, SegmentSyncState::MergeFailed);
    assert!(s1.remote_acked);
    let s2 = s.segments.get(&2).unwrap();
    assert_eq!(s2.state, SegmentSyncState::Pending, "destroying quarantined segment must not touch sibling session state");
    assert!(!s2.remote_acked);
    assert_eq!(s.stats.discarded_segments, 0, "destroy alone must not change session discard counters");
    assert!(audit_has_event(&manager, "user_quarantine_destroyed"));
    let audit = read_audit(&manager);
    let destroy_event = audit.iter().rev().find(|v| v.get("event").and_then(|e| e.as_str()) == Some("user_quarantine_destroyed")).unwrap();
    assert_eq!(destroy_event["segment"], 1);
    assert_eq!(destroy_event["bytes"], src1.len() as u64);
    assert!(fs::read_to_string(h.paths.logs.join("audit.log")).unwrap().contains("QUARANTINE_DESTROYED task=task-destroy segment=1 reason=user_quarantine_destroy"));
    assert!(journal_has_stage(&manager, task_id, "quarantine_destroyed"));
    // Second action is rejected, Agent sibling still intact.
    assert!(manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));
    assert!(manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err().contains("已经处理完成"));
    assert!(agent_source_path(&h, task_id, 2).is_file());

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 8. Old Agent: 404/405 report -> unsupported (terminal, no retry); destroy stays safe
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_agent_notify_marks_unsupported_without_retry_and_destroy_stays_pending() {
    let base = std::env::temp_dir().join(format!("lr-q-old-agent-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-old-agent";
    let fake = spawn_fake_agent(FakeBehavior::OldAgent405).await;
    attach_host(&manager, host_id, token, fake.port).await;
    let now = now_ts();
    let sid = "sess-old-agent";
    let src = b"old-agent-source".to_vec();
    let seg = dummy_segment(1, task_id, 1, host_id, &src, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, b"old-agent-bad").unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "unsupported").unwrap_or(false) }).await, "405 report route must be marked unsupported");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.notify_state, "unsupported");
    assert_eq!(r.status, "pending");
    assert_eq!(r.notified_at, None);
    assert_eq!(r.deadline, r.quarantined_at + QUARANTINE_REVIEW_DAYS * 86_400, "unsupported notify keeps controller deadline");
    assert_eq!(fake.counters.reports.load(Ordering::SeqCst), 1);
    let bad_path = PathBuf::from(r.local_bad_path.clone().unwrap());
    assert!(bad_path.is_file());
    // `unsupported` is terminal: neither maintenance (even with initial 0 timestamp) nor a
    // direct retry may hammer the old Agent again.
    {
        let mut all = manager.quarantine_reviews.write().await;
        all.iter_mut().find(|x| x.key == key).unwrap().last_notify_attempt_at = 0;
    }
    manager.maintain_quarantine_reviews().await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.notify_state, "unsupported");
    assert_eq!(r.last_notify_attempt_at, 0, "unsupported reviews must not be retried by maintenance");
    assert!(!manager.try_notify_quarantine(&key).await);
    assert_eq!(fake.counters.reports.load(Ordering::SeqCst), 1, "no further report requests to old Agent");
    // Destroy on an old Agent cannot selectively delete one segment: return a clear error,
    // keep the review pending and local evidence intact, never fall back to task-wide destroy.
    let err = manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap_err();
    assert!(err.contains("旧版 Agent"), "old Agent destroy error should explain compatibility: {err}");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert!(bad_path.is_file(), "failed old-Agent destroy must keep local evidence for later retry/expiry");
    assert_eq!(fake.counters.destroys.load(Ordering::SeqCst), 1);
    assert!(fake.counters.acks.load(Ordering::SeqCst) == 0);
    assert!(!audit_has_event(&manager, "user_quarantine_destroyed"));

    fake.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 9. Missing / already-gone Agent segments: terminal notify + idempotent destroy/ACK cleanup
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_or_already_destroyed_agent_segments_are_terminal_and_cleanup_handles_404() {
    let base = std::env::temp_dir().join(format!("lr-q-gone-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let now = now_ts();

    // Agent has one task whose segment is already destroyed (e.g. auto-expired before the
    // controller's quarantine report arrived) and no record of `missing-task-1`.
    let mut gone_meta = dummy_meta(1, b"gone-source", now);
    gone_meta.destroyed = true;
    gone_meta.destroy_reason = Some("auto_expired".into());
    let mut gone_meta_410 = dummy_meta(1, b"gone-source-410", now);
    gone_meta_410.destroyed = true;
    gone_meta_410.destroy_reason = Some("auto_expired".into());
    let h = start_agent(&base, token, 7, vec![ended_task("task-gone", now, vec![gone_meta]), ended_task("task-ack-gone", now, vec![gone_meta_410])], &[]).await;
    attach_host(&manager, host_id, token, h.port).await;

    // --- A. Report gets 404 not_found -> unsupported; destroy gets 404 not_found -> already gone.
    let sid_a = "sess-gone-a";
    let seg_a = dummy_segment(1, "missing-task-1", 1, host_id, b"missing-src", SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid_a, "missing-task-1", host_id, &base, now - 100, vec![seg_a]));
    let ev_a = base.join("evidence-a.bad");
    fs::write(&ev_a, b"bad-a").unwrap();
    manager.register_quarantine(sid_a, 1, "integrity_failed", "missing task", Some(&ev_a)).await;
    let key_a = review_key(host_id, "missing-task-1", 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key_a).await.map(|r| r.notify_state == "unsupported").unwrap_or(false) }).await, "Agent 404 not_found must be terminal unsupported");
    let r = get_review(&manager, &key_a).await.unwrap();
    assert_eq!(r.status, "pending");
    assert_eq!(r.notified_at, None);
    let bad_a = PathBuf::from(r.local_bad_path.clone().unwrap());
    assert!(bad_a.is_file());
    {
        let mut all = manager.quarantine_reviews.write().await;
        all.iter_mut().find(|x| x.key == key_a).unwrap().last_notify_attempt_at = 0;
    }
    manager.maintain_quarantine_reviews().await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(get_review(&manager, &key_a).await.unwrap().last_notify_attempt_at, 0, "404 terminal notify must not be retried");
    let msg = manager.destroy_quarantine_review(host_id, "missing-task-1", 1).await.unwrap();
    assert!(msg.contains("已不存在"), "message: {msg}");
    let r = get_review(&manager, &key_a).await.unwrap();
    assert_eq!(r.status, "destroyed");
    assert!(r.resolved_at.is_some());
    assert!(!bad_a.exists(), "already-gone destroy cleans local evidence");
    let audit = read_audit(&manager);
    let ev = audit.iter().rev().find(|v| v.get("event").and_then(|e| e.as_str()) == Some("user_quarantine_destroyed")).unwrap();
    assert_eq!(ev["already_gone"], true);

    // --- B. Report gets 409 destroyed -> terminal unsupported (not endless failed retry).
    let sid_b = "sess-gone-b";
    let seg_b = dummy_segment(1, "task-gone", 1, host_id, b"gone-src", SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid_b, "task-gone", host_id, &base, now - 100, vec![seg_b]));
    let ev_b = base.join("evidence-b.bad");
    fs::write(&ev_b, b"bad-b").unwrap();
    manager.register_quarantine(sid_b, 1, "integrity_failed", "already destroyed", Some(&ev_b)).await;
    let key_b = review_key(host_id, "task-gone", 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key_b).await.map(|r| r.notify_state == "unsupported").unwrap_or(false) }).await, "409 destroyed must be terminal unsupported, not failed retry loop");
    let r = get_review(&manager, &key_b).await.unwrap();
    assert_eq!(r.status, "pending");
    assert_eq!(r.notified_at, None);
    let bad_b = PathBuf::from(r.local_bad_path.clone().unwrap());
    {
        let mut all = manager.quarantine_reviews.write().await;
        all.iter_mut().find(|x| x.key == key_b).unwrap().last_notify_attempt_at = 0;
    }
    manager.maintain_quarantine_reviews().await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let r = get_review(&manager, &key_b).await.unwrap();
    assert_eq!(r.notify_state, "unsupported");
    assert_eq!(r.last_notify_attempt_at, 0, "409 terminal notify must not be retried");
    // Destroy sees 409 not_quarantined, checks the Agent task view, confirms the segment is
    // already destroyed, and resolves locally without touching anything else.
    let msg = manager.destroy_quarantine_review(host_id, "task-gone", 1).await.unwrap();
    assert!(msg.contains("已不存在"), "message: {msg}");
    assert_eq!(get_review(&manager, &key_b).await.unwrap().status, "destroyed");
    assert!(!bad_b.exists());
    let view = agent_view(&h, "task-gone").await;
    assert!(view.segments[0].destroyed);
    assert_eq!(view.segments[0].destroy_reason.as_deref(), Some("auto_expired"), "controller must not rewrite Agent's existing destroy reason");

    // --- C. Post-recovery ACK cleanup treats 404 (task pruned) and 410 (already destroyed) as done.
    let mut r404 = sample_review(host_id, "missing-task-2", 1, "recovered", now);
    r404.source_cleanup_pending = true;
    r404.resolved_at = Some(now);
    let rec404 = base.join("recordings").join("远程失败文件").join("r404.ts");
    fs::create_dir_all(rec404.parent().unwrap()).unwrap();
    fs::write(&rec404, b"recovered-404").unwrap();
    r404.recovered_path = Some(rec404.display().to_string());
    let mut r410 = sample_review(host_id, "task-ack-gone", 1, "recovered", now);
    r410.source_cleanup_pending = true;
    r410.resolved_at = Some(now);
    let rec410 = base.join("recordings").join("远程失败文件").join("r410.ts");
    fs::write(&rec410, b"recovered-410").unwrap();
    r410.recovered_path = Some(rec410.display().to_string());
    {
        let mut all = manager.quarantine_reviews.write().await;
        all.push(r404.clone());
        all.push(r410.clone());
    }
    manager.maintain_quarantine_reviews().await;
    assert!(wait_for(Duration::from_secs(5), || async {
        let all = manager.quarantine_reviews().await;
        all.iter().find(|x| x.key == r404.key).map(|x| !x.source_cleanup_pending).unwrap_or(false)
            && all.iter().find(|x| x.key == r410.key).map(|x| !x.source_cleanup_pending).unwrap_or(false)
    }).await, "ACK cleanup must treat 404 not_found and 410 as already cleaned");
    assert!(rec404.is_file() && rec410.is_file(), "ACK cleanup must not delete recovered TS files");
    assert!(journal_has_stage(&manager, "missing-task-1", "quarantine_destroyed"));
    assert!(journal_has_stage(&manager, "task-gone", "quarantine_destroyed"));

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 10. Destroy syncs a previously failed protection report before selective destroy
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn destroy_syncs_failed_notification_before_selective_destroy() {
    let base = std::env::temp_dir().join(format!("lr-q-destroy-sync-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-destroy-sync";
    let now = now_ts();
    let src = b"destroy-sync-source".to_vec();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![dummy_meta(1, &src, now)])], &[(task_id, 1, &src)]).await;
    let (proxy_port, ctl, proxy_handle) = start_fault_proxy(h.port).await;
    ctl.fail_report.store(true, Ordering::SeqCst);
    attach_host(&manager, host_id, token, proxy_port).await;

    let sid = "sess-destroy-sync";
    let seg = dummy_segment(1, task_id, 1, host_id, &src, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, b"bad-evidence").unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(4), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "failed").unwrap_or(false) }).await);
    let bad_path = PathBuf::from(get_review(&manager, &key).await.unwrap().local_bad_path.unwrap());
    assert!(agent_view(&h, task_id).await.segments[0].quarantine.is_none());
    ctl.fail_report.store(false, Ordering::SeqCst);

    // Destroy first synchronizes the failed report; the Agent then knows the quarantine
    // and accepts the selective destroy instead of returning 409 not_quarantined.
    let msg = manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap();
    assert!(msg.contains("已销毁隔离分段 #1"), "message: {msg}");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "destroyed");
    assert_eq!(r.notify_state, "confirmed", "destroy must sync a failed report before destroying");
    assert!(r.notified_at.is_some());
    assert!(!bad_path.exists());
    let view = agent_view(&h, task_id).await;
    let a1 = &view.segments[0];
    assert!(a1.destroyed && !a1.acked);
    assert_eq!(a1.destroy_reason.as_deref(), Some("user_quarantine_destroy"));
    let q = a1.quarantine.clone().expect("report must have reached Agent before destroy");
    assert_eq!(q.state, "resolved");
    assert_eq!(q.resolution.as_deref(), Some("user_quarantine_destroy"));
    assert!(!agent_source_path(&h, task_id, 1).exists());
    assert!(ctl.report_calls.load(Ordering::SeqCst) >= 2, "destroy should retry the failed report");
    assert!(fs::read_to_string(h.paths.logs.join("audit.log")).unwrap().contains("QUARANTINE_DESTROYED"));

    proxy_handle.abort();
    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 11. Expiry: controller cleans local evidence when the Agent deadline is due
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_quarantine_review_cleans_local_evidence_on_maintenance() {
    let base = std::env::temp_dir().join(format!("lr-q-expire-local-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-expire-local";
    let now = now_ts();
    let past_deadline = now - 5;
    let fake = spawn_fake_agent(FakeBehavior::ReportPastDeadline(past_deadline)).await;
    attach_host(&manager, host_id, token, fake.port).await;
    let sid = "sess-expire-local";
    let seg = dummy_segment(1, task_id, 1, host_id, b"expired-source", SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 8 * 86_400, vec![seg]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, b"expired-bad-evidence").unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.deadline, past_deadline, "controller adopts Agent's due deadline");
    assert_eq!(r.status, "pending", "expiry happens in maintenance, not in register");
    let bad_path = PathBuf::from(r.local_bad_path.clone().unwrap());
    assert!(bad_path.is_file());

    manager.maintain_quarantine_reviews().await;
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "expired");
    assert!(r.resolved_at.is_some());
    assert!(!r.source_cleanup_pending);
    assert!(!bad_path.exists(), "expired review must clean local .bad evidence");
    let audit = read_audit(&manager);
    let ev = audit.iter().rev().find(|v| v.get("event").and_then(|e| e.as_str()) == Some("quarantine_review_expired")).unwrap();
    assert_eq!(ev["task_id"], task_id);
    assert_eq!(ev["segment"], 1);
    assert!(journal_has_stage(&manager, task_id, "quarantine_expired"));
    // Resolved history is kept for 30 days, and a second maintenance tick is a no-op.
    assert_eq!(manager.quarantine_reviews().await.len(), 1);
    let resolved_at = r.resolved_at;
    manager.maintain_quarantine_reviews().await;
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "expired");
    assert_eq!(r.resolved_at, resolved_at);
    assert!(manager.store.load_quarantine_reviews().iter().any(|x| x.key == key && x.status == "expired"));

    fake.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 12. Stale `recovering` (crashed worker): reset for retry, or expired when overdue
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_recovering_is_reset_or_expired_by_maintenance_and_can_retry_with_resume() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-q-stale-recovering-{}", uuid::Uuid::new_v4().simple()));
    let fx = tiny_ts(&base, "good").await;
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let now = now_ts();
    let task_resume = "task-stale-resume";
    let task_overdue = "task-stale-overdue";
    let overdue_src = b"overdue-source-bytes".to_vec();
    let h = start_agent(
        &base,
        token,
        7,
        vec![
            ended_task(task_resume, now, vec![ts_meta(1, &fx, now)]),
            ended_task(task_overdue, now, vec![dummy_meta(1, &overdue_src, now)]),
        ],
        &[(task_resume, 1, &fx.bytes), (task_overdue, 1, &overdue_src)],
    ).await;
    attach_host(&manager, host_id, token, h.port).await;

    let sid1 = "sess-stale-resume";
    let seg1 = fx_segment(1, task_resume, 1, host_id, &fx, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid1, task_resume, host_id, &base, now - 100, vec![seg1]));
    let sid2 = "sess-stale-overdue";
    let seg2 = dummy_segment(1, task_overdue, 1, host_id, &overdue_src, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid2, task_overdue, host_id, &base, now - 100, vec![seg2]));
    let ev1 = base.join("evidence-resume.bad");
    fs::write(&ev1, &fx.bytes).unwrap();
    let ev2 = base.join("evidence-overdue.bad");
    fs::write(&ev2, b"bad-overdue").unwrap();
    manager.register_quarantine(sid1, 1, "integrity_failed", "resume me", Some(&ev1)).await;
    manager.register_quarantine(sid2, 1, "integrity_failed", "overdue", Some(&ev2)).await;
    let key1 = review_key(host_id, task_resume, 1);
    let key2 = review_key(host_id, task_overdue, 1);
    assert!(wait_for(Duration::from_secs(5), || async {
        let a = get_review(&manager, &key1).await.map(|r| r.notify_state == "confirmed").unwrap_or(false);
        let b = get_review(&manager, &key2).await.map(|r| r.notify_state == "confirmed").unwrap_or(false);
        a && b
    }).await);
    let bad1 = PathBuf::from(get_review(&manager, &key1).await.unwrap().local_bad_path.unwrap());
    let bad2 = PathBuf::from(get_review(&manager, &key2).await.unwrap().local_bad_path.unwrap());
    // Simulate a crashed manual recovery: state persisted as recovering, stale timestamp,
    // and for review 1 a partially downloaded work file that should be resumed on retry.
    let safe1 = key1.replace(':', "_");
    let work = state.paths.data_dir.join("remote").join("quarantine_work");
    fs::create_dir_all(&work).unwrap();
    let part1 = work.join(format!("{safe1}.part"));
    fs::write(&part1, &fx.bytes[..128.min(fx.bytes.len())]).unwrap();
    {
        let mut all = manager.quarantine_reviews.write().await;
        for r in all.iter_mut() {
            if r.key == key1 || r.key == key2 {
                r.status = "recovering".into();
                r.manual_attempts = 1;
                r.last_manual_attempt_at = Some(now - 3600);
                r.last_error = None;
            }
            if r.key == key2 { r.deadline = now - 1; }
        }
        let snapshot = all.clone();
        drop(all);
        manager.store.save_quarantine_reviews(&snapshot).unwrap();
    }
    // While a fresh recovery is genuinely running, user actions must be rejected.
    assert!(manager.destroy_quarantine_review(host_id, task_overdue, 1).await.unwrap_err().contains("正在手动拉回"));

    manager.maintain_quarantine_reviews().await;
    let r1 = get_review(&manager, &key1).await.unwrap();
    assert_eq!(r1.status, "pending", "stale recovering must be reset to pending");
    assert!(r1.last_error.as_deref().unwrap_or("").contains("中断"), "last_error: {:?}", r1.last_error);
    assert_eq!(r1.manual_attempts, 1, "reset keeps attempt history");
    assert!(bad1.is_file(), "resetting a stale recovering review must keep local evidence for retry");
    assert!(agent_source_path(&h, task_resume, 1).is_file());
    assert!(journal_has_stage(&manager, task_resume, "manual_recovery_interrupted"));
    let r2 = get_review(&manager, &key2).await.unwrap();
    assert_eq!(r2.status, "expired", "stale recovering past its deadline must expire, not stick forever");
    assert!(r2.resolved_at.is_some());
    assert!(!bad2.exists(), "expired stale recovering review cleans local .bad evidence");
    assert!(journal_has_stage(&manager, task_overdue, "quarantine_expired"));
    assert!(agent_source_path(&h, task_overdue, 1).is_file(), "controller expiry leaves Agent-side cleanup to Agent's own expiry scan");

    // After the reset, the same review is actionable again; the leftover .part is resumed
    // via HTTP Range and the recovered file is verified against the full Agent metadata.
    let msg = manager.start_manual_quarantine_pull(host_id, task_resume, 1).await.unwrap();
    assert!(msg.contains("已开始手动拉回"));
    assert!(wait_for(Duration::from_secs(15), || async { get_review(&manager, &key1).await.map(|r| r.status == "recovered" && !r.source_cleanup_pending).unwrap_or(false) }).await, "reset review must be retryable and complete");
    let r1 = get_review(&manager, &key1).await.unwrap();
    assert_eq!(r1.manual_attempts, 2);
    assert_eq!(r1.last_error, None);
    let recovered = PathBuf::from(r1.recovered_path.clone().unwrap());
    assert_eq!(fs::read(&recovered).unwrap(), fx.bytes, "resumed download + verification must yield full good TS");
    assert!(!part1.exists());
    assert!(!bad1.exists());
    let view = agent_view(&h, task_resume).await;
    assert!(view.segments[0].acked);
    assert!(!agent_source_path(&h, task_resume, 1).exists());

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 13. Controller restart resets persisted `recovering` to pending
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovering_review_resets_to_pending_after_controller_restart() {
    let base = std::env::temp_dir().join(format!("lr-q-restart-{}", uuid::Uuid::new_v4().simple()));
    let paths = test_paths(&base);
    let store = RemoteStore::load_or_create(&paths).unwrap();
    let now = now_ts();
    let bad = base.join("appdata").join("remote").join("quarantine_evidence").join("test-host-1_task-restart_1.bad");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, b"restart-bad-evidence").unwrap();
    let mut persisted = sample_review("test-host-1", "task-restart", 1, "recovering", now);
    persisted.manual_attempts = 2;
    persisted.last_manual_attempt_at = Some(now - 5);
    persisted.local_bad_path = Some(bad.display().to_string());
    persisted.deadline = now + 6 * 86_400;
    let deadline = persisted.deadline;
    store.save_quarantine_reviews(&[persisted]).unwrap();

    let state = AppState::init(test_paths(&base)).await.unwrap();
    state.remote.shutdown().await;
    let reviews = state.remote.quarantine_reviews().await;
    assert_eq!(reviews.len(), 1);
    let r = &reviews[0];
    assert_eq!(r.status, "pending", "a recovering worker cannot survive restart; review must be reset");
    assert!(r.last_error.as_deref().unwrap_or("").contains("重启"), "last_error: {:?}", r.last_error);
    assert_eq!(r.manual_attempts, 2, "attempt history preserved");
    assert_eq!(r.deadline, deadline, "deadline unchanged by restart repair");
    assert_eq!(r.local_bad_path.as_deref(), Some(bad.to_string_lossy().as_ref()));
    assert!(bad.is_file(), "restart repair must keep local evidence for retry");
    let saved = state.remote.store.load_quarantine_reviews();
    assert_eq!(saved[0].status, "pending", "reset state must be persisted so another restart is stable");
    // The review is no longer blocked behind "正在手动拉回": actions reach the normal
    // host lookup / validation path instead of the recovering guard.
    let err = state.remote.destroy_quarantine_review("test-host-1", "task-restart", 1).await.unwrap_err();
    assert!(err.contains("远程主机不存在"), "destroy should pass the recovering guard after restart reset: {err}");
    assert_eq!(state.remote.quarantine_reviews().await[0].status, "pending");
    // Manual pull is accepted (not rejected as "still recovering"); with no host configured the
    // spawned recovery fails cleanly back to pending instead of sticking in recovering.
    let started = state.remote.start_manual_quarantine_pull("test-host-1", "task-restart", 1).await;
    assert!(started.is_ok(), "manual pull must not be rejected as still recovering: {started:?}");
    assert!(wait_for(Duration::from_secs(4), || async {
        state.remote.quarantine_reviews().await.first().map(|r| r.status == "pending" && r.last_error.is_some()).unwrap_or(false)
    }).await, "failed recovery after restart must return to pending, not stay recovering");
    let after = state.remote.quarantine_reviews().await.remove(0);
    assert!(after.last_error.as_deref().unwrap_or("").contains("远程主机不存在"), "last_error: {:?}", after.last_error);
    assert_eq!(after.manual_attempts, 3);

    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 14. 30-day pruning of resolved history (persisted)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolved_history_is_pruned_after_30_days_and_persisted() {
    let base = std::env::temp_dir().join(format!("lr-q-history-{}", uuid::Uuid::new_v4().simple()));
    let paths = test_paths(&base);
    let manager = RemoteManager::new(&paths).unwrap();
    let now = now_ts();
    let day = 86_400i64;
    let mut reviews: Vec<QuarantineReview> = Vec::new();
    {
        let mut add = |task: &str, status: &str, resolved_at: Option<i64>| {
            let mut r = sample_review("test-host-1", task, 1, status, now);
            r.resolved_at = resolved_at;
            r.deadline = if status == "pending" { now + day } else { now };
            r.quarantined_at = if status == "pending" { now - 60 * day } else { now - 40 * day };
            r.last_notify_attempt_at = now;
            reviews.push(r);
        };
        add("hist-destroyed-old", "destroyed", Some(now - 30 * day - 120));
        add("hist-expired-old", "expired", Some(now - 31 * day));
        add("hist-recovered-old", "recovered", Some(now - 30 * day - 1));
        add("hist-resolved-no-time", "destroyed", None);
        add("hist-destroyed-recent", "destroyed", Some(now - 29 * day));
        add("hist-recovered-boundary", "recovered", Some(now - 30 * day + 5));
        add("hist-pending-old", "pending", None);
    }
    let mut recovering = sample_review("test-host-1", "hist-recovering", 1, "recovering", now);
    recovering.last_manual_attempt_at = Some(now);
    recovering.resolved_at = None;
    reviews.push(recovering);
    manager.quarantine_reviews.write().await.extend(reviews);
    manager.store.save_quarantine_reviews(&manager.quarantine_reviews().await).unwrap();
    assert_eq!(manager.quarantine_reviews().await.len(), 8);

    manager.maintain_quarantine_reviews().await;
    let mut keys: Vec<String> = manager.quarantine_reviews().await.into_iter().map(|r| r.task_id).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["hist-destroyed-recent", "hist-pending-old", "hist-recovered-boundary", "hist-recovering"],
        "only resolved history older than 30 days (or without resolved_at) is pruned; pending/recovering are never pruned"
    );
    let mut saved: Vec<String> = manager.store.load_quarantine_reviews().into_iter().map(|r| r.task_id).collect();
    saved.sort();
    assert_eq!(saved, keys, "pruned history must be persisted to quarantine_reviews.json");
    let pending = manager.quarantine_reviews().await.into_iter().find(|r| r.task_id == "hist-pending-old").unwrap();
    assert_eq!(pending.status, "pending", "old pending review with a future deadline is kept until expiry");
    assert_eq!(pending.deadline, now + day);
    // Second tick is idempotent.
    manager.maintain_quarantine_reviews().await;
    assert_eq!(manager.quarantine_reviews().await.len(), 4);
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 15. Agent side: pending review survives generic TTL, history prune and log cleanup
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_pending_quarantine_survives_generic_ttl_history_prune_and_log_cleanup() {
    let base = std::env::temp_dir().join(format!("lr-q-agent-protect-{}", uuid::Uuid::new_v4().simple()));
    let root = base.join("agent-ttl");
    let paths = AgentPaths::from_root(&root);
    for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] {
        fs::create_dir_all(d).unwrap();
    }
    // TTL = 1 day and task history retention = 1 day: the task ended 3 days ago, so BOTH
    // the generic TTL sweep and history pruning would remove it if pending_review were ignored.
    let port = free_port();
    fs::write(paths.agent_config_file(), serde_json::to_vec(&agent_file_config(&root, port, "t", 1)).unwrap()).unwrap();
    let mut log_settings = AgentLogSettings::default();
    log_settings.task.retention_days = 1;
    save_agent_log_settings(&root, &log_settings).unwrap();

    let now = now_ts();
    let ended_at = now - 3 * 86_400;
    let src1 = b"protected-quarantine-source".to_vec();
    let src2 = b"sibling-source-bytes".to_vec();
    let mut meta1 = dummy_meta(1, &src1, ended_at - 10);
    meta1.quarantine = Some(SegmentQuarantineInfo {
        state: "pending_review".into(),
        reason: "integrity_failed".into(),
        message: "3 failures".into(),
        reported_at: now - 3600,
        deadline: now + 6 * 86_400,
        auto_attempts: 3,
        integrity_failures: 3,
        no_progress_failures: 0,
        resolved_at: None,
        resolution: None,
    });
    let meta2 = dummy_meta(2, &src2, ended_at - 10);
    let task = ended_task("task-ttl-protected", ended_at, vec![meta1, meta2]);
    let task_dir = paths.recordings.join("task-ttl-protected");
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("seg_000001.ts"), &src1).unwrap();
    fs::write(task_dir.join("seg_000002.ts"), &src2).unwrap();
    fs::write(paths.tasks_file(), serde_json::to_vec(&serde_json::json!({"tasks": [task]})).unwrap()).unwrap();
    // Old task logs that the Agent log manager is allowed to clean up.
    let old_time = SystemTime::now() - Duration::from_secs(3 * 86_400);
    for name in ["task-ttl-protected.log", "task-events-ttl-protected.log"] {
        let p = paths.logs.join(name);
        fs::write(&p, b"old task log line\n").unwrap();
        fs::File::options().write(true).open(&p).unwrap().set_modified(old_time).unwrap();
    }
    let journal = paths.task_journal_dir().join("task-ttl-protected.jsonl");
    fs::create_dir_all(paths.task_journal_dir()).unwrap();
    fs::write(&journal, b"{\"stage\":\"app_quarantine\"}\n").unwrap();

    let state = AgentState::init(paths.clone()).await.unwrap();
    // AgentState::init spawns its own expiry loop which runs an immediate scan; let that
    // initial pass finish before driving an explicit deterministic scan.
    tokio::time::sleep(Duration::from_millis(250)).await;
    state.expiry_scan().await;

    // Generic TTL must not destroy either source while the review is pending.
    let view = state.get_task("task-ttl-protected").expect("pending review task must survive history pruning");
    assert_eq!(view.segments.len(), 2);
    let s1 = &view.segments[0];
    assert!(!s1.destroyed && !s1.acked, "pending review segment must not be auto-expired or ACKed");
    assert_eq!(s1.quarantine.as_ref().unwrap().state, "pending_review");
    assert_eq!(s1.destroy_reason, None);
    let s2 = &view.segments[1];
    assert!(!s2.destroyed && !s2.acked, "sibling unacked segment is covered by the task-level protection");
    assert!(task_dir.join("seg_000001.ts").is_file(), "pending quarantine source TS must survive generic TTL/history prune/log cleanup");
    assert!(task_dir.join("seg_000002.ts").is_file());
    assert_eq!(fs::read(task_dir.join("seg_000001.ts")).unwrap(), src1);
    assert!(journal.is_file(), "task journal must survive while review is pending");
    // Log cleanup actually ran and removed the old task logs; recordings were untouched.
    assert!(!paths.logs.join("task-ttl-protected.log").exists(), "old task log should be cleaned by log manager");
    assert!(!paths.logs.join("task-events-ttl-protected.log").exists(), "old task-events log should be cleaned by log manager");
    let health = state.health().await;
    assert_eq!(health.quarantine_pending_segments, 1);
    assert_eq!(health.quarantine_pending_bytes, src1.len() as u64);
    assert_eq!(health.quarantine_earliest_deadline, now + 6 * 86_400);

    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 16. Agent side: 7-day expiry destroys only the selected quarantined segment
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_quarantine_expiry_destroys_only_selected_segment() {
    let base = std::env::temp_dir().join(format!("lr-q-agent-expire-{}", uuid::Uuid::new_v4().simple()));
    let root = base.join("agent-expire");
    let paths = AgentPaths::from_root(&root);
    for d in [&paths.config, &paths.certs, &paths.data, &paths.recordings, &paths.logs, &paths.bin] {
        fs::create_dir_all(d).unwrap();
    }
    let port = free_port();
    fs::write(paths.agent_config_file(), serde_json::to_vec(&agent_file_config(&root, port, "t", 7)).unwrap()).unwrap();
    let now = now_ts();
    let src1 = b"due-quarantine-source".to_vec();
    let src2 = b"sibling-source-kept".to_vec();
    let mut meta1 = dummy_meta(1, &src1, now - 10);
    meta1.quarantine = Some(SegmentQuarantineInfo {
        state: "pending_review".into(),
        reason: "integrity_failed".into(),
        message: "3 failures".into(),
        reported_at: now - QUARANTINE_REVIEW_DAYS * 86_400,
        deadline: now - 1,
        auto_attempts: 3,
        integrity_failures: 3,
        no_progress_failures: 0,
        resolved_at: None,
        resolution: None,
    });
    let meta2 = dummy_meta(2, &src2, now - 10);
    let task = ended_task("task-expire", now, vec![meta1, meta2]);
    let task_dir = paths.recordings.join("task-expire");
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("seg_000001.ts"), &src1).unwrap();
    fs::write(task_dir.join("seg_000002.ts"), &src2).unwrap();
    fs::write(paths.tasks_file(), serde_json::to_vec(&serde_json::json!({"tasks": [task]})).unwrap()).unwrap();

    let state = AgentState::init(paths.clone()).await.unwrap();
    // Let the expiry loop's immediate startup scan settle before driving our explicit scan
    // and asserting audit/journal side effects.
    tokio::time::sleep(Duration::from_millis(250)).await;
    state.expiry_scan().await;

    let view = state.get_task("task-expire").unwrap();
    let s1 = &view.segments[0];
    assert!(s1.destroyed, "due quarantine segment must be destroyed by Agent 7-day expiry");
    assert!(!s1.acked, "expiry destroy is not a delivery ACK");
    assert_eq!(s1.destroy_reason.as_deref(), Some("quarantine_review_expired"));
    let q = s1.quarantine.as_ref().unwrap();
    assert_eq!(q.state, "resolved");
    assert_eq!(q.resolution.as_deref(), Some("quarantine_review_expired"));
    assert!(q.resolved_at.is_some());
    assert!(!task_dir.join("seg_000001.ts").exists(), "expired quarantined source must be deleted");
    let s2 = &view.segments[1];
    assert!(!s2.destroyed && !s2.acked, "sibling segment must remain untouched by quarantine expiry");
    assert!(s2.quarantine.is_none());
    assert!(task_dir.join("seg_000002.ts").is_file(), "sibling source TS must be kept");
    assert_eq!(fs::read(task_dir.join("seg_000002.ts")).unwrap(), src2);
    let audit = fs::read_to_string(paths.logs.join("audit.log")).unwrap_or_default();
    assert!(audit.contains("QUARANTINE_DESTROYED task=task-expire segment=1 reason=quarantine_review_expired"), "audit: {audit}");
    assert!(paths.task_journal_dir().join("task-expire.jsonl").is_file());
    assert!(fs::read_to_string(paths.task_journal_dir().join("task-expire.jsonl")).unwrap().contains("quarantine_released"));
    assert_eq!(state.health().await.quarantine_pending_segments, 0);

    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 17. Status boundaries: expired cannot be pulled manually; recovering cannot be destroyed
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_pull_rejects_expired_and_destroy_rejects_recovering_without_touching_source() {
    let base = std::env::temp_dir().join(format!("lr-q-boundary-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-boundary";
    let now = now_ts();
    let src = b"boundary-source-bytes".to_vec();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![dummy_meta(1, &src, now)])], &[(task_id, 1, &src)]).await;
    attach_host(&manager, host_id, token, h.port).await;
    let sid = "sess-boundary";
    let seg = dummy_segment(1, task_id, 1, host_id, &src, SegmentSyncState::MergeFailed);
    manager.sessions.write().await.push(session_fixture(sid, task_id, host_id, &base, now - 100, vec![seg]));
    let evidence_src = base.join("evidence-src.bad");
    fs::write(&evidence_src, b"boundary-bad").unwrap();
    manager.register_quarantine(sid, 1, "integrity_failed", "three integrity failures", Some(&evidence_src)).await;
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await);
    let bad_path = PathBuf::from(get_review(&manager, &key).await.unwrap().local_bad_path.unwrap());

    // Expired (deadline reached) cannot be manually pulled back, even before maintenance
    // has flipped its status to `expired`.
    {
        let mut all = manager.quarantine_reviews.write().await;
        all.iter_mut().find(|x| x.key == key).unwrap().deadline = now_ts() - 1;
    }
    let err = manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err();
    assert!(err.contains("7天处理期限"), "expired manual pull error: {err}");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert_eq!(r.manual_attempts, 0, "rejected expired pull must not consume an attempt");
    assert!(agent_source_path(&h, task_id, 1).is_file());
    assert!(bad_path.is_file());

    // Recovering cannot be destroyed or started again; Agent source and evidence stay put.
    {
        let mut all = manager.quarantine_reviews.write().await;
        let r = all.iter_mut().find(|x| x.key == key).unwrap();
        r.deadline = now_ts() + 7 * 86_400;
        r.status = "recovering".into();
        r.manual_attempts = 1;
        r.last_manual_attempt_at = Some(now_ts());
    }
    let err = manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap_err();
    assert!(err.contains("正在手动拉回"), "destroy while recovering: {err}");
    let err = manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err();
    assert!(err.contains("正在手动拉回"), "second manual pull while recovering: {err}");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "recovering");
    assert_eq!(r.manual_attempts, 1, "rejected second pull must not start another attempt");
    let view = agent_view(&h, task_id).await;
    assert!(!view.segments[0].destroyed && !view.segments[0].acked, "rejected actions must not touch Agent source");
    assert!(agent_source_path(&h, task_id, 1).is_file());
    assert!(bad_path.is_file(), "rejected actions must not clean local evidence");
    assert!(!audit_has_event(&manager, "user_quarantine_destroyed"));

    // Terminal statuses reject both actions with the completed message.
    for status in ["destroyed", "expired", "recovered"] {
        {
            let mut all = manager.quarantine_reviews.write().await;
            let r = all.iter_mut().find(|x| x.key == key).unwrap();
            r.status = status.into();
            r.resolved_at = Some(now_ts());
        }
        let err = manager.start_manual_quarantine_pull(host_id, task_id, 1).await.unwrap_err();
        assert!(err.contains("已经处理完成"), "{status} manual pull: {err}");
        let err = manager.destroy_quarantine_review(host_id, task_id, 1).await.unwrap_err();
        assert!(err.contains("已经处理完成"), "{status} destroy: {err}");
    }
    assert!(agent_source_path(&h, task_id, 1).is_file());

    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}

// ===========================================================================
// 18. Full pull pipeline: bounded no-progress transfer failures -> quarantine without .bad
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transfer_no_progress_failures_quarantine_without_bad_evidence_and_keep_source() {
    let base = std::env::temp_dir().join(format!("lr-q-transfer-{}", uuid::Uuid::new_v4().simple()));
    let state = controller(&base).await;
    let manager = state.remote.clone();
    let token = "quarantine-test-token-0123456789";
    let host_id = "test-host-1";
    let task_id = "task-transfer";
    let now = now_ts();
    let src = b"transfer-source-must-be-kept".to_vec();
    let h = start_agent(&base, token, 7, vec![ended_task(task_id, now, vec![dummy_meta(1, &src, now)])], &[(task_id, 1, &src)]).await;
    let (proxy_port, ctl, proxy_handle) = start_fault_proxy(h.port).await;
    ctl.fail_download.store(true, Ordering::SeqCst);
    attach_host(&manager, host_id, token, proxy_port).await;

    let sid = "sess-transfer";
    let mut sess = session_fixture(sid, task_id, host_id, &base, now - 100, vec![]);
    sess.attempts[0].status = AttemptStatus::Recording;
    sess.attempts[0].final_seq_known = false;
    sess.attempts[0].last_remote_seq = 0;
    manager.sessions.write().await.push(sess);

    for i in 0..5 {
        manager.process_pull_session(sid).await;
        let s = manager.session_by_id(sid).await.unwrap();
        let seg = s.segments.get(&1).cloned().expect("segment 1 ingested");
        if i < 4 {
            assert_eq!(seg.state, SegmentSyncState::Pending);
            assert_eq!(seg.no_progress_failures, i + 1, "no-progress streak increments on each 503 download");
            assert_eq!(seg.integrity_failures, 0);
            assert!(seg.next_retry_at.is_some(), "bounded backoff scheduled before final failure");
            assert_eq!(s.stats.discarded_segments, 0);
            assert!(manager.quarantine_reviews().await.is_empty());
            manager.mutate_session(sid, |s| {
                if let Some(x) = s.segments.get_mut(&1) { x.next_retry_at = None; }
            }).await;
        }
    }
    let key = review_key(host_id, task_id, 1);
    assert!(wait_for(Duration::from_secs(5), || async { get_review(&manager, &key).await.map(|r| r.notify_state == "confirmed").unwrap_or(false) }).await, "transfer quarantine must notify Agent");
    let r = get_review(&manager, &key).await.unwrap();
    assert_eq!(r.status, "pending");
    assert_eq!(r.reason, "transfer_failed");
    assert_eq!(r.auto_attempts, 5);
    assert_eq!(r.no_progress_failures, 5);
    assert_eq!(r.integrity_failures, 0);
    assert_eq!(r.local_bad_path, None, "pure transfer failure has no corrupt payload to preserve");
    assert!(!r.message.is_empty());
    assert!(r.notified_at.is_some());
    assert_eq!(r.deadline, r.quarantined_at + QUARANTINE_REVIEW_DAYS * 86_400);
    let evidence_dir = manager.store.root.join("quarantine_evidence");
    let evidence_files: Vec<PathBuf> = fs::read_dir(&evidence_dir).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    assert!(evidence_files.is_empty(), "no .bad evidence should be written for transfer failures: {:?}", evidence_files);

    let s = manager.session_by_id(sid).await.unwrap();
    let seg = s.segments.get(&1).unwrap();
    assert_eq!(seg.state, SegmentSyncState::MergeFailed);
    assert!(seg.remote_acked, "mark_missing sets remote_acked to stop normal ACK retries");
    assert_eq!(seg.no_progress_failures, 5);
    assert_eq!(seg.integrity_failures, 0);
    assert_eq!(seg.attempts, 5);
    assert!(seg.missing_reason.as_deref().map(|x| x.contains("transfer_failed")).unwrap_or(false));
    assert!(seg.last_error.as_deref().map(|x| x.contains("transfer_failed")).unwrap_or(false));
    assert!(s.incomplete);
    assert_eq!(s.stats.discarded_segments, 1);
    assert_eq!(s.stats.downloaded_segments, 0);
    assert!(s.missing_segments.iter().any(|m| m.global_seq == 1 && m.reason.contains("transfer_failed")));
    assert!(!Path::new(&base).join("staging").join("segments").join("seg_000001.part").exists());

    let view = agent_view(&h, task_id).await;
    let a1 = &view.segments[0];
    assert!(!a1.acked && !a1.destroyed, "transfer-failed source must be protected, not acked/destroyed");
    let q = a1.quarantine.clone().expect("Agent must record quarantine for transfer_failed");
    assert_eq!(q.state, "pending_review");
    assert_eq!(q.reason, "transfer_failed");
    assert_eq!(q.auto_attempts, 5);
    assert_eq!(q.no_progress_failures, 5);
    assert_eq!(q.integrity_failures, 0);
    assert_eq!(q.deadline, r.deadline);
    assert!(agent_source_path(&h, task_id, 1).is_file(), "Agent source TS must be kept for the 7-day review window");
    assert_eq!(fs::read(agent_source_path(&h, task_id, 1)).unwrap(), src);
    let health = h.state.health().await;
    assert_eq!(health.quarantine_pending_segments, 1);
    assert_eq!(health.quarantine_pending_bytes, src.len() as u64);
    assert!(wait_for(Duration::from_secs(2), || async {
        journal_has_stage(&manager, task_id, "quarantined") && journal_has_stage(&manager, task_id, "quarantine_notified")
    }).await);
    assert!(audit_has_event(&manager, "segment_quarantined_pending_review"));
    // A further pull must not retry or ACK the quarantined segment.
    manager.process_pull_session(sid).await;
    let s = manager.session_by_id(sid).await.unwrap();
    assert_eq!(s.segments.get(&1).unwrap().state, SegmentSyncState::MergeFailed);
    assert_eq!(s.segments.get(&1).unwrap().attempts, 5, "quarantined segment is no longer pulled automatically");
    assert!(agent_source_path(&h, task_id, 1).is_file());
    assert!(!agent_view(&h, task_id).await.segments[0].acked);

    proxy_handle.abort();
    h.handle.abort();
    let _ = fs::remove_dir_all(&base);
}
