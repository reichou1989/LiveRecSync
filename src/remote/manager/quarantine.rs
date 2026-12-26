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

async fn file_sha256_size(path: &Path) -> Result<(String, u64), String> {
    let meta = tokio::fs::metadata(path).await.map_err(|e| format!("读取文件信息失败：{e}"))?;
    if !meta.is_file() { return Err("不是普通文件".into()); }
    let sha = crate::remote::merge::sha256_file(path).await?.to_ascii_lowercase();
    Ok((sha, meta.len()))
}

async fn move_file_into(src: &Path, dst: &Path) -> Result<(), String> {
    let _ = tokio::fs::remove_file(dst).await;
    if tokio::fs::rename(src, dst).await.is_ok() { return Ok(()); }
    tokio::fs::copy(src, dst).await.map_err(|e| format!("复制文件失败：{e}"))?;
    let _ = tokio::fs::remove_file(src).await;
    Ok(())
}

struct RawRecoveryOutcome {
    target: PathBuf,
    mode: String,
    raw_unverified: bool,
    awaiting_cleanup: bool,
    sha256: String,
    size: u64,
    evidence_sha256: Option<String>,
    evidence_size: Option<u64>,
    evidence_matches: Option<bool>,
}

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
                ..Default::default()
            };
            all.push(review.clone());
            review
        };
        self.save_reviews().await;
        let bad_path = review.local_bad_path.clone();
        if let Some(p) = bad_path.as_deref() {
            if let Ok((sha, size)) = file_sha256_size(Path::new(p)).await {
                self.update_review(&review.key, |x| {
                    x.evidence_sha256 = Some(sha);
                    x.evidence_size = Some(size);
                }).await;
            }
        }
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
            // A new manual attempt discards any previous "save current download
            // anyway" candidate; the old .bad evidence is never touched here.
            r.raw_download_path = None;
            r.raw_download_sha256 = None;
            r.raw_download_size = None;
            r.raw_download_matches_evidence = None;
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

    async fn ensure_evidence_fingerprint(&self, key: &str) -> Result<Option<(String, u64)>, String> {
        let r = self.quarantine_reviews.read().await.iter().find(|r| r.key == key).cloned().ok_or_else(|| "未找到该隔离待确认记录".to_string())?;
        if let Some(p) = r.local_bad_path.as_deref().filter(|p| !p.is_empty()) {
            if Path::new(p).is_file() {
                let (sha, size) = file_sha256_size(Path::new(p)).await?;
                if r.evidence_sha256.as_deref() != Some(sha.as_str()) || r.evidence_size != Some(size) {
                    self.update_review(key, |x| { x.evidence_sha256 = Some(sha.clone()); x.evidence_size = Some(size); }).await;
                }
                return Ok(Some((sha, size)));
            }
        }
        match (r.evidence_sha256.filter(|s| !s.trim().is_empty()), r.evidence_size) {
            (Some(sha), Some(size)) => Ok(Some((sha.to_ascii_lowercase(), size))),
            _ => Ok(None),
        }
    }

    async fn recovery_target_path(&self, state: &Arc<AppState>, r: &QuarantineReview) -> Result<PathBuf, String> {
        let root = state.active_recordings_dir().await;
        let host_dir = sanitize_component(&r.host_name, 48);
        let platform_dir = sanitize_component(&r.platform, 32);
        let anchor_dir = sanitize_component(&r.anchor_name, 48);
        let date = DateTime::from_timestamp(r.started_at, 0).map(|d| d.with_timezone(&Local).format("%Y-%m-%d").to_string()).unwrap_or_else(|| "未知日期".into());
        let dir = root.join("远程失败文件").join(host_dir).join(platform_dir).join(anchor_dir).join(date);
        tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("创建远程失败文件目录失败：{e}"))?;
        let base = sanitize_component(&format!("{}_缺段{:03}", r.file_prefix, r.agent_seq), 180);
        let mut target = dir.join(format!("{base}.ts")); let mut n = 2;
        while target.exists() { target = dir.join(format!("{base}_{n}.ts")); n += 1; }
        Ok(target)
    }

    async fn write_recovery_sidecar(&self, r: &QuarantineReview) {
        if let Some(p) = r.recovered_path.as_deref().filter(|p| !p.is_empty()) {
            let side = Path::new(p).with_extension("json");
            if let Ok(raw) = serde_json::to_vec_pretty(r) { let _ = tokio::fs::write(side, raw).await; }
        }
    }

    async fn run_manual_recovery(self: Arc<Self>, key: String, attempt: u32) {
        let Some(r) = self.quarantine_reviews.read().await.iter().find(|r| r.key == key && r.status == "recovering" && r.manual_attempts == attempt).cloned() else { return };
        let result: Result<RawRecoveryOutcome, String> = async {
            let state = self.state_ref().ok_or_else(|| "App状态不可用".to_string())?;
            let (client, _, _) = self.client_for_host(&r.host_id).await?;
            let work = state.paths.data_dir.join("remote").join("quarantine_work"); let _ = tokio::fs::create_dir_all(&work).await;
            let safe = key.replace(':', "_");
            let part = work.join(format!("{safe}.part"));
            let raw_pending = work.join(format!("{safe}.raw_pending.ts"));
            // A fresh attempt replaces any older mismatch candidate; .bad evidence is never touched.
            let _ = tokio::fs::remove_file(&raw_pending).await;

            // Manual recovery is a raw rescue: Agent's original size/duration/hash are
            // NOT used as a save gate. Only download completeness and the actual .bad
            // evidence fingerprint are checked below.
            let mut dl = client.download_segment(&r.task_id, r.agent_seq, &part).await;
            if let Err(e) = &dl {
                if e.status == Some(416) || e.code == "bad_range" {
                    let _ = tokio::fs::remove_file(&part).await;
                    dl = client.download_segment(&r.task_id, r.agent_seq, &part).await;
                }
            }
            dl.map_err(|e| format!("下载失败：{e}"))?;
            let (dl_sha, dl_size) = file_sha256_size(&part).await.map_err(|e| format!("计算下载文件指纹失败：{e}"))?;
            let evidence = self.ensure_evidence_fingerprint(&key).await.map_err(|e| format!("读取隔离证据指纹失败：{e}"))?;
            let matches = evidence.as_ref().map(|(sha, _)| sha.eq_ignore_ascii_case(&dl_sha));

            if matches == Some(false) {
                let ev = evidence.clone().unwrap();
                move_file_into(&part, &raw_pending).await.map_err(|e| format!("保留待确认下载文件失败：{e}"))?;
                let _ = self.transition_review_attempt(&key, attempt, &["recovering"], |x| {
                    x.raw_download_path = Some(raw_pending.display().to_string());
                    x.raw_download_sha256 = Some(dl_sha.clone());
                    x.raw_download_size = Some(dl_size);
                    x.raw_download_matches_evidence = Some(false);
                    x.evidence_sha256 = Some(ev.0.clone());
                    x.evidence_size = Some(ev.1);
                }).await;
                let short = |s: &str| s.chars().take(12).collect::<String>();
                return Err(format!(
                    "新下载文件与隔离证据 SHA-256 不一致：新下载 {} 字节（{}…），证据 {} 字节（{}…）；原证据未覆盖，可确认后选择“仍然保存当前下载文件”",
                    dl_size, short(&dl_sha), ev.1, short(&ev.0)
                ));
            }

            // Strict verification is now informational only: if it passes (and evidence
            // matches or is absent) keep the legacy validated/auto-cleanup behaviour.
            // Otherwise save as raw unverified TS awaiting cleanup confirmation.
            let strict_ok = verify_ts(&state.paths.ffprobe, &part, r.size_bytes, &r.sha256, &r.fingerprint, r.duration_sec).await.is_ok();
            let validated = strict_ok && matches != Some(false);
            let (mode, raw_unverified, awaiting_cleanup) = if validated {
                ("validated".to_string(), false, false)
            } else if matches == Some(true) {
                ("manual_raw_evidence_matched".to_string(), true, true)
            } else {
                ("manual_raw_no_evidence".to_string(), true, true)
            };
            let target = self.recovery_target_path(&state, &r).await?;
            move_file_into(&part, &target).await.map_err(|e| format!("保存恢复分段失败：{e}"))?;
            let (saved_sha, saved_size) = match file_sha256_size(&target).await {
                Ok(v) => v,
                Err(e) => { let _ = tokio::fs::remove_file(&target).await; return Err(format!("保存后复核失败：{e}")); }
            };
            if saved_sha != dl_sha || saved_size != dl_size {
                let _ = tokio::fs::remove_file(&target).await;
                return Err("保存后复核失败：磁盘文件与下载文件指纹不一致".into());
            }
            Ok(RawRecoveryOutcome {
                target, mode, raw_unverified, awaiting_cleanup, sha256: saved_sha, size: saved_size,
                evidence_sha256: evidence.as_ref().map(|(sha, _)| sha.clone()),
                evidence_size: evidence.as_ref().map(|(_, size)| *size),
                evidence_matches: matches,
            })
        }.await;
        match result {
            Ok(saved) => {
                let now = now_ts();
                let updated = self.transition_review_attempt(&key, attempt, &["recovering"], |x| {
                    x.status = "recovered".into();
                    x.recovered_path = Some(saved.target.display().to_string());
                    x.resolved_at = Some(now);
                    x.last_error = None;
                    x.recovery_mode = Some(saved.mode.clone());
                    x.raw_unverified = saved.raw_unverified;
                    x.recovered_sha256 = Some(saved.sha256.clone());
                    x.recovered_size = Some(saved.size);
                    x.evidence_sha256 = saved.evidence_sha256.clone();
                    x.evidence_size = saved.evidence_size;
                    x.evidence_matches = saved.evidence_matches;
                    x.cleanup_awaiting_confirm = saved.awaiting_cleanup;
                    x.cleanup_confirmed_at = if saved.awaiting_cleanup { None } else { Some(now) };
                    x.source_cleanup_pending = !saved.awaiting_cleanup;
                    x.raw_download_path = None;
                    x.raw_download_sha256 = None;
                    x.raw_download_size = None;
                    x.raw_download_matches_evidence = None;
                }).await;
                let Some(up) = updated else {
                    let _ = tokio::fs::remove_file(&saved.target).await;
                    let _ = tokio::fs::remove_file(saved.target.with_extension("json")).await;
                    return;
                };
                self.write_recovery_sidecar(&up).await;
                if saved.awaiting_cleanup {
                    // Keep both the remote source and local .bad evidence until explicit
                    // confirmation, or until maintenance falls back at the original deadline.
                    self.append_controller_event(&r.task_id, "info", "manual_recovery_saved",
                        &format!("隔离分段 #{} 手动原始拉回已保存为独立 TS（{}，未做播放校验）：{}；远端源文件与隔离证据保留，待确认清理", r.agent_seq, saved.mode, saved.target.display()),
                        Some(serde_json::json!({"host_id":r.host_id,"segment":r.agent_seq,"saved_path":saved.target.display().to_string(),"recovery_mode":saved.mode,"raw_unverified":true,"recovered_size":saved.size,"recovered_sha256":saved.sha256,"evidence_sha256":up.evidence_sha256,"evidence_matches":up.evidence_matches,"cleanup_awaiting_confirm":true}))).await;
                } else {
                    // Legacy validated recovery: safe to clean evidence immediately and ACK.
                    Self::cleanup_bad(&up).await;
                    self.append_controller_event(&r.task_id, "info", "manual_recovery_saved",
                        &format!("隔离分段 #{} 手动拉回校验通过，已保存为独立 TS：{}", r.agent_seq, saved.target.display()),
                        Some(serde_json::json!({"host_id":r.host_id,"segment":r.agent_seq,"saved_path":saved.target.display().to_string(),"recovery_mode":saved.mode,"raw_unverified":false,"recovered_size":saved.size,"recovered_sha256":saved.sha256,"evidence_matches":up.evidence_matches}))).await;
                    self.spawn_quarantine_ack_cleanup(&key);
                }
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

    /// Explicit user override after a raw download differs from the quarantine evidence.
    pub async fn force_save_manual_raw(&self, host_id: &str, task_id: &str, seq: u32) -> Result<String, String> {
        let key = Self::quarantine_key(host_id, task_id, seq);
        let op_lock = self.session_lock(&format!("quarantine-op:{key}"));
        let _op_guard = op_lock.lock().await;
        let _ = self.ensure_evidence_fingerprint(&key).await?;
        let r = self.quarantine_reviews.read().await.iter().find(|r| r.key == key).cloned().ok_or_else(|| "未找到该隔离待确认记录".to_string())?;
        if r.status == "recovering" { return Err("该分段正在手动拉回，请等待本次尝试结束".into()); }
        if r.status != "pending" { return Err("该隔离记录已经处理完成".into()); }
        if r.raw_download_matches_evidence != Some(false) { return Err("当前没有与隔离证据不一致的待确认下载文件，请先重新手动拉回".into()); }
        let raw_path = PathBuf::from(r.raw_download_path.clone().ok_or_else(|| "没有待确认的原始下载文件，请重新手动拉回".to_string())?);
        if !raw_path.is_file() { return Err("待确认的原始下载文件已不存在，请重新手动拉回".into()); }
        let expected_sha = r.raw_download_sha256.clone().ok_or_else(|| "待确认下载文件缺少指纹记录，请重新手动拉回".to_string())?;
        let (sha, size) = file_sha256_size(&raw_path).await.map_err(|e| format!("复核待确认下载文件失败：{e}"))?;
        if !sha.eq_ignore_ascii_case(&expected_sha) || r.raw_download_size != Some(size) {
            return Err("待确认的下载文件内容已变化，请重新手动拉回".into());
        }
        let state = self.state_ref().ok_or_else(|| "App状态不可用".to_string())?;
        let target = self.recovery_target_path(&state, &r).await?;
        move_file_into(&raw_path, &target).await.map_err(|e| format!("保存原始下载文件失败：{e}"))?;
        let (saved_sha, saved_size) = match file_sha256_size(&target).await {
            Ok(v) => v,
            Err(e) => { let _ = tokio::fs::remove_file(&target).await; return Err(format!("保存后复核失败：{e}")); }
        };
        if saved_sha != sha || saved_size != size {
            let _ = tokio::fs::remove_file(&target).await;
            return Err("保存后复核失败：磁盘文件与待确认下载文件指纹不一致".into());
        }
        let now = now_ts();
        let updated = self.transition_review(&key, &["pending"], |x| {
            x.status = "recovered".into();
            x.recovered_path = Some(target.display().to_string());
            x.resolved_at = Some(now);
            x.last_error = None;
            x.recovery_mode = Some("manual_raw_forced".into());
            x.raw_unverified = true;
            x.recovered_sha256 = Some(saved_sha.clone());
            x.recovered_size = Some(saved_size);
            x.evidence_matches = Some(false);
            x.cleanup_awaiting_confirm = true;
            x.cleanup_confirmed_at = None;
            x.source_cleanup_pending = false;
            x.raw_download_path = None;
            x.raw_download_sha256 = None;
            x.raw_download_size = None;
            x.raw_download_matches_evidence = None;
        }).await;
        let Some(up) = updated else {
            let _ = tokio::fs::remove_file(&target).await;
            return Err("隔离记录状态已变化，放弃本次强制保存".into());
        };
        self.write_recovery_sidecar(&up).await;
        self.append_controller_event(&task_id, "info", "manual_recovery_saved",
            &format!("隔离分段 #{} 按用户确认强制保存当前原始下载文件为独立 TS（与隔离证据不一致，未校验）：{}；待确认清理", seq, target.display()),
            Some(serde_json::json!({"host_id":host_id,"segment":seq,"saved_path":target.display().to_string(),"recovery_mode":"manual_raw_forced","raw_unverified":true,"forced":true,"recovered_size":saved_size,"recovered_sha256":saved_sha,"evidence_matches":false,"cleanup_awaiting_confirm":true}))).await;
        Ok("已按你的确认保存当前下载文件为原始 .ts（与隔离证据不一致，未校验）；原证据和远端源文件暂时保留，待确认清理".into())
    }

    /// User confirms cleanup of a manually/raw saved recovery: now ACK/delete the
    /// remote source and remove local `.bad` evidence once the Agent confirms.
    pub async fn confirm_quarantine_cleanup(&self, host_id: &str, task_id: &str, seq: u32) -> Result<String, String> {
        let key = Self::quarantine_key(host_id, task_id, seq);
        let op_lock = self.session_lock(&format!("quarantine-op:{key}"));
        let _op_guard = op_lock.lock().await;
        let r = self.quarantine_reviews.read().await.iter().find(|r| r.key == key).cloned().ok_or_else(|| "未找到该隔离待确认记录".to_string())?;
        if r.status == "recovering" { return Err("该分段正在手动拉回，请等待本次尝试结束".into()); }
        if r.status != "recovered" { return Err("该隔离记录尚未保存完成，不能确认清理".into()); }
        if r.source_cleanup_pending {
            self.spawn_quarantine_ack_cleanup(&key);
            return Ok("清理已在进行中，后台会继续重试直到 Agent 确认".into());
        }
        if !r.cleanup_awaiting_confirm { return Err("该隔离记录已经处理完成".into()); }
        let now = now_ts();
        let updated = self.transition_review(&key, &["recovered"], |x| {
            x.cleanup_awaiting_confirm = false;
            x.cleanup_confirmed_at = Some(now);
            x.source_cleanup_pending = true;
            x.last_error = None;
        }).await.ok_or_else(|| "隔离记录状态已变化，请刷新后重试".to_string())?;
        self.write_recovery_sidecar(&updated).await;
        self.append_controller_event(&task_id, "info", "manual_raw_cleanup_confirmed",
            &format!("用户确认清理隔离分段 #{}：开始通知 Agent 删除远端源文件并清理本地隔离证据", seq), None).await;
        self.spawn_quarantine_ack_cleanup(&key);
        Ok("已确认清理：正在通知 Agent 删除远端源文件并清理本地隔离证据；后台会重试直到确认".into())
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
                self.write_recovery_sidecar(&up).await;
                // Raw recoveries keep `.bad` evidence until the remote source deletion is
                // actually confirmed (or the fallback cleanup is triggered). Validated legacy
                // recoveries already removed it at save time; removing again is harmless.
                if !up.cleanup_awaiting_confirm { Self::cleanup_bad(&up).await; }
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
                "recovered" if r.cleanup_awaiting_confirm => {
                    // User has not clicked "确认清理". Fall back to the existing quarantine
                    // retention deadline: once reached, proceed with the normal cleanup.
                    if r.deadline <= now {
                        if let Some(up) = self.transition_review(&r.key, &["recovered"], |x| {
                            x.cleanup_awaiting_confirm = false;
                            x.cleanup_confirmed_at = Some(now);
                            x.source_cleanup_pending = true;
                        }).await {
                            self.write_recovery_sidecar(&up).await;
                            self.append_controller_event(&r.task_id, "info", "manual_raw_cleanup_auto_due",
                                &format!("隔离分段 #{} 已原始保存，但用户未在保留期内确认清理；按原保留到期时间自动清理远端源文件与隔离证据", r.agent_seq), None).await;
                            self.spawn_quarantine_ack_cleanup(&r.key);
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
