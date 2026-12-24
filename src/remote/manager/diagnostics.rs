use super::*;

impl RemoteManager {

    /// Compare the controller's persisted attempts with the tasks that really exist
    /// (or really still have files) on one Agent. Never deletes historical data:
    /// an untracked *active* task is stopped immediately to bound damage; any
    /// already-ended/unacked mismatch is logged and surfaced by diagnostics until
    /// an operator decides whether to recover or destroy it.
    pub(crate) async fn reconcile_agent_tasks(self: &Arc<Self>, host_id: &str) {
        let Some(host) = self.host_by_id(host_id).await else { return };
        let Ok((client, _, _)) = self.client_for_host(host_id).await else { return };
        let Ok(view) = client.list_tasks().await else { return };
        let attempts: Vec<TaskAttempt> = self.sessions.read().await.iter()
            .flat_map(|s| s.attempts.iter().cloned()).collect();
        let by_id: HashMap<&str, &TaskAttempt> = attempts.iter().map(|a| (a.task_id.as_str(), a)).collect();
        for task in &view.tasks {
            let active = matches!(task.status.as_str(), "starting" | "recording" | "stopping");
            let unacked = task.segments.iter().filter(|s| !s.acked && !s.destroyed).count() as u64;
            let bytes: u64 = task.segments.iter().filter(|s| !s.acked && !s.destroyed).map(|s| s.size_bytes).sum();
            let tracked = by_id.get(task.id.as_str()).copied();
            let orphan_active = active && tracked.map(|a| a.final_seq_known).unwrap_or(true);
            let orphan_files = !active && unacked > 0 && tracked.map(|a| matches!(a.status, AttemptStatus::Failed)).unwrap_or(true);
            if orphan_active {
                let _ = client.stop_task(&task.id, "orphan_cleanup").await;
                self.store.append_event(&format!(
                    "ORPHAN_ACTIVE_STOPPED host={} task={} status={} controller_known={}",
                    host.name, task.id, task.status, tracked.is_some()
                ));
                tracing::warn!(target: "liverecsync::remote", host = %host.name, task_id = %task.id, "发现控制器未跟踪的活动Agent任务，已请求停止并保留分段");
            } else if orphan_files {
                let key = format!("orphan-files:{}:{}", task.id, unacked);
                let already = {
                    let map = self.runtime.read().await;
                    map.get(host_id).map(|rt| rt.reconcile_warned.contains(&key)).unwrap_or(false)
                };
                if !already {
                    self.update_runtime(host_id, |rt| { rt.reconcile_warned.insert(key); }).await;
                    self.store.append_event(&format!(
                        "ORPHAN_FILES_DETECTED host={} task={} unacked_segments={} unacked_bytes={} controller_attempt={}",
                        host.name, task.id, unacked, bytes,
                        tracked.map(|a| format!("{:?}", a.status)).unwrap_or_else(|| "missing".into())
                    ));
                    tracing::warn!(target: "liverecsync::remote", host = %host.name, task_id = %task.id, unacked, bytes, "发现Agent保留但控制器无法拉取的历史文件，请运行拉取自检并人工确认处置");
                }
            }
        }
    }

