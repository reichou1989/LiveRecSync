//! Quarantine review lifecycle: durable records, Agent notification, manual
//! recovery into `<recordings>/远程失败文件`, selective destroy and expiry.
//!
//! Network side effects triggered by the background maintenance loop (quarantine
//! notification retries and post-recovery source-cleanup ACK retries) are always
//! spawned as short-lived background jobs with an in-flight guard. A slow or
//! disconnected Agent must never stall the pull/merge/ACK loop for other sessions.
use super::*;
use std::fs;
use std::path::Path;
use crate::remote::models::QuarantineReview;

/// A manual recovery stuck in `recovering` for longer than this (crashed task,
/// aborted runtime, ...) is considered interrupted and may be retried or expired.
const MANUAL_RECOVERY_STALE_SECS: i64 = 30 * 60;
/// Minimum delay between background notification retries.
const NOTIFY_RETRY_SECS: i64 = 5;
/// Resolved (recovered/destroyed/expired) lightweight history retention.
const RESOLVED_RETENTION_DAYS: i64 = 30;

/// Removes a key from `RemoteManager::quarantine_inflight` even if the spawned
/// job panics or is cancelled, so a failed attempt can always be retried later.
struct QuarantineInflightGuard {
    manager: Arc<RemoteManager>,
    key: String,
}

impl Drop for QuarantineInflightGuard {
    fn drop(&mut self) {
        self.manager
            .quarantine_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl RemoteManager {
    fn quarantine_key(host_id: &str, task_id: &str, seq: u32) -> String { format!("{host_id}:{task_id}:{seq}") }

    pub async fn quarantine_reviews(&self) -> Vec<QuarantineReview> {
        self.quarantine_reviews.read().await.clone()
    }

    pub(crate) async fn append_controller_event(&self, task_id: &str, level: &str, stage: &str, message: &str, details: Option<serde_json::Value>) {
        if task_id.is_empty() || !task_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') { return; }
        let dir = self.store.root.join("task-journal"); let _ = fs::create_dir_all(&dir);
        let now = Utc::now();
        let mut v = serde_json::json!({"ts":now.timestamp(),"time":Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            "source":"app","level":level,"stage":stage,"message":crate::logging::redact(message)});
        if let Some(d) = details { v["details"] = d; }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{task_id}.jsonl"))) {
            use std::io::Write; let _ = writeln!(f, "{}", v);
        }
    }

    async fn save_reviews(&self) {
        let reviews = self.quarantine_reviews.read().await.clone();
        if let Err(e) = self.store.save_quarantine_reviews(&reviews) { tracing::error!(error=%e, "保存隔离待确认记录失败"); }
    }

    async fn update_review<F: FnOnce(&mut QuarantineReview)>(&self, key: &str, f: F) -> Option<QuarantineReview> {
        let mut all = self.quarantine_reviews.write().await;
        let r = all.iter_mut().find(|r| r.key == key)?; f(r); let out = r.clone(); drop(all);
        self.save_reviews().await; Some(out)
    }

    /// Compare-and-set transition: only applies `f` when the review is still in one
    /// of `allowed` states. Prevents stale snapshots (expiry vs. destroy vs. manual
    /// recovery, or a notification response arriving after the review was resolved)
    /// from overwriting a newer state.
    async fn transition_review<F: FnOnce(&mut QuarantineReview)>(&self, key: &str, allowed: &[&str], f: F) -> Option<QuarantineReview> {
        let mut all = self.quarantine_reviews.write().await;
        let r = all.iter_mut().find(|r| r.key == key)?;
        if !allowed.contains(&r.status.as_str()) { return None; }
        f(r); let out = r.clone(); drop(all);
        self.save_reviews().await; Some(out)
    }

    /// Same as `transition_review`, additionally requiring the current manual
    /// recovery attempt number so a timed-out old worker can never overwrite the
    /// state of a newer retry.
    async fn transition_review_attempt<F: FnOnce(&mut QuarantineReview)>(&self, key: &str, attempt: u32, allowed: &[&str], f: F) -> Option<QuarantineReview> {
        let mut all = self.quarantine_reviews.write().await;
        let r = all.iter_mut().find(|r| r.key == key)?;
        if !allowed.contains(&r.status.as_str()) || r.manual_attempts != attempt { return None; }
        f(r); let out = r.clone(); drop(all);
        self.save_reviews().await; Some(out)
    }

    fn begin_quarantine_inflight(&self, key: &str) -> bool {
        self.quarantine_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string())
    }

