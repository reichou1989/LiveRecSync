use super::*;

impl RemoteManager {

    pub(crate) async fn maintenance_loop(self: Arc<Self>) {
        let mut reconcile_tick = 0u32;
        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            self.handles.lock().unwrap_or_else(|e| e.into_inner()).retain(|h| !h.is_finished());
            self.host_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|_, v| Arc::strong_count(v) > 1);
            self.session_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|_, v| Arc::strong_count(v) > 1);
            self.check_offline_fallbacks().await;
            self.maintain_quarantine_reviews().await;
            reconcile_tick = reconcile_tick.wrapping_add(1);
            if reconcile_tick % 12 == 0 {
                let now = now_ts();
                let host_ids: Vec<String> = self.hosts.read().await.iter()
                    .filter(|h| h.enabled && !h.deletion_requested)
                    .map(|h| h.id.clone())
                    .collect();
                for hid in host_ids {
                    let due = {
                        let map = self.runtime.read().await;
                        map.get(&hid).map(|rt| now.saturating_sub(rt.last_reconcile_ms) >= 10).unwrap_or(true)
                    };
                    if due {
                        self.update_runtime(&hid, |rt| rt.last_reconcile_ms = now).await;
                        let manager = self.clone();
                        tokio::spawn(async move { manager.reconcile_agent_tasks(&hid).await; });
                    }
                }
            }
            self.finalize_pending_deletions().await;
            let (pull_ids, merge_ids): (Vec<String>, Vec<String>) = {
                let sessions = self.sessions.read().await;
                let mut pull = Vec::new();
                let mut merge = Vec::new();
                for s in sessions.iter() {
                    let terminal = matches!(s.status, SessionStatus::Completed | SessionStatus::Failed);
                    // Remote cleanup continues even after a session is completed, so a completed
                    // recording never strands an un-ACKed remote TS.
                    if !terminal
                        || s.segments
                            .values()
                            .any(|x| !x.remote_acked && x.state != SegmentSyncState::MergeFailed)
                    {
                        pull.push(s.id.clone());
                    }
                    if !terminal {
                        merge.push(s.id.clone());
                    }
                }
                (pull, merge)
            };
            for id in pull_ids {
                let lock = self.session_lock(&format!("pull:{id}"));
                if let Ok(guard) = lock.try_lock_owned() {
                    let manager = self.clone();
                    tokio::spawn(async move {
                        let _guard = guard;
                        manager.process_pull_session_inner(&id).await;
                    });
                }
            }
            for id in merge_ids {
                let lock = self.session_lock(&format!("merge:{id}"));
                if let Ok(guard) = lock.try_lock_owned() {
                    let manager = self.clone();
                    tokio::spawn(async move {
                        let _guard = guard;
                        manager.process_merge_session(&id).await;
                    });
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(800)) => {}
                _ = self.session_notify.notified() => {}
            }
        }
    }

    pub(crate) async fn check_offline_fallbacks(&self) {
        let timing = self.liveness().await;
        let now = now_ts();
        let candidates: Vec<(String, u64, String)> = {
            let sessions = self.sessions.read().await;
            sessions
                .iter()
                .filter(|s| {
                    !s.ending
                        && !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                        && s.attempts.iter().any(|a| !a.final_seq_known)
                })
                .filter_map(|s| {
                    let a = s.attempts.iter().rev().find(|a| !a.final_seq_known)?;
                    Some((s.id.clone(), s.room_id, a.host_id.clone()))
                })
                .collect()
        };
        let runtime = self.runtime.read().await.clone();
        for (sid, rid, hid) in candidates {
            if self.is_config_updating(&hid) {
                continue;
            }
            if let Some(rt) = runtime.get(&hid) {
                if rt.tracker.fallback_due(now, timing.fallback_after_secs) {
                    self.trigger_local_fallback(&sid, rid, "host_offline").await;
                }
            }
        }
    }

    pub(crate) async fn finalize_pending_deletions(&self) {
        let ids: Vec<String> = self
            .hosts
            .read()
            .await
            .iter()
            .filter(|h| h.deletion_requested)
            .map(|h| h.id.clone())
            .collect();
        for id in ids {
            let pending = self.pending_pull_for_host(&id).await;
            let active = self.active_attempts_on_host(&id).await;
            let unacked = {
                let sessions = self.sessions.read().await;
                sessions.iter().any(|s| {
                    s.segments
                        .values()
                        .any(|seg| {
                            seg.host_id == id
                                && !seg.remote_acked
                                && seg.state != SegmentSyncState::MergeFailed
                        })
                })
            };
            if pending.segments == 0 && active == 0 && !unacked {
                let _ = self.remove_host_local(&id).await;
            }
        }
    }
}