    pub async fn host_logs(
        &self,
        id: &str,
        lines: usize,
        source: &str,
        task_id: Option<&str>,
    ) -> Result<RemoteLogView, String> {
        let limit = lines.clamp(1, 2000);
        let host = self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let source = if source.trim().is_empty() { "agent" } else { source.trim() };
        let tail = |v: Vec<String>, n: usize| -> Vec<String> {
            let start = v.len().saturating_sub(n);
            v[start..].to_vec()
        };
        let local_scheduler = || -> Vec<String> {
            let (lines, _) = crate::log_utils::tail_text(
                &self.store.remote_log_path(),
                20000,
                2 * 1024 * 1024,
            );
            lines
                .into_iter()
                .filter(|l| l.contains(id) || l.contains(&host.name))
                .collect()
        };
        let local_hysteria = || -> Vec<String> {
            let (lines, _) = crate::log_utils::tail_text(
                &self.store.logs_dir.join(format!("hysteria-{id}.log")),
                limit,
                crate::log_utils::MAX_LOG_READ_BYTES,
            );
            lines
        };
        let mut out: Vec<String> = Vec::new();
        match source {
            "local_hysteria" => out = tail(local_hysteria(), limit),
            "local_scheduler" => out = tail(local_scheduler(), limit),
            "components" => {
                let (lines, _) = crate::log_utils::tail_text(
                    &self.store.logs_dir.join(format!("components-{id}.log")),
                    limit,
                    crate::log_utils::MAX_LOG_READ_BYTES,
                );
                out = lines;
            }
            "all" => {
                let per = (limit / 6).max(20);
                if let Ok((client, _, _)) = self.client_for_host(id).await {
                    if let Ok(view) = client.logs_source(limit, "all", task_id).await {
                        out.extend(view.lines.into_iter().take(limit.saturating_sub(per * 2)));
                    }
                }
                for line in tail(local_hysteria(), per) {
                    out.push(format!("[local_hysteria] {line}"));
                }
                for line in tail(local_scheduler(), per) {
                    out.push(format!("[local_scheduler] {line}"));
                }
                out = tail(out, limit);
            }
            "agent" | "hysteria" | "net" | "task" | "audit" => {
                match self.client_for_host(id).await {
                    Ok((client, _, _)) => match client.logs_source(limit, source, task_id).await {
                        Ok(view) => out = view.lines,
                        Err(e) => {
                            out.push(format!("[读取远程 {source} 日志失败] {e}"));
                            out.extend(tail(local_scheduler(), limit.saturating_sub(1)));
                        }
                    },
                    Err(e) => {
                        out.push(format!("[远程主机不可达，显示本机调度日志] {e}"));
                        out.extend(tail(local_scheduler(), limit.saturating_sub(1)));
                    }
                }
            }
            _ => out = tail(local_scheduler(), limit),
        }
        let age_s = std::fs::metadata(self.store.remote_log_path())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Ok(RemoteLogView {
            ok: true,
            lines: out,
            age_s,
        })
    }

    pub(crate) fn append_local_audit(&self, value: serde_json::Value) {
        self.store.append_audit(&value);
    }

    pub(crate) fn audit_expired_once(&self, host: &RemoteHost, task: &OldFileTask, session: Option<&RemoteSession>) {
        let key = format!("{}:{}", host.id, task.task_id);
        let mut seen = self.expired_audited.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.insert(key) {
            return;
        }
        if seen.len() > 4096 {
            let keys: Vec<String> = seen.iter().take(seen.len() - 2048).cloned().collect();
            for k in keys {
                seen.remove(&k);
            }
        }
        drop(seen);
        let reason = task.expiry_reason.clone().unwrap_or_else(|| "auto_expired".into());
        self.append_local_audit(serde_json::json!({
            "event": reason,
            "actor": if reason == "user_destroyed" { "user" } else { "agent" },
            "timestamp": now_ts(),
            "host_id": host.id,
            "host_name": host.name,
            "task_id": task.task_id,
            "room_id": session.map(|s| s.room_id).or(task.room_id),
            "anchor_name": session.map(|s| s.anchor_name.clone()).unwrap_or_else(|| task.anchor_name.clone()),
            "segments": task.expired_segments,
            "bytes": task.expired_bytes,
        }));
    }