    /// Fire-and-forget Agent notification (initial report or retry). The review is
    /// already durable before this is called; a slow/offline Agent therefore never
    /// blocks registration, the pull pipeline or the maintenance loop.
    fn spawn_quarantine_notify(&self, key: &str) {
        let Some(manager) = self.arc_self() else { return };
        let inflight = format!("notify:{key}");
        if !self.begin_quarantine_inflight(&inflight) { return; }
        let key = key.to_string();
        tokio::spawn(async move {
            let _guard = QuarantineInflightGuard { manager: manager.clone(), key: inflight };
            manager.try_notify_quarantine(&key).await;
        });
    }

    /// Fire-and-forget retry of the post-recovery source deletion ACK.
    fn spawn_quarantine_ack_cleanup(&self, key: &str) {
        let Some(manager) = self.arc_self() else { return };
        let inflight = format!("ack:{key}");
        if !self.begin_quarantine_inflight(&inflight) { return; }
        let key = key.to_string();
        tokio::spawn(async move {
            let _guard = QuarantineInflightGuard { manager: manager.clone(), key: inflight };
            let _ = manager.cleanup_recovered_source(&key).await;
        });
    }

    /// Called after the final bounded retry exhausted and `mark_missing` persisted.
    pub(crate) async fn register_quarantine(&self, session_id: &str, global_seq: u32, reason: &str, message: &str, evidence: Option<&Path>) {
        let Some(s) = self.session_by_id(session_id).await else { return };
        let Some(seg) = s.segments.get(&global_seq).cloned() else { return };
        let key = Self::quarantine_key(&seg.host_id, &seg.task_id, seg.agent_seq);
        let now = now_ts();
        let review = {
            // Hold the write lock across duplicate check + evidence preservation + push so
            // two concurrent registrations for the same Agent segment cannot both insert.
            let mut all = self.quarantine_reviews.write().await;
            if all.iter().any(|r| r.key == key || (r.task_id == seg.task_id && r.agent_seq == seg.agent_seq)) { return; }
            let mut bad_path = None;
            if let Some(src) = evidence.filter(|p| p.is_file()) {
                let dir = self.store.root.join("quarantine_evidence"); let _ = fs::create_dir_all(&dir);
                let dst = dir.join(format!("{}.bad", key.replace(':', "_")));
                // Move when possible (same data dir); fall back to copy for cross-device cases.
                let moved = fs::rename(src, &dst).is_ok() || fs::copy(src, &dst).is_ok();
                if moved { bad_path = Some(dst.display().to_string()); }
            }
            let review = QuarantineReview {
                key: key.clone(), host_id: seg.host_id.clone(), host_name: seg.host_name.clone(), session_id: session_id.to_string(),
                room_id: s.room_id, platform: s.platform.display_name().to_string(),
                anchor_name: if s.anchor_name.trim().is_empty() { format!("直播间{}", s.room_id) } else { s.anchor_name.clone() },
                display_name: if !s.title_translated.trim().is_empty() { s.title_translated.clone() } else if !s.title.trim().is_empty() { s.title.clone() } else { s.anchor_name.clone() },
                task_id: seg.task_id.clone(), agent_seq: seg.agent_seq, global_seq, size_bytes: seg.size_bytes, duration_sec: seg.duration_sec,
                sha256: seg.sha256.clone(), fingerprint: seg.fingerprint.clone(), started_at: s.started_at, file_prefix: s.file_prefix.clone(),
                reason: reason.to_string(), message: crate::logging::redact(message), auto_attempts: seg.attempts,
                integrity_failures: seg.integrity_failures, no_progress_failures: seg.no_progress_failures,
                quarantined_at: now, local_bad_path: bad_path.clone(),
                notify_state: "pending".into(), notified_at: None, last_notify_attempt_at: 0,
                deadline: now + crate::remote::protocol::QUARANTINE_REVIEW_DAYS * 86_400,
                status: "pending".into(), manual_attempts: 0, last_manual_attempt_at: None, last_error: None, recovered_path: None,
                resolved_at: None, source_cleanup_pending: false,
            };
            all.push(review.clone());
            review
        };
        self.save_reviews().await;
        let bad_path = review.local_bad_path.clone();
        self.append_controller_event(&seg.task_id, "error", "quarantined",
            &format!("分段 #{} 自动拉回多次失败，已本地隔离并等待用户确认：{reason} {message}", seg.agent_seq),
            Some(serde_json::json!({"host_id":seg.host_id,"segment":seg.agent_seq,"global_seq":global_seq,"reason":reason,"bad_evidence":bad_path}))).await;
        self.append_local_audit(serde_json::json!({"event":"segment_quarantined_pending_review","actor":"app","timestamp":now,
            "host_id":seg.host_id,"host_name":seg.host_name,"task_id":seg.task_id,"segment":seg.agent_seq,"bytes":seg.size_bytes,"reason":reason}));
        self.spawn_quarantine_notify(&key);
    }

