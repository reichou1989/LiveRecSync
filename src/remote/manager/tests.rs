use super::*;
use super::upgrades::*;
use super::diagnostics::*;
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