    /// Query the Agent for terminal tasks with un-ACKed segments (including recently expired
    /// tombstones) and enrich them with local room/session mapping.
    pub async fn old_files(&self, id: &str) -> Result<OldFilesReport, String> {
        let host = self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let (client, _, _) = self.client_for_host(id).await?;
        let view = client.stale_files().await.map_err(|e| format!("读取远程旧文件失败：{e}"))?;
        let sessions = self.sessions.read().await.clone();
        let mut tasks = view.tasks;
        let mut old_tasks = 0u32;
        let mut old_segments = 0u32;
        let mut old_bytes = 0u64;
        let mut expired_tasks = 0u32;
        for t in tasks.iter_mut() {
            if let Some(s) = sessions.iter().find(|s| s.attempts.iter().any(|a| a.task_id == t.task_id)) {
                t.session_id = Some(s.id.clone());
                t.room_id = Some(s.room_id);
                t.anchor_name = s.anchor_name.clone();
                t.display_name = if s.anchor_name.trim().is_empty() { format!("#{}", s.room_id) } else { s.anchor_name.clone() };
                t.local_pending_segments = s.segments.values().filter(|seg| seg.task_id == t.task_id && seg.state == SegmentSyncState::Pending).count() as u32;
                t.local_can_pull = !t.expired && t.unacked_segments > 0;
                if t.expired {
                    self.audit_expired_once(&host, t, Some(s));
                }
            } else if t.expired {
                self.audit_expired_once(&host, t, None);
            }
            if t.old && !t.expired {
                old_tasks += 1;
                old_segments += t.unacked_segments;
                old_bytes = old_bytes.saturating_add(t.unacked_bytes);
            }
            if t.expired {
                expired_tasks += 1;
            }
        }
        Ok(OldFilesReport {
            ok: true,
            host_id: host.id.clone(),
            host_name: host.name.clone(),
            ttl_days: view.ttl_days,
            warn_hours: view.warn_hours,
            tasks,
            old_tasks,
            old_segments,
            old_bytes,
            expired_tasks,
            generated_at: view.generated_at,
        })
    }

