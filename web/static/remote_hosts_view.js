/* 远程主机卡片：指标图表与录制/收尾展示（原生 ES 模块） */
export function createRemoteHostsView(env) {
  const { state, esc, fmtTime, fmtSize, fmtClock, fmtDur, fmtPercent, platformLabel, isRemoteWarningDismissed } = env;

const REMOTE_STATUS_CLASS = {
  pending_deploy: "pending", connecting: "starting", online: "completed",
  judging: "interrupted", offline: "failed", disabled: "disabled", terminating: "finalizing",
};
const REMOTE_STATUS_TEXT = {
  pending_deploy: "待部署", connecting: "连接中", online: "在线", judging: "判定期",
  offline: "离线", disabled: "已停用", terminating: "收尾中",
};

function fmtBps(v) {
  const n = Number(v) || 0;
  if (n < 1024) return Math.round(n) + " B/s";
  if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KB/s";
  return (n / 1024 / 1024).toFixed(2) + " MB/s";
}

function sparklineSeries(history, series, opts) {
  const rows = (Array.isArray(history) ? history : []).slice(-60);
  if (rows.length < 2) return '<span class="muted remote-chart-empty">采样中…</span>';
  const valueOf = (s, row) => {
    const v = typeof s.value === "function" ? Number(s.value(row)) : Number(row && row[s.key]);
    return isFinite(v) && v > 0 ? v : 0;
  };
  let max = (opts && Number(opts.max)) || 0;
  if (!max) {
    let m = 1;
    series.forEach(s => rows.forEach(row => { m = Math.max(m, valueOf(s, row)); }));
    max = m;
  }
  const lines = series.map(s => {
    const pts = rows.map((row, i) => {
      const x = (i / (rows.length - 1)) * 140;
      const y = 30 - (Math.min(valueOf(s, row), max) / max) * 27;
      return x.toFixed(1) + "," + y.toFixed(1);
    }).join(" ");
    return '<polyline fill="none" stroke="' + esc(s.color) + '" stroke-width="1.8" stroke-linejoin="round" stroke-linecap="round" points="' + pts + '"/>';
  }).join("");
  return '<svg class="remote-spark" viewBox="0 0 140 32" preserveAspectRatio="none" aria-hidden="true">' + lines + "</svg>";
}

function sparkline(history, key, color) {
  return sparklineSeries(history, [{ key: key, color: color }]);
}

function percentSeries(usedKey, totalKey) {
  return row => {
    const total = Number(row && row[totalKey]) || 0;
    const used = Number(row && row[usedKey]) || 0;
    return total > 0 ? Math.max(0, Math.min(100, used / total * 100)) : 0;
  };
}

function remoteHostCardHtml(h) {
  const id = String(h.id || "");
  const st = String(h.status || "offline");
  const m = h.metrics || {};
  const maxRec = Math.max(1, Number(h.max_recordings) || 1);
  const active = Number(h.active_recordings) || 0;
  const activeDetails = Array.isArray(h.active_recording_details) ? h.active_recording_details : [];
  const memPct = m.mem_total_bytes > 0 ? (Number(m.mem_used_bytes) / Number(m.mem_total_bytes) * 100) : 0;
  const diskPct = m.disk_total_bytes > 0 ? (Number(m.disk_used_bytes) / Number(m.disk_total_bytes) * 100) : 0;
  const pendingDeploy = st === "pending_deploy" || !h.paired;
  const busy = state.remoteBusy.has(id) || !!h.deleting;
  const upStateEarly = String(h.upgrade_state || "idle");
  const upActiveEarly = ["building", "uploading", "applying", "verifying"].includes(upStateEarly);
  const componentStatus = Array.isArray(h.components) ? h.components : [];
  const outdatedComponents = componentStatus.filter(c => c && c.outdated === true);
  const dis = busy ? " disabled" : "";
  const actions = '<div class="remote-actions">' +
    '<button class="btn sm" type="button" data-ract="agent-panel" data-id="' + esc(id) + '" title="打开该主机 Agent 自带的扩展面板（由 Agent 版本决定内容，App 只提供通用宿主）">Agent 面板</button>' +
    '<button class="btn sm ghost" type="button" data-ract="self-check" data-id="' + esc(id) + '"' + dis + ' title="统一自检：连接链路、Agent组件、磁盘及拉回队列；可深入检测待拉回分段">健康与自检</button>' +
    '<button class="btn sm ghost" type="button" data-ract="quarantine" data-id="' + esc(id) + '">待确认文件' + (Number(h.quarantine_pending_count) > 0 ? '（' + esc(String(h.quarantine_pending_count)) + '）' : '') + '</button>' +
    '<button class="btn sm ghost" type="button" data-ract="edit" data-id="' + esc(id) + '"' + dis + '>编辑</button>' +
    '<button class="btn sm ghost" type="button" data-ract="upgrade" data-id="' + esc(id) + '"' + (busy || upActiveEarly ? " disabled" : "") + ' title="检查并更新 Agent、Hysteria 2、FFmpeg / ffprobe 组件（Agent 热升级不中断当前录制）">' + (upActiveEarly ? "更新中 " + esc(String(h.upgrade_progress || 0)) + "%" : (outdatedComponents.length ? "更新组件（" + esc(String(outdatedComponents.length)) + "）" : "更新组件")) + "</button>" +
    (h.enabled
      ? '<button class="btn sm ghost" type="button" data-ract="disable" data-id="' + esc(id) + '"' + dis + ' title="停用后不再分配新任务，已有任务继续录制与拉取">停用</button>'
      : '<button class="btn sm ghost" type="button" data-ract="enable" data-id="' + esc(id) + '"' + dis + '>启用</button>') +
    '<button class="btn sm ghost danger" type="button" data-ract="delete" data-id="' + esc(id) + '"' + (h.enabled || busy || h.deleting ? " disabled" : "") +
      ' title="' + esc(h.delete_block_reason || (Number(h.active_recordings) > 0 ? "删除前会确认将进行中任务切换本地兜底" : "移除本地主机配置")) + '">删除</button>' +
    (!h.enabled && !h.deleting && Number(h.pending_pull_segments) > 0
      ? '<button class="btn sm ghost danger" type="button" data-ract="force-delete" data-id="' + esc(id) + '" title="远程永久离线时放弃未拉回片段并删除本地配置">强制删除</button>' : "") +
    "</div>";
  const stateExtra = st === "judging"
    ? '<div class="room-err">心跳判定期：连续失败 ' + esc(String(h.consecutive_failures)) + " 次，约 " + esc(String(h.judging_remaining_secs || 0)) + " 秒后判定离线；期间新任务等待。</div>"
    : (h.fallback_remaining_secs != null ? '<div class="room-notice">失联兜底倒计时：' + esc(String(h.fallback_remaining_secs)) + " 秒</div>" : "");
  const err = h.last_error ? '<div class="room-err">' + esc(String(h.last_error)) + "</div>" : "";
  const qCount = Number(h.quarantine_pending_count || 0);
  const qDeadline = Number(h.quarantine_earliest_deadline || 0);
  const qDays = qDeadline > 0 ? Math.max(0, Math.ceil((qDeadline - Math.floor(Date.now() / 1000)) / 86400)) : 0;
  const quarantineWarn = qCount > 0
    ? '<div class="alert warn remote-old-warning"><span><b>隔离文件待确认：' + esc(String(qCount)) + ' 段 · ' + esc(fmtSize(Number(h.quarantine_pending_bytes || 0))) + (qDeadline > 0 ? ' · 最早约 ' + esc(String(qDays)) + ' 天后到期' : '') + '。</b>请打开“待确认文件”决定拉回留存或销毁；不处理将按7天规则自动销毁。</span><button type="button" class="btn sm" data-ract="quarantine" data-id="' + esc(id) + '">查看</button></div>'
    : "";
  const oldWarnKey = "old-files:" + id + ":" + String(h.old_files_tasks || 0);
  const oldWarn = Number(h.old_files_tasks) > 0
    ? (isRemoteWarningDismissed(oldWarnKey)
      ? ""
      : '<div class="alert warn remote-old-warning dismissible"><span>警告：有 ' + esc(String(h.old_files_tasks)) + " 个任务超过 24 小时仍未拉回（" + esc(String(h.old_files_segments)) + " 个分段，" + esc(fmtSize(h.old_files_bytes)) + '），请点击“检测旧文件”处理；到期将自动销毁。</span><button type="button" class="alert-x" data-dismiss-remote-warning="old-files" data-warning-key="' + esc(oldWarnKey) + '" aria-label="关闭这条警告" title="关闭警告">&times;</button></div>')
    : "";
  const pendingText = Number(h.pending_pull_segments) > 0
    ? '<span style="color:var(--warn)">待拉回 ' + esc(String(h.pending_pull_segments)) + " 段 · " + esc(fmtSize(h.pending_pull_bytes)) + "</span>"
    : '<span class="muted">待拉回 0 段</span>';
  const activeRows = activeDetails.map(r => Object.assign({ phase: "recording" }, r, {
    phase: r.phase === "finalizing" ? "finalizing" : "recording",
  }));
  const activeTitle = "正在进行的任务";
  const activeHtml = activeRows.length
    ? '<div class="remote-active-list"><div class="remote-active-title">' + activeTitle + "</div>" +
        activeRows.map(r => {
          const finalizing = r.phase === "finalizing";
          return '<div class="remote-active-item' + (finalizing ? " finalizing" : "") + '">' +
            '<span class="remote-active-dot' + (finalizing ? " finalizing" : "") + '"></span>' +
            '<span class="remote-active-name" title="' + esc(String(r.display_name || r.anchor_name || "")) + '">' + esc(String(r.display_name || r.anchor_name || "未知主播")) + "</span>" +
            '<span class="remote-active-id" title="主播 ID / 房间号">' + esc(platformLabel(r.platform)) + " · ID " + esc(String(r.room_key || r.room_id || "—")) + "</span>" +
            '<span class="remote-active-state' + (finalizing ? " finalizing" : "") + '" title="' + (finalizing ? "远程录制已停止，正在拉回剩余切片并完成合并" : "远程主机正在录制") + '">' + (finalizing ? "收尾中" : "录制中") + "</span>" +
            '<span class="fill"></span>' +
            '<span class="remote-active-time" data-host-elapsed="' + esc(String(Number(r.started_at) || 0)) + '" title="本次远程录制已持续时间">' + esc(fmtClock(Number(r.elapsed_secs) || 0)) + "</span>" +
          "</div>";
        }).join("") + "</div>"
    : '<div class="remote-active-empty muted">当前没有正在进行的任务</div>';
  const hist = Array.isArray(h.metrics_history) ? h.metrics_history : [];
  const memSeries = [{ value: percentSeries("mem_used_bytes", "mem_total_bytes"), color: "var(--warn)" }];
  const diskSeries = [{ value: percentSeries("disk_used_bytes", "disk_total_bytes"), color: "var(--brand)" }];
  const txSeries = [{ key: "net_tx_bps", color: "var(--ok)" }];
  const rxSeries = [{ key: "net_rx_bps", color: "var(--brand)" }];
  const latestAgent = String(h.latest_agent_version || "");
  const currentAgent = String(h.agent_version || "").trim();
  const outdated = h.agent_outdated === true;
  const canHotUpgrade = h.agent_can_hot_upgrade === true;
  const upState = upStateEarly;
  const upActive = upActiveEarly;
  const versionBadge = componentStatus.length
    ? (outdatedComponents.length
      ? '<span class="remote-version-badge warn">' + esc(String(outdatedComponents.length)) + " 项组件可更新：" + esc(outdatedComponents.map(c => c.label + " " + c.current + " → " + c.latest).join("；")) + "</span>"
      : '<span class="remote-version-badge ok">组件已是最新</span>')
    : (outdated
      ? '<span class="remote-version-badge warn">Agent ' + esc(currentAgent || "—") + " → " + esc(latestAgent) + (canHotUpgrade ? " 可在线升级" : " 需手动安装新版") + "</span>"
      : (currentAgent ? '<span class="remote-version-badge ok">Agent ' + esc(currentAgent) + " 已是最新</span>" : '<span class="remote-version-badge">Agent 版本未知</span>'));
  const versionDismissKey = "version:" + id + ":" + upState + ":" + componentStatus.map(c => [c.id, c.current, c.latest, c.outdated].join(":")).join("|");
  const warningKey = "upgrade:" + id + ":" + upState + ":" + String(h.upgrade_message || "") + ":" + String(h.upgrade_updated_at || "");
  const upgradeBanner = upActive
    ? '<div class="alert info remote-upgrade-banner"><b>组件更新中 ' + esc(String(h.upgrade_progress || 0)) + '%：</b>' + esc(String(h.upgrade_message || "")) + "</div>"
    : (upState === "failed" || upState === "success"
      ? (isRemoteWarningDismissed(warningKey)
        ? ""
        : '<div class="alert ' + (upState === "failed" ? "bad" : "ok") + ' remote-upgrade-banner dismissible"><span><b>' + (upState === "failed" ? "组件更新失败：" : "组件更新完成：") + '</b>' + esc(String(h.upgrade_message || (upState === "failed" ? "未知错误" : "已是最新版本"))) + '</span><button type="button" class="alert-x" data-dismiss-remote-warning="upgrade" data-warning-key="' + esc(warningKey) + '" aria-label="关闭这条提示" title="关闭提示">&times;</button></div>')
      : "");
  return '<article class="card remote-host-card' + (st === "offline" ? " offline" : "") + '" data-host-id="' + esc(id) + '" data-version-warning="' + esc(versionBadge || "") + '" data-version-key="' + esc(versionDismissKey) + '" data-upgrade-state="' + esc(upState) + '" data-upgrade-key="' + esc(upState === "failed" || upState === "success" ? warningKey : "") + '" data-upgrade-message="' + esc(String(h.upgrade_message || "")) + '">' +
    '<div class="remote-host-top">' +
      '<div><div class="remote-host-name">' + esc(h.name || "未命名主机") + '</div>' +
      '<div class="mono muted">' + esc(h.public_host || "—") + ":" + esc(String(h.listen_port || "")) + " · UDP " + esc(String(h.hop_start || "")) + "–" + esc(String(h.hop_end || "")) + "</div></div>" +
      '<div class="remote-state-wrap"><span class="badge ' + esc(REMOTE_STATUS_CLASS[st] || "unknown") + '">' + esc(h.state_label || REMOTE_STATUS_TEXT[st] || st) + "</span>" +
      (h.deleting ? '<span class="badge finalizing">删除收尾</span>' : "") + "</div>" +
    "</div>" +
    '<div class="remote-quick">' +
      '<div><span class="muted">录制名额</span><b>' + esc(String(active)) + " / " + esc(String(h.max_recordings)) + "</b></div>" +
      '<div><span class="muted">Brutal</span><b>' + esc(String(h.brutal_mbps)) + " Mbps</b></div>" +
      '<div><span class="muted">最低空间</span><b>' + esc(String(h.min_free_gb)) + " GB</b></div>" +
      '<div><span class="muted">最近心跳</span><b>' + esc(fmtTime(h.last_success_at)) + "</b></div>" +
    "</div>" +
    activeHtml +
    '<div class="remote-metric-grid">' +
      '<div class="remote-metric"><div class="remote-metric-head"><span>CPU</span><b>' + esc(fmtPercent(m.cpu_percent)) + '</b></div><div class="remote-bar"><i style="width:' + Math.min(100, Number(m.cpu_percent) || 0).toFixed(1) + '%"></i></div><div class="remote-chart-slot">' + sparkline(hist, "cpu_percent", "var(--brand)") + '</div><div class="muted remote-metric-foot">负载 ' + esc(Number(m.load1 || 0).toFixed(2)) + " / " + esc(Number(m.load5 || 0).toFixed(2)) + " / " + esc(Number(m.load15 || 0).toFixed(2)) + " · 5 分钟</div></div>" +
      '<div class="remote-metric"><div class="remote-metric-head"><span>内存</span><b>' + esc(fmtSize(m.mem_used_bytes)) + " / " + esc(fmtSize(m.mem_total_bytes)) + '</b></div><div class="remote-bar"><i class="warn" style="width:' + Math.min(100, memPct).toFixed(1) + '%"></i></div><div class="remote-chart-slot">' + sparklineSeries(hist, memSeries, { max: 100 }) + '</div><div class="muted remote-metric-foot">已用 ' + esc(fmtPercent(memPct)) + " · 5 分钟</div></div>" +
      '<div class="remote-metric"><div class="remote-metric-head"><span>磁盘（/opt/liverecsync）</span><b>' + esc(fmtSize(m.disk_free_bytes)) + ' 可用</b></div><div class="remote-bar"><i style="width:' + Math.min(100, diskPct).toFixed(1) + '%"></i></div><div class="remote-chart-slot">' + sparklineSeries(hist, diskSeries, { max: 100 }) + '</div><div class="muted remote-metric-foot">共 ' + esc(fmtSize(m.disk_total_bytes)) + " · 已用 " + esc(fmtPercent(diskPct)) + " · 5 分钟</div></div>" +
      '<div class="remote-metric remote-net-metric"><div class="remote-metric-head"><span>网络</span><b>5 分钟趋势</b></div>' +
        '<div class="remote-net-row"><span class="remote-net-label up">↑ 上行</span><b>' + esc(fmtBps(m.net_tx_bps)) + '</b><span class="remote-net-label down">↓ 下行</span><b>' + esc(fmtBps(m.net_rx_bps)) + "</b></div>" +
        '<div class="remote-chart-slot remote-net-chart">' + sparklineSeries(hist, txSeries.concat(rxSeries)) + "</div>" +
        '<div class="muted remote-metric-foot">累计 ↑ ' + esc(fmtSize(m.net_tx_total_bytes)) + " · ↓ " + esc(fmtSize(m.net_rx_total_bytes)) + " · 运行 " + esc(fmtDur(m.uptime_secs)) + "</div></div>" +
    "</div>" +
    '<div class="remote-meta-line">' + pendingText +
      '<span>Agent ' + esc(h.agent_version || "—") + "</span><span>Hysteria " + esc(h.hysteria_version || "—") + "</span><span>FFmpeg " + esc(h.ffmpeg_version || "—") + "</span>" +
      '<span class="' + (h.config_revision_ok ? "muted" : "remote-warn-text") + '">配置 r' + esc(String(h.config_revision || 1)) + (h.config_revision_ok ? " 已同步" : " 待同步") + "</span>" +
    "</div>" + quarantineWarn + oldWarn + stateExtra + err + actions +
    (pendingDeploy ? '<div class="remote-deploy-hint"><b>一键部署：</b>远程主机执行 <code>curl -fsSL https://github.com/reichou1989/LiveRecSync/releases/latest/download/install-agent.sh | sudo bash</code>，再执行 <code>sudo /opt/liverecsync/bin/liverecsync-agent enroll</code>，把终端显示的端口、配对码和证书指纹填入 App 的“现场配对”。云安全组放行 UDP ' + esc(String(h.hop_start)) + "–" + esc(String(h.hop_end)) + " 与监听端口 " + esc(String(h.listen_port)) + "。</div>" : "") +
  "</article>";
}

  return { remoteHostCardHtml, fmtBps };
}
