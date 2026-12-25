/* 远程主机“健康与自检”：快速只读自检 + 用户主动触发的深入分段探测。 */
export function createSelfCheckUi(env) {
  const { $, esc, api, toast, fmtTime, fmtSize, openLrModal, hostById } = env;

  function statusMeta(status) {
    if (status === "ok") return { icon: "✓", label: "正常", cls: "ok" };
    if (status === "warn") return { icon: "!", label: "提醒", cls: "warn" };
    return { icon: "✕", label: "异常", cls: "error" };
  }

  function quickReportHtml(r) {
    const meta = statusMeta(r.status);
    const title = r.status === "ok" ? "快速自检通过" : r.status === "warn" ? "有提醒或无法验证项，无已确认严重异常" : "发现需要处理的异常";
    const groups = Array.isArray(r.groups) ? r.groups : [];
    const counts = { ok: 0, warn: 0, error: 0 };
    groups.forEach(g => (g.items || []).forEach(it => { const k = it.status === "ok" ? "ok" : it.status === "warn" ? "warn" : "error"; counts[k] += 1; }));
    let html = '<div class="selfcheck-summary selfcheck-' + meta.cls + '">' +
      '<div class="selfcheck-summary-head"><span class="selfcheck-icon" aria-hidden="true">' + meta.icon + '</span><div><b>' + esc(title) + '</b><div>' + esc(r.summary || "") + '</div></div></div>' +
      '<div class="selfcheck-meta">' +
        '<span class="selfcheck-chip ok">正常 ' + counts.ok + '</span>' +
        '<span class="selfcheck-chip warn">提醒/无法验证 ' + counts.warn + '</span>' +
        '<span class="selfcheck-chip error">异常 ' + counts.error + '</span>' +
        '<span>Agent ' + esc(r.agent_version || "版本未知") + '</span>' +
        '<span>耗时 ' + esc(String(r.duration_ms || 0)) + ' ms</span>' +
        (r.generated_at ? '<span>' + esc(fmtTime(r.generated_at)) + '</span>' : "") +
        (r.degraded ? '<span class="selfcheck-chip warn">旧 Agent 基础降级</span>' : "") +
      '</div></div>';
    if (r.legacy_agent) {
      html += '<div class="alert warn">当前 Agent 较旧，只完成基础健康检查；服务、UDP 端口、跳端口规则、目录权限和日志预算等细项显示为“无法验证”，不会当作已通过，也不会全部判为失败。</div>';
    }
    const groupHtml = g => {
      const gm = statusMeta(g.status);
      const items = Array.isArray(g.items) ? g.items : [];
      return '<section class="selfcheck-group selfcheck-' + gm.cls + '" data-group="' + esc(g.id || "") + '">' +
        '<div class="selfcheck-group-head"><span class="selfcheck-icon" aria-hidden="true">' + gm.icon + '</span><b>' + esc(g.title || g.id || "检查分组") + '</b><span class="selfcheck-badge ' + gm.cls + '">' + gm.label + '</span></div>' +
        '<div class="selfcheck-items">' + items.map(it => {
          const im = statusMeta(it.status);
          return '<div class="selfcheck-item selfcheck-' + im.cls + '">' +
            '<span class="selfcheck-icon" aria-hidden="true">' + im.icon + '</span>' +
            '<div class="selfcheck-item-main"><div class="selfcheck-item-title"><b>' + esc(it.label || it.id || "检查项") + '</b><span class="selfcheck-badge ' + im.cls + '">' + im.label + '</span></div>' +
            '<div class="selfcheck-detail">' + esc(it.detail || "") + '</div>' +
            (it.hint ? '<div class="selfcheck-hint">' + esc(it.hint) + '</div>' : "") + '</div></div>';
        }).join("") + '</div></section>';
    };
    // 三组检查高度差异很大（环境项最多）。把连接链路和录制拉回放左列、环境放右列，
    // 各自独立纵向堆叠，避免 CSS 网格下一行被最高卡片撑开而在左下方留下大块错位空白。
    const env = groups.find(g => g.id === "environment");
    const leftGroups = groups.filter(g => g !== env);
    html += '<div class="selfcheck-columns' + (env ? "" : " single") + '">' +
      '<div class="selfcheck-col selfcheck-col-left">' + leftGroups.map(groupHtml).join("") + '</div>' +
      (env ? '<div class="selfcheck-col selfcheck-col-right">' + groupHtml(env) + '</div>' : "") +
      '</div>';
    html += '<div class="selfcheck-note">本次是只读快速自检，总超时约 10 秒；不会拉取分段、不执行 Range 探测、不占用录制任务锁，也不会重启服务。需要检查待拉回分段可点击下方“深入检测待拉回分段”。</div>';
    return html;
  }

  function deepReportHtml(r) {
    const checks = Array.isArray(r.checks) ? r.checks : [];
    const failures = checks.filter(c => !c.ok).length;
    return '<div class="alert ' + (r.healthy ? "ok" : "bad") + '"><b>' + (r.healthy ? "深入检测通过" : "深入检测发现 " + failures + " 项异常") + '：</b>' + esc(r.summary || "") + '</div>' +
      '<div class="diag-list">' + checks.map(c =>
        '<div class="diag-item ' + (c.ok ? "ok" : "bad") + '">' +
          '<div class="diag-head"><span class="diag-mark">' + (c.ok ? "✓" : "✕") + '</span><b>' + esc(c.name || "") + '</b></div>' +
          '<div class="diag-detail">' + esc(c.detail || "") + '</div></div>').join("") + '</div>' +
      (r.generated_at ? '<div class="muted mt8" style="font-size:12px">深入检测时间：' + esc(fmtTime(r.generated_at)) + '</div>' : "");
  }

  function show(id) {
    const host = hostById(id);
    const hostName = (host && host.name) || id;
    openLrModal("健康与自检 · " + hostName,
      '<div id="selfCheckBody" class="selfcheck-body">' +
        '<div id="selfCheckQuick" class="selfcheck-quick"><div class="selfcheck-loading"><span class="spinner" aria-hidden="true"></span>正在执行快速自检：核对连接链路、Agent 环境与录制拉回概况…</div></div>' +
        '<div id="selfCheckDeepWrap" class="selfcheck-deep-wrap"><div class="selfcheck-deep-head"><div><b>深入检测待拉回分段（按需）</b><div class="muted">会逐个对最多 12 个待拉回分段做只读 Range 探测并核对 Agent 任务；独立 60 秒预算，不会每次自动执行。</div></div><button class="btn sm ghost" type="button" id="btnSelfCheckDeep">深入检测待拉回分段</button></div><div id="selfCheckDeep" class="selfcheck-deep"></div></div>' +
      '</div>',
      '<span class="lr-win-tip">自检全程只读；同主机单次、完成后 5 秒冷却、全局最多同时检查 2 台主机</span>' +
      '<button class="btn sm ghost" type="button" data-lr-modal-close="1">关闭</button>' +
      '<button class="btn sm" type="button" id="btnSelfCheckQuick">重新快速自检</button>', true);
    const quickBox = $("#selfCheckQuick");
    const deepBox = $("#selfCheckDeep");
    const quickBtn = $("#btnSelfCheckQuick");
    const deepBtn = $("#btnSelfCheckDeep");
    let busyQuick = false;
    let busyDeep = false;
    let quickUntil = 0;
    let deepUntil = 0;
    let timer = null;
    const cooldownMs = 5000;

    const tick = () => {
      if (!$("#selfCheckBody")) { if (timer) { clearInterval(timer); timer = null; } return; }
      const now = Date.now();
      if (quickBtn) {
        const left = Math.max(0, Math.ceil((quickUntil - now) / 1000));
        quickBtn.disabled = busyQuick || left > 0;
        quickBtn.textContent = busyQuick ? "快速自检中…" : (left > 0 ? "快速自检冷却 " + left + " 秒" : "重新快速自检");
      }
      if (deepBtn) {
        const left = Math.max(0, Math.ceil((deepUntil - now) / 1000));
        deepBtn.disabled = busyDeep || left > 0;
        deepBtn.textContent = busyDeep ? "深入检测中…" : (left > 0 ? "深入检测冷却 " + left + " 秒" : "深入检测待拉回分段");
      }
    };
    timer = setInterval(tick, 250);
    tick();

    const loadQuick = async () => {
      if (busyQuick) return;
      busyQuick = true; tick();
      if (quickBox) quickBox.innerHTML = '<div class="selfcheck-loading"><span class="spinner" aria-hidden="true"></span>正在执行快速自检：核对连接链路、Agent 环境与录制拉回概况…</div>';
      try {
        const r = await api("GET", "api/remote-hosts/" + encodeURIComponent(id) + "/self-check", undefined, { timeoutMs: 14000 });
        if (!quickBox || !quickBox.isConnected) return;
        quickBox.innerHTML = quickReportHtml(r);
        quickUntil = Date.now() + Number(r.cooldown_ms || cooldownMs);
      } catch (e) {
        if (!quickBox || !quickBox.isConnected) return;
        const msg = (e && e.message) ? e.message : "快速自检失败";
        quickBox.innerHTML = '<div class="alert bad"><b>快速自检未完成：</b>' + esc(msg) + '</div><div class="selfcheck-note">这是只读检查，未修改主机或服务。若提示正在检查/冷却，请稍候再试；若连接失败，请先确认主机在线。</div>';
        // Busy/cooldown responses already carry their own remaining-time hint;
        // keep the short client cooldown so repeated clicks do not hammer.
        quickUntil = Date.now() + cooldownMs;
        if (host && host.status !== "offline") toast("快速自检未完成：" + msg, true);
      } finally {
        busyQuick = false; tick();
      }
    };

    const loadDeep = async () => {
      if (busyDeep) return;
      busyDeep = true; tick();
      if (deepBox) deepBox.innerHTML = '<div class="selfcheck-loading"><span class="spinner" aria-hidden="true"></span>正在按需深入检测待拉回分段（只读 Range 探测，最多 60 秒）…</div>';
      try {
        const r = await api("GET", "api/remote-hosts/" + encodeURIComponent(id) + "/pull-check", undefined, { timeoutMs: 70000 });
        if (!deepBox || !deepBox.isConnected) return;
        deepBox.innerHTML = deepReportHtml(r);
        deepUntil = Date.now() + cooldownMs;
      } catch (e) {
        if (!deepBox || !deepBox.isConnected) return;
        const msg = (e && e.message) ? e.message : "深入检测失败";
        deepBox.innerHTML = '<div class="alert bad"><b>深入检测未完成：</b>' + esc(msg) + '</div>';
        deepUntil = Date.now() + cooldownMs;
        toast("深入检测未完成：" + msg, true);
      } finally {
        busyDeep = false; tick();
      }
    };

    if (quickBtn) quickBtn.addEventListener("click", loadQuick);
    if (deepBtn) deepBtn.addEventListener("click", loadDeep);
    loadQuick();
  }

  return { show };
}