    /// User explicitly requested to pull an old task. Re-ingest any un-ACKed Agent segments that
    /// are missing locally, reopen a terminal session for recovery, then pull in the background.
    pub async fn pull_old_files(self: &Arc<Self>, host_id: &str, task_id: &str) -> Result<String, String> {
        let host = self.host_by_id(host_id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let session_id = {
            let sessions = self.sessions.read().await;
            sessions
                .iter()
                .find(|s| s.attempts.iter().any(|a| a.task_id == task_id))
                .map(|s| s.id.clone())
                .ok_or_else(|| "本地找不到该任务对应的会话记录".to_string())?
        };
        let (client, _, _) = self.client_for_host(host_id).await?;
        let view = client.task(task_id).await.map_err(|e| format!("读取远程任务失败：{e}"))?;
        let now = now_ts();
        let mut added = 0u32;
        self.mutate_session(&session_id, |s| {
            let Some(attempt) = s.attempts.iter().find(|a| a.task_id == task_id).cloned() else { return };
            for seg in &view.segments {
                if seg.acked || seg.destroyed {
                    continue;
                }
                let global = attempt.base_seq + seg.seq.saturating_sub(1);
                if global >= s.next_seq {
                    s.next_seq = global + 1;
                }
                s.segments.entry(global).or_insert_with(|| {
                    added += 1;
                    RemoteSegmentState {
                        global_seq: global,
                        task_id: task_id.to_string(),
                        agent_seq: seg.seq,
                        host_id: host_id.to_string(),
                        host_name: host.name.clone(),
                        size_bytes: seg.size_bytes,
                        sha256: seg.sha256.clone(),
                        duration_sec: seg.duration_sec,
                        fingerprint: seg.fingerprint.clone(),
                        state: SegmentSyncState::Pending,
                        local_path: None,
                        remote_acked: false,
                        downloaded_at: None,
                        attempts: 0,
                        last_error: None,
                        missing_reason: None,
                        integrity_failures: 0,
                        no_progress_failures: 0,
                        next_retry_at: None,
                    }
                });
            }
            if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
                s.status = SessionStatus::Active;
                s.ended_at = None;
                s.ending = true;
                s.end_reason = Some("old_file_recovery".into());
                s.local_fallback_active = false;
                s.last_error = None;
                s.last_merge_attempt_at = 0;
            }
        })
        .await;
        self.append_local_audit(serde_json::json!({
            "event": "user_pull_requested", "actor": "user", "timestamp": now,
            "host_id": host_id, "host_name": host.name, "task_id": task_id, "session_id": session_id,
            "new_local_segments": added,
        }));
        let manager = self.clone();
        let sid = session_id.clone();
        let tid = task_id.to_string();
        tokio::spawn(async move {
            for _ in 0..600 {
                manager.process_pull_session(&sid).await;
                let done = manager.session_by_id(&sid).await.map(|s| {
                    !s.segments.values().any(|seg| seg.task_id == tid && seg.state == SegmentSyncState::Pending)
                }).unwrap_or(true);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            manager.session_notify.notify_waiters();
        });
        Ok("已开始拉取旧文件未 ACK 分段，后台会继续拉回、校验并按原规则合并".into())
    }

    /// User explicitly destroys un-ACKed remote TS for a task. The Agent records a tombstone and
    /// audit log; the controller records the user action and stops local retries for these pieces.
    pub async fn destroy_old_files(self: &Arc<Self>, host_id: &str, task_id: &str) -> Result<String, String> {
        let host = self.host_by_id(host_id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let (client, _, _) = self.client_for_host(host_id).await?;
        let before = client.stale_files().await.map_err(|e| format!("读取远程旧文件失败：{e}"))?;
        let target = before.tasks.iter().find(|t| t.task_id == task_id);
        let segs = target.map(|t| t.unacked_segments).unwrap_or(0);
        let bytes = target.map(|t| t.unacked_bytes).unwrap_or(0);
        let resp = client.destroy_task(task_id).await.map_err(|e| format!("销毁远程文件失败：{e}"))?;
        let now = now_ts();
        let session_id = {
            let sessions = self.sessions.read().await;
            sessions.iter().find(|s| s.attempts.iter().any(|a| a.task_id == task_id)).map(|s| s.id.clone())
        };
        if let Some(sid) = &session_id {
            self.mutate_session(sid, |s| {
                for seg in s.segments.values_mut() {
                    if seg.task_id == task_id && seg.state == SegmentSyncState::Pending {
                        seg.state = SegmentSyncState::MergeFailed;
                        seg.last_error = Some("远程未拉回片段已被用户主动销毁".into());
                    }
                }
                s.last_error = Some("远程未拉回片段已被用户主动销毁，缺失片段不会跳过合并".into());
            })
            .await;
        }
        self.expired_audited.lock().unwrap_or_else(|e| e.into_inner()).insert(format!("{}:{}", host_id, task_id));
        self.append_local_audit(serde_json::json!({
            "event": "user_destroyed", "actor": "user", "timestamp": now,
            "host_id": host_id, "host_name": host.name, "task_id": task_id,
            "session_id": session_id, "segments": segs, "bytes": bytes,
        }));
        self.store.append_event(&format!("USER_DESTROYED host={} task={} segments={} bytes={}", host.name, task_id, segs, bytes));
        Ok(resp.message)
    }

    /// Startup reconciliation for local staging directories: remove empty/completed dirs and
    /// temp artifacts, but never auto-delete non-empty orphan TS directories.
    pub async fn cleanup_local_staging(self: &Arc<Self>, state: &Arc<AppState>) {
        let root = state.active_recordings_dir().await;
        let base = root.join(".liverecsync-remote");
        let Ok(entries) = std::fs::read_dir(&base) else { return };
        let sessions = self.sessions.read().await.clone();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let sid = entry.file_name().to_string_lossy().to_string();
            let sess = sessions.iter().find(|s| s.id == sid);
            match sess {
                Some(s) if s.status == SessionStatus::Completed => {
                    let _ = std::fs::remove_dir_all(&path);
                }
                Some(s) if s.status == SessionStatus::Failed => {
                    // Keep unmerged TS for manual recovery/retry.
                    cleanup_temp_files_in(&path);
                }
                Some(_) => cleanup_temp_files_in(&path),
                None => {
                    let has_ts = dir_has_extension(&path, "ts");
                    if !has_ts {
                        let _ = std::fs::remove_dir_all(&path);
                    } else {
                        tracing::warn!(staging = %path.display(), "发现不属于任何远程会话的非空 TS 临时目录，已保留不自动删除");
                    }
                }
            }
        }
    }

    /// On-demand diagnosis for "why is this host not pulling segments". Read-only: performs
    /// health/task/Range probes and inspects local `.part` files without mutating either side.
    pub async fn diagnose_pull(&self, id: &str) -> Result<PullDiagnosticReport, String> {
        let host = self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let timing = self.liveness().await;
        let rt = self.host_runtime(id).await;
        let status = state_for(&host, &rt, &timing);
        let sessions = self.sessions.read().await.clone();
        let mut checks: Vec<PullDiagnosticCheck> = Vec::new();
        let mut add = |name: &str, ok: bool, detail: String| {
            checks.push(PullDiagnosticCheck { name: name.to_string(), ok, detail });
        };

        add(
            "主机状态",
            host.enabled && !host.deletion_requested && status == HostRuntimeState::Online,
            format!(
                "启用={}，删除中={}，状态={}，连续心跳失败={}，最近成功心跳={}",
                host.enabled,
                host.deletion_requested,
                state_label(status),
                rt.tracker.consecutive_failures,
                rt.tracker.last_success_at.map(|t| t.to_string()).unwrap_or_else(|| "无".into())
            ),
        );
        let tunnel_present = self
            .tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id);
        add(
            "本地 Hysteria 隧道",
            tunnel_present && rt.tunnel_port.is_some(),
            match rt.tunnel_port {
                Some(port) => format!(
                    "本地转发端口 127.0.0.1:{}，隧道状态 {}，客户端进程{}",
                    port,
                    if rt.tunnel_state.is_empty() { "未知" } else { &rt.tunnel_state },
                    if tunnel_present { "存在" } else { "不存在" }
                ),
                None => format!(
                    "尚未分配本地转发端口，隧道状态 {}，最近错误：{}",
                    if rt.tunnel_state.is_empty() { "未知" } else { &rt.tunnel_state },
                    rt.last_error.as_deref().unwrap_or("无")
                ),
            },
        );

        let mut client_ok = false;
        let mut client_for_probe: Option<AgentClient> = None;
        match self.client_for_host(id).await {
            Ok((client, _, _)) => {
                client_for_probe = Some(client.clone());
                match client.health().await {
                    Ok(h) => {
                        client_ok = true;
                        add(
                            "Agent API 与健康状态",
                            true,
                            format!(
                                "连通正常；Agent {}，Hysteria {}，FFmpeg {}，活动任务 {}/{}，配置版本 {}，磁盘可用 {:.2} GB",
                                h.agent_version,
                                h.hysteria_version,
                                h.ffmpeg_version,
                                h.active_tasks,
                                h.max_recordings,
                                h.config_revision,
                                h.metrics.disk_free_bytes as f64 / 1024.0 / 1024.0 / 1024.0
                            ),
                        );
                    }
                    Err(e) => add(
                        "Agent API 与健康状态",
                        false,
                        format!("隧道内请求 Agent 失败：{e}（检查 Hysteria 端口跳跃/云安全组 UDP 放行、Agent 服务）"),
                    ),
                }
            }
            Err(e) => add("Agent API 与健康状态", false, format!("本地隧道入口不可用：{e}")),
        }

        let pending: Vec<(RemoteSession, RemoteSegmentState)> = sessions
            .iter()
            .flat_map(|s| {
                s.segments
                    .values()
                    .filter(|seg| seg.host_id == id && seg.state == SegmentSyncState::Pending)
                    .cloned()
                    .map(move |seg| (s.clone(), seg))
            })
            .collect();
        let pending_bytes: u64 = pending.iter().map(|(_, seg)| seg.size_bytes).sum();
        let pending_ack_count = sessions
            .iter()
            .flat_map(|s| s.segments.values())
            .filter(|seg| {
                seg.host_id == id
                    && !seg.remote_acked
                    && matches!(seg.state, SegmentSyncState::Verified | SegmentSyncState::Merged)
            })
            .count();
        add(
            "本地待拉回队列",
            true,
            if pending.is_empty() {
                format!(
                    "没有待拉回切片（待重试远端删除 ACK {} 个）",
                    pending_ack_count
                )
            } else {
                format!(
                    "待拉回 {} 个切片，共 {:.2} MB；待重试远端删除 ACK {} 个",
                    pending.len(),
                    pending_bytes as f64 / 1024.0 / 1024.0,
                    pending_ack_count
                )
            },
        );
        add(
            "远端删除确认",
            pending_ack_count == 0,
            if pending_ack_count == 0 {
                "所有本地已校验切片均已通知 Agent 删除源文件".into()
            } else {
                format!(
                    "{} 个已验证/已合并切片尚未收到 Agent 删除确认；后台拉取流程会独立重试，不阻塞本地合并",
                    pending_ack_count
                )
            },
        );

        if let Some(client) = client_for_probe {
            match client.list_tasks().await {
                Ok(tasks) => {
                    let active = tasks.tasks.iter().filter(|t| matches!(t.status.as_str(), "starting" | "recording" | "stopping")).count();
                    add(
                        "Agent 任务清单",
                        client_ok,
                        format!(
                            "Agent 返回 {} 个任务，其中活动录制 {} 个",
                            tasks.tasks.len(),
                            active
                        ),
                    );
                    let by_id: HashMap<&str, &crate::remote::protocol::AgentTaskView> =
                        tasks.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
                    let attempts: HashMap<&str, &TaskAttempt> = sessions.iter()
                        .flat_map(|s| s.attempts.iter())
                        .map(|a| (a.task_id.as_str(), a))
                        .collect();
                    let mut mismatches = Vec::new();
                    for task in &tasks.tasks {
                        let unacked = task.segments.iter().filter(|x| !x.acked && !x.destroyed).count();
                        let active = matches!(task.status.as_str(), "starting" | "recording" | "stopping");
                        let tracked = attempts.get(task.id.as_str()).copied();
                        if active && tracked.map(|a| a.final_seq_known).unwrap_or(true) {
                            mismatches.push(format!("活动孤儿任务 {}（{})", task.id, task.status));
                        } else if unacked > 0 && tracked.map(|a| matches!(a.status, AttemptStatus::Failed)).unwrap_or(true) {
                            mismatches.push(format!("失败/未知任务 {} 仍保留 {} 个未ACK分段", task.id, unacked));
                        }
                    }
                    add(
                        "控制器与Agent任务对账",
                        mismatches.is_empty(),
                        if mismatches.is_empty() {
                            "App账本与Agent实际任务一致，无孤儿活动任务或失败任务残留文件".into()
                        } else {
                            format!("发现 {} 项不一致：{}（不会自动删除历史文件，请先确认是否为重复录制并单独处理）", mismatches.len(), mismatches.join("；"))
                        },
                    );
                    for (sess, seg) in pending.iter().take(12) {
                        let name = format!("切片 #{}", seg.global_seq);
                        let Some(task) = by_id.get(seg.task_id.as_str()) else {
                            add(
                                &name,
                                false,
                                format!(
                                    "Agent 任务清单中没有任务 {}（Agent 可能重启、镜像重装或任务记录丢失），本地无法通过该任务下载",
                                    seg.task_id
                                ),
                            );
                            continue;
                        };
                        let Some(meta) = task.segments.iter().find(|x| x.seq == seg.agent_seq) else {
                            add(
                                &name,
                                false,
                                format!(
                                    "任务 {} 当前状态 {}，尚无该分段元数据（stop_reason={}，error={}）",
                                    seg.task_id,
                                    task.status,
                                    task.stop_reason.as_deref().unwrap_or("无"),
                                    task.last_error.as_deref().unwrap_or("无")
                                ),
                            );
                            continue;
                        };
                        if meta.acked {
                            add(
                                &name,
                                false,
                                format!(
                                    "Agent 已 ACK 并删除任务 {} 的分段 {}，但本地仍标记为待拉回（旧版本重新摄入了已合并切片；1.0.11 会自动清理该过时条目并继续后续切片，若本项持续存在请反馈）",
                                    seg.task_id, seg.agent_seq
                                ),
                            );
                            continue;
                        }
                        let part = PathBuf::from(&sess.staging_dir)
                            .join("segments")
                            .join(format!("seg_{:06}.part", seg.global_seq));
                        let part_len = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                        match client.probe_segment(&seg.task_id, seg.agent_seq).await {
                            Ok(206) | Ok(200) => {
                                let local_note = if part_len == 0 {
                                    "本地无残留 .part，可从头下载".to_string()
                                } else if part_len == seg.size_bytes {
                                    "本地已有完整大小 .part：1.0.10 会先校验，通过直接用，不通过删除重拉；旧版会因 Range 从 EOF 开始返回 416 而反复失败".to_string()
                                } else if part_len > seg.size_bytes {
                                    "本地 .part 大于远端大小，将删除重拉".to_string()
                                } else {
                                    format!("本地 .part {}/{} 字节，可 Range 续传", part_len, seg.size_bytes)
                                };
                                add(
                                    &name,
                                    true,
                                    format!(
                                        "任务 {}（{}）分段 {} 可下载：HTTP Range 探测成功，{} 字节，{}",
                                        seg.task_id, task.status, seg.agent_seq, seg.size_bytes, local_note
                                    ),
                                );
                            }
                            Ok(404) => add(
                                &name,
                                false,
                                format!(
                                    "任务 {} 元数据存在但 Agent 磁盘上的分段文件缺失（任务 {}，stop_reason={}）",
                                    seg.task_id,
                                    task.status,
                                    task.stop_reason.as_deref().unwrap_or("无")
                                ),
                            ),
                            Ok(410) => add(
                                &name,
                                false,
                                format!("任务 {} 分段 {} 已被 Agent 标记删除（HTTP 410）", seg.task_id, seg.agent_seq),
                            ),
                            Ok(other) => add(&name, false, format!("分段下载探测返回 HTTP {other}")),
                            Err(e) => add(
                                &name,
                                false,
                                format!("分段 {} 下载探测失败：{e}", seg.agent_seq),
                            ),
                        }
                    }
                    if pending.len() > 12 {
                        add(
                            "其余待拉回切片",
                            true,
                            format!("另有 {} 个待拉回切片未逐一探测", pending.len() - 12),
                        );
                    }
                    if pending.is_empty() && active > 0 {
                        add(
                            "录制中提示",
                            true,
                            "Agent 仍在录制但暂无已完成分段；TS 每满一个分段周期才会出现在拉取队列".into(),
                        );
                    }
                }
                Err(e) => add("Agent 任务清单", false, format!("读取任务清单失败：{e}")),
            }
        }

        let failures: Vec<&PullDiagnosticCheck> = checks.iter().filter(|c| !c.ok).collect();
        let healthy = failures.is_empty();
        let summary = if healthy {
            if pending.is_empty() {
                "检测通过：当前没有待拉回切片，远端删除确认也无积压。".into()
            } else {
                format!("检测通过：{} 个待拉回切片均可从 Agent 下载，拉取队列可正常处理。", pending.len())
            }
        } else {
            format!(
                "发现 {} 项问题：{}",
                failures.len(),
                failures
                    .iter()
                    .take(2)
                    .map(|c| format!("{}：{}", c.name, c.detail))
                    .collect::<Vec<_>>()
                    .join("；")
            )
        };
        Ok(PullDiagnosticReport {
            healthy,
            host_id: host.id,
            host_name: host.name,
            summary,
            checks,
            generated_at: now_ts(),
        })
    }
}

pub(crate) fn cleanup_temp_files_in(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            cleanup_temp_files_in(&path);
        } else if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if name.ends_with(".part") || name.ends_with(".tmp.mp4") || name.starts_with("concat-") && name.ends_with(".txt") {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

pub(crate) fn dir_has_extension(dir: &std::path::Path, ext: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && dir_has_extension(&path, ext) {
            return true;
        }
        if path.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case(ext)).unwrap_or(false) {
            return true;
        }
    }
    false
}
