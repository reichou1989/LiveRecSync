use super::*;

impl RemoteManager {

    pub(crate) fn validate_host_fields(host: &RemoteHost, secrets: &RemoteHostSecrets) -> Result<(), String> {
        if host.name.trim().is_empty() || host.name.chars().count() > 40 {
            return Err("主机名称长度必须在 1–40 个字符之间".into());
        }
        validate_public_host(&host.public_host)?;
        validate_host_numbers(host.max_recordings, host.min_free_gb, host.brutal_mbps)?;
        validate_hysteria_network(host.listen_port, host.hop_start, host.hop_end, host.hop_interval_secs)?;
        if !(1..=30).contains(&host.unacked_ttl_days) {
            return Err("未 ACK 临时文件保留期必须在 1–30 天之间".into());
        }
        if secrets.agent_token.is_empty() || secrets.hysteria_auth.is_empty() || secrets.salamander_password.is_empty() {
            return Err("主机安全凭据不完整".into());
        }
        Ok(())
    }

    pub async fn create_host(
        self: &Arc<Self>,
        req: RemoteHostCreate,
        defaults: &SettingsDefaults,
    ) -> Result<RemoteHost, String> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let now = now_ts();
        let public_host = validate_public_host(&req.public_host)?;
        let host = RemoteHost {
            id: id.clone(),
            name: req.name.trim().to_string(),
            public_host,
            enabled: true,
            max_recordings: req.max_recordings.unwrap_or(defaults.max_recordings),
            deploy_state: HostDeployState::Pending,
            deployed_at: None,
            min_free_gb: req.min_free_gb.unwrap_or(defaults.min_free_gb),
            brutal_mbps: req.brutal_mbps.unwrap_or(defaults.brutal_mbps),
            listen_port: req.listen_port.unwrap_or(defaults.listen_port),
            hop_start: req.hop_start.unwrap_or(defaults.hop_start),
            hop_end: req.hop_end.unwrap_or(defaults.hop_end),
            hop_interval_secs: req.hop_interval_secs.unwrap_or(defaults.hop_interval_secs),
            unacked_ttl_days: req.unacked_ttl_days.unwrap_or(DEFAULT_UNACKED_TTL_DAYS),
            config_revision: 1,
            ca_cert_pem: String::new(),
            ca_fingerprint: String::new(),
            created_at: now,
            updated_at: now,
            disabled_at: None,
            deletion_requested: false,
            deletion_requested_at: None,
            last_error: None,
        };
        let mut host = host;
        let secrets = generate_host_certs(&id, &host.public_host)?;
        host.ca_cert_pem = secrets.ca_cert_pem.clone();
        host.ca_fingerprint = ca_fingerprint_from_pem(&secrets.ca_cert_pem)?;
        Self::validate_host_fields(&host, &secrets)?;
        self.store.save_host_secrets(&id, &secrets)?;
        {
            let mut hosts = self.hosts.write().await;
            hosts.push(host.clone());
        }
        self.runtime.write().await.insert(id.clone(), HostRuntime::default());
        self.persist_hosts().await;
        // Write a local client config immediately so tunnel setup is consistent.
        let port = tunnel::pick_free_local_port().unwrap_or(0);
        if port > 0 {
            let _ = tunnel::write_client_config(&self.store, &host, &secrets, port);
        }
        self.spawn_host_loop(id.clone());
        self.host_notify.notify_waiters();
        Ok(host)
    }

    /// One-time on-site pairing: create host-specific credentials locally, then push them to the
    /// temporary enrollment endpoint started by `liverecsync-agent enroll` on the remote host.
    pub async fn enroll_host(
        self: &Arc<Self>,
        req: RemoteHostCreate,
        defaults: &SettingsDefaults,
        enroll_port: u16,
        pairing_code: &str,
        enroll_fingerprint: &str,
    ) -> Result<RemoteHost, String> {
        if pairing_code.trim().len() < 16 {
            return Err("配对码无效".into());
        }
        if req.name.trim().is_empty() || req.public_host.trim().is_empty() {
            return Err("请填写主机名称和公网地址".into());
        }
        // On-site pairing can complete an already-created pending host card, so one
        // "create" action never creates two host entries for the same machine.
        if let Some(existing_id) = req.existing_host_id.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            let existing = self.host_by_id(existing_id).await.ok_or_else(|| "待配对的远程主机不存在".to_string())?;
            if existing.deploy_state == HostDeployState::Paired {
                return Err("该远程主机已经完成配对".into());
            }
            let mut secrets = self.store.load_host_secrets(&existing.id)?;
            let mut updated = existing;
            let old_public_host = updated.public_host.clone();
            updated.name = req.name.trim().to_string();
            updated.public_host = validate_public_host(&req.public_host)?;
            if let Some(v) = req.max_recordings { updated.max_recordings = v; }
            if let Some(v) = req.min_free_gb { updated.min_free_gb = v; }
            if let Some(v) = req.brutal_mbps { updated.brutal_mbps = v; }
            if let Some(v) = req.listen_port { updated.listen_port = v; }
            if let Some(v) = req.hop_start { updated.hop_start = v; }
            if let Some(v) = req.hop_end { updated.hop_end = v; }
            if let Some(v) = req.hop_interval_secs { updated.hop_interval_secs = v; }
            if let Some(v) = req.unacked_ttl_days { updated.unacked_ttl_days = v; }
            updated.updated_at = now_ts();
            if updated.public_host != old_public_host {
                // The host has never been deployed; regenerate its server certificate for
                // the corrected address while keeping its enrollment credentials intact.
                let fresh = generate_host_certs(&updated.id, &updated.public_host)?;
                secrets.ca_cert_pem = fresh.ca_cert_pem;
                secrets.ca_key_pem = fresh.ca_key_pem;
                secrets.server_cert_pem = fresh.server_cert_pem;
                secrets.server_key_pem = fresh.server_key_pem;
                updated.ca_cert_pem = secrets.ca_cert_pem.clone();
                updated.ca_fingerprint = ca_fingerprint_from_pem(&secrets.ca_cert_pem)?;
            }
            Self::validate_host_fields(&updated, &secrets)?;
            self.store.save_host_secrets(&updated.id, &secrets)?;
            {
                let mut hosts = self.hosts.write().await;
                if let Some(h) = hosts.iter_mut().find(|h| h.id == updated.id) {
                    *h = updated.clone();
                }
            }
            self.persist_hosts().await;
            return self
                .enroll_existing_host(&updated, enroll_port, pairing_code, enroll_fingerprint)
                .await;
        }

        // New host flow: prepare credentials in memory/temporary files, perform the remote
        // enrollment handshake first, and only create/persist the host card after the Agent
        // accepts the one-time code. Cancelled/failed attempts leave no host entry.
        let id = uuid::Uuid::new_v4().simple().to_string();
        let now = now_ts();
        let public_host = validate_public_host(&req.public_host)?;
        let mut host = RemoteHost {
            id: id.clone(),
            name: req.name.trim().to_string(),
            public_host,
            enabled: true,
            max_recordings: req.max_recordings.unwrap_or(defaults.max_recordings),
            deploy_state: HostDeployState::Pending,
            deployed_at: None,
            min_free_gb: req.min_free_gb.unwrap_or(defaults.min_free_gb),
            brutal_mbps: req.brutal_mbps.unwrap_or(defaults.brutal_mbps),
            listen_port: req.listen_port.unwrap_or(defaults.listen_port),
            hop_start: req.hop_start.unwrap_or(defaults.hop_start),
            hop_end: req.hop_end.unwrap_or(defaults.hop_end),
            hop_interval_secs: req.hop_interval_secs.unwrap_or(defaults.hop_interval_secs),
            unacked_ttl_days: req.unacked_ttl_days.unwrap_or(DEFAULT_UNACKED_TTL_DAYS),
            config_revision: 1,
            ca_cert_pem: String::new(),
            ca_fingerprint: String::new(),
            created_at: now,
            updated_at: now,
            disabled_at: None,
            deletion_requested: false,
            deletion_requested_at: None,
            last_error: None,
        };
        let secrets = generate_host_certs(&id, &host.public_host)?;
        host.ca_cert_pem = secrets.ca_cert_pem.clone();
        host.ca_fingerprint = ca_fingerprint_from_pem(&secrets.ca_cert_pem)?;
        Self::validate_host_fields(&host, &secrets)?;
        let payload = serde_json::json!({
            "code": pairing_code.trim(),
            "host_id": host.id,
            "host_name": host.name,
            "agent_token": secrets.agent_token,
            "hysteria_auth": secrets.hysteria_auth,
            "salamander_password": secrets.salamander_password,
            "ca_cert_pem": secrets.ca_cert_pem,
            "server_cert_pem": secrets.server_cert_pem,
            "server_key_pem": secrets.server_key_pem,
            "public_host": host.public_host,
            "listen_port": host.listen_port,
            "hop_start": host.hop_start,
            "hop_end": host.hop_end,
            "hop_interval_secs": host.hop_interval_secs,
            "brutal_mbps": host.brutal_mbps,
            "max_recordings": host.max_recordings,
            "min_free_gb": host.min_free_gb,
            "unacked_ttl_days": host.unacked_ttl_days,
        });
        let (status, body) = match crate::remote::enroll_tls::post_json(
            &host.public_host,
            enroll_port,
            enroll_fingerprint,
            &payload,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                return Err(format!(
                    "连接远程主机临时配对服务失败（{e}）：https://{}:{}。未创建主机卡片；请确认远程主机仍在前台运行 `sudo /opt/liverecsync/bin/liverecsync-agent enroll`，已放行 TCP {enroll_port}，并核对配对码与证书指纹。",
                    host.public_host, enroll_port
                ));
            }
        };
        if !(200..300).contains(&status) {
            return Err(format!("远程主机拒绝配对（HTTP {status}）：{}。未创建主机卡片。", body.chars().take(200).collect::<String>()));
        }
        host.deploy_state = HostDeployState::Paired;
        host.deployed_at = Some(now);
        host.updated_at = now;
        self.store.save_host_secrets(&id, &secrets)?;
        {
            let mut hosts = self.hosts.write().await;
            hosts.push(host.clone());
        }
        self.runtime.write().await.insert(id.clone(), HostRuntime::default());
        self.persist_hosts().await;
        let port = tunnel::pick_free_local_port().unwrap_or(0);
        if port > 0 { let _ = tunnel::write_client_config(&self.store, &host, &secrets, port); }
        self.spawn_host_loop(id.clone());
        self.store.append_event(&format!("{} host={} paired via one-time enroll", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), host.name));
        self.host_notify.notify_waiters();
        Ok(host)
    }

    /// Pair an existing pending host in place; used by the UI when the user first
    /// created the host card and later pastes the on-site pairing code.
    pub async fn enroll_existing_host(
        self: &Arc<Self>,
        host: &RemoteHost,
        enroll_port: u16,
        pairing_code: &str,
        enroll_fingerprint: &str,
    ) -> Result<RemoteHost, String> {
        if pairing_code.trim().len() < 16 {
            return Err("配对码无效".into());
        }
        let existing = self.host_by_id(&host.id).await.ok_or_else(|| "待配对的远程主机不存在".to_string())?;
        if existing.deploy_state == HostDeployState::Paired {
            return Err("该远程主机已经完成配对".into());
        }
        let secrets = self.store.load_host_secrets(&existing.id)?;
        Self::validate_host_fields(&existing, &secrets)?;
        let payload = serde_json::json!({
            "code": pairing_code.trim(),
            "host_id": existing.id,
            "host_name": existing.name,
            "agent_token": secrets.agent_token,
            "hysteria_auth": secrets.hysteria_auth,
            "salamander_password": secrets.salamander_password,
            "ca_cert_pem": secrets.ca_cert_pem,
            "server_cert_pem": secrets.server_cert_pem,
            "server_key_pem": secrets.server_key_pem,
            "public_host": existing.public_host,
            "listen_port": existing.listen_port,
            "hop_start": existing.hop_start,
            "hop_end": existing.hop_end,
            "hop_interval_secs": existing.hop_interval_secs,
            "brutal_mbps": existing.brutal_mbps,
            "max_recordings": existing.max_recordings,
            "min_free_gb": existing.min_free_gb,
            "unacked_ttl_days": existing.unacked_ttl_days,
        });
        let (status, body) = match crate::remote::enroll_tls::post_json(
            &existing.public_host,
            enroll_port,
            enroll_fingerprint,
            &payload,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                return Err(format!(
                    "连接远程主机临时配对服务失败（{e}）：https://{}:{}。请确认：① 远程主机仍在前台运行 `sudo /opt/liverecsync/bin/liverecsync-agent enroll` 且尚未配对；② 云安全组/系统防火墙已放行 TCP {enroll_port}；③ 公网地址 {} 可被 NAS 访问；④ 配对码和终端显示的证书指纹完全一致。",
                    existing.public_host, enroll_port, existing.public_host
                ));
            }
        };
        if !(200..300).contains(&status) {
            return Err(format!("远程主机拒绝配对（HTTP {status}）：{}", body.chars().take(200).collect::<String>()));
        }
        let now = now_ts();
        {
            let mut hosts = self.hosts.write().await;
            if let Some(h) = hosts.iter_mut().find(|h| h.id == host.id) {
                h.deploy_state = HostDeployState::Paired;
                h.deployed_at = Some(now);
                h.updated_at = now;
            }
        }
        self.persist_hosts().await;
        self.store.append_event(&format!("{} host={} paired via one-time enroll", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), host.name));
        self.host_notify.notify_waiters();
        Ok(self.host_by_id(&existing.id).await.unwrap_or(existing))
    }

    pub async fn enable_host(&self, id: &str) -> Result<RemoteHost, String> {
        {
            let mut hosts = self.hosts.write().await;
            let h = hosts.iter_mut().find(|h| h.id == id).ok_or_else(|| "远程主机不存在".to_string())?;
            if h.deletion_requested {
                return Err("主机正在删除收尾中，不能重新启用".into());
            }
            h.enabled = true;
            h.disabled_at = None;
            h.updated_at = now_ts();
        }
        self.persist_hosts().await;
        self.host_notify.notify_waiters();
        self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".into())
    }

    pub async fn disable_host(&self, id: &str) -> Result<RemoteHost, String> {
        {
            let mut hosts = self.hosts.write().await;
            let h = hosts.iter_mut().find(|h| h.id == id).ok_or_else(|| "远程主机不存在".to_string())?;
            h.enabled = false;
            h.disabled_at = Some(now_ts());
            h.updated_at = now_ts();
        }
        self.persist_hosts().await;
        self.host_notify.notify_waiters();
        self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".into())
    }

    pub async fn update_host(&self, id: &str, patch: RemoteHostPatch) -> Result<RemoteHost, String> {
        let lock = self.host_lock(id);
        let _guard = lock.lock().await;
        let any_field = patch.name.is_some()
            || patch.public_host.is_some()
            || patch.max_recordings.is_some()
            || patch.min_free_gb.is_some()
            || patch.brutal_mbps.is_some()
            || patch.listen_port.is_some()
            || patch.hop_start.is_some()
            || patch.hop_end.is_some()
            || patch.hop_interval_secs.is_some()
            || patch.unacked_ttl_days.is_some()
            || patch.regenerate_salamander.unwrap_or(false);
        let has_operational = patch.public_host.is_some()
            || patch.max_recordings.is_some()
            || patch.min_free_gb.is_some()
            || patch.brutal_mbps.is_some()
            || patch.listen_port.is_some()
            || patch.hop_start.is_some()
            || patch.hop_end.is_some()
            || patch.hop_interval_secs.is_some()
            || patch.unacked_ttl_days.is_some()
            || patch.regenerate_salamander.unwrap_or(false)
            || !any_field;
        self.config_updating
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string());
        let result = self.update_host_inner(id, patch, has_operational).await;
        self.config_updating
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        result
    }

    pub(crate) async fn update_host_inner(
        &self,
        id: &str,
        patch: RemoteHostPatch,
        has_operational: bool,
    ) -> Result<RemoteHost, String> {
        let old_host = self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        let old_secrets = self.store.load_host_secrets(id)?;
        let mut new_host = old_host.clone();
        if let Some(v) = patch.name {
            new_host.name = v.trim().to_string();
        }

        // Name-only edits never touch the remote Agent or transport configuration and are
        // allowed while the host is offline.
        if !has_operational {
            if new_host.name.trim().is_empty() || new_host.name.chars().count() > 40 {
                return Err("主机名称长度必须在 1–40 个字符之间".into());
            }
            Self::validate_host_fields(&new_host, &old_secrets)?;
            new_host.updated_at = now_ts();
            {
                let mut hosts = self.hosts.write().await;
                if let Some(h) = hosts.iter_mut().find(|h| h.id == id) {
                    *h = new_host.clone();
                }
            }
            self.persist_hosts().await;
            self.host_notify.notify_waiters();
            return Ok(new_host);
        }

        let paired = old_host.deploy_state == HostDeployState::Paired;
        if let Some(v) = patch.public_host {
            let parsed = validate_public_host(&v)?;
            if paired && parsed != old_host.public_host {
                return Err("已配对主机的公网地址已锁定；如需更换地址，请先删除该主机后重新配对".into());
            }
            new_host.public_host = parsed;
        }
        if let Some(v) = patch.max_recordings { new_host.max_recordings = v; }
        if let Some(v) = patch.min_free_gb { new_host.min_free_gb = v; }
        if let Some(v) = patch.brutal_mbps { new_host.brutal_mbps = v; }
        if let Some(v) = patch.listen_port { new_host.listen_port = v; }
        if let Some(v) = patch.hop_start { new_host.hop_start = v; }
        if let Some(v) = patch.hop_end { new_host.hop_end = v; }
        if let Some(v) = patch.hop_interval_secs { new_host.hop_interval_secs = v; }
        if let Some(v) = patch.unacked_ttl_days { new_host.unacked_ttl_days = v; }
        let mut new_secrets = old_secrets.clone();
        if patch.regenerate_salamander.unwrap_or(false) {
            new_secrets.salamander_password = random_secret_hex(24);
        }
        let public_changed = new_host.public_host != old_host.public_host;
        if public_changed {
            if paired {
                return Err("已配对主机的公网地址已锁定；如需更换地址，请先删除该主机后重新配对".into());
            }
            let fresh = generate_host_certs(id, &new_host.public_host)?;
            new_secrets.ca_cert_pem = fresh.ca_cert_pem;
            new_secrets.ca_key_pem = fresh.ca_key_pem;
            new_secrets.server_cert_pem = fresh.server_cert_pem;
            new_secrets.server_key_pem = fresh.server_key_pem;
            new_host.ca_cert_pem = new_secrets.ca_cert_pem.clone();
            new_host.ca_fingerprint = ca_fingerprint_from_pem(&new_secrets.ca_cert_pem)?;
            new_host.deploy_state = HostDeployState::Pending;
            new_host.deployed_at = None;
            new_host.last_error = Some("公网地址已变更：请在重新配对前确认新地址".into());
        }
        new_host.config_revision = old_host.config_revision.saturating_add(1);
        new_host.updated_at = now_ts();
        Self::validate_host_fields(&new_host, &new_secrets)?;

        // Unpaired hosts are configured locally and take effect when they are paired.
        if !paired {
            self.store.save_host_secrets(id, &new_secrets)?;
            {
                let mut hosts = self.hosts.write().await;
                if let Some(h) = hosts.iter_mut().find(|h| h.id == id) {
                    *h = new_host.clone();
                }
            }
            self.persist_hosts().await;
            if public_changed {
                self.stop_tunnel(id).await;
                self.update_runtime(id, |rt| {
                    rt.tunnel_port = None;
                    rt.tunnel_state = "reconnecting".into();
                    rt.config_revision_seen = 0;
                })
                .await;
            }
            self.host_notify.notify_waiters();
            return Ok(new_host);
        }

        // Paired hosts must be genuinely reachable at the moment of saving operational settings.
        let (old_client, _, _) = self
            .client_for_host(id)
            .await
            .map_err(|e| format!("主机当前不在线，无法修改运行配置：{e}"))?;
        let before = tokio::time::timeout(Duration::from_secs(6), old_client.health())
            .await
            .map_err(|_| "主机当前不在线（连接检查超时），无法修改运行配置".to_string())?
            .map_err(|e| format!("主机当前不在线，无法修改运行配置：{e}"))?;
        if !before.ok {
            return Err("主机当前不在线，无法修改运行配置".into());
        }
        if before.config_revision != old_host.config_revision {
            return Err(format!(
                "远端配置版本 {} 与本地 {} 不一致，请先恢复配置同步后再修改",
                before.config_revision, old_host.config_revision
            ));
        }

        let apply = AgentConfigApply {
            config_revision: new_host.config_revision,
            hysteria: crate::remote::bundle::agent_hysteria_config(&new_host, &new_secrets),
            min_free_bytes: gb_to_bytes(new_host.min_free_gb),
            reserve_bytes: RESERVED_SEGMENT_BYTES,
            max_recordings: new_host.max_recordings,
            unacked_ttl_days: new_host.unacked_ttl_days,
        };
        let apply_resp = old_client
            .apply_config(&apply)
            .await
            .map_err(|e| format!("下发新配置失败：{e}"))?;
        if !apply_resp.ok || apply_resp.config_revision != Some(new_host.config_revision) {
            let _ = old_client.rollback_config(new_host.config_revision).await;
            return Err(format!(
                "远程主机未接受新配置版本 {}（返回 {:?}：{}）",
                new_host.config_revision,
                apply_resp.config_revision,
                apply_resp.message
            ));
        }

        let deadline = Instant::now() + Duration::from_secs(22);
        let wait = Duration::from_millis(1800).min(deadline.saturating_duration_since(Instant::now()));
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        self.stop_tunnel(id).await;
        self.update_runtime(id, |rt| {
            rt.tunnel_port = None;
            rt.tunnel_state = "restarting".into();
        })
        .await;

        let mut committed = false;
        let mut last_error = "新配置尚未生效".to_string();
        while Instant::now() < deadline {
            let port = match self.ensure_tunnel_with_secrets(&new_host, &new_secrets).await {
                Ok(port) => port,
                Err(e) => {
                    last_error = format!("重建本地隧道失败：{e}");
                    let remain = deadline.saturating_duration_since(Instant::now());
                    if !remain.is_zero() {
                        tokio::time::sleep(remain.min(Duration::from_millis(500))).await;
                    }
                    continue;
                }
            };
            let c2 = match AgentClient::new(port, &new_secrets.agent_token) {
                Ok(c) => c,
                Err(e) => {
                    last_error = format!("创建 Agent 客户端失败：{e}");
                    break;
                }
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, c2.health()).await {
                Ok(Ok(h)) if h.ok && h.config_revision == new_host.config_revision => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        last_error = "远程确认超时".into();
                        break;
                    }
                    match tokio::time::timeout(remaining, c2.commit_config(new_host.config_revision)).await {
                        Ok(Ok(ack)) if ack.ok && ack.revision == new_host.config_revision => {
                            committed = true;
                            break;
                        }
                        Ok(Ok(ack)) => last_error = format!("远程确认版本不一致：{}", ack.revision),
                        Ok(Err(e)) => last_error = format!("远程确认新配置失败：{e}"),
                        Err(_) => last_error = "远程确认新配置超时".into(),
                    }
                }
                Ok(Ok(h)) => {
                    last_error = format!(
                        "远程配置版本尚未生效（远端 {}，期望 {}）",
                        h.config_revision, new_host.config_revision
                    );
                }
                Ok(Err(e)) => last_error = format!("新隧道健康检查失败：{e}"),
                Err(_) => last_error = "新隧道健康检查超时".into(),
            }
            let remain = deadline.saturating_duration_since(Instant::now());
            if !remain.is_zero() {
                tokio::time::sleep(remain.min(Duration::from_millis(500))).await;
            }
        }

        if committed {
            self.store.save_host_secrets(id, &new_secrets)?;
            {
                let mut hosts = self.hosts.write().await;
                if let Some(h) = hosts.iter_mut().find(|h| h.id == id) {
                    *h = new_host.clone();
                }
            }
            self.persist_hosts().await;
            self.update_runtime(id, |rt| {
                rt.config_revision_seen = new_host.config_revision;
                rt.last_error = None;
            })
            .await;
            self.host_notify.notify_waiters();
            return Ok(new_host);
        }

        // New configuration was not confirmed: keep the old active secrets untouched and
        // restore the old tunnel. The Agent watchdog also rolls back after 45 seconds.
        if let Ok(port) = self.ensure_tunnel_with_secrets(&new_host, &new_secrets).await {
            if let Ok(c2) = AgentClient::new(port, &new_secrets.agent_token) {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    c2.rollback_config(new_host.config_revision),
                )
                .await;
            }
        }
        self.stop_tunnel(id).await;
        self.update_runtime(id, |rt| {
            rt.tunnel_port = None;
            rt.tunnel_state = "reconnecting".into();
        })
        .await;
        let _ = self.ensure_tunnel(&old_host).await;
        Err(format!("新配置未能在 22 秒内确认并提交，已回滚：{last_error}"))
    }

    pub async fn delete_host(&self, id: &str, force: bool, confirm_switch: bool) -> Result<String, String> {
        let host = self.host_by_id(id).await.ok_or_else(|| "远程主机不存在".to_string())?;
        if host.enabled {
            return Err("请先停用远程主机，再执行删除".into());
        }
        if host.deletion_requested {
            return Ok("主机已处于删除收尾中".into());
        }
        let pending = self.pending_pull_for_host(id).await;
        let active_sessions: Vec<String> = {
            let sessions = self.sessions.read().await;
            sessions
                .iter()
                .filter(|s| {
                    !matches!(s.status, SessionStatus::Completed | SessionStatus::Failed)
                        && s.attempts
                            .iter()
                            .any(|a| a.host_id == id && !a.final_seq_known)
                })
                .map(|s| s.id.clone())
                .collect()
        };
        if force {
            for sid in &active_sessions {
                self.force_session_cleanup_for_host(sid, id).await;
            }
            self.discard_pending_for_host(id).await;
            self.remove_host_local(id).await?;
            return Ok("已强制删除本地主机配置，并放弃未拉回片段".into());
        }
        if pending.segments > 0 {
            return Err(format!(
                "仍有 {} 个存续 TS（{:.1} MB）尚未拉回，暂不能删除",
                pending.segments,
                pending.bytes as f64 / 1024.0 / 1024.0
            ));
        }
        if !active_sessions.is_empty() {
            if !confirm_switch {
                return Err("CONFIRM_SWITCH:仍有进行中的远程录制任务，确认后将对应直播间切换到本地兜底".into());
            }
            {
                let mut hosts = self.hosts.write().await;
                if let Some(h) = hosts.iter_mut().find(|h| h.id == id) {
                    h.deletion_requested = true;
                    h.deletion_requested_at = Some(now_ts());
                    h.updated_at = now_ts();
                }
            }
            self.persist_hosts().await;
            for sid in &active_sessions {
                if let Some(sess) = self.session_by_id(sid).await {
                    self.begin_local_fallback(sid, sess.room_id, "host_delete").await;
                    let client = self.client_for_host(id).await.ok().map(|x| x.0);
                    let active_task = sess
                        .attempts
                        .iter()
                        .rev()
                        .find(|a| a.host_id == id && !a.final_seq_known)
                        .map(|a| a.task_id.clone());
                    if let (Some(c), Some(tid)) = (client, active_task) {
                        let _ = c.stop_task(&tid, "host_delete").await;
                        self.mutate_session(sid, |s| {
                            if let Some(a) = s.attempts.iter_mut().find(|a| a.task_id == tid) {
                                a.stop_sent = true;
                            }
                        })
                        .await;
                    }
                }
            }
            self.host_notify.notify_waiters();
            self.session_notify.notify_waiters();
            return Ok("已切换为本地兜底；待收尾 TS 全部拉回并合并后会自动移除主机配置".into());
        }
        self.remove_host_local(id).await?;
        Ok("远程主机已从本地配置中删除；远端程序不会自动卸载".into())
    }

    pub(crate) async fn force_session_cleanup_for_host(&self, session_id: &str, host_id: &str) {
        let Some(sess) = self.session_by_id(session_id).await else { return };
        if !sess.ending {
            self.begin_local_fallback(session_id, sess.room_id, "host_delete").await;
        }
        self.mutate_session(session_id, |s| {
            for a in s.attempts.iter_mut() {
                if a.host_id == host_id && !a.final_seq_known {
                    a.final_seq_known = true;
                    a.status = AttemptStatus::HandedOver;
                    a.ended_at = Some(now_ts());
                    a.stop_reason = Some("forced_delete".into());
                }
            }
            let removed: Vec<u32> = s
                .segments
                .iter()
                .filter(|(_, seg)| seg.host_id == host_id && seg.state == SegmentSyncState::Pending)
                .map(|(seq, _)| *seq)
                .collect();
            for seq in &removed {
                s.segments.remove(seq);
                s.stats.discarded_segments += 1;
            }
            if s.current_group.iter().any(|seq| removed.contains(seq)) {
                s.current_group.clear();
                s.current_group_duration = 0.0;
                s.current_group_fingerprint = None;
            }
        })
        .await;
    }

    pub(crate) async fn discard_pending_for_host(&self, host_id: &str) {
        let ids: Vec<String> = self.sessions.read().await.iter().map(|s| s.id.clone()).collect();
        for sid in ids {
            self.mutate_session(&sid, |s| {
                let removed: Vec<u32> = s
                    .segments
                    .iter()
                    .filter(|(_, seg)| seg.host_id == host_id && seg.state == SegmentSyncState::Pending)
                    .map(|(seq, _)| *seq)
                    .collect();
                for seq in &removed {
                    s.segments.remove(seq);
                    s.stats.discarded_segments += 1;
                }
                if s.current_group.iter().any(|seq| removed.contains(seq)) {
                    s.current_group.clear();
                    s.current_group_duration = 0.0;
                    s.current_group_fingerprint = None;
                }
            })
            .await;
        }
    }

    pub(crate) async fn remove_host_local(&self, id: &str) -> Result<(), String> {
        {
            let lock = self.host_lock(id);
            let _g = lock.lock().await;
            self.stop_tunnel(id).await;
            let mut hosts = self.hosts.write().await;
            hosts.retain(|h| h.id != id);
            drop(hosts);
            self.persist_hosts().await;
            let _ = self.store.delete_host_secrets(id);
            let _ = std::fs::remove_file(self.store.client_config_path(id));
            let _ = std::fs::remove_dir_all(self.store.root.join("hosts").join(id));
            self.runtime.write().await.remove(id);
            self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
            self.upgrades.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
            let prefix = format!("{id}:");
            self.expired_audited
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|k| !k.starts_with(&prefix));
            self.host_locks.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        }
        self.host_notify.notify_waiters();
        Ok(())
    }
}