    /// Idempotently tell the Agent to protect the source segment for seven days.
    /// Returns true only when the Agent confirmed the quarantine (or had already
    /// confirmed it). Safe to call repeatedly: a confirmed review never talks to the
    /// Agent again, and an `unsupported` review is terminal (old Agent / source gone).
    pub(crate) async fn try_notify_quarantine(&self, key: &str) -> bool {
        let Some(r) = self.quarantine_reviews.read().await.iter().find(|r| r.key == key).cloned() else { return false };
        if r.notify_state == "confirmed" { return true; }
        if r.notify_state == "unsupported" { return false; }
        if r.status != "pending" && r.status != "recovering" { return false; }
        let now = now_ts();
        let _ = self.update_review(key, |x| x.last_notify_attempt_at = now).await;
        let result = match self.client_for_host(&r.host_id).await {
            Ok((client, _, _)) => client.report_quarantine(&r.task_id, r.agent_seq, &r.reason, &r.message, r.auto_attempts, r.integrity_failures, r.no_progress_failures).await,
            Err(e) => Err(AgentCallError { status: None, code: "transport".into(), message: e }),
        };
        // Record completion time, not start time: an 8s timeout must not make the next
        // maintenance tick believe the 5s retry cooldown already elapsed.
        let finished = now_ts();
        match result {
            Ok(v) => {
                let deadline = v.pointer("/quarantine/deadline").and_then(|x| x.as_i64()).filter(|d| *d > 0).unwrap_or(r.deadline);
                let notified = now_ts();
                let updated = self.transition_review(key, &["pending", "recovering"], |x| {
                    x.notify_state = "confirmed".into();
                    x.notified_at = Some(notified);
                    x.last_notify_attempt_at = finished;
                    x.deadline = deadline;
                }).await;
                let Some(up) = updated else { return false };
                self.append_controller_event(&up.task_id, "info", "quarantine_notified",
                    &format!("已通知 Agent 分段 #{} 隔离待确认，Agent 保留源文件至 {}", up.agent_seq, deadline),
                    Some(serde_json::json!({"host_id":up.host_id,"segment":up.agent_seq,"deadline":deadline}))).await;
                true
            }
            Err(e) => {
                // 404/405: old Agent without quarantine routes (or task/segment no longer
                // exists). 409/410: Agent reports the segment already acked/destroyed, so
                // there is nothing left to protect. All are terminal; retrying forever
                // would just burn requests every few seconds and never succeed.
                let terminal = matches!(e.status, Some(404) | Some(405) | Some(409) | Some(410));
                let _ = self.transition_review(key, &["pending", "recovering"], |x| {
                    x.notify_state = if terminal { "unsupported".into() } else { "failed".into() };
                    x.last_notify_attempt_at = finished;
                }).await;
                false
            }
        }
    }

    async fn cleanup_bad(review: &QuarantineReview) {
        if let Some(p) = review.local_bad_path.as_ref() { if !p.is_empty() { let _ = tokio::fs::remove_file(p).await; } }
    }

