use super::*;

impl RemoteManager {

    pub(crate) async fn find_reusable_session(&self, room_id: u64) -> Option<RemoteSession> {
        self.sessions
            .read()
            .await
            .iter()
            .rev()
            .find(|s| {
                s.room_id == room_id
                    && !s.ending
                    && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
            })
            .cloned()
    }

    pub(crate) async fn start_session(&self, state: &Arc<AppState>, room: &Room, resolution: &RoomResolution) -> Result<String, String> {
        let settings = state.settings.read().await.clone();
        let active_root = state.active_recordings_dir().await;
        let now = now_ts();
        let dt: DateTime<Local> = DateTime::from_timestamp(now, 0)
            .map(|d| d.with_timezone(&Local))
            .unwrap_or_else(Local::now);
        let anchor = if !resolution.anchor_name.trim().is_empty() {
            resolution.anchor_name.trim().to_string()
        } else if !room.anchor_name.trim().is_empty() {
            room.anchor_name.clone()
        } else {
            format!("{}直播间{}", room.platform.display_name(), room.room_key)
        };
        let title = if !resolution.title.trim().is_empty() { resolution.title.clone() } else { room.title.clone() };
        let platform_folder = sanitize_component(room.platform.display_name(), 24);
        let anchor_folder = sanitize_component(&anchor, 40);
        let date_folder = dt.format("%Y-%m-%d").to_string();
        let archive_dir = active_root.join(platform_folder).join(anchor_folder).join(date_folder);
        std::fs::create_dir_all(&archive_dir).map_err(|e| format!("创建远程归档目录失败：{e}"))?;
        let file_prefix = make_session_file_prefix(&anchor, now, &archive_dir);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let staging_dir = active_root.join(".liverecsync-remote").join(&id);
        std::fs::create_dir_all(staging_dir.join("segments")).map_err(|e| format!("创建远程暂存目录失败：{e}"))?;
        let translated_title = if settings.translate_enabled
            && settings.translate_platforms.contains(&room.platform)
            && room.media.title_translated_source.trim() == title.trim()
        {
            room.media.title_translated.trim().to_string()
        } else {
            String::new()
        };
        let session = RemoteSession {
            id: id.clone(),
            room_id: room.id,
            platform: room.platform,
            anchor_name: anchor,
            title,
            title_translated: translated_title,
            quality: room.quality,
            root_dir: active_root.display().to_string(),
            archive_dir: archive_dir.display().to_string(),
            staging_dir: staging_dir.display().to_string(),
            file_prefix,
            started_at: now,
            ended_at: None,
            status: SessionStatus::Active,
            next_seq: 1,
            next_part: 1,
            attempts: Vec::new(),
            segments: Default::default(),
            current_group: Vec::new(),
            current_group_duration: 0.0,
            current_group_fingerprint: None,
            hosts_used: Vec::new(),
            last_host_id: None,
            last_host_name: None,
            local_fallback_active: false,
            handed_over: false,
            ending: false,
            end_reason: None,
            last_error: None,
            stats: Default::default(),
            created_remote_recording_ids: Vec::new(),
            updating_room_runtime: false,
            last_merge_attempt_at: 0,
            incomplete: false,
            missing_segments: Vec::new(),
        };
        {
            let mut sessions = self.sessions.write().await;
            sessions.push(session);
        }
        self.persist_sessions().await;
        append_room_log(&state.paths.room_log(room.id), &format!("创建远程录制会话 {id}"));
        Ok(id)
    }

    pub(crate) fn protocol_string(p: &StreamProtocol) -> String {
        match p {
            StreamProtocol::Hls => "hls",
            StreamProtocol::Flv => "flv",
            StreamProtocol::Rtmp => "rtmp",
            StreamProtocol::Other => "other",
        }
        .into()
    }

