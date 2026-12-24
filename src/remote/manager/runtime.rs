use super::*;

impl RemoteManager {

    pub(crate) fn spawn_host_loop(self: &Arc<Self>, host_id: String) {
        let manager = self.clone();
        let handle = tokio::spawn(async move {
            manager.host_loop(host_id).await;
        });
        self.handles.lock().unwrap_or_else(|e| e.into_inner()).push(handle);
    }

    pub(crate) async fn host_loop(self: Arc<Self>, host_id: String) {
        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                break;
            }
            let Some(host) = self.host_by_id(&host_id).await else { break };
            let timing = self.liveness().await;
            let interval = timing.heartbeat_secs.max(1);
            let has_work = self.host_has_work(&host_id).await;
            if !host.enabled && !has_work && !host.deletion_requested {
                if self.tunnel_port(&host_id).await.is_some() {
                    self.stop_tunnel(&host_id).await;
                }
                self.update_runtime(&host_id, |rt| {
                    rt.tunnel_port = None;
                    rt.tunnel_state = "stopped".into();
                })
                .await;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
                    _ = self.host_notify.notified() => {}
                }
                continue;
            }
            {
                let lock = self.host_lock(&host_id);
                let _guard = lock.lock().await;
                if self.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                self.heartbeat_once(&host_id).await;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
                _ = self.host_notify.notified() => {}
            }
        }
    }

    pub(crate) async fn host_has_work(&self, host_id: &str) -> bool {
        let sessions = self.sessions.read().await;
        sessions.iter().any(|s| {
            let active_attempt = !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                && s.attempts
                    .iter()
                    .any(|a| a.host_id == host_id && !a.final_seq_known);
            // Deferred remote ACK/cleanup tombstones also keep the tunnel alive after completion.
            let pending_remote_ops = s.segments.values().any(|seg| {
                seg.host_id == host_id
                    && (seg.state == SegmentSyncState::Pending
                        || (!seg.remote_acked && seg.state != SegmentSyncState::MergeFailed))
            });
            active_attempt || pending_remote_ops
        })
    }

    pub(crate) async fn tunnel_port(&self, host_id: &str) -> Option<u16> {
        self.runtime.read().await.get(host_id).and_then(|r| r.tunnel_port)
    }

    pub(crate) async fn stop_tunnel(&self, host_id: &str) {
        let proc = self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).remove(host_id);
        if let Some(mut p) = proc {
            tunnel::stop_child(&mut p.child).await;
        }
    }

    pub(crate) async fn ensure_tunnel(&self, host: &RemoteHost) -> Result<(u16, RemoteHostSecrets), String> {
        let secrets = self.store.load_host_secrets(&host.id)?;
        let port = self.ensure_tunnel_with_secrets(host, &secrets).await?;
        Ok((port, secrets))
    }

    /// Ensure the local tunnel using an explicit secrets snapshot. Config updates use this
    /// to test the staged configuration before it is written to the active secrets store.
    pub(crate) async fn ensure_tunnel_with_secrets(&self, host: &RemoteHost, secrets: &RemoteHostSecrets) -> Result<u16, String> {
        // Reap exited client processes before deciding whether a restart is needed.
        let exited = {
            let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
            match map.get_mut(&host.id) {
                Some(p) => match p.child.try_wait() {
                    Ok(Some(_)) => {
                        map.remove(&host.id);
                        true
                    }
                    _ => false,
                },
                None => false,
            }
        };
        if exited {
            self.update_runtime(&host.id, |rt| rt.tunnel_state = "restarting".into()).await;
        }
        let existing_port = self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).get(&host.id).map(|p| p.local_port);
        if let Some(port) = existing_port {
            return Ok(port);
        }
        let local_port = tunnel::pick_free_local_port()?;
        let cfg_path = tunnel::write_client_config(&self.store, host, secrets, local_port)?;
        let binary = self.ensure_local_hysteria().await?;
        let log_path = self.store.logs_dir.join(format!("hysteria-{}.log", host.id));
        let child = tunnel::spawn_client(&binary, &cfg_path, &log_path)?;
        self.tunnels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host.id.clone(), TunnelProc { child, local_port });
        self.update_runtime(&host.id, |rt| {
            rt.tunnel_port = Some(local_port);
            rt.tunnel_state = "running".into();
        })
        .await;
        Ok(local_port)
    }

    pub(crate) async fn client_for_host(&self, host_id: &str) -> Result<(AgentClient, RemoteHost, RemoteHostSecrets), String> {
        let host = self.host_by_id(host_id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let port = self
            .tunnel_port(host_id)
            .await
            .ok_or_else(|| "本地 Hysteria 隧道尚未就绪".to_string())?;
        let secrets = self.store.load_host_secrets(host_id)?;
        let client = AgentClient::new(port, &secrets.agent_token)?;
        Ok((client, host, secrets))
    }

    pub(crate) async fn heartbeat_once(&self, host_id: &str) {
        let Some(host) = self.host_by_id(host_id).await else { return };
        let timing = self.liveness().await;
        let not_before = host.disabled_at;
        let now = now_ts();
        let _ = not_before;
        let (port, secrets) = match self.ensure_tunnel(&host).await {
            Ok(v) => v,
            Err(e) => {
                self.update_runtime(host_id, |rt| {
                    rt.last_error = Some(e.clone());
                    rt.tunnel_state = "error".into();
                    rt.tunnel_port = None;
                })
                .await;
                if host.deploy_state == HostDeployState::Paired {
                    self.record_heartbeat_failure(host_id, &e, &timing, now).await;
                }
                return;
            }
        };
        let client = match AgentClient::new(port, &secrets.agent_token) {
            Ok(c) => c,
            Err(e) => {
                self.update_runtime(host_id, |rt| rt.last_error = Some(e)).await;
                return;
            }
        };
        match client.health().await {
            Ok(h) => {
                let mut became_paired = false;
                {
                let mut map = self.runtime.write().await;
                let rt = map.entry(host_id.to_string()).or_default();
                let required = gb_to_bytes(host.min_free_gb)
                    .saturating_add(RESERVED_SEGMENT_BYTES)
                    .saturating_add(DISK_RECOVERY_HYSTERESIS_BYTES);
                if h.metrics.disk_free_bytes >= required {
                    rt.disk_low_blocked = false;
                }
                rt.tracker.success(now);
                    rt.metrics = h.metrics.clone();
                    rt.history.push_back(h.metrics.clone());
                    while rt.history.len() > 60 {
                        rt.history.pop_front();
                    }
                    rt.agent_version = h.agent_version.clone();
                    rt.hysteria_version = h.hysteria_version.clone();
                    rt.ffmpeg_version = h.ffmpeg_version.clone();
                    rt.config_revision_seen = h.config_revision;
                    rt.tunnel_port = Some(port);
                    rt.tunnel_state = "connected".into();
                    rt.last_error = None;
                }
                if host.deploy_state == HostDeployState::Pending || host.deployed_at.is_none() {
                    let mut hosts = self.hosts.write().await;
                    if let Some(entry) = hosts.iter_mut().find(|x| x.id == host_id) {
                        entry.deploy_state = HostDeployState::Paired;
                        entry.deployed_at = Some(now);
                        entry.last_error = None;
                        became_paired = true;
                    }
                    drop(hosts);
                    if became_paired {
                        self.persist_hosts().await;
                        self.store.append_event(&format!("host={} paired agent={} hysteria={}", host.name, h.agent_version, h.hysteria_version));
                    }
                }
                if h.config_revision != host.config_revision {
                    self.update_runtime(host_id, |rt| {
                        rt.last_error = Some(format!(
                            "配置版本不一致：远端 {}，期望 {}",
                            h.config_revision, host.config_revision
                        ));
                    })
                    .await;
                }
            }
            Err(e) => {
                self.update_runtime(host_id, |rt| {
                    rt.tunnel_state = "degraded".into();
                    rt.last_error = Some(e.to_string());
                })
                .await;
                if host.deploy_state == HostDeployState::Paired {
                    self.record_heartbeat_failure(host_id, &e.to_string(), &timing, now).await;
                }
            }
        }
    }

    pub(crate) async fn record_heartbeat_failure(&self, host_id: &str, err: &str, timing: &LivenessTiming, now: i64) {
        let offline = {
            let mut map = self.runtime.write().await;
            let rt = map.entry(host_id.to_string()).or_default();
            let was_offline = rt.tracker.offline_marked_at.is_some();
            let offline = rt.tracker.failure(now, timing.offline_failures);
            rt.last_error = Some(err.to_string());
            if offline && !was_offline {
                rt.tunnel_state = "offline".into();
            } else if !offline {
                rt.tunnel_state = "judging".into();
            }
            offline
        };
        if offline {
            self.store.append_event(&format!("host_id={host_id} offline after {} failures: {err}", timing.offline_failures));
        }
    }
}