    /// Resolve a pending review (expiry/destroy) or a stale overdue `recovering` one.
    /// The state transition is guarded so a concurrent newer state is never clobbered.
    async fn finish_review(&self, review: &QuarantineReview, status: &str, reason: &str, allow_recovering: bool) -> bool {
        let now = now_ts();
        let updated = if allow_recovering {
            self.transition_review_attempt(&review.key, review.manual_attempts, &["recovering"], |x| {
                x.status = status.into(); x.resolved_at = Some(now); x.source_cleanup_pending = false;
            }).await
        } else {
            self.transition_review(&review.key, &["pending"], |x| {
                x.status = status.into(); x.resolved_at = Some(now); x.source_cleanup_pending = false;
            }).await
        };
        let Some(up) = updated else { return false };
        Self::cleanup_bad(&up).await;
        self.append_controller_event(&up.task_id,
            if status == "recovered" { "info" } else { "warn" }, &format!("quarantine_{status}"),
            &format!("隔离分段 #{} 已处理：{}", review.agent_seq, reason),
            Some(serde_json::json!({"host_id":review.host_id,"segment":review.agent_seq,"status":status,"reason":reason,"recovered_path":review.recovered_path}))).await;
        true
    }

    pub async fn destroy_quarantine_review(&self, host_id: &str, task_id: &str, seq: u32) -> Result<String, String> {
        let key = Self::quarantine_key(host_id, task_id, seq);
        // Serialize user actions per review so destroy and manual pull cannot interleave.
        let op_lock = self.session_lock(&format!("quarantine-op:{key}"));
        let _op_guard = op_lock.lock().await;
        let r = self.quarantine_reviews.read().await.iter().find(|r| r.key == key).cloned().ok_or_else(|| "未找到该隔离待确认记录".to_string())?;
        if r.status == "recovering" { return Err("该分段正在手动拉回，请等待本次尝试结束".into()); }
        if r.status != "pending" { return Err("该隔离记录已经处理完成".into()); }
        // If the protection report never reached the Agent (failed/pending), sync it now
        // before asking for the selective destroy; otherwise a healthy new Agent would
        // reject the destroy with 409 not_quarantined until a later maintenance retry.
        if matches!(r.notify_state.as_str(), "pending" | "failed") {
            let _ = self.try_notify_quarantine(&key).await;
        }
        let (client, _, _) = self.client_for_host(host_id).await?;
        let mut already_gone = false;
        let v = match client.destroy_quarantined_segment(task_id, seq, "user_quarantine_destroy").await {
            Ok(v) => v,
            Err(e) if matches!(e.status, Some(410)) => { already_gone = true; serde_json::json!({"ok":true,"freed_bytes":0,"already":true}) },
            Err(e) if e.status == Some(409) && e.code == "acked" => { already_gone = true; serde_json::json!({"ok":true,"freed_bytes":0,"already":true}) },
            // Agent no longer knows the task/segment: the source file is already gone
            // (TTL cleanup, history prune, ...). Finishing locally is the honest result.
            Err(e) if e.status == Some(404) && matches!(e.code.as_str(), "not_found" | "segment_not_found") => {
                already_gone = true; serde_json::json!({"ok":true,"freed_bytes":0,"already":true})
            }
            // Agent has no quarantine record for the segment: either the source was already
            // acked/destroyed before our report arrived, or the protection report never landed.
            // Ask for the task view; only treat it as already gone when the segment is really
            // acked/destroyed, never silently resolve a still-existing source.
            Err(e) if e.status == Some(409) && e.code == "not_quarantined" => {
                let gone = match client.task(task_id).await {
                    Ok(view) => view.segments.iter().find(|s| s.seq == seq).map(|s| s.acked || s.destroyed).unwrap_or(false),
                    Err(_) => false,
                };
                if gone {
                    already_gone = true; serde_json::json!({"ok":true,"freed_bytes":0,"already":true})
                } else {
                    return Err(format!("通知 Agent 销毁隔离分段失败：{e}"));
                }
            }
            // A plain 404/405 (no Agent JSON error code) means the route is missing: an old
            // Agent without the selective quarantine destroy endpoint. Never fall back to
            // task-wide destroy here, that would delete sibling segments the user kept.
            Err(e) if matches!(e.status, Some(404) | Some(405)) => {
                return Err("旧版 Agent 不支持按分段销毁隔离文件；未删除任何远程分段，请升级 Agent 或等待其保留期自动清理".into());
            }
            Err(e) => return Err(format!("通知 Agent 销毁隔离分段失败：{e}")),
        };
        let freed = v["freed_bytes"].as_u64().unwrap_or(0);
        let finished = self.finish_review(&r, "destroyed", "用户确认销毁远程源文件", false).await;
        if !finished {
            // The review was expired concurrently (deadline passed while the Agent call was
            // in flight); expiry already cleaned local evidence and the remote source is now
            // confirmed gone as well. Keep the resolved history intact.
            if let Some(cur) = self.quarantine_reviews.read().await.iter().find(|x| x.key == key).cloned() {
                Self::cleanup_bad(&cur).await;
            }
        }
        self.append_local_audit(serde_json::json!({"event":"user_quarantine_destroyed","actor":"user","timestamp":now_ts(),
            "host_id":host_id,"task_id":task_id,"segment":seq,"bytes":freed,"already_gone":already_gone}));
        Ok(if already_gone {
            format!("远程隔离分段 #{seq} 已不存在，已清理本地隔离证据")
        } else {
            format!("已销毁隔离分段 #{seq} 的远程源文件，释放 {freed} 字节；本地隔离证据已同步清理")
        })
    }