    pub(crate) async fn try_start_attempt(
        &self,
        state: &Arc<AppState>,
        session_id: &str,
        host_id: &str,
        room: &Room,
        resolution: &RoomResolution,
    ) -> Result<String, AgentCallError> {
        let Some(stream) = resolution.stream.as_ref() else {
            return Err(AgentCallError { status: None, code: "no_stream".into(), message: "无可用直播流".into() });
        };
        let (client, host, _) = self.client_for_host(host_id).await.map_err(|e| AgentCallError {
            status: None,
            code: "tunnel".into(),
            message: e,
        })?;
        let settings = state.settings.read().await.clone();
        let task_id = uuid::Uuid::new_v4().simple().to_string();
        let req = CreateTaskRequest {
            task_id: task_id.clone(),
            stream_url: stream.url.clone(),
            protocol: Self::protocol_string(&stream.protocol),
            headers: stream.headers.clone(),
            segment_secs: settings.remote_segment_minutes.saturating_mul(60).max(1),
            min_free_bytes: gb_to_bytes(host.min_free_gb),
            reserve_bytes: RESERVED_SEGMENT_BYTES,
        };
        let now = now_ts();
        // Persist the intent before talking to the Agent. If the HTTP response is lost after
        // the Agent started FFmpeg, the next poll can still adopt or stop the same task.
        self
            .mutate_session(session_id, |s| {
                let base_seq = s.next_seq;
                let status = if s.ending { AttemptStatus::HandedOver } else { AttemptStatus::Starting };
                s.attempts.push(TaskAttempt {
                    task_id: task_id.clone(),
                    host_id: host.id.clone(),
                    host_name: host.name.clone(),
                    base_seq,
                    status,
                    started_at: now,
                    ended_at: None,
                    last_seen_at: now,
                    stop_reason: None,
                    last_error: None,
                    last_remote_seq: 0,
                    final_seq_known: false,
                    last_agent_status: "requesting".into(),
                    stop_sent: false,
                });
                s.last_host_id = Some(host.id.clone());
                s.last_host_name = Some(host.name.clone());
                if !s.hosts_used.contains(&host.name) {
                    s.hosts_used.push(host.name.clone());
                }
            })
            .await
            .ok_or_else(|| AgentCallError { status: None, code: "no_session".into(), message: "会话不存在".into() })?;
        match client.create_task(&req).await {
            Ok(_) => {}
            Err(e) => {
                let uncertain = e.status.is_none() || e.code == "duplicate_task";
                if !uncertain {
                    let msg = e.to_string();
                    let tid = task_id.clone();
                    self.mutate_session(session_id, |s| {
                        if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                            a.final_seq_known = true;
                            a.ended_at = Some(now_ts());
                            a.status = AttemptStatus::Failed;
                            a.last_error = Some(msg);
                        }
                    })
                    .await;
                    return Err(e);
                }
                match client.task(&task_id).await {
                    Ok(view) => {
                        let tid = task_id.clone();
                        self.mutate_session(session_id, |s| {
                            if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                                a.last_agent_status = view.status.clone();
                                if a.status != AttemptStatus::HandedOver {
                                    a.status = match view.status.as_str() {
                                        "starting" => AttemptStatus::Starting,
                                        "recording" => AttemptStatus::Recording,
                                        "stopping" => AttemptStatus::Recording,
                                        "failed" => AttemptStatus::Failed,
                                        _ => AttemptStatus::Ended,
                                    };
                                }
                            }
                        })
                        .await;
                    }
                    Err(qe) if qe.code == "not_found" => {
                        let msg = e.to_string();
                        let tid = task_id.clone();
                        self.mutate_session(session_id, |s| {
                            if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                                a.final_seq_known = true;
                                a.ended_at = Some(now_ts());
                                a.status = AttemptStatus::Failed;
                                a.last_error = Some(msg);
                            }
                        })
                        .await;
                        return Err(e);
                    }
                    Err(_) => {
                        // Still uncertain: keep the attempt active and let the background pull
                        // loop resolve it instead of starting a duplicate task on another host.
                        let tid = task_id.clone();
                        self.mutate_session(session_id, |s| {
                            if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                                a.last_error = Some("启动结果确认中，等待后台查询".into());
                            }
                        })
                        .await;
                    }
                }
            }
        }
        self.update_runtime(host_id, |rt| rt.last_assign_ms = now_ts() * 1000).await;
        state
            .set_runtime(room.id, |rt| {
                rt.status = RoomPhase::Recording.as_str().into();
                rt.is_live = true;
                rt.last_checked_at = Some(now);
                rt.last_error = None;
                rt.error_code = None;
                rt.recording_id = Some(task_id.clone());
                rt.recording_started_at = Some(now);
                rt.retry_count = 0;
                rt.notice = Some(format!("远程录制中 · {}", host.name));
                rt.disabled_badge_until = None;
                rt.remote_host_id = Some(host.id.clone());
                rt.remote_host_name = Some(host.name.clone());
                rt.local_fallback_active = false;
                rt.remote_session_id = Some(session_id.to_string());
                rt.remote_phase = Some("recording".into());
            })
            .await;
        append_room_log(
            &state.paths.room_log(room.id),
            &format!("远程任务已下发：host={} task={} session={}", host.name, task_id, session_id),
        );
        self.session_notify.notify_waiters();
        Ok(task_id)
    }

    pub(crate) async fn begin_local_fallback(&self, session_id: &str, room_id: u64, reason: &str) {
        self.mutate_session(session_id, |s| {
            s.ending = true;
            s.end_reason = Some(reason.to_string());
            s.handed_over = true;
            s.local_fallback_active = true;
            if !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                s.status = SessionStatus::Draining;
            }
            for a in s.attempts.iter_mut() {
                if !a.final_seq_known && matches!(a.status, AttemptStatus::Starting | AttemptStatus::Recording) {
                    a.status = AttemptStatus::HandedOver;
                }
            }
        })
        .await;
        self.fallback_rooms.write().await.insert(room_id, FallbackRoom { session_id: session_id.to_string() });
        self.session_notify.notify_waiters();
    }

    pub(crate) async fn trigger_local_fallback(&self, session_id: &str, room_id: u64, reason: &str) {
        self.begin_local_fallback(session_id, room_id, reason).await;
        if let Some(s) = self.session_by_id(session_id).await {
            if let Some(a) = s.attempts.iter().rev().find(|a| !a.final_seq_known) {
                if let Ok((c, _, _)) = self.client_for_host(&a.host_id).await {
                    let _ = c.stop_task(&a.task_id, "fallback").await;
                }
            }
        }
    }

    pub(crate) async fn end_session(&self, session_id: &str, reason: &str) {
        let Some(sess) = self.session_by_id(session_id).await else { return };
        if sess.ending {
            return;
        }
        self.mutate_session(session_id, |s| {
            s.ending = true;
            s.end_reason = Some(reason.to_string());
            s.status = SessionStatus::Draining;
        })
        .await;
        if let Some(a) = sess.attempts.iter().rev().find(|a| !a.final_seq_known) {
            let stop_reason = match reason {
                "engine_stop" => "engine_stop",
                "room_disabled" => "room_disabled",
                "room_deleted" => "room_deleted",
                "platform_offline" => "stopped",
                _ => "stopped",
            };
            if let Ok((c, _, _)) = self.client_for_host(&a.host_id).await {
                if c.stop_task(&a.task_id, stop_reason).await.is_ok() {
                    let tid = a.task_id.clone();
                    self.mutate_session(session_id, |s| {
                        if let Some(x) = s.attempts.iter_mut().find(|x| x.task_id == tid) {
                            x.stop_sent = true;
                        }
                    })
                    .await;
                }
            }
        }
        self.session_notify.notify_waiters();
    }

    pub(crate) async fn wait_session_finished(&self, session_id: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(s) = self.session_by_id(session_id).await {
                if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                    return true;
                }
            } else {
                return true;
            }
            if self.shutdown.load(Ordering::SeqCst) || Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub async fn supervise_room(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        room: &Room,
        initial: &RoomResolution,
        control: &Arc<RoomControl>,
        stop_rx: &mut watch::Receiver<bool>,
    ) -> RemoteRoomOutcome {
        if self.fallback_rooms.read().await.contains_key(&room.id) {
            return RemoteRoomOutcome::Fallback;
        }
        let mut resolution = initial.clone();
        let session_id = match self.find_reusable_session(room.id).await {
            Some(s) => s.id,
            None => match self.start_session(state, room, &resolution).await {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(room_id = room.id, error = %e, "创建远程会话失败，回退本地录制");
                    return RemoteRoomOutcome::Fallback;
                }
            },
        };
        let settings = state.settings.read().await.clone();
        let poll_delay = Duration::from_secs(settings.poll_interval_secs.max(5));
        let mut last_platform_poll = Instant::now();
        let mut prev_active_task: Option<String> = None;
        let mut excluded: HashSet<String> = HashSet::new();

        loop {
            if self.shutdown.load(Ordering::SeqCst)
                || state.shutting_down.load(Ordering::SeqCst)
                || self.state_ref().is_none()
            {
                return RemoteRoomOutcome::Handled;
            }
            if *stop_rx.borrow() {
                let current_room = state.rooms.read().await.iter().find(|r| r.id == room.id).cloned();
                let reason = if state.paused.load(Ordering::SeqCst) {
                    "engine_stop"
                } else if current_room.is_none() {
                    "room_deleted"
                } else if current_room.as_ref().map(|r| !r.enabled).unwrap_or(true) {
                    "room_disabled"
                } else {
                    "stopped"
                };
                self.end_session(&session_id, reason).await;
                let wait = if reason == "engine_stop" { Duration::from_secs(150) } else { Duration::from_secs(45) };
                let _ = self.wait_session_finished(&session_id, wait).await;
                // A closed room must not keep an enabled caret while a late agent finalizer
                // drains the last slice in the background.
                if reason == "room_disabled"
                    && state.rooms.read().await.iter().any(|r| r.id == room.id && !r.enabled)
                {
                    state.set_runtime(room.id, |rt| {
                        rt.stopping = false;
                        rt.status = RoomPhase::Disabled.as_str().into();
                        rt.remote_phase = None;
                        rt.is_live = false;
                        rt.notice = Some("已暂停该直播间的值守".into());
                    }).await;
                } else {
                    self.reconcile_room_ui(room.id).await;
                    if reason == "stopped" {
                        let _ = self.clear_room_fallback(room.id).await;
                        let _ = state
                            .update_room(
                                room.id,
                                crate::models::RoomPatch {
                                    enabled: Some(false),
                                    ..Default::default()
                                },
                            )
                            .await;
                        self.reconcile_room_ui(room.id).await;
                    }
                }
                return RemoteRoomOutcome::Handled;
            }
            if self.fallback_rooms.read().await.contains_key(&room.id) {
                return RemoteRoomOutcome::Fallback;
            }
            let Some(sess) = self.session_by_id(&session_id).await else {
                return RemoteRoomOutcome::Handled;
            };
            if matches!(sess.status, SessionStatus::Completed | SessionStatus::Failed) {
                return RemoteRoomOutcome::Handled;
            }
            if sess.handed_over && sess.local_fallback_active {
                return RemoteRoomOutcome::Fallback;
            }
            let current_room = state.rooms.read().await.iter().find(|r| r.id == room.id).cloned();
            let Some(current_room) = current_room else {
                self.end_session(&session_id, "room_deleted").await;
                let _ = self.wait_session_finished(&session_id, Duration::from_secs(30)).await;
                return RemoteRoomOutcome::Handled;
            };
            if !current_room.enabled {
                self.end_session(&session_id, "room_disabled").await;
                let _ = self.wait_session_finished(&session_id, Duration::from_secs(30)).await;
                if state.rooms.read().await.iter().any(|r| r.id == room.id && !r.enabled) {
                    state.set_runtime(room.id, |rt| {
                        rt.status = RoomPhase::Disabled.as_str().into();
                        rt.stopping = false;
                        rt.remote_phase = None;
                        rt.is_live = false;
                        rt.notice = Some("已暂停该直播间的值守".into());
                    }).await;
                } else {
                    self.reconcile_room_ui(room.id).await;
                }
                return RemoteRoomOutcome::Handled;
            }

            let active_attempt = sess
                .attempts
                .iter()
                .rev()
                .find(|a| !a.final_seq_known)
                .cloned();

            if let Some(attempt) = active_attempt {
                prev_active_task = Some(attempt.task_id.clone());
                excluded.clear();
                // Keep the room runtime in sync with the actual remote task. This covers
                // reattaching to a persisted session after an app restart/upgrade and the
                // periodic light platform refresh inside this supervisor loop.
                state
                    .set_runtime(room.id, |rt| {
                        rt.status = RoomPhase::Recording.as_str().into();
                        rt.is_live = true;
                        rt.last_error = None;
                        rt.error_code = None;
                        rt.notice = Some(format!("远程录制中 · {}", attempt.host_name));
                        rt.disabled_badge_until = None;
                        rt.remote_host_id = Some(attempt.host_id.clone());
                        rt.remote_host_name = Some(attempt.host_name.clone());
                        rt.local_fallback_active = false;
                        rt.remote_session_id = Some(session_id.clone());
                        rt.remote_phase = Some("recording".into());
                    })
                    .await;
                // Offline fallback timer (background maintenance also enforces this).
                let rt = self.host_runtime(&attempt.host_id).await;
                let timing = self.liveness().await;
                if !self.is_config_updating(&attempt.host_id)
                    && rt.tracker.fallback_due(now_ts(), timing.fallback_after_secs)
                {
                    self.trigger_local_fallback(&session_id, room.id, "host_offline").await;
                    return RemoteRoomOutcome::Fallback;
                }
                if last_platform_poll.elapsed() >= poll_delay {
                    last_platform_poll = Instant::now();
                    match state.resolve_room_once(&current_room).await {
                        Ok(res) => {
                            if !res.live {
                                self.end_session(&session_id, "platform_offline").await;
                                let _ = self.wait_session_finished(&session_id, Duration::from_secs(45)).await;
                                return RemoteRoomOutcome::Handled;
                            }
                            if res.stream.is_some() {
                                resolution = res;
                            }
                        }
                        Err(e) => {
                            state
                                .set_runtime(room.id, |r| {
                                    r.remote_error = Some(format!("检测直播状态暂时失败：{e}"));
                                })
                                .await;
                        }
                    }
                }
                let _ = &control.wake;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(450)) => {}
                    _ = stop_rx.changed() => {}
                    _ = control.wake.notified() => {}
                    _ = self.session_notify.notified() => {}
                }
                continue;
            }

            // No unfinal attempt: either ending/draining, or need to schedule a new attempt.
            if sess.ending {
                if matches!(sess.status, SessionStatus::Completed | SessionStatus::Failed) {
                    return RemoteRoomOutcome::Handled;
                }
                if self.wait_session_finished(&session_id, Duration::from_secs(2)).await {
                    return RemoteRoomOutcome::Handled;
                }
                continue;
            }
            if prev_active_task.take().is_some() {
                // A task ended/reconnected: force a fresh platform resolve before re-dispatch.
                last_platform_poll = Instant::now() - poll_delay;
            }
            if last_platform_poll.elapsed() >= poll_delay {
                last_platform_poll = Instant::now();
                match state.resolve_room_once(&current_room).await {
                    Ok(res) => {
                        if !res.live {
                            self.end_session(&session_id, "platform_offline").await;
                            let _ = self.wait_session_finished(&session_id, Duration::from_secs(20)).await;
                            return RemoteRoomOutcome::Handled;
                        }
                        if res.stream.is_some() {
                            resolution = res;
                        }
                    }
                    Err(e) => {
                        state
                            .set_runtime(room.id, |r| {
                                r.remote_error = Some(format!("重连前解析失败：{e}"));
                            })
                            .await;
                    }
                }
            }
            if !resolution.live || resolution.stream.is_none() {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(600)) => {}
                    _ = stop_rx.changed() => {}
                }
                continue;
            }
            match self.choose_host_excluding(&excluded).await {
                ScheduleDecision::WaitForJudgment => {
                    state
                        .set_runtime(room.id, |rt| {
                            rt.remote_phase = Some("waiting_judgment".into());
                            rt.notice = Some("远程主机心跳判定中，等待调度完成".into());
                        })
                        .await;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                        _ = stop_rx.changed() => {}
                    }
                }
                ScheduleDecision::NoHost => {
                    self.begin_local_fallback(&session_id, room.id, "no_host").await;
                    append_room_log(&state.paths.room_log(room.id), "没有可用的远程主机，切换本机兜底");
                    return RemoteRoomOutcome::Fallback;
                }
                ScheduleDecision::Assign(host_id) => {
                    match self.try_start_attempt(state, &session_id, &host_id, &current_room, &resolution).await {
                        Ok(_) => {
                            last_platform_poll = Instant::now();
                        }
                        Err(e) => {
                            let code = e.code.clone();
                            let msg = e.to_string();
                            self.store.append_event(&format!("assign host={host_id} failed code={code}: {msg}"));
                            excluded.insert(host_id.clone());
                            self.update_runtime(&host_id, |rt| rt.last_error = Some(format!("任务下发失败：{msg}"))).await;
                            if excluded.len() >= self.hosts.read().await.len().saturating_add(1) {
                                self.begin_local_fallback(&session_id, room.id, "assign_failed").await;
                                return RemoteRoomOutcome::Fallback;
                            }
                        }
                    }
                }
            }
        }
    }
}
