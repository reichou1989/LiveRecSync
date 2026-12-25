use super::*;
use super::upgrades::*;
use crate::config::AppPaths;
use crate::models::{Platform, Quality, RecordMode, RoomMedia};
use crate::platform::{RoomResolution, StreamInfo, StreamProtocol};
use crate::remote::certs::generate_host_certs;
use crate::remote::protocol::{AgentFileConfig, AgentHysteriaConfig};
use crate::remote_agent::api::router as agent_router;
use crate::remote_agent::record::{AgentPaths, AgentState};
use std::process::Command;
use std::fs;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn parses_latest_btbn_linux_gpl_version() {
    let html = r#"
      ffmpeg-n8.1-latest-linux64-gpl-shared-8.1.tar.xz
      ffmpeg-n8.1-latest-linux64-gpl-8.1.tar.xz
      ffmpeg-n9.1-latest-linux64-gpl-shared-9.1.tar.xz
      ffmpeg-n9.1-latest-linux64-gpl-9.1.tar.xz
      ffmpeg-master-latest-linux64-gpl.tar.xz
    "#;
    assert_eq!(parse_btbn_latest(html).as_deref(), Some("9.1"));
    assert!(parse_btbn_latest("none").is_none());
}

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

fn make_hls(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let pattern = dir.join("seg_%03d.ts");
    let playlist = dir.join("index.m3u8");
    let out = Command::new(test_ffmpeg())
        .args([
            "-hide_banner", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=15",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
            "-t", "6",
            "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
            "-g", "30", "-keyint_min", "30", "-sc_threshold", "0",
            "-c:a", "aac", "-b:a", "48k", "-f", "hls", "-hls_time", "2",
            "-hls_list_size", "0", "-hls_segment_filename",
        ])
        .arg(&pattern)
        .arg(&playlist)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

async fn serve_dir(dir: PathBuf) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let dir = dir.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let Ok(n) = socket.read(&mut tmp).await else { return };
                    if n == 0 { break; }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") { break; }
                }
                let req = String::from_utf8_lossy(&buf);
                let raw = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");
                let rel = raw.split('?').next().unwrap_or("/").trim_start_matches('/');
                if rel.contains("..") { return; }
                match fs::read(dir.join(rel)) {
                    Ok(body) => {
                        let ct = if rel.ends_with(".m3u8") { "application/vnd.apple.mpegurl" } else { "video/mp2t" };
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                    }
                    Err(_) => {
                        let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_orchestrator_pulls_acks_and_archives_remote_session() {
    if !ffmpeg_ok() {
        eprintln!("SKIP: ffmpeg unavailable");
        return;
    }
    let base = std::env::temp_dir().join(format!("lr-manager-it-{}", uuid::Uuid::new_v4().simple()));
    let app_paths = test_paths(&base);
    let state = AppState::init(app_paths).await.unwrap();
    // Test-only short segment override: 0 is normally rejected by validate_settings, but
    // try_start_attempt clamps to 1 second so short synthetic fixtures produce multiple TS.
    state.settings.write().await.remote_segment_minutes = 0;
    let manager = state.remote.clone();
    // This test drives pull/merge/ACK steps explicitly and deliberately rewinds ACK flags.
    // Stop the background maintenance loop first so it cannot race the simulated lost-ACK window.
    manager.shutdown().await;

    // Direct-loopback Agent (Hysteria transport is covered by the separate live tunnel test).
    let agent_root = base.join("agent");
    let apaths = AgentPaths::from_root(&agent_root);
    for d in [&apaths.config, &apaths.certs, &apaths.data, &apaths.recordings, &apaths.logs, &apaths.bin] {
        fs::create_dir_all(d).unwrap();
    }
    let agent_port = free_port();
    let token = "manager-integration-agent-token-0123456789";
    let acfg = AgentFileConfig {
        root_dir: agent_root.display().to_string(),
        bind_addr: format!("127.0.0.1:{agent_port}"),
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
        max_recordings: 2,
        config_revision: 1,
        unacked_ttl_days: 7,
        ffmpeg_path: Some(test_ffmpeg()),
        ffprobe_path: Some(test_ffprobe()),
        skip_firewall: true,
        hysteria_service: String::new(),
        agent_service: String::new(),
    };
    fs::write(apaths.agent_config_file(), serde_json::to_vec(&acfg).unwrap()).unwrap();
    let agent_state = AgentState::init(apaths.clone()).await.unwrap();
    let listener = TcpListener::bind(("127.0.0.1", agent_port)).await.unwrap();
    let agent_task = tokio::spawn(async move {
        let _ = axum::serve(listener, agent_router(agent_state)).await;
    });

    let host_id = "test-host-1";
    let secrets = generate_host_certs(host_id, "127.0.0.1").unwrap();
    let mut secrets = secrets;
    secrets.agent_token = token.into();
    manager.store.save_host_secrets(host_id, &secrets).unwrap();
    let now = now_ts();
    let host = RemoteHost {
        id: host_id.into(),
        name: "test-host".into(),
        public_host: "127.0.0.1".into(),
        enabled: true,
        max_recordings: 2,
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
    {
        let mut rt = manager.runtime.write().await;
        let entry = rt.entry(host_id.into()).or_default();
        entry.tracker.success(now);
        entry.tunnel_port = Some(agent_port);
        entry.tunnel_state = "connected".into();
        entry.config_revision_seen = 1;
        entry.metrics.disk_free_bytes = 100 * 1024 * 1024 * 1024;
        entry.metrics.disk_total_bytes = 200 * 1024 * 1024 * 1024;
    }

    let hls_dir = base.join("hls");
    make_hls(&hls_dir);
    let (origin, origin_task) = serve_dir(hls_dir).await;
    let room = Room {
        id: 1,
        platform: Platform::Bilibili,
        input_url: "https://live.bilibili.com/1".into(),
        room_key: "1".into(),
        alias: String::new(),
        quality: Quality::Origin,
        enabled: true,
        auto_record: true,
        anchor_name: "tester".into(),
        title: "Integration Live".into(),
        cover_url: String::new(),
        media: RoomMedia { record_mode: RecordMode::Remote, ..Default::default() },
        created_at: now,
        updated_at: now,
    };
    state.rooms.write().await.push(room.clone());
    let resolution = RoomResolution {
        live: true,
        anchor_name: "tester".into(),
        title: "Integration Live".into(),
        cover_url: None,
        stream: Some(StreamInfo {
            url: format!("{origin}/index.m3u8"),
            protocol: StreamProtocol::Hls,
            headers: Vec::new(),
            quality_label: "原画".into(),
        }),
        notice: None,
        cookie_updates: Vec::new(),
    };
    let session_id = manager.start_session(&state, &room, &resolution).await.unwrap();
    let task_id = manager
        .try_start_attempt(&state, &session_id, host_id, &room, &resolution)
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        manager.process_pull_session(&session_id).await;
        manager.process_merge_session(&session_id).await;
        let s = manager.session_by_id(&session_id).await.unwrap();
        let attempts_done = s.attempts.iter().all(|a| a.final_seq_known);
        let no_pending = !s.segments.values().any(|x| x.state == SegmentSyncState::Pending);
        if attempts_done && no_pending && s.segments.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let before_end = manager.session_by_id(&session_id).await.unwrap();
    assert!(before_end.attempts.iter().all(|a| a.final_seq_known), "attempt did not finish: {:?}", before_end.attempts);
    assert!(before_end.segments.len() >= 2, "expected >=2 verified segments, got {}", before_end.segments.len());
    assert!(before_end.segments.values().all(|x| x.state == SegmentSyncState::Verified && x.remote_acked));
    assert!(!apaths.recordings.join(&task_id).join("seg_000001.ts").exists(), "ACK must delete Agent TS");

    manager
        .mutate_session(&session_id, |s| {
            // Simulate lost ACK responses / a temporarily unreachable host: all files are
            // locally verified but remote deletion is not confirmed yet.
            for seg in s.segments.values_mut() {
                seg.remote_acked = false;
            }
            s.ending = true;
            s.end_reason = Some("test_end".into());
            s.status = SessionStatus::Draining;
        })
        .await;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut final_session = manager.session_by_id(&session_id).await.unwrap();
    while Instant::now() < deadline && !matches!(final_session.status, SessionStatus::Completed | SessionStatus::Failed) {
        // Only the merge pipeline runs here: merging must not wait for remote ACK/deletion.
        manager.process_merge_session(&session_id).await;
        final_session = manager.session_by_id(&session_id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(final_session.status, SessionStatus::Completed, "session error: {:?}", final_session.last_error);
    assert_eq!(final_session.stats.merged_parts, 1);
    assert!(final_session.segments.len() >= 2);
    assert!(final_session
        .segments
        .values()
        .all(|x| x.state == SegmentSyncState::Merged && !x.remote_acked));
    // Independent ACK retry: the Agent already deleted these files, so 410/acked counts as
    // success and clears the tombstones even after the session completed.
    manager.process_pull_session(&session_id).await;
    let cleared = manager.session_by_id(&session_id).await.unwrap();
    assert!(cleared.segments.is_empty(), "merged tombstones should clear after ACK retry");
    // Regression: Agent task views keep historical acked segments forever. Polling again
    // after merged segments were cleaned must NOT resurrect them as Pending.
    manager.process_pull_session(&session_id).await;
    let after_repoll = manager.session_by_id(&session_id).await.unwrap();
    assert!(after_repoll.segments.is_empty(), "acked merged segments must not be re-ingested");
    // Self-heal state corrupted by old versions: a stale Pending entry whose Agent segment is
    // already acked and whose local TS is gone must be dropped rather than retried forever.
    let stale = RemoteSegmentState {
        global_seq: 1,
        task_id: task_id.clone(),
        agent_seq: 1,
        host_id: host_id.into(),
        host_name: "test-host".into(),
        size_bytes: before_end.segments.get(&1).map(|x| x.size_bytes).unwrap_or(0),
        sha256: before_end.segments.get(&1).map(|x| x.sha256.clone()).unwrap_or_default(),
        duration_sec: before_end.segments.get(&1).map(|x| x.duration_sec).unwrap_or(0.0),
        fingerprint: before_end.segments.get(&1).map(|x| x.fingerprint.clone()).unwrap_or_default(),
        state: SegmentSyncState::Pending,
        local_path: None,
        remote_acked: true,
        downloaded_at: None,
        attempts: 0,
        last_error: None,
        missing_reason: None,
        integrity_failures: 0,
        no_progress_failures: 0,
        next_retry_at: None,
    };
    manager
        .mutate_session(&session_id, |s| {
            s.segments.insert(1, stale);
        })
        .await;
    manager.process_pull_session(&session_id).await;
    let healed = manager.session_by_id(&session_id).await.unwrap();
    assert!(healed.segments.is_empty(), "stale pending entry with acked remote must self-heal");
    assert_eq!(final_session.created_remote_recording_ids.len(), 1);
    let rec_id = &final_session.created_remote_recording_ids[0];
    let recording = {
        let recs = state.recordings.read().await;
        recs.iter().find(|r| r.id == *rec_id).cloned()
    }
    .expect("remote final recording should be indexed");
    assert_eq!(recording.source, RecordingSource::Remote);
    assert_eq!(recording.status, RecordingStatus::Completed);
    let mp4 = &recording.files[0].mp4_path;
    assert!(PathBuf::from(mp4).is_file());
    assert!(recording.files[0].duration_sec > 3.5);
    let staging_ts = cleared.staging_dir.clone();
    assert!(!PathBuf::from(staging_ts).join("segments").join("seg_000001.ts").exists(), "merged local TS should be cleaned");

    agent_task.abort();
    origin_task.abort();
    let _ = fs::remove_dir_all(&base);
}

fn fallback_session_fixture(id: &str, room_id: u64, base: &Path) -> RemoteSession {
    RemoteSession {
        id: id.into(), room_id, platform: Platform::Bilibili, anchor_name: "fallback-tester".into(),
        title: "fallback test".into(), title_translated: String::new(), quality: Quality::Origin,
        root_dir: base.join("recordings").display().to_string(),
        archive_dir: base.join("recordings").join("fallback").display().to_string(),
        staging_dir: base.join("staging").display().to_string(), file_prefix: "fallback-test".into(),
        started_at: now_ts(), ended_at: None, status: SessionStatus::Active, next_seq: 1, next_part: 1,
        attempts: vec![], segments: Default::default(), current_group: vec![], current_group_duration: 0.0,
        current_group_fingerprint: None, hosts_used: vec![], last_host_id: None, last_host_name: None,
        local_fallback_active: false, handed_over: false, ending: false, end_reason: None, last_error: None,
        stats: Default::default(), created_remote_recording_ids: vec![], updating_room_runtime: false,
        last_merge_attempt_at: 0, incomplete: false, missing_segments: vec![],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fallback_remote_completion_preserves_recording_runtime() {
    let base = std::env::temp_dir().join(format!("lr-fallback-runtime-{}", uuid::Uuid::new_v4().simple()));
    let state = AppState::init(test_paths(&base)).await.unwrap();
    let manager = state.remote.clone();
    let room_id = 901u64;
    let now = now_ts();
    state.rooms.write().await.push(Room {
        id: room_id, platform: Platform::Bilibili, input_url: "https://live.bilibili.com/901".into(), room_key: "901".into(),
        alias: String::new(), quality: Quality::Origin, enabled: true, auto_record: true, anchor_name: "fallback-tester".into(),
        title: "fallback test".into(), cover_url: String::new(), media: RoomMedia { record_mode: RecordMode::Remote, ..Default::default() },
        created_at: now, updated_at: now,
    });
    let sid = "fallback-state-session";
    manager.sessions.write().await.push(fallback_session_fixture(sid, room_id, &base));
    manager.begin_local_fallback(sid, room_id, "no_host").await;
    assert!(manager.fallback_rooms.read().await.contains_key(&room_id));

    // What run_recording_session publishes when local FFmpeg is confirmed running.
    state.recordings.write().await.push(Recording {
        id: "local-recording-1".into(), room_id, platform: Platform::Bilibili, anchor_name: "fallback-tester".into(), title: "fallback test".into(),
        title_translated: String::new(), file_prefix: "fallback-test".into(), quality: Quality::Origin, started_at: now, ended_at: None,
        duration_sec: 0.0, size_bytes: 0, status: RecordingStatus::Starting, error: None, files: vec![], work_dir: String::new(),
        archive_dir: base.join("recordings").display().to_string(), kept_raw: false, root_dir: base.join("recordings").display().to_string(),
        source: RecordingSource::Local, remote_hosts: vec![], remote_session_id: String::new(), incomplete: false, missing_segments: vec![],
    });
    state.set_runtime(room_id, |rt| {
        rt.status = RoomPhase::Recording.as_str().into(); rt.stopping = false; rt.is_live = true;
        rt.recording_id = Some("local-recording-1".into()); rt.recording_started_at = Some(now);
    }).await;

    // The background merger finalizes this empty/handed-over remote session AFTER local capture started.
    // This was the production race that overwrote recording -> stopping/finalizing.
    manager.process_merge_session(sid).await;
    let saved = manager.session_by_id(sid).await.unwrap();
    assert_eq!(saved.status, SessionStatus::Completed);
    assert!(saved.handed_over && saved.local_fallback_active, "remote cleanup must not release local ownership");
    // Repeated reconciliation/mutation must be idempotent and never overwrite local runtime.
    for _ in 0..3 {
        manager.reconcile_room_ui(room_id).await;
        manager.mutate_session(sid, |s| { s.updating_room_runtime = !s.updating_room_runtime; }).await;
    }
    let rt = state.get_runtime(room_id).await;
    assert_eq!(rt.status, "recording"); assert!(!rt.stopping && rt.is_live);
    assert_eq!(rt.recording_id.as_deref(), Some("local-recording-1"));
    let snap = manager.room_ui_snapshot().await;
    let ui = snap.get(&room_id).expect("fallback ownership must be published");
    assert!(ui.local_fallback_active && !ui.stopping && !ui.remote_recording);
    assert_eq!(ui.phase.as_deref(), Some("local_fallback"));
    let rooms = state.rooms_view().await;
    let room = rooms.iter().find(|v| v.room.id == room_id).unwrap();
    assert_eq!(room.runtime.status, "recording");
    assert!(room.runtime.local_fallback_active && !room.runtime.stopping && room.runtime.is_live);
    assert!(room.runtime.notice.as_deref().unwrap_or("").contains("本机兜底录制中"));
    let health = state.health().await;
    assert_eq!(health.rooms.local_recording, 1);
    assert_eq!(health.rooms.stopping, 0);
    let active = health.recording.iter().find(|v| v.recording.id == "local-recording-1").expect("active local recording");
    assert_eq!(active.recording.status, RecordingStatus::Recording, "fallback recording must not be shown as finalizing");
    let views = state.recordings_view(Some("active"), None).await;
    assert_eq!(views.iter().find(|v| v.recording.id == "local-recording-1").unwrap().recording.status, RecordingStatus::Recording);
    // Only the local recorder itself may enter the real short finalizing window.
    state.set_runtime(room_id, |rt| { rt.status = "stopping".into(); rt.stopping = true; rt.is_live = false; }).await;
    let finalizing = state.health().await;
    assert_eq!(finalizing.rooms.stopping, 1);
    let view = finalizing.recording.iter().find(|v| v.recording.id == "local-recording-1").unwrap();
    assert_eq!(view.recording.status, RecordingStatus::Finalizing, "real local finalization must still be visible");
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_fallback_ownership_survives_restart_and_releases_durably() {
    let base = std::env::temp_dir().join(format!("lr-fallback-restart-{}", uuid::Uuid::new_v4().simple()));
    let paths = test_paths(&base);
    let store = RemoteStore::load_or_create(&paths).unwrap();
    let mut s = fallback_session_fixture("persisted-fallback", 902, &base);
    // Production shape after the buggy merge completion, but with ownership preserved by the fix.
    s.status = SessionStatus::Completed; s.ending = true; s.end_reason = Some("no_host".into()); s.ended_at = Some(now_ts());
    s.handed_over = true; s.local_fallback_active = true;
    store.save_sessions(&[s]).unwrap();
    let state = AppState::init(paths).await.unwrap();
    assert!(state.remote.fallback_rooms.read().await.contains_key(&902), "Completed remote session must still restore local ownership");
    let ui = state.remote.room_ui_snapshot().await;
    let entry = ui.get(&902).unwrap();
    assert!(entry.local_fallback_active && !entry.stopping && entry.remote_recording == false);
    assert_eq!(entry.phase.as_deref(), Some("local_fallback"));
    // Simulate a local logical clock of live capture; reconcile from restored ownership must preserve it.
    state.set_runtime(902, |rt| { rt.status="recording".into(); rt.is_live=true; rt.stopping=false; rt.recording_id=Some("local-902".into()); }).await;
    state.remote.reconcile_room_ui(902).await;
    let rt = state.get_runtime(902).await; assert_eq!(rt.status,"recording"); assert!(!rt.stopping);
    // Explicit release (offline/disable/delete/pause) clears memory AND durable ownership.
    state.remote.clear_room_fallback(902).await;
    assert!(!state.remote.fallback_rooms.read().await.contains_key(&902));
    let persisted = state.remote.store.load_sessions(); let saved = persisted.iter().find(|s| s.id=="persisted-fallback").unwrap();
    assert!(!saved.local_fallback_active, "release must persist so restart cannot resurrect fallback");
    assert!(saved.handed_over, "handed_over remains historical evidence only");
    let fresh = RemoteManager::new(&test_paths(&base)).unwrap();
    assert!(fresh.fallback_rooms.read().await.is_empty());
    let _ = fs::remove_dir_all(&base);
}

/// Real local FFmpeg through the same recording function used by fallback: a handed-over
/// remote-mode room must stay "recording" while bytes grow, even after remote cleanup completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_local_fallback_ffmpeg_stays_recording_while_files_grow() {
    if !ffmpeg_ok() { eprintln!("SKIP: ffmpeg unavailable"); return; }
    let base = std::env::temp_dir().join(format!("lr-fallback-real-ffmpeg-{}", uuid::Uuid::new_v4().simple()));
    let state = AppState::init(test_paths(&base)).await.unwrap();
    let manager = state.remote.clone();
    let room_id = 903u64; let now = now_ts();
    let room = Room {
        id: room_id, platform: Platform::Bilibili, input_url: "https://live.bilibili.com/903".into(), room_key: "903".into(),
        alias: String::new(), quality: Quality::Origin, enabled: true, auto_record: true, anchor_name: "real-fallback".into(),
        title: "real local fallback".into(), cover_url: String::new(), media: RoomMedia { record_mode: RecordMode::Remote, ..Default::default() },
        created_at: now, updated_at: now,
    };
    state.rooms.write().await.push(room.clone());
    let sid = "real-fallback-remote-session";
    manager.sessions.write().await.push(fallback_session_fixture(sid, room_id, &base));
    manager.begin_local_fallback(sid, room_id, "no_host").await;

    let hls = base.join("hls"); make_hls(&hls);
    let (origin, origin_handle) = serve_dir(hls).await;
    let resolution = RoomResolution {
        live: true, anchor_name: "real-fallback".into(), title: "real local fallback".into(), cover_url: None,
        stream: Some(StreamInfo { url: format!("{origin}/index.m3u8"), protocol: StreamProtocol::Hls, headers: vec![], quality_label: "原画".into() }),
        notice: None, cookie_updates: vec![],
    };
    let control = Arc::new(RoomControl::new());
    let mut stop_rx = control.stop_tx.subscribe();
    let recording_task = tokio::spawn({
        let state = state.clone(); let room = room.clone(); let resolution = resolution.clone(); let control = control.clone();
        async move { crate::engine::run_recording_session(&state, &room, &resolution, &control, &mut stop_rx).await; }
    });
    // Wait until actual FFmpeg has produced bytes and the runtime confirms local capture.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut grew = false;
    while Instant::now() < deadline {
        let rt = state.get_runtime(room_id).await;
        let h = state.health().await;
        if rt.status == "recording" && rt.recording_id.is_some() && h.recording.iter().any(|v| v.recording.source == RecordingSource::Local && v.recording.size_bytes > 0) {
            grew = true; break;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert!(grew, "real local fallback capture should produce growing bytes");
    // The background merge finishing AFTER capture started was the production race.
    manager.process_merge_session(sid).await;
    manager.reconcile_room_ui(room_id).await;
    for _ in 0..3 {
        manager.mutate_session(sid, |s| { s.updating_room_runtime = !s.updating_room_runtime; }).await;
        let h = state.health().await;
        let active = h.recording.iter().find(|v| v.recording.source == RecordingSource::Local).expect("local recording active");
        assert_eq!(active.recording.status, RecordingStatus::Recording, "files growing must not be shown as finalizing");
        assert_eq!(h.rooms.recording, 1); assert_eq!(h.rooms.local_recording, 1); assert_eq!(h.rooms.stopping, 0);
        let rv = state.rooms_view().await;
        let v = rv.iter().find(|r| r.room.id == room_id).unwrap();
        assert_eq!(v.runtime.status, "recording"); assert!(!v.runtime.stopping && v.runtime.local_fallback_active);
        tokio::time::sleep(Duration::from_millis(180)).await;
    }
    let saved = manager.session_by_id(sid).await.unwrap();
    assert_eq!(saved.status, SessionStatus::Completed);
    assert!(saved.handed_over && saved.local_fallback_active);
    // Let the short synthetic HLS finish naturally and pass through real local finalization.
    tokio::time::timeout(Duration::from_secs(20), recording_task).await.expect("local recording completes").unwrap();
    let rt = state.get_runtime(room_id).await;
    assert!(!rt.stopping, "after local finalization the stopping/finalizing flag must clear");
    assert!(rt.recording_id.is_none());
    let recs = state.recordings.read().await.clone();
    let rec = recs.iter().find(|r| r.room_id == room_id && r.source == RecordingSource::Local).expect("completed local recording");
    assert!(matches!(rec.status, RecordingStatus::Completed | RecordingStatus::Interrupted), "unexpected final status {:?} error {:?}", rec.status, rec.error);
    assert!(rec.size_bytes > 0 && !rec.files.is_empty(), "actual files recorded/metadata finalized");
    origin_handle.abort();
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_handover_reason_keeps_ownership_and_clear_all_persists_release() {
    let base = std::env::temp_dir().join(format!("lr-fallback-reasons-{}", uuid::Uuid::new_v4().simple()));
    let state = AppState::init(test_paths(&base)).await.unwrap();
    let manager = state.remote.clone();
    let reasons = ["no_host", "assign_failed", "host_offline", "host_delete", "force_end_task"];
    for (i, reason) in reasons.iter().enumerate() {
        let room_id = 910 + i as u64;
        let sid = format!("fallback-reason-{i}");
        manager.sessions.write().await.push(fallback_session_fixture(&sid, room_id, &base));
        manager.begin_local_fallback(&sid, room_id, reason).await;
        manager.process_merge_session(&sid).await;
        let s = manager.session_by_id(&sid).await.unwrap();
        assert_eq!(s.status, SessionStatus::Completed, "{reason}");
        assert_eq!(s.end_reason.as_deref(), Some(*reason));
        assert!(s.handed_over && s.local_fallback_active, "{reason} must keep durable local ownership");
    }
    assert_eq!(manager.fallback_rooms.read().await.len(), reasons.len());
    manager.clear_all_fallbacks().await;
    assert!(manager.fallback_rooms.read().await.is_empty());
    let persisted = manager.store.load_sessions();
    for i in 0..reasons.len() {
        let s = persisted.iter().find(|s| s.id == format!("fallback-reason-{i}")).unwrap();
        assert!(!s.local_fallback_active, "clear_all must persist release");
        assert!(s.handed_over);
    }
    let _ = fs::remove_dir_all(&base);
}