    pub async fn start_manual_quarantine_pull(self: &Arc<Self>, host_id: &str, task_id: &str, seq: u32) -> Result<String, String> {
        let key = Self::quarantine_key(host_id, task_id, seq);
        // Serialize user actions per review: a second click (or destroy) must observe the
        // recovering state instead of starting a second concurrent download/overwriting it.
        let op_lock = self.session_lock(&format!("quarantine-op:{key}"));
        let _op_guard = op_lock.lock().await;
        let now = now_ts();
        let updated = {
            let mut all = self.quarantine_reviews.write().await;
            let Some(r) = all.iter_mut().find(|r| r.key == key) else { return Err("未找到该隔离待确认记录".to_string()) };
            if r.status == "recovering" { return Err("该分段正在手动拉回，请稍候".into()); }
            if r.status != "pending" { return Err("该隔离记录已经处理完成".into()); }
            if r.deadline <= now { return Err("该隔离分段已到7天处理期限，不再接受手动拉回".into()); }
            r.status = "recovering".into();
            r.manual_attempts = r.manual_attempts.saturating_add(1);
            r.last_manual_attempt_at = Some(now);
            r.last_error = None;
            let out = r.clone(); drop(all);
            self.save_reviews().await; out
        };
        // A previously failed/pending notification is retried in the background; manual
        // recovery must still work even if the Agent cannot confirm the quarantine report
        // (old Agent / transient report error) as long as the source is downloadable.
        if matches!(updated.notify_state.as_str(), "pending" | "failed") {
            self.spawn_quarantine_notify(&key);
        }
        self.append_controller_event(&updated.task_id, "info", "manual_recovery_started",
            &format!("用户手动拉回隔离分段 #{}（第 {} 次）", updated.agent_seq, updated.manual_attempts), None).await;
        let manager = self.clone();
        let attempt = updated.manual_attempts;
        tokio::spawn(async move { manager.run_manual_recovery(key, attempt).await; });
        Ok("已开始手动拉回；完成后将校验并保存到录像目录/远程失败文件".into())
    }

