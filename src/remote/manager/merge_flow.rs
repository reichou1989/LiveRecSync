use super::*;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct MergeJournal {
    part: u32,
    group: Vec<u32>,
    output_path: String,
    fingerprint: StreamFingerprint,
    expected_duration_sec: f64,
}

pub(crate) enum MergeStep {
    Continue,
    MergeNow,
    Wait,
    NotFound,
    Finish(SessionStatus, Option<String>),
}

/// Distinct task owners of a merge group's global sequences, with each task's Agent-local
/// (`agent_seq`) and global sequences. Falls back to the session's attempts (empty sequence
/// lists) when segment metadata is already gone so a merge failure stays attributable.
fn merge_group_owners(sess: &RemoteSession, group: &[u32]) -> Vec<(String, String, Vec<u32>, Vec<u32>)> {
    let mut out: Vec<(String, String, Vec<u32>, Vec<u32>)> = Vec::new();
    for seq in group {
        let Some(seg) = sess.segments.get(seq) else { continue };
        if let Some(x) = out.iter_mut().find(|x| x.0.as_str() == seg.task_id.as_str()) {
            x.2.push(seg.agent_seq);
            x.3.push(*seq);
        } else {
            out.push((seg.task_id.clone(), seg.host_id.clone(), vec![seg.agent_seq], vec![*seq]));
        }
    }
    if out.is_empty() {
        for a in &sess.attempts {
            if !a.task_id.is_empty() && !out.iter().any(|x| x.0.as_str() == a.task_id.as_str()) {
                out.push((a.task_id.clone(), a.host_id.clone(), Vec::new(), Vec::new()));
            }
        }
    }
    out.retain(|x| !x.0.is_empty());
    out
}

impl RemoteManager {

    /// Append a completion/failure summary under every task that belongs to this session
    /// (attempts first, then any task only still referenced by a segment). Called once when
    /// the merge pipeline reaches a terminal state.
    async fn record_session_finish(&self, s: &RemoteSession, status: SessionStatus) {
        let mut targets: Vec<(String, String)> = Vec::new();
        for a in &s.attempts {
            if !a.task_id.is_empty() && !targets.iter().any(|x| x.0.as_str() == a.task_id.as_str()) {
                targets.push((a.task_id.clone(), a.host_id.clone()));
            }
        }
        for seg in s.segments.values() {
            if !seg.task_id.is_empty() && !targets.iter().any(|x| x.0.as_str() == seg.task_id.as_str()) {
                targets.push((seg.task_id.clone(), seg.host_id.clone()));
            }
        }
        if targets.is_empty() { return; }
        let missing: Vec<u32> = s.missing_segments.iter().map(|m| m.global_seq).collect();
        let elapsed_sec = s.ended_at.unwrap_or_else(now_ts).saturating_sub(s.started_at).max(0);
        let failed = status == SessionStatus::Failed;
        for (task_id, host_id) in &targets {
            let details = serde_json::json!({
                "session_id": &s.id, "host_id": host_id, "status": if failed { "failed" } else { "completed" },
                "incomplete": s.incomplete, "missing_segments": &missing,
                "downloaded_segments": s.stats.downloaded_segments, "merged_parts": s.stats.merged_parts,
                "merged_bytes": s.stats.merged_bytes, "discarded_segments": s.stats.discarded_segments,
                "handed_over": s.handed_over, "local_fallback_active": s.local_fallback_active,
                "end_reason": &s.end_reason, "elapsed_sec": elapsed_sec, "attempts": s.attempts.len(),
                "recording_ids": &s.created_remote_recording_ids,
            });
            if failed {
                let reason = s.last_error.as_deref().unwrap_or(if s.incomplete { "存在缺失分段且未生成可合并内容" } else { "未生成可合并内容" });
                let message = format!("远程会话失败：未生成可合并的 MP4（已下载校验 {} 段，丢弃 {} 段，缺失 {} 段）；原因：{reason}", s.stats.downloaded_segments, s.stats.discarded_segments, missing.len());
                self.append_controller_event(task_id, "error", "session_failed", &message, Some(details)).await;
            } else {
                let mut message = if s.stats.merged_parts == 0 {
                    format!("远程会话完成：没有需要合并的分段（已下载校验 {} 段，丢弃 {} 段，缺失 {} 段）", s.stats.downloaded_segments, s.stats.discarded_segments, missing.len())
                } else {
                    format!("远程会话完成：已生成 {} 个 MP4，共 {} 字节（已拉回校验 {} 段，丢弃 {} 段，缺失 {} 段）", s.stats.merged_parts, s.stats.merged_bytes, s.stats.downloaded_segments, s.stats.discarded_segments, missing.len())
                };
                if s.incomplete { message.push_str("；存在缺失分段，输出标记为不完整"); }
                if s.handed_over { message.push_str(if s.local_fallback_active { "；已交接本地兜底录制" } else { "；会话已交接（本地兜底当前未激活）" }); }
                self.append_controller_event(task_id, "info", "session_completed", &message, Some(details)).await;
            }
        }
    }

