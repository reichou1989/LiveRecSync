use super::*;

const MAX_INTEGRITY_FAILURES: u32 = 3;
const MAX_NO_PROGRESS_FAILURES: u32 = 5;

fn transient_retry_delay_secs(streak: u32) -> i64 {
    match streak {
        0 | 1 => 5,
        2 => 15,
        3 => 30,
        4 => 60,
        _ => 120,
    }
}

fn integrity_retry_delay_secs(streak: u32) -> i64 {
    match streak {
        0 | 1 => 10,
        2 => 30,
        _ => 90,
    }
}

impl RemoteManager {

    /// Pull/verify/ACK pipeline. Completely independent from local MP4 merging.
    pub(crate) async fn process_pull_session(&self, session_id: &str) {
        let lock = self.session_lock(&format!("pull:{session_id}"));
        let _guard = lock.lock().await;
        self.process_pull_session_inner(session_id).await;
    }

    pub(crate) async fn process_pull_session_inner(&self, session_id: &str) {
        let Some(state) = self.state_ref() else { return };
        // 1. Poll remote attempts and ingest new segments.
        let attempt_snaps: Vec<(TaskAttempt, bool)> = {
            let Some(s) = self.session_by_id(session_id).await else { return };
            s.attempts
                .iter()
                .filter(|a| !a.final_seq_known)
                .map(|a| (a.clone(), s.ending || s.handed_over))
                .collect()
        };
        for (attempt, stopping) in attempt_snaps {
            let Ok((client, _, _)) = self.client_for_host(&attempt.host_id).await else { continue };
            if (stopping || attempt.status == AttemptStatus::HandedOver) && !attempt.stop_sent {
                let reason = {
                    let s = self.session_by_id(session_id).await;
                    match s.as_ref().and_then(|x| x.end_reason.as_deref()) {
                        Some("host_delete") => "host_delete",
                        Some("room_disabled") => "room_disabled",
                        Some("room_deleted") => "room_deleted",
                        Some("engine_stop") => "engine_stop",
                        _ => "fallback",
                    }
                };
                if client.stop_task(&attempt.task_id, reason).await.is_ok() {
                    let tid = attempt.task_id.clone();
                    self.mutate_session(session_id, |s| {
                        if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                            a.stop_sent = true;
                        }
                    })
                    .await;
                }
            }
            match client.task(&attempt.task_id).await {
                Ok(view) => {
                    let tid = attempt.task_id.clone();
                    let now = now_ts();
                    self.mutate_session_dirty(session_id, |s| {
                        let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) else { return ((), false) };
                        let mut dirty = false;
                        a.last_seen_at = now;
                        if a.last_agent_status != view.status {
                            a.last_agent_status = view.status.clone();
                            dirty = true;
                        }
                        if a.status != AttemptStatus::HandedOver {
                            let new_status = match view.status.as_str() {
                                "starting" => AttemptStatus::Starting,
                                "recording" => AttemptStatus::Recording,
                                "stopping" => AttemptStatus::Recording,
                                "failed" => AttemptStatus::Failed,
                                _ => AttemptStatus::Ended,
                            };
                            if a.status != new_status {
                                a.status = new_status;
                                dirty = true;
                            }
                        }
                        if view.stop_reason.is_some() && a.stop_reason != view.stop_reason {
                            a.stop_reason = view.stop_reason.clone();
                            dirty = true;
                        }
                        if view.last_error.is_some() && a.last_error != view.last_error {
                            a.last_error = view.last_error.clone();
                            dirty = true;
                        }
                        for seg in &view.segments {
                            let global = a.base_seq + seg.seq.saturating_sub(1);
                            if global >= s.next_seq {
                                s.next_seq = global + 1;
                                dirty = true;
                            }
                            if seg.seq > a.last_remote_seq {
                                a.last_remote_seq = seg.seq;
                                dirty = true;
                            }
                            let host_id = a.host_id.clone();
                            let host_name = a.host_name.clone();
                            let task_id = a.task_id.clone();
                            if seg.acked {
                                // Agent only marks acked after our verified ACK. A missing local
                                // entry therefore means it was already merged+cleaned; never
                                // resurrect it as Pending from the historical task view.
                                let ts_path = PathBuf::from(&s.staging_dir)
                                    .join("segments")
                                    .join(format!("seg_{:06}.ts", global));
                                let ts_exists = ts_path.is_file();
                                let mut remove_entry = false;
                                if let Some(entry) = s.segments.get_mut(&global) {
                                    if !entry.remote_acked {
                                        dirty = true;
                                    }
                                    entry.remote_acked = true;
                                    if entry.state == SegmentSyncState::Merged {
                                        remove_entry = true;
                                    } else if entry.state == SegmentSyncState::Pending && !ts_exists {
                                        // Self-heal state corrupted by older versions that
                                        // re-ingested merged/acked segments.
                                        remove_entry = true;
                                    }
                                }
                                if remove_entry {
                                    s.segments.remove(&global);
                                    dirty = true;
                                    tracing::warn!(
                                        session_id,
                                        global_seq = global,
                                        task_id = %task_id,
                                        "清理已被 Agent ACK 的过期待拉回/已合并墓碑切片"
                                    );
                                }
                            } else if !s.segments.contains_key(&global) {
                                s.segments.insert(global, RemoteSegmentState {
                                    global_seq: global,
                                    task_id: task_id.clone(),
                                    agent_seq: seg.seq,
                                    host_id: host_id.clone(),
                                    host_name: host_name.clone(),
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
                                });
                                dirty = true;
                            }
                        }
                        if matches!(view.status.as_str(), "ended" | "failed") && !a.final_seq_known {
                            a.final_seq_known = true;
                            a.ended_at = view.ended_at.or(Some(now));
                            if a.status != AttemptStatus::HandedOver {
                                a.status = if view.status == "failed" { AttemptStatus::Failed } else { AttemptStatus::Ended };
                            }
                            dirty = true;
                        }
                        ((), dirty)
                    })
                    .await;
                    if view.stop_reason.as_deref() == Some("disk_low") {
                        self.update_runtime(&attempt.host_id, |rt| rt.disk_low_blocked = true).await;
                    }
                }
                Err(e) if e.code == "not_found" => {
                    let tid = attempt.task_id.clone();
                    self.mutate_session(session_id, |s| {
                        // During creation ambiguity the original POST may still be in
                        // flight or may not have arrived yet. Never declare the task
                        // lost or mark its future segments missing during this grace
                        // state; the supervisor keeps using the same task id.
                        if s.attempts.iter().any(|a| {
                            a.task_id == tid
                                && !a.final_seq_known
                                && (a.status == AttemptStatus::Starting || a.last_agent_status == "confirming")
                        }) {
                            if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                                a.last_error = Some("创建结果确认中：Agent 暂未查到，等待同一任务号重试".into());
                            }
                            return;
                        }
                        let lost: Vec<(u32, String, bool)> = s
                            .segments
                            .iter()
                            .filter(|(_, seg)| seg.task_id == tid && seg.state != SegmentSyncState::Verified)
                            .map(|(seq, seg)| (*seq, seg.host_id.clone(), seg.state != SegmentSyncState::MergeFailed))
                            .collect();
                        for (seq, host_id, newly_missing) in &lost {
                            s.mark_missing(*seq, &tid, host_id, "agent_task_lost");
                            if *newly_missing {
                                s.stats.discarded_segments += 1;
                            }
                        }
                        if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                            a.final_seq_known = true;
                            a.ended_at = Some(now_ts());
                            if a.status != AttemptStatus::HandedOver {
                                a.status = AttemptStatus::Failed;
                            }
                            a.last_error = Some("Agent 已无此任务记录，未拉回片段可能丢失".into());
                        }
                        s.incomplete = true;
                        s.last_error = Some("Agent 任务记录丢失；缺失片段已标记，现有内容会继续合并".into());
                    })
                    .await;
                }
                Err(_) => {}
            }
        }

        // 2. Pull pending segments in global order, one at a time per session.
        let pending: Option<RemoteSegmentState> = {
            let now = now_ts();
            let s = self.session_by_id(session_id).await;
            s.and_then(|s| {
                s.segments
                    .values()
                    .filter(|x| {
                        x.state == SegmentSyncState::Pending
                            && x.next_retry_at.map(|t| t <= now).unwrap_or(true)
                    })
                    .min_by_key(|x| x.global_seq)
                    .cloned()
            })
        };
        if let Some(seg) = pending {
            let _ = self.pull_segment(&state, session_id, &seg).await;
        }

        // 3. Retry remote source deletion ACKs independently of merging. Segments that have
        // already been merged locally keep a small `Merged` tombstone until the Agent confirms
        // deletion, so a temporary network failure never blocks MP4 creation.
        let unacked: Vec<RemoteSegmentState> = {
            let s = self.session_by_id(session_id).await;
            s.map(|s| {
                s.segments
                    .values()
                    .filter(|x| {
                        !x.remote_acked
                            && matches!(x.state, SegmentSyncState::Verified | SegmentSyncState::Merged)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
        };
        for seg in unacked {
            if let Ok((client, _, _)) = self.client_for_host(&seg.host_id).await {
                let acked = match client.ack_segment(&seg.task_id, seg.agent_seq).await {
                    Ok(_) => true,
                    Err(e) if e.status == Some(410) || e.code == "acked" => true,
                    Err(_) => false,
                };
                if acked {
                    let gs = seg.global_seq;
                    self.mutate_session(session_id, |s| {
                        let mut remove = false;
                        if let Some(x) = s.segments.get_mut(&gs) {
                            x.remote_acked = true;
                            remove = x.state == SegmentSyncState::Merged;
                        }
                        if remove {
                            s.segments.remove(&gs);
                        }
                    })
                    .await;
                }
            }
        }
    }

    async fn note_transfer_failure(
        &self,
        session_id: &str,
        seg: &RemoteSegmentState,
        part: &std::path::Path,
        existing_len: u64,
        error: &str,
    ) -> Result<(), String> {
        let new_len = tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0);
        let progressed = new_len > existing_len;
        let now = now_ts();
        let mut diagnosed = None;
        self.mutate_session(session_id, |s| {
            let Some(x) = s.segments.get_mut(&seg.global_seq) else { return };
            if x.state != SegmentSyncState::Pending {
                return;
            }
            if progressed {
                x.no_progress_failures = 0;
                x.next_retry_at = Some(now + 3);
                x.last_error = Some(format!("传输中断但已续传到 {new_len}/{} 字节：{error}", x.size_bytes));
                return;
            }
            x.no_progress_failures = x.no_progress_failures.saturating_add(1);
            let streak = x.no_progress_failures;
            if streak >= MAX_NO_PROGRESS_FAILURES {
                let reason = format!("transfer_failed: {error}");
                s.mark_missing(seg.global_seq, &seg.task_id, &seg.host_id, &reason);
                s.stats.discarded_segments = s.stats.discarded_segments.saturating_add(1);
                diagnosed = Some((streak, true));
            } else {
                x.next_retry_at = Some(now + transient_retry_delay_secs(streak));
                x.last_error = Some(format!("下载连续无进展 {streak} 次：{error}"));
                diagnosed = Some((streak, false));
            }
        }).await;
        if let Some((streak, skipped)) = diagnosed {
            if skipped {
                self.store.append_event(&format!(
                    "SEGMENT_QUARANTINED session={session_id} seq={} task={} reason=transfer_failed_no_progress failures={streak}",
                    seg.global_seq, seg.task_id
                ));
                tracing::warn!(session_id, seq = seg.global_seq, task_id = %seg.task_id, streak, "分段连续无进展达到上限，标记缺失并继续后续分段");
                return Ok(());
            }
        }
        Err(if progressed { format!("传输中断（已续传）：{error}") } else { error.to_string() })
    }

    async fn note_integrity_failure(
        &self,
        session_id: &str,
        seg: &RemoteSegmentState,
        part: &std::path::Path,
        bad_path: &std::path::Path,
        error: &str,
    ) -> Result<(), String> {
        let now = now_ts();
        let failures = self.session_by_id(session_id).await
            .and_then(|s| s.segments.get(&seg.global_seq).map(|x| x.integrity_failures))
            .unwrap_or(seg.integrity_failures)
            .saturating_add(1);
        if failures >= MAX_INTEGRITY_FAILURES {
            // Preserve one bounded piece of evidence on the final failure instead of
            // endlessly downloading and deleting the same corrupt bytes.
            let _ = tokio::fs::remove_file(bad_path).await;
            let _ = tokio::fs::rename(part, bad_path).await;
            self.mutate_session(session_id, |s| {
                if s.segments.get(&seg.global_seq).map(|x| x.state == SegmentSyncState::Pending).unwrap_or(false) {
                    let reason = format!("integrity_failed: {error}");
                    s.mark_missing(seg.global_seq, &seg.task_id, &seg.host_id, &reason);
                    if let Some(x) = s.segments.get_mut(&seg.global_seq) {
                        x.integrity_failures = failures;
                        x.next_retry_at = None;
                        x.last_error = Some(format!("连续 {failures} 次完整性校验失败，已隔离并跳过：{error}"));
                    }
                    s.stats.discarded_segments = s.stats.discarded_segments.saturating_add(1);
                    s.last_error = Some(format!("第 {} 段连续校验失败，已隔离并标记缺失；后续分段会继续拉取合并", seg.global_seq));
                }
            }).await;
            self.store.append_event(&format!(
                "SEGMENT_QUARANTINED session={session_id} seq={} task={} reason=integrity_failed failures={failures} error={error}",
                seg.global_seq, seg.task_id
            ));
            tracing::warn!(session_id, seq = seg.global_seq, task_id = %seg.task_id, failures, error = %error, "分段完整性校验连续失败，已隔离并允许后续分段继续");
            return Ok(());
        }
        let _ = tokio::fs::remove_file(part).await;
        self.mutate_session(session_id, |s| {
            if let Some(x) = s.segments.get_mut(&seg.global_seq) {
                x.integrity_failures = failures;
                // Force a clean download rather than appending to bytes already
                // proven inconsistent with the Agent metadata.
                x.no_progress_failures = 0;
                x.next_retry_at = Some(now + integrity_retry_delay_secs(failures));
                x.last_error = Some(format!("完整性校验失败（第 {failures}/{MAX_INTEGRITY_FAILURES} 次）：{error}"));
            }
        }).await;
        Err(error.to_string())
    }

    pub(crate) async fn pull_segment(&self, state: &Arc<AppState>, session_id: &str, seg: &RemoteSegmentState) -> Result<(), String> {
        let Some(sess) = self.session_by_id(session_id).await else { return Err("会话不存在".into()) };
        let staging = PathBuf::from(&sess.staging_dir);
        let part = staging.join("segments").join(format!("seg_{:06}.part", seg.global_seq));
        let ts_path = staging.join("segments").join(format!("seg_{:06}.ts", seg.global_seq));
        let now = now_ts();
        let client = match self.client_for_host(&seg.host_id).await {
            Ok((client, _, _)) => client,
            Err(e) => {
                let len = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
                self.mutate_session(session_id, |s| {
                    if let Some(x) = s.segments.get_mut(&seg.global_seq) {
                        x.attempts = x.attempts.saturating_add(1);
                        x.next_retry_at = Some(now + 5);
                        x.last_error = Some(format!("等待远程隧道恢复：{e}"));
                    }
                }).await;
                let _ = len;
                return Err(e);
            }
        };
        // A `.ts` file already exists only after a previous local verification+rename. If an old
        // version wrongly resurrected its metadata as Pending, verify and promote it instead of
        // asking the Agent (which already deleted the source) for it again.
        if ts_path.is_file()
            && verify_ts(
                &state.paths.ffprobe,
                &ts_path,
                seg.size_bytes,
                &seg.sha256,
                &seg.fingerprint,
                seg.duration_sec,
            )
            .await
            .is_ok()
        {
            let ack_ok = match client.ack_segment(&seg.task_id, seg.agent_seq).await {
                Ok(_) => true,
                Err(e) if e.status == Some(410) || e.code == "acked" => true,
                Err(_) => false,
            };
            self.mutate_session(session_id, |s| {
                let mut promoted = false;
                if let Some(x) = s.segments.get_mut(&seg.global_seq) {
                    if x.state == SegmentSyncState::Pending
                        && x.task_id == seg.task_id
                        && x.agent_seq == seg.agent_seq
                    {
                        x.state = SegmentSyncState::Verified;
                        x.local_path = Some(ts_path.display().to_string());
                        x.downloaded_at = Some(now);
                        x.remote_acked = ack_ok;
                        x.last_error = None;
                        x.missing_reason = None;
                        x.integrity_failures = 0;
                        x.no_progress_failures = 0;
                        x.next_retry_at = None;
                        s.stats.downloaded_segments += 1;
                        promoted = true;
                    }
                }
                promoted
            })
            .await;
            self.session_notify.notify_waiters();
            return Ok(());
        }
        let _ = self
            .mutate_session(session_id, |s| {
                if let Some(x) = s.segments.get_mut(&seg.global_seq) {
                    x.attempts += 1;
                    x.last_error = None;
                }
            })
            .await;

        // Recover safely from a previously completed `.part` left by an app restart. Sending a
        // Range starting at EOF would return 416 forever, so verify it locally first; if it is
        // corrupt discard it and download from zero.
        let mut part_len = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        if part_len > seg.size_bytes {
            let _ = tokio::fs::remove_file(&part).await;
            part_len = 0;
        }
        let mut verified = false;
        if part_len == seg.size_bytes && seg.size_bytes > 0 {
            if verify_ts(
                &state.paths.ffprobe,
                &part,
                seg.size_bytes,
                &seg.sha256,
                &seg.fingerprint,
                seg.duration_sec,
            )
            .await
            .is_ok()
            {
                verified = true;
            } else {
                let _ = tokio::fs::remove_file(&part).await;
            }
        }

        if !verified {
            match client.download_segment(&seg.task_id, seg.agent_seq, &part).await {
                Ok(_) => {}
                Err(e) if e.code == "auto_expired" || e.code == "user_destroyed" => {
                    let _ = tokio::fs::remove_file(&part).await;
                    let reason = e.code.clone();
                    self.mutate_session(session_id, |s| {
                        let still_pending = s
                            .segments
                            .get(&seg.global_seq)
                            .map(|x| x.state == SegmentSyncState::Pending)
                            .unwrap_or(false);
                        if still_pending {
                            s.mark_missing(seg.global_seq, &seg.task_id, &seg.host_id, &reason);
                            s.stats.discarded_segments += 1;
                        }
                        s.last_error = Some(if reason == "auto_expired" {
                            "存在远程已自动过期清理的片段，已标记缺失并继续合并现有内容".into()
                        } else {
                            "存在用户主动销毁的片段，已标记缺失并继续合并现有内容".into()
                        });
                    })
                    .await;
                    self.append_local_audit(serde_json::json!({
                        "event": reason, "actor": if reason == "auto_expired" { "agent" } else { "user" },
                        "timestamp": now_ts(), "host_id": seg.host_id, "task_id": seg.task_id,
                        "session_id": session_id, "global_seq": seg.global_seq,
                        "segments": 1, "bytes": seg.size_bytes,
                    }));
                    return Ok(());
                }
                Err(e) if e.status == Some(410) || e.code == "acked" => {
                    // Agent already ACKed/deleted this segment. The local TS path was checked
                    // above; if it is absent, this Pending entry is a stale resurrection from an
                    // older version. Drop it instead of retrying forever.
                    self.mutate_session(session_id, |s| {
                        if s.segments
                            .get(&seg.global_seq)
                            .map(|x| x.state == SegmentSyncState::Pending)
                            .unwrap_or(false)
                        {
                            s.segments.remove(&seg.global_seq);
                        }
                    })
                    .await;
                    tracing::warn!(
                        session_id,
                        global_seq = seg.global_seq,
                        task_id = %seg.task_id,
                        "下载返回 410/acked，清理已被远端删除的过期待拉回条目"
                    );
                    return Ok(());
                }
                Err(e) => {
                    // A stale/incompatible partial file must not poison every retry.
                    if e.status == Some(416) {
                        let _ = tokio::fs::remove_file(&part).await;
                    }
                    return self.note_transfer_failure(session_id, seg, &part, part_len, &format!("下载失败：{e}")).await;
                }
            }
            if let Err(e) = verify_ts(
                &state.paths.ffprobe,
                &part,
                seg.size_bytes,
                &seg.sha256,
                &seg.fingerprint,
                seg.duration_sec,
            )
            .await
            {
                let bad_path = staging.join("segments").join(format!("seg_{:06}.bad", seg.global_seq));
                return self.note_integrity_failure(session_id, seg, &part, &bad_path, &e).await;
            }
        }
        tokio::fs::rename(&part, &ts_path)
            .await
            .map_err(|e| format!("保存已校验 TS 失败：{e}"))?;
        // 410/acked means an earlier ACK already deleted the remote copy (e.g. response lost),
        // so the desired deletion state is satisfied and idempotently counts as success.
        let ack_ok = match client.ack_segment(&seg.task_id, seg.agent_seq).await {
            Ok(_) => true,
            Err(e) if e.status == Some(410) || e.code == "acked" => true,
            Err(_) => false,
        };
        let promoted = self
            .mutate_session(session_id, |s| {
                let mut promoted = false;
                if let Some(x) = s.segments.get_mut(&seg.global_seq) {
                    if x.state == SegmentSyncState::Pending
                        && x.task_id == seg.task_id
                        && x.agent_seq == seg.agent_seq
                    {
                        x.state = SegmentSyncState::Verified;
                        x.local_path = Some(ts_path.display().to_string());
                        x.downloaded_at = Some(now);
                        x.remote_acked = ack_ok;
                        x.last_error = None;
                        x.missing_reason = None;
                        x.integrity_failures = 0;
                        x.no_progress_failures = 0;
                        x.next_retry_at = None;
                        s.stats.downloaded_segments += 1;
                        promoted = true;
                    }
                }
                promoted
            })
            .await
            .unwrap_or(false);
        if !promoted {
            let current_state = self
                .session_by_id(session_id)
                .await
                .and_then(|s| s.segments.get(&seg.global_seq).map(|x| x.state));
            if current_state != Some(SegmentSyncState::Verified) {
                let _ = tokio::fs::remove_file(&ts_path).await;
            }
        }
        self.session_notify.notify_waiters();
        Ok(())
    }
}

#[cfg(test)]
mod retry_policy_tests {
    use super::*;

    #[test]
    fn retry_budgets_are_bounded_and_backoff_increases() {
        assert_eq!(MAX_INTEGRITY_FAILURES, 3);
        assert_eq!(MAX_NO_PROGRESS_FAILURES, 5);
        let mut last = 0;
        for streak in 1..=MAX_NO_PROGRESS_FAILURES {
            let d = transient_retry_delay_secs(streak);
            assert!(d >= last && d <= 120);
            last = d;
        }
        assert_eq!(integrity_retry_delay_secs(1), 10);
        assert_eq!(integrity_retry_delay_secs(2), 30);
        assert_eq!(integrity_retry_delay_secs(3), 90);
    }
}