    async fn run_manual_recovery(self: Arc<Self>, key: String, attempt: u32) {
        let Some(r) = self.quarantine_reviews.read().await.iter().find(|r| r.key == key && r.status == "recovering" && r.manual_attempts == attempt).cloned() else { return };
        let result: Result<PathBuf, String> = async {
            let state = self.state_ref().ok_or_else(|| "App状态不可用".to_string())?;
            let (client, _, _) = self.client_for_host(&r.host_id).await?;
            let work = state.paths.data_dir.join("remote").join("quarantine_work"); let _ = tokio::fs::create_dir_all(&work).await;
            let safe = key.replace(':', "_"); let part = work.join(format!("{safe}.part"));
            client.download_segment(&r.task_id, r.agent_seq, &part).await.map_err(|e| format!("下载失败：{e}"))?;
            if let Err(e) = verify_ts(&state.paths.ffprobe, &part, r.size_bytes, &r.sha256, &r.fingerprint, r.duration_sec).await {
                // Verification failed: keep the corrupt bytes as local evidence, never as a
                // recovered recording. The review returns to pending so the user can retry.
                let dir = self.store.root.join("quarantine_evidence"); let _ = tokio::fs::create_dir_all(&dir).await;
                let bad = dir.join(format!("{safe}.bad")); let _ = tokio::fs::remove_file(&bad).await;
                let mut evidence = None;
                if tokio::fs::rename(&part, &bad).await.is_ok() {
                    evidence = Some(bad.display().to_string());
                } else if tokio::fs::copy(&part, &bad).await.is_ok() {
                    let _ = tokio::fs::remove_file(&part).await;
                    evidence = Some(bad.display().to_string());
                }
                if let Some(p) = evidence {
                    let _ = self.transition_review_attempt(&key, attempt, &["recovering"], |x| { x.local_bad_path = Some(p); }).await;
                }
                return Err(format!("校验失败（仍可手动重试）：{e}"));
            }
            let root = state.active_recordings_dir().await;
            let host_dir = sanitize_component(&r.host_name, 48); let platform_dir = sanitize_component(&r.platform, 32);
            let anchor_dir = sanitize_component(&r.anchor_name, 48);
            let date = DateTime::from_timestamp(r.started_at, 0).map(|d| d.with_timezone(&Local).format("%Y-%m-%d").to_string()).unwrap_or_else(|| "未知日期".into());
            let dir = root.join("远程失败文件").join(host_dir).join(platform_dir).join(anchor_dir).join(date);
            tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("创建远程失败文件目录失败：{e}"))?;
            let base = sanitize_component(&format!("{}_缺段{:03}", r.file_prefix, r.agent_seq), 180);
            let mut target = dir.join(format!("{base}.ts")); let mut n = 2;
            while target.exists() { target = dir.join(format!("{base}_{n}.ts")); n += 1; }
            if tokio::fs::rename(&part, &target).await.is_err() {
                if let Err(e) = tokio::fs::copy(&part, &target).await {
                    let _ = tokio::fs::remove_file(&target).await;
                    return Err(format!("保存恢复分段失败：{e}"));
                }
                let _ = tokio::fs::remove_file(&part).await;
            }
            let recovered = target.clone();
            let updated = self.transition_review_attempt(&key, attempt, &["recovering"], |x| {
                x.status = "recovered".into(); x.recovered_path = Some(recovered.display().to_string());
                x.resolved_at = Some(now_ts()); x.last_error = None; x.source_cleanup_pending = true;
            }).await;
            let Some(up) = updated else {
                // Stale worker (review expired or a newer manual attempt took over): never
                // publish a recovery result that does not belong to the current state.
                let _ = tokio::fs::remove_file(&target).await;
                let _ = tokio::fs::remove_file(target.with_extension("json")).await;
                return Err("隔离记录状态已变化，放弃本次恢复结果".into());
            };
            let side = target.with_extension("json");
            if let Ok(raw) = serde_json::to_vec_pretty(&up) { let _ = tokio::fs::write(side, raw).await; }
            Self::cleanup_bad(&up).await;
            Ok(target)
        }.await;
        match result {
            Ok(path) => {
                self.append_controller_event(&r.task_id, "info", "manual_recovery_saved",
                    &format!("隔离分段 #{} 手动拉回校验通过，已保存为独立 TS：{}", r.agent_seq, path.display()),
                    Some(serde_json::json!({"host_id":r.host_id,"segment":r.agent_seq,"saved_path":path.display().to_string()}))).await;
                // ACK/delete the Agent source in the background; if it fails the review keeps
                // source_cleanup_pending=true and maintenance retries until the Agent confirms.
                self.spawn_quarantine_ack_cleanup(&key);
            }
            Err(e) => {
                let redacted = crate::logging::redact(&e);
                let reverted = self.transition_review_attempt(&key, attempt, &["recovering"], |x| {
                    x.status = "pending".into();
                    x.last_error = Some(redacted.clone());
                }).await;
                if reverted.is_some() {
                    self.append_controller_event(&r.task_id, "warn", "manual_recovery_failed",
                        &format!("隔离分段 #{} 第 {} 次手动拉回失败：{e}", r.agent_seq, r.manual_attempts), None).await;
                }
            }
        }
    }

    async fn cleanup_recovered_source(&self, key: &str) -> Result<(), String> {
        let Some(r) = self.quarantine_reviews.read().await.iter().find(|r| r.key == key).cloned() else { return Ok(()) };
        if r.status != "recovered" || !r.source_cleanup_pending { return Ok(()); }
        let (client, _, _) = self.client_for_host(&r.host_id).await?;
        let ack = client.ack_segment(&r.task_id, r.agent_seq).await;
        let done = match &ack {
            Ok(_) => true,
            Err(e) if e.status == Some(410) => true,
            // Agent already forgot the task/segment (history pruned): the source is gone.
            Err(e) if e.status == Some(404) && matches!(e.code.as_str(), "not_found" | "segment_not_found") => true,
            Err(_) => false,
        };
        if done {
            if let Some(up) = self.transition_review(key, &["recovered"], |x| x.source_cleanup_pending = false).await {
                // Keep the sidecar next to the recovered TS consistent with the durable review
                // after the Agent confirmed source deletion.
                if let Some(p) = up.recovered_path.as_deref().filter(|p| !p.is_empty()) {
                    let side = Path::new(p).with_extension("json");
                    if let Ok(raw) = serde_json::to_vec_pretty(&up) { let _ = tokio::fs::write(side, raw).await; }
                }
            }
            Ok(())
        } else {
            Err(ack.err().map(|e| e.to_string()).unwrap_or_else(|| "ACK 失败".into()))
        }
    }

    /// Idempotent maintenance hook: background notify retries, ACK retries, stale
    /// `recovering` recovery, local expiry cleanup and 30-day pruning of resolved
    /// lightweight history. Never awaits Agent I/O directly.
    pub(crate) async fn maintain_quarantine_reviews(self: &Arc<Self>) {
        let list = self.quarantine_reviews.read().await.clone(); let now = now_ts();
        for r in list {
            match r.status.as_str() {
                "pending" => {
                    if r.deadline <= now {
                        if self.finish_review(&r, "expired", "隔离待确认超过保留期，已清理本地证据；Agent按7天规则清理源文件", false).await {
                            self.append_local_audit(serde_json::json!({"event":"quarantine_review_expired","actor":"system","timestamp":now,
                                "host_id":r.host_id,"task_id":r.task_id,"segment":r.agent_seq}));
                        }
                    } else if matches!(r.notify_state.as_str(), "pending" | "failed") && now.saturating_sub(r.last_notify_attempt_at) >= NOTIFY_RETRY_SECS {
                        self.spawn_quarantine_notify(&r.key);
                    }
                }
                "recovering" => {
                    // A recovery worker that crashed/panicked or was killed by an App shutdown
                    // would otherwise leave the review stuck in `recovering` forever (destroy
                    // and manual pull both refuse that state). After a generous timeout reset
                    // it to pending, or expire it directly when the 7-day deadline has passed.
                    let started = r.last_manual_attempt_at.unwrap_or(0);
                    if now.saturating_sub(started) >= MANUAL_RECOVERY_STALE_SECS {
                        if r.deadline <= now {
                            if self.finish_review(&r, "expired", "隔离待确认超过保留期，已清理本地证据；Agent按7天规则清理源文件", true).await {
                                self.append_local_audit(serde_json::json!({"event":"quarantine_review_expired","actor":"system","timestamp":now,
                                    "host_id":r.host_id,"task_id":r.task_id,"segment":r.agent_seq}));
                            }
                        } else if self.transition_review_attempt(&r.key, r.manual_attempts, &["recovering"], |x| {
                            x.status = "pending".into();
                            x.last_error = Some("上次手动拉回中断（App 重启或任务异常），可重新发起".into());
                        }).await.is_some() {
                            self.append_controller_event(&r.task_id, "warn", "manual_recovery_interrupted",
                                &format!("隔离分段 #{} 上次手动拉回中断，已恢复为待确认状态，可重新发起", r.agent_seq), None).await;
                        }
                    }
                }
                "recovered" if r.source_cleanup_pending => { self.spawn_quarantine_ack_cleanup(&r.key); }
                _ => {}
            }
        }
        let before = self.quarantine_reviews.read().await.len();
        { let mut all = self.quarantine_reviews.write().await;
            all.retain(|r| r.status == "pending" || r.status == "recovering" || r.resolved_at.map(|t| now.saturating_sub(t) < RESOLVED_RETENTION_DAYS * 86_400).unwrap_or(false));
        }
        if self.quarantine_reviews.read().await.len() != before { self.save_reviews().await; }
    }
}
