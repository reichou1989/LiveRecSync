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

impl RemoteManager {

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
                    self.mutate_session(session_id, |s| {
                        s.status = status;
                        s.ended_at = Some(now_ts());
                        s.local_fallback_active = false;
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
                    self.session_notify.notify_waiters();
                    break;
                }
                MergeStep::MergeNow => {
                    if let Err(e) = self.merge_current_group(&state, session_id).await {
                        let room_id = self.session_by_id(session_id).await.map(|s| s.room_id);
                        self.mutate_session(session_id, |s| {
                            s.last_error = Some(e.clone());
                            s.last_merge_attempt_at = now_ts();
                        })
                        .await;
                        if let Some(rid) = room_id {
                            append_room_log(&state.paths.room_log(rid), &format!("远程合并失败：{e}"));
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
        let merged = if final_path.exists() {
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
        self.mutate_session(session_id, |s| {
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
            s.created_remote_recording_ids.push(rid);
            s.last_error = None;
            s.last_merge_attempt_at = 0;
        })
        .await;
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
        self.session_notify.notify_waiters();
        Ok(())
    }
}
