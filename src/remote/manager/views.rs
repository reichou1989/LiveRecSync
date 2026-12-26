use super::*;
use super::upgrades::GITHUB_SELF_UPDATE_MIN_AGENT_VERSION;

impl RemoteManager {

    /// A remote attempt has ended. Do not leave its stop label behind once no live worker or
    /// uncompleted cleanup can own it. Per-room worker state is reset on release, so a paused
    /// engine must not be mistaken for a still-running stop.
    /// Do not regress a completed remote attempt to stopping while its owning worker is running.
    /// A separately running worker publishes active recording from the session as its authority.
    pub(crate) async fn reconcile_room_ui(&self, room_id: u64) {
        let Some(state) = self.state_ref() else { return };
        let room = state.rooms.read().await.iter().find(|r| r.id == room_id).cloned();
        let (has_session, _current_remote) = {
            let sessions = self.sessions.read().await;
            let matching: Vec<_> = sessions.iter().filter(|s| s.room_id == room_id).collect();
            let current = matching.iter().rev().find(|s| !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed));
            (matching.iter().any(|s| s.ending || s.status == SessionStatus::Draining), current.map(|s| {
                let active = s.attempts.iter().rev().any(|a| {
                    matches!(a.status, AttemptStatus::Starting | AttemptStatus::Recording) && !a.final_seq_known
                });
                (active && !s.local_fallback_active, if s.ending || s.status == SessionStatus::Draining { "draining" }
                 else if active { "recording" } else if s.local_fallback_active { "fallback_wait" } else { "waiting_judgment" })
            }))
        };
        let has_fallback = self.fallback_rooms.read().await.contains_key(&room_id);
        if has_fallback {
            // Local fallback owns the runtime. Remote session Draining/Completed
            // transitions (including reconcile calls from background merge/pull)
            // may only refresh remote metadata here; they must never rewrite the
            // local recorder's status, stopping flag, liveness or recording id.
            state.set_runtime(room_id, |rt| {
                rt.remote_host_id = None;
                rt.remote_host_name = None;
                rt.local_fallback_active = true;
                rt.remote_phase = Some("local_fallback".into());
                rt.remote_pending_segments = 0;
                rt.remote_queued_seconds = 0.0;
                rt.remote_error = None;
            }).await;
            return;
        }
        let required_disabled = room.as_ref().map(|r| !r.enabled).unwrap_or(true) || state.paused.load(Ordering::SeqCst);
        let draining = has_session && !required_disabled;
        state.set_runtime(room_id, |rt| {
            if !has_fallback {
                rt.remote_host_id = None;
                rt.remote_host_name = None;
                rt.local_fallback_active = false;
                rt.remote_session_id = None;
            }
            rt.remote_pending_segments = 0;
            rt.remote_queued_seconds = 0.0;
            rt.remote_error = None;
            rt.remote_phase = if has_fallback { Some("local_fallback".into()) } else { None };
            rt.stopping = draining || has_fallback;
            rt.is_live = false;
            if room.is_none() {
                rt.status = "disabled".into();
            } else if has_fallback {
                rt.status = "stopping".into();
            } else if required_disabled {
                rt.status = RoomPhase::Disabled.as_str().into();
                rt.notice = Some(if state.paused.load(Ordering::SeqCst) { "录制引擎已停止，请在概览页启动引擎" } else { "已暂停该直播间的值守" }.into());
            } else {
                // A new worker is still deciding whether this remote phase should be active. Do not
                // leave a completed session's badge on the room while that is decided.
                rt.status = RoomPhase::Pending.as_str().into();
                rt.notice = Some("远程录制已停止".into());
            }
        }).await;
        let _ = _current_remote;
        let Some(state) = self.state_ref() else { return };
        let room_enabled = state.rooms.read().await.iter().find(|r| r.id == room_id).map(|r| r.enabled);
        let next = {
            let sessions = self.sessions.read().await;
            let draining = sessions.iter().any(|s| s.room_id == room_id && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) && s.ending);
            draining || self.fallback_rooms.read().await.contains_key(&room_id)
        };
        state
            .set_runtime(room_id, |rt| {
                if next {
                    rt.status = "stopping".into();
                    rt.stopping = true;
                    rt.remote_phase = Some("draining".into());
                    rt.is_live = false;
                } else {
                    rt.stopping = false;
                    rt.remote_phase = None;
                    rt.remote_pending_segments = 0;
                    rt.remote_queued_seconds = 0.0;
                    rt.local_fallback_active = false;
                    rt.remote_session_id = None;
                    rt.remote_host_id = None;
                    rt.remote_host_name = None;
                    rt.remote_error = None;
                    rt.is_live = false;
                    rt.notice = if room_enabled.is_none() {
                        None
                    } else if state.paused.load(Ordering::SeqCst) {
                        Some("录制引擎已停止，请在概览页启动引擎".into())
                    } else if room_enabled == Some(false) {
                        Some("已暂停该直播间的值守".into())
                    } else {
                        Some("远程录制已停止".into())
                    };
                    rt.status = if room_enabled.is_none() || state.paused.load(Ordering::SeqCst) || room_enabled == Some(false) {
                        "disabled".into()
                    } else {
                        RoomPhase::Pending.as_str().into()
                    };
                }
            })
            .await;
    }

    pub(crate) async fn pending_pull_for_host(&self, host_id: &str) -> HostPendingPull {
        let sessions = self.sessions.read().await;
        let mut segments = 0u32;
        let mut bytes = 0u64;
        for s in sessions.iter() {
            if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                continue;
            }
            for seg in s.segments.values() {
                if seg.host_id == host_id && seg.state == SegmentSyncState::Pending {
                    segments += 1;
                    bytes = bytes.saturating_add(seg.size_bytes);
                }
            }
        }
        HostPendingPull { segments, bytes }
    }

    pub(crate) async fn active_attempts_on_host(&self, host_id: &str) -> u32 {
        let sessions = self.sessions.read().await;
        let mut count = 0u32;
        for s in sessions.iter() {
            if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                continue;
            }
            if s.attempts.iter().any(|a| a.host_id == host_id && !a.final_seq_known) {
                count += 1;
            }
        }
        count
    }

    pub async fn hosts_view(&self) -> RemoteHostList {
        let timing = self.liveness().await;
        let hosts = self.hosts.read().await.clone();
        let runtime = self.runtime.read().await.clone();
        let sessions = self.sessions.read().await.clone();
        let quarantine_recent = self.quarantine_reviews.read().await.clone();
        let rooms_snapshot = if let Some(st) = self.state_ref() {
            st.rooms.read().await.clone()
        } else {
            Vec::new()
        };
        let now = now_ts();
        let mut views = Vec::with_capacity(hosts.len());
        let mut totals = RemoteHostTotals::default();
        for host in hosts {
            let rt = runtime.get(&host.id).cloned().unwrap_or_default();
            let state = state_for(&host, &rt, &timing);
            let pending = self.pending_pull_from(&sessions, &host.id);
            let active = Self::active_attempts_from(&sessions, &host.id);
            let mut old_files_tasks = 0u32;
            let mut old_files_segments = 0u32;
            let mut old_files_bytes = 0u64;
            for s in sessions.iter() {
                for a in s.attempts.iter().filter(|a| a.host_id == host.id && a.final_seq_known) {
                    let ended = a.ended_at.unwrap_or(a.last_seen_at);
                    if now.saturating_sub(ended) < (OLD_FILE_WARN_HOURS * 3600) as i64 {
                        continue;
                    }
                    let segs: Vec<&RemoteSegmentState> = s
                        .segments
                        .values()
                        .filter(|x| {
                            x.task_id == a.task_id
                                && !x.remote_acked
                                && !matches!(x.state, SegmentSyncState::Merged | SegmentSyncState::MergeFailed)
                        })
                        .collect();
                    if !segs.is_empty() {
                        old_files_tasks += 1;
                        old_files_segments += segs.len() as u32;
                        old_files_bytes = old_files_bytes.saturating_add(segs.iter().map(|x| x.size_bytes).sum::<u64>());
                    }
                }
            }
            let mut active_details: Vec<HostActiveRecording> = Vec::new();
            for session in sessions.iter().filter(|s| {
                !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && !s.local_fallback_active
            }) {
                let session_ending = session.ending || session.status == SessionStatus::Draining;
                let host_has_pending_work = session.segments.values().any(|seg| {
                    seg.host_id == host.id
                        && (seg.state == SegmentSyncState::Pending
                            || seg.state == SegmentSyncState::Verified
                            || (seg.state == SegmentSyncState::Merged && !seg.remote_acked))
                });
                let active_attempt = session.attempts.iter().rev().find(|a| {
                    a.host_id == host.id
                        && !a.final_seq_known
                        && matches!(a.status, AttemptStatus::Starting | AttemptStatus::Recording)
                });
                let latest_host_attempt = session.attempts.iter().rev().find(|a| a.host_id == host.id);
                let latest_session_attempt = session.attempts.last();
                let finalizing_attempt = if session_ending {
                    latest_host_attempt.filter(|a| {
                        host_has_pending_work
                            || latest_session_attempt
                                .map(|latest| latest.task_id == a.task_id)
                                .unwrap_or(false)
                    })
                } else {
                    None
                };
                let chosen = active_attempt.or(finalizing_attempt);
                if let Some(attempt) = chosen {
                    let phase = if active_attempt.is_some() && !session_ending {
                        "recording"
                    } else {
                        "finalizing"
                    };
                    let room = rooms_snapshot.iter().find(|r| r.id == session.room_id);
                    let room_key = room.map(|r| r.room_key.clone()).unwrap_or_else(|| format!("#{}", session.room_id));
                    let display_name = room
                        .map(|r| {
                            if !r.alias.trim().is_empty() {
                                r.alias.clone()
                            } else if !r.anchor_name.trim().is_empty() {
                                r.anchor_name.clone()
                            } else if !session.anchor_name.trim().is_empty() {
                                session.anchor_name.clone()
                            } else {
                                format!("{} {}", session.platform.display_name(), room_key)
                            }
                        })
                        .unwrap_or_else(|| session.anchor_name.clone());
                    active_details.push(HostActiveRecording {
                        room_id: session.room_id,
                        platform: session.platform,
                        room_key,
                        anchor_name: if !session.anchor_name.trim().is_empty() {
                            session.anchor_name.clone()
                        } else {
                            display_name.clone()
                        },
                        display_name,
                        task_id: attempt.task_id.clone(),
                        started_at: attempt.started_at,
                        elapsed_secs: (now - attempt.started_at).max(0) as u64,
                        phase: phase.to_string(),
                    });
                }
            }
            let judging_remaining = if state == HostRuntimeState::Judging {
                let left_failures = timing.offline_failures.saturating_sub(rt.tracker.consecutive_failures);
                left_failures.saturating_mul(timing.heartbeat_secs as u32)
            } else {
                0
            };
            let fallback_remaining = if let Some(last) = rt.tracker.last_success_at {
                let due = last + timing.fallback_after_secs as i64;
                let active_here = sessions.iter().any(|s| {
                    !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                        && !s.ending
                        && s.attempts.iter().any(|a| a.host_id == host.id && !a.final_seq_known)
                });
                if active_here && now < due && rt.tracker.consecutive_failures > 0 {
                    Some((due - now).max(0) as u32)
                } else {
                    None
                }
            } else {
                None
            };
            let (can_delete, delete_block_reason) = if host.deletion_requested {
                (false, Some("主机正在删除收尾中".to_string()))
            } else if host.enabled {
                (false, Some("请先停用远程主机".to_string()))
            } else if pending.segments > 0 {
                (
                    false,
                    Some(format!("仍有 {} 个存续 TS 待拉回（{:.1} MB）", pending.segments, pending.bytes as f64 / 1024.0 / 1024.0)),
                )
            } else {
                (true, None)
            };
            totals.total += 1;
            if state == HostRuntimeState::Online || state == HostRuntimeState::Judging {
                totals.online += 1;
            }
            totals.active_recordings += active;
            if state == HostRuntimeState::PendingDeploy {
                totals.pending_deploy += 1;
            }
            let latest = self.latest_agent_target();
            let current_agent = rt.agent_version.trim();
            let agent_outdated = !current_agent.is_empty() && version_lt(current_agent, &latest);
            let agent_can_hot_upgrade = !current_agent.is_empty() && !version_lt(current_agent, GITHUB_SELF_UPDATE_MIN_AGENT_VERSION);
            let up = self.upgrades.lock().unwrap_or_else(|e| e.into_inner()).get(&host.id).cloned().unwrap_or_default();
            let (hysteria_latest, ffmpeg_latest) = self.latest_component_values();
            let current_hysteria = normalize_version(rt.hysteria_version.trim(), 3);
            let current_ffmpeg_raw = rt.ffmpeg_version.trim();
            let current_ffmpeg = normalize_ffmpeg_version(current_ffmpeg_raw);
            let components = vec![
                HostComponentStatus {
                    id: "agent".into(),
                    label: "Agent".into(),
                    current: current_agent.to_string(),
                    latest: latest.clone(),
                    outdated: agent_outdated,
                    can_online_update: agent_can_hot_upgrade,
                },
                HostComponentStatus {
                    id: "hysteria".into(),
                    label: "Hysteria 2".into(),
                    current: current_hysteria.clone(),
                    latest: hysteria_latest.clone(),
                    outdated: !current_hysteria.is_empty() && version_lt(&current_hysteria, &hysteria_latest),
                    can_online_update: agent_can_hot_upgrade && !version_lt(current_agent, "1.0.21"),
                },
                HostComponentStatus {
                    id: "ffmpeg".into(),
                    label: "FFmpeg / ffprobe".into(),
                    current: current_ffmpeg.to_string(),
                    latest: ffmpeg_latest.clone(),
                    outdated: !current_ffmpeg.is_empty() && version_lt(&current_ffmpeg, &ffmpeg_latest),
                    can_online_update: agent_can_hot_upgrade && !version_lt(current_agent, "1.0.21"),
                },
            ];
    let mine: Vec<&crate::remote::models::QuarantineReview> = quarantine_recent.iter().filter(|r| r.host_id == host.id && (matches!(r.status.as_str(), "pending" | "recovering") || (r.status == "recovered" && r.cleanup_awaiting_confirm))).collect();
            let quarantine_pending_count = mine.len() as u32;
            let quarantine_pending_bytes = mine.iter().map(|r| r.size_bytes).sum();
            let quarantine_earliest_deadline = mine.iter().map(|r| r.deadline).filter(|d| *d > 0).min().unwrap_or(0);
            views.push(RemoteHostUi {
                host: host.clone(),
                status: state,
                state_label: state_label(state).into(),
                paired: host.deploy_state == HostDeployState::Paired,
                last_heartbeat_at: rt.tracker.last_failure_at.or(rt.tracker.last_success_at),
                last_success_at: rt.tracker.last_success_at,
                consecutive_failures: rt.tracker.consecutive_failures,
                judging_remaining_secs: judging_remaining,
                fallback_remaining_secs: fallback_remaining,
                active_recordings: active,
                active_recording_details: active_details,
                old_files_tasks,
                old_files_segments,
                old_files_bytes,
                latest_agent_version: latest,
                agent_outdated,
                agent_can_hot_upgrade,
                upgrade_state: up.state,
                upgrade_progress: up.progress,
                upgrade_message: up.message,
                upgrade_target_version: up.target_version,
                upgrade_updated_at: up.updated_at,
                components,
                pending_pull_segments: pending.segments,
                pending_pull_bytes: pending.bytes,
                config_revision_ok: rt.config_revision_seen == host.config_revision,
                agent_version: rt.agent_version.clone(),
                hysteria_version: rt.hysteria_version.clone(),
                ffmpeg_version: rt.ffmpeg_version.clone(),
                tunnel_state: rt.tunnel_state.clone(),
                last_error: rt.last_error.clone().or(host.last_error.clone()),
                metrics: rt.metrics.clone(),
                metrics_history: rt.history.iter().cloned().collect(),
                can_delete,
                delete_block_reason,
                deleting: host.deletion_requested,
                quarantine_pending_count,
                quarantine_pending_bytes,
                quarantine_earliest_deadline,
            });
        }
        RemoteHostList { hosts: views, totals }
    }

    pub(crate) fn pending_pull_from(&self, sessions: &[RemoteSession], host_id: &str) -> HostPendingPull {
        let mut segments = 0u32;
        let mut bytes = 0u64;
        for s in sessions.iter() {
            if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                continue;
            }
            for seg in s.segments.values() {
                if seg.host_id == host_id && seg.state == SegmentSyncState::Pending {
                    segments += 1;
                    bytes = bytes.saturating_add(seg.size_bytes);
                }
            }
        }
        HostPendingPull { segments, bytes }
    }

    pub(crate) fn active_attempts_from(sessions: &[RemoteSession], host_id: &str) -> u32 {
        sessions
            .iter()
            .filter(|s| {
                !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                    && s.attempts.iter().any(|a| a.host_id == host_id && !a.final_seq_known)
            })
            .count() as u32
    }

    pub async fn room_ui_snapshot(&self) -> HashMap<u64, RoomRemoteUi> {
        let sessions = self.sessions.read().await.clone();
        let mut out: HashMap<u64, RoomRemoteUi> = HashMap::new();
        for s in sessions.iter().filter(|s| {
            !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                || s.segments
                    .values()
                    .any(|x| !x.remote_acked && x.state != SegmentSyncState::MergeFailed)
        }) {
            let active = s.attempts.iter().rev().find(|a| {
                matches!(a.status, AttemptStatus::Starting | AttemptStatus::Recording) && !a.final_seq_known
            });
            out.insert(
                s.room_id,
                RoomRemoteUi {
                    room_id: s.room_id,
                    record_mode: RecordMode::Remote,
                    remote_recording: active.is_some() && !s.local_fallback_active,
                    remote_host_id: active.map(|a| a.host_id.clone()),
                    remote_host_name: active.map(|a| a.host_name.clone()),
                    local_fallback_active: s.local_fallback_active && s.handed_over,
                    session_id: Some(s.id.clone()),
                    phase: Some(if s.local_fallback_active && s.handed_over {
                        "local_fallback".into()
                    } else {
                        match s.status {
                            SessionStatus::Active => if s.ending { "draining" } else { "recording" }.into(),
                            SessionStatus::Reconnecting => "reconnecting".into(),
                            SessionStatus::FallbackWait => "fallback_wait".into(),
                            SessionStatus::Draining => "draining".into(),
                            SessionStatus::Completed => "completed".into(),
                            SessionStatus::Failed => "failed".into(),
                        }
                    }),
                    stopping: !self.shutdown.load(Ordering::SeqCst)
                        && self.state_ref().map(|st| !st.paused.load(Ordering::SeqCst)).unwrap_or(true)
                        && (s.ending || s.status == SessionStatus::Draining)
                        && !s.local_fallback_active,
                    pending_segments: s.pending_download_count(),
                    queued_seconds: s.current_group_duration,
                    last_error: s.last_error.clone(),
                },
            );
        }
        for (room_id, fb) in self.fallback_rooms.read().await.iter() {
            out.insert(
                *room_id,
                RoomRemoteUi {
                    room_id: *room_id,
                    record_mode: RecordMode::Remote,
                    remote_recording: false,
                    remote_host_id: None,
                    remote_host_name: None,
                    local_fallback_active: true,
                    session_id: Some(fb.session_id.clone()),
                    phase: Some("local_fallback".into()),
                    // Fallback ownership means local capture owns the room, not
                    // that the remote side is still stopping. Local runtime owns
                    // stopping/finalizing; this marker must remain false.
                    stopping: false,
                    pending_segments: out.get(room_id).map(|x| x.pending_segments).unwrap_or(0),
                    queued_seconds: out.get(room_id).map(|x| x.queued_seconds).unwrap_or(0.0),
                    last_error: None,
                },
            );
        }
        out
    }

    pub async fn active_recording_views(&self) -> Vec<crate::models::RecordingView> {
        let sessions = self.sessions.read().await.clone();
        let now = now_ts();
        let mut out = Vec::new();
        for s in sessions {
            if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) || s.local_fallback_active {
                continue;
            }
            let active = s.attempts.iter().rev().find(|a| {
                matches!(a.status, AttemptStatus::Starting | AttemptStatus::Recording) && !a.final_seq_known
            });
            let Some(attempt) = active else { continue };
            let queued_bytes: u64 = s
                .segments
                .values()
                .filter(|x| x.state == SegmentSyncState::Verified)
                .map(|x| x.size_bytes)
                .sum();
            let rec = Recording {
                id: format!("remote-active-{}", s.id),
                room_id: s.room_id,
                platform: s.platform,
                anchor_name: s.anchor_name.clone(),
                title: s.title.clone(),
                title_translated: s.title_translated.clone(),
                file_prefix: s.file_prefix.clone(),
                quality: s.quality,
                started_at: s.started_at,
                ended_at: None,
                duration_sec: 0.0,
                size_bytes: s.stats.merged_bytes + queued_bytes,
                status: if s.ending || s.status == SessionStatus::Draining { RecordingStatus::Finalizing } else { RecordingStatus::Recording },
                error: None,
                files: Vec::new(),
                work_dir: String::new(),
                archive_dir: s.archive_dir.clone(),
                kept_raw: false,
                root_dir: s.root_dir.clone(),
                source: RecordingSource::Remote,
                remote_hosts: vec![attempt.host_name.clone()],
                remote_session_id: s.id.clone(),
                incomplete: s.incomplete,
                missing_segments: s.missing_segments.iter().map(|m| m.global_seq).collect(),
            };
            let mut view = crate::models::RecordingView::from_recording(
                rec,
                true,
                Some(s.stats.merged_bytes + queued_bytes),
                Some((now - s.started_at).max(0) as f64),
            );
            if s.ending || s.status == SessionStatus::Draining {
                view.recording.status = RecordingStatus::Finalizing;
            }
            out.push(view);
        }
        out
    }

    pub async fn clear_room_fallback(&self, room_id: u64) {
        self.fallback_rooms.write().await.remove(&room_id);
        // Release both the in-memory ownership and its durable marker. `handed_over`
        // stays as history; `local_fallback_active` is the current ownership flag used
        // by restart recovery. Remote drain jobs remain untouched.
        let mut sessions = self.sessions.write().await;
        let mut changed = false;
        for s in sessions.iter_mut().filter(|s| s.room_id == room_id) {
            if s.local_fallback_active {
                s.local_fallback_active = false;
                changed = true;
            }
        }
        if changed {
            if let Err(e) = self.store.save_sessions(&sessions) {
                tracing::error!(room_id, error = %e, "保存兜底释放状态失败");
            }
        }
    }

    pub async fn clear_all_fallbacks(&self) {
        self.fallback_rooms.write().await.clear();
        let mut sessions = self.sessions.write().await;
        let mut changed = false;
        for s in sessions.iter_mut() {
            if s.local_fallback_active {
                s.local_fallback_active = false;
                changed = true;
            }
        }
        if changed {
            if let Err(e) = self.store.save_sessions(&sessions) {
                tracing::error!(error = %e, "保存全部兜底释放状态失败");
            }
        }
    }

    pub(crate) async fn host_snapshots(&self, excluded: &HashSet<String>) -> (Vec<RemoteHost>, Vec<HostSnapshot>, bool) {
        let timing = self.liveness().await;
        let hosts = self.hosts.read().await.clone();
        let runtime = self.runtime.read().await.clone();
        let mut any_judging = false;
        let mut snaps = Vec::new();
        for h in &hosts {
            if !h.enabled || h.deletion_requested {
                continue;
            }
            let rt = runtime.get(&h.id).cloned().unwrap_or_default();
            if excluded.contains(&h.id) {
                continue;
            }
            let state = state_for(h, &rt, &timing);
            if state == HostRuntimeState::Judging {
                any_judging = true;
            }
            let active = self.active_attempts_on_host(&h.id).await;
    let disk_ok = !rt.disk_low_blocked
        && crate::remote::planner::disk_eligible(
            rt.metrics.disk_free_bytes,
            gb_to_bytes(h.min_free_gb)
                .saturating_add(RESERVED_SEGMENT_BYTES)
                .saturating_add(DISK_RECOVERY_HYSTERESIS_BYTES),
        );
            snaps.push(HostSnapshot {
                id: h.id.clone(),
                enabled: true,
                state,
                active_recordings: active,
                max_recordings: h.max_recordings.max(1),
                disk_ok,
                last_assigned_at: rt.last_assign_ms,
            });
        }
        (hosts, snaps, any_judging)
    }

    pub(crate) async fn choose_host_excluding(&self, excluded: &HashSet<String>) -> ScheduleDecision {
        if let Some(st) = self.state_ref() {
            if !st.settings.read().await.remote_feature_enabled {
                return ScheduleDecision::NoHost;
            }
        }
        let (_hosts, snaps, any_judging) = self.host_snapshots(excluded).await;
        if any_judging {
            return ScheduleDecision::WaitForJudgment;
        }
        choose_host(&snaps)
    }
}