    /// Local MP4 grouping/merge pipeline. It consumes only locally verified files and never
    /// waits for remote ACK/deletion or for future segments once the configured duration target
    /// has been reached.
    pub(crate) async fn process_merge_session(&self, session_id: &str) {
        let Some(state) = self.state_ref() else { return };
        for _ in 0..8 {
            let action = self.plan_merge_step(session_id).await;
            match action {
                MergeStep::Continue => continue,
                MergeStep::Wait => break,
                MergeStep::NotFound => break,
                MergeStep::Finish(status, err) => {
                    let mut already_finished = false;
                    self.mutate_session(session_id, |s| {
                        already_finished = matches!(s.status, SessionStatus::Completed | SessionStatus::Failed);
                        s.status = status;
                        s.ended_at = Some(now_ts());
                        // `Completed` only means the remote side has no more work to pull,
                        // merge or clean. A handed-over session can be remotely complete
                        // while the room is still actively recording in local fallback;
                        // that ownership is released only by clear_room_fallback (offline,
                        // disable, delete, engine pause). Clearing it here caused false
                        // "stopping/finalizing" labels and broke restart recovery.
                        if !s.handed_over {
                            s.local_fallback_active = false;
                        }
                        if let Some(e) = err {
                            s.last_error = Some(e);
                        }
                    })
                    .await;
                    if status == SessionStatus::Completed {
                        if let Some(s) = self.session_by_id(session_id).await {
                            let _ = tokio::fs::remove_dir_all(&s.staging_dir).await;
                        }
                    }
                    if !already_finished {
                        if let Some(finished) = self.session_by_id(session_id).await {
                            self.record_session_finish(&finished, status).await;
                        }
                    }
                    self.session_notify.notify_waiters();
                    break;
                }
                MergeStep::MergeNow => {
                    if let Err(e) = self.merge_current_group(&state, session_id).await {
                        let room_id = self.session_by_id(session_id).await.map(|s| s.room_id);
                        let failure = self.mutate_session(session_id, |s| {
                            let old_error = s.last_error.clone();
                            let old_attempt_at = s.last_merge_attempt_at;
                            let group = s.current_group.clone();
                            let part = s.next_part;
                            let owners = merge_group_owners(s, &group);
                            let incomplete = s.incomplete;
                            let missing: Vec<u32> = s.missing_segments.iter().map(|m| m.global_seq).collect();
                            let sid = s.id.clone();
                            s.last_error = Some(e.clone());
                            s.last_merge_attempt_at = now_ts();
                            // Same error on the 15s retry (and this is a real retry of a
                            // previously recorded failure): do not append an identical event.
                            if old_error.as_deref() == Some(e.as_str()) && old_attempt_at > 0 {
                                return None;
                            }
                            Some((owners, group, part, incomplete, missing, sid))
                        })
                        .await
                        .flatten();
                        if let Some(rid) = room_id {
                            append_room_log(&state.paths.room_log(rid), &format!("远程合并失败：{e}"));
                        }
                        if let Some((owners, group, part, incomplete, missing, sid)) = failure {
                            let group_list = group.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join("、");
                            for (task_id, host_id, agent_seqs, global_seqs) in &owners {
                                let agent_list = agent_seqs.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join("、");
                                let message = if agent_seqs.is_empty() {
                                    format!("合并组（全局段 {group_list}）合并失败（part {part:03}）：{e}；后续会自动重试，相同错误不重复记录")
                                } else {
                                    format!("分段 {agent_list} 所在合并组（全局段 {group_list}）合并失败（part {part:03}）：{e}；后续会自动重试，相同错误不重复记录")
                                };
                                let mut details = serde_json::json!({
                                    "session_id": &sid, "host_id": host_id, "part": part, "group": &group,
                                    "segments": agent_seqs, "global_seqs": global_seqs,
                                    "incomplete": incomplete, "missing_segments": &missing,
                                });
                                if let Some(first) = agent_seqs.first() { details["segment"] = serde_json::json!(*first); }
                                if let Some(first) = global_seqs.first() { details["global_seq"] = serde_json::json!(*first); }
                                self.append_controller_event(task_id, "error", "merge_failed", &message, Some(details)).await;
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    pub(crate) async fn plan_merge_step(&self, session_id: &str) -> MergeStep {
        let Some(mut s) = self.session_by_id(session_id).await else { return MergeStep::NotFound };
        if matches!(s.status, SessionStatus::Completed | SessionStatus::Failed) {
            return MergeStep::NotFound;
        }
        if s.last_merge_attempt_at > 0 && now_ts() - s.last_merge_attempt_at < 15 {
            return MergeStep::Wait;
        }
        let merge_secs = if let Some(st) = self.state_ref() {
            let settings = st.settings.read().await;
            settings.remote_merge_minutes.saturating_mul(60).max(1)
        } else {
            1800
        };
        let all_final = s.attempts.iter().all(|a| a.final_seq_known);
        let any_pending = s
            .segments
            .values()
            .any(|x| x.state == SegmentSyncState::Pending);
        if s.current_group.is_empty() {
            // Choose the lowest locally verified segment as the new group head. Remote ACK
            // status and later pending segments are intentionally irrelevant here.
            let Some((&head_seq, _)) = s
                .segments
                .iter()
                .filter(|(_, x)| x.state == SegmentSyncState::Verified)
                .min_by_key(|(seq, _)| **seq)
            else {
                if s.ending && all_final && !any_pending {
                    if s.stats.merged_parts == 0 && (s.incomplete || s.last_error.is_some()) {
                        return MergeStep::Finish(SessionStatus::Failed, None);
                    }
                    return MergeStep::Finish(SessionStatus::Completed, None);
                }
                return MergeStep::Wait;
            };
            // Wait for an earlier segment that is still being pulled; missing placeholders can
            // be skipped because their contiguous block is closed at the gap.
            if s
                .segments
                .iter()
                .any(|(seq, x)| *seq < head_seq && x.state == SegmentSyncState::Pending)
            {
                return MergeStep::Wait;
            }
            let head = s.segments.get(&head_seq).cloned().unwrap();
            let gs = head_seq;
            let dur = head.duration_sec;
            let fp = head.fingerprint.clone();
            self.mutate_session(session_id, |s| {
                s.current_group = vec![gs];
                s.current_group_duration = dur;
                s.current_group_fingerprint = Some(fp);
            })
            .await;
            s = self.session_by_id(session_id).await.unwrap();
        }
        let group_last = *s.current_group.last().unwrap();
        let next_seq = group_last + 1;
        let next_seg = s.segments.get(&next_seq).cloned();
        let group_fp = s.current_group_fingerprint.clone().unwrap_or_default();
        if merge_duration_reached(s.current_group_duration, merge_secs) {
            return MergeStep::MergeNow;
        }
        match next_seg {
            Some(seg) if seg.state == SegmentSyncState::Verified => {
                if seg.fingerprint != group_fp {
                    return MergeStep::MergeNow;
                }
                let dur = seg.duration_sec;
                let gs = next_seq;
                let new_duration = s.current_group_duration + dur;
                self.mutate_session(session_id, |s| {
                    s.current_group.push(gs);
                    s.current_group_duration += dur;
                })
                .await;
                // If this append reached the threshold, merge on the next loop iteration.
                if merge_duration_reached(new_duration, merge_secs) {
                    return MergeStep::MergeNow;
                }
                MergeStep::Continue
            }
            Some(seg) if seg.state == SegmentSyncState::Pending => {
                let _ = seg;
                MergeStep::Wait
            }
            // Missing / previously merged sequence: close the current contiguous block and
            // let the next loop start a new block from the next verified segment.
            Some(_) => MergeStep::MergeNow,
            None => {
                let later_verified = s
                    .segments
                    .range(next_seq.saturating_add(1)..)
                    .any(|(_, x)| x.state == SegmentSyncState::Verified);
                if later_verified {
                    // An implicit hole exists before a later verified segment.
                    return MergeStep::MergeNow;
                }
                if s.ending && all_final && !any_pending {
                    // Tail end with no further segments from any final attempt.
                    return MergeStep::MergeNow;
                }
                MergeStep::Wait
            }
        }
    }

    pub(crate) async fn merge_current_group(&self, state: &Arc<AppState>, session_id: &str) -> Result<(), String> {
        let Some(sess) = self.session_by_id(session_id).await else { return Err("会话不存在".into()) };
        if sess.current_group.is_empty() {
            return Ok(());
        }
        let mut segs = Vec::new();
        for seq in &sess.current_group {
            // The pull/ACK pipeline may clean a merged tombstone between planning and execution.
            // Treat the plan as stale and let the next iteration rebuild the group instead of
            // recording a permanent merge failure.
            if !sess.segments.contains_key(seq) {
                self.mutate_session(session_id, |s| {
                    s.current_group.clear();
                    s.current_group_duration = 0.0;
                    s.current_group_fingerprint = None;
                    s.last_merge_attempt_at = 0;
                }).await;
                self.session_notify.notify_waiters();
                return Ok(());
            }
            let Some(seg) = sess.segments.get(seq) else { return Err(format!("合并组缺少分段 {seq} 元数据")) };
            // Merging depends only on the local verification result. Remote source deletion is
            // handled independently by the pull/ACK pipeline.
            if seg.state != SegmentSyncState::Verified {
                return Err(format!("分段 {seq} 尚未完成本地校验"));
            }
            let Some(path) = seg.local_path.as_ref().filter(|p| std::path::Path::new(p).is_file()) else {
                return Err(format!("分段 {seq} 本地文件缺失"));
            };
            segs.push(MergeSegment {
                global_seq: *seq,
                path: PathBuf::from(path),
                duration_sec: seg.duration_sec,
                fingerprint: seg.fingerprint.clone(),
            });
        }
        let part = sess.next_part;
        let merge_started = Instant::now();
        let staging_path = PathBuf::from(&sess.staging_dir);
        let archive_path = PathBuf::from(&sess.archive_dir);
        let final_path = archive_path.join(format!("{}_{:03}.mp4", sess.file_prefix, part));
        let journal_path = staging_path.join(format!("merge-part-{part:03}.json"));
        let first_fp = segs
            .first()
            .map(|s| s.fingerprint.clone())
            .ok_or_else(|| "合并组为空".to_string())?;
        let expected_duration: f64 = segs.iter().map(|s| s.duration_sec).sum();
        let journal = MergeJournal {
            part,
            group: sess.current_group.clone(),
            output_path: final_path.display().to_string(),
            fingerprint: first_fp.clone(),
            expected_duration_sec: expected_duration,
        };
        let adopted_existing = final_path.exists();
        let merged = if adopted_existing {
            // A previous run may have finished the MP4 and crashed before recording the result.
            // Only adopt an existing file when the journal and its media checks match exactly.
            let saved: Option<MergeJournal> = tokio::fs::read(&journal_path)
                .await
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
            let valid_journal = saved
                .as_ref()
                .map(|j| {
                    j.part == journal.part
                        && j.group == journal.group
                        && j.output_path == journal.output_path
                        && j.fingerprint == journal.fingerprint
                })
                .unwrap_or(false);
            if !valid_journal {
                return Err(format!(
                    "目标 MP4 已存在但缺少匹配的合并记录，拒绝覆盖：{}",
                    final_path.display()
                ));
            }
            let info = probe_media(&state.paths.ffprobe, &final_path).await?;
            let tol = (expected_duration * 0.005).max(3.0);
            if info.fingerprint != first_fp
                || (info.duration_sec - expected_duration).abs() > tol
            {
                return Err(format!(
                    "目标 MP4 与上次合并记录不一致，拒绝覆盖：{}",
                    final_path.display()
                ));
            }
            let size_bytes = tokio::fs::metadata(&final_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            MergedGroup {
                output_path: final_path.clone(),
                size_bytes,
                duration_sec: info.duration_sec,
                part,
            }
        } else {
            crate::remote::store::write_json_atomic(&journal_path, &journal)
                .map_err(|e| format!("写入合并记录失败：{e}"))?;
            merge_group(
                &state.paths.ffmpeg,
                &state.paths.ffprobe,
                &staging_path,
                &archive_path,
                &sess.file_prefix,
                part,
                &segs,
                1800,
            )
            .await?
        };
        let now = now_ts();
        let first_start = sess.started_at;
        let rec = Recording {
            id: format!("remote-{}-{part:03}", sess.id),
            room_id: sess.room_id,
            platform: sess.platform,
            anchor_name: sess.anchor_name.clone(),
            title: sess.title.clone(),
            title_translated: sess.title_translated.clone(),
            file_prefix: sess.file_prefix.clone(),
            quality: sess.quality,
            started_at: first_start,
            ended_at: Some(now),
            duration_sec: merged.duration_sec,
            size_bytes: merged.size_bytes,
            status: RecordingStatus::Completed,
            error: None,
            files: vec![RecordingFile {
                mp4_path: merged.output_path.display().to_string(),
                raw_path: None,
                size_bytes: merged.size_bytes,
                duration_sec: merged.duration_sec,
                part,
            }],
            work_dir: String::new(),
            archive_dir: sess.archive_dir.clone(),
            kept_raw: false,
            root_dir: sess.root_dir.clone(),
            source: RecordingSource::Remote,
            remote_hosts: sess.hosts_used.clone(),
            remote_session_id: sess.id.clone(),
            incomplete: sess.incomplete,
            missing_segments: sess.missing_segments.iter().map(|m| m.global_seq).collect(),
        };
        state.add_remote_recording(rec).await;
        let group = sess.current_group.clone();
        let paths: Vec<String> = segs.iter().map(|s| s.path.display().to_string()).collect();
        let output = merged.output_path.display().to_string();
        let size = merged.size_bytes;
        let rid = format!("remote-{}-{part:03}", sess.id);
        let (owners, incomplete, missing) = self.mutate_session(session_id, |s| {
            let owners = merge_group_owners(s, &group);
            for seq in &group {
                let acked = s.segments.get(seq).map(|x| x.remote_acked).unwrap_or(true);
                if acked {
                    s.segments.remove(seq);
                } else if let Some(x) = s.segments.get_mut(seq) {
                    // Keep a lightweight tombstone so the pull pipeline can retry remote
                    // deletion even after the local TS is merged and removed.
                    x.state = SegmentSyncState::Merged;
                    x.local_path = None;
                    x.last_error = None;
                }
            }
            s.current_group.clear();
            s.current_group_duration = 0.0;
            s.current_group_fingerprint = None;
            s.next_part += 1;
            s.stats.merged_parts += 1;
            s.stats.merged_bytes += size;
            s.created_remote_recording_ids.push(rid.clone());
            s.last_error = None;
            s.last_merge_attempt_at = 0;
            (owners, s.incomplete, s.missing_segments.iter().map(|m| m.global_seq).collect::<Vec<u32>>())
        })
        .await
        .unwrap_or_default();
        for p in paths {
            let _ = tokio::fs::remove_file(p).await;
        }
        let _ = tokio::fs::remove_file(&journal_path).await;
        append_room_log(
            &state.paths.room_log(sess.room_id),
            &format!(
                "远程 TS 已合并：part={part:03} segments={} duration={:.2}s file={output} size={size} elapsed={:.2}s",
                group.len(),
                merged.duration_sec,
                merge_started.elapsed().as_secs_f64()
            ),
        );
        let elapsed_ms = merge_started.elapsed().as_millis() as u64;
        let group_list = group.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join("、");
        for (task_id, host_id, agent_seqs, global_seqs) in &owners {
            let agent_list = agent_seqs.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join("、");
            let mut message = if agent_seqs.is_empty() {
                format!("合并组（全局段 {group_list}）已生成 part {part:03}：输出 {output}，大小 {size} 字节，时长 {:.2} 秒", merged.duration_sec)
            } else {
                format!("分段 {agent_list} 已合并为 part {part:03}（合并组全局段 {group_list}）：输出 {output}，大小 {size} 字节，时长 {:.2} 秒", merged.duration_sec)
            };
            if adopted_existing { message.push_str("；复用已存在且核对一致的合并输出"); }
            if incomplete { message.push_str("；会话不完整（存在缺失分段）"); }
            let mut details = serde_json::json!({
                "session_id": &sess.id, "host_id": host_id, "part": part, "group": &group,
                "segments": agent_seqs, "global_seqs": global_seqs,
                "output_path": &output, "bytes": size, "duration_sec": merged.duration_sec,
                "incomplete": incomplete, "missing_segments": &missing,
                "elapsed_ms": elapsed_ms, "adopted_existing": adopted_existing, "recording_id": &rid,
            });
            if let Some(first) = agent_seqs.first() { details["segment"] = serde_json::json!(*first); }
            if let Some(first) = global_seqs.first() { details["global_seq"] = serde_json::json!(*first); }
            self.append_controller_event(task_id, "info", "merged", &message, Some(details)).await;
        }
        self.session_notify.notify_waiters();
        Ok(())
    }
}
