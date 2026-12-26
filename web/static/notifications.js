/* 独立通知显示模块：顶部高优先级横幅、铃铛与右侧抽屉、右上角轻提示/操作反馈。
 * 业务组件只调用发布接口或 pushLow/showActionError；本模块统一渲染与跳转。 */
export function createNotificationsUi(env) {
  const { $, esc, api, fmtTime, navigate } = env;
  const topbar = document.querySelector(".topbar");
  if (!topbar) throw new Error("topbar missing");
  let data = { active: [], history: [], summary: { high: 0, medium: 0, active: 0, unread: 0 }, low_seq: 0 };
  let lowCursor = 0;
  let lowEpoch = "";
  let firstPoll = true;
  let polling = false;
  let pollAgain = false;
  let drawerOpen = false;
  let activeTab = "active";
  let started = false;
  let timer = null;
  const collapsedHigh = new Map();
  const localToastTimes = new Map();
  const mediumSeen = new Map();
  let lastBannerSig = "";
  let lastDrawerSig = "";

  const bell = document.createElement("button");
  bell.id = "btnNotifications";
  bell.type = "button";
  bell.className = "notif-bell";
  bell.setAttribute("aria-label", "通知中心");
  bell.setAttribute("aria-controls", "notifDrawer");
  bell.setAttribute("aria-expanded", "false");
  bell.innerHTML = '<svg viewBox="0 0 24 24" width="17" height="17" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M18 8a6 6 0 0 0-12 0c0 7-3 7-3 9h18c0-2-3-2-3-9"/><path d="M13.73 21a2 2 0 0 1-3.46 0"/></svg><span class="notif-bell-label">通知</span><span class="notif-badge" id="notifBadge" hidden>0</span>';
  const anchor = $("#enginePill") || topbar.querySelector(".lab-top-return") || null;
  topbar.insertBefore(bell, anchor);

  const bannerHost = document.createElement("div");
  bannerHost.id = "notificationBannerHost";
  bannerHost.className = "notif-banner-host";
  bannerHost.hidden = true;
  topbar.insertAdjacentElement("afterend", bannerHost);

  const stack = document.createElement("div");
  stack.id = "notifToastStack";
  stack.className = "notif-toast-stack";
  stack.setAttribute("aria-live", "polite");
  document.body.appendChild(stack);

  const root = document.createElement("div");
  root.id = "notifDrawerRoot";
  root.className = "notif-drawer-root";
  root.hidden = true;
  root.innerHTML = '<div class="notif-drawer-mask" data-notif-close="1"></div>' +
    '<aside class="notif-drawer" id="notifDrawer" role="dialog" aria-modal="true" aria-labelledby="notifDrawerTitle" tabindex="-1">' +
      '<div class="notif-drawer-head"><div><h2 id="notifDrawerTitle">通知中心</h2><div class="notif-drawer-sub" id="notifHeadSummary"></div></div><button type="button" class="notif-drawer-close" data-notif-close="1" aria-label="关闭通知中心">&times;</button></div>' +
      '<div class="notif-tabs" role="tablist" aria-label="通知分类"><button type="button" role="tab" class="notif-tab" id="notifTabActive" data-notif-tab="active">待处理 <span id="notifTabActiveCount">0</span></button><button type="button" role="tab" class="notif-tab" id="notifTabHistory" data-notif-tab="history">历史 <span id="notifTabHistoryCount">0</span></button></div>' +
      '<div class="notif-drawer-body" id="notifDrawerBody"></div>' +
      '<div class="notif-drawer-foot"><span>高、中通知保存在应用数据中；已处理历史保留 30 天、最多 500 条。点击通知可前往处理。</span></div>' +
    '</aside>';
  document.body.appendChild(root);
  const drawer = root.querySelector(".notif-drawer");
  const drawerBody = root.querySelector("#notifDrawerBody");

  function updateBannerHeight() {
    const h = bannerHost.hidden ? 0 : Math.ceil(bannerHost.getBoundingClientRect().height);
    document.documentElement.style.setProperty("--notif-banner-height", h + "px");
  }

  function priorityLabel(p) {
    return p === "high" ? "高优先级" : p === "medium" ? "中优先级" : "低优先级";
  }

  function resolutionLabel(r) {
    switch (r) {
      case "acknowledged": return "用户已确认";
      case "auto_resolved": return "条件已恢复";
      case "test_resolved": return "测试页模拟恢复";
      default: return "已解决";
    }
  }

  function renderBell() {
    const s = data.summary || {};
    const n = Number(s.active) || 0;
    const badge = bell.querySelector("#notifBadge");
    badge.hidden = n <= 0;
    badge.textContent = n > 99 ? "99+" : String(n || 0);
    bell.classList.toggle("has-high", Number(s.high) > 0);
    bell.classList.toggle("has-medium", Number(s.high) === 0 && n > 0);
    bell.classList.toggle("has-unread", Number(s.unread) > 0);
    bell.setAttribute("aria-label", n > 0 ? "通知中心，" + n + " 条待关注" + (Number(s.unread) > 0 ? "，" + s.unread + " 条未读" : "") : "通知中心，没有待关注通知");
  }

  function actionButton(rec, cls) {
    if (!rec.action || !rec.action.label) return "";
    return '<button type="button" class="' + cls + '" data-notif-action="' + esc(rec.id) + '">' + esc(rec.action.label) + "</button>";
  }

  function renderBanner() {
    const highs = (data.active || []).filter(r => r.priority === "high");
    const visible = highs.find(r => collapsedHigh.get(r.id) !== r.updated_at);
    // 轮询可能每两秒返回完全相同的通知；内容未变化时绝不重写 DOM，
    // 否则会反复触发入场动画，在多条高优先级并存时表现为顶部横幅不停闪烁。
    const sig = highs.map(r => r.id + ":" + r.updated_at + ":" + (r.read_at || 0)).join("|") + "::" +
      (visible ? visible.id + ":" + visible.updated_at + ":" + (visible.read_at || 0) : "none");
    if (sig === lastBannerSig) return;
    lastBannerSig = sig;
    if (!visible) {
      bannerHost.hidden = true;
      bannerHost.innerHTML = "";
      updateBannerHeight();
      return;
    }
    const id = esc(visible.id);
    let html = '<div class="notif-banner" role="alert" data-notif-banner="' + id + '">' +
      '<span class="notif-banner-icon" aria-hidden="true">!</span>' +
      '<div class="notif-banner-text"><div class="notif-banner-title"><b>' + esc(visible.title) + '</b><span class="notif-priority-tag high">高优先级</span>' + (visible.test ? '<span class="notif-test-tag">测试</span>' : "") + (Number(visible.occurrence_count) > 1 ? '<span class="notif-repeat-tag">共 ' + esc(String(visible.occurrence_count)) + ' 次</span>' : "") + '</div>' +
      '<div class="notif-banner-msg">' + esc(visible.message) + '</div>' +
      '<div class="notif-banner-meta">' + esc(visible.component || visible.source) + ' · ' + esc(fmtTime(visible.updated_at)) + (visible.read_at ? ' · 已查看' : ' · 新出现') + '</div></div>' +
      '<div class="notif-banner-actions">' + actionButton(visible, "notif-banner-btn") +
        (highs.length > 1 ? '<button type="button" class="notif-banner-more" data-notif-open="1">另有 ' + esc(String(highs.length - 1)) + ' 项高优先级</button>' : '<button type="button" class="notif-banner-more" data-notif-open="1">通知中心</button>') +
        '<button type="button" class="notif-banner-collapse" data-notif-collapse="' + id + '" title="暂时收起横幅；问题未解决前仍保留在通知中心">收起</button>' +
      '</div></div>';
    bannerHost.innerHTML = html;
    bannerHost.hidden = false;
    updateBannerHeight();
  }

  function activeItemHtml(r) {
    const unread = !r.read_at;
    const interactive = !!r.action;
    const mainAttrs = interactive ? ' role="button" tabindex="0" data-notif-action="' + esc(r.id) + '"' : "";
    return '<article class="notif-item priority-' + esc(r.priority) + (unread ? " is-unread" : "") + (r.test ? " is-test" : "") + '" data-notif-id="' + esc(r.id) + '">' +
      '<div class="notif-item-mark" aria-hidden="true">' + (r.priority === "high" ? "!" : "i") + '</div>' +
      '<div class="notif-item-content">' +
        '<div class="notif-item-main"' + mainAttrs + '>' +
          '<div class="notif-item-title"><span class="notif-unread-dot" title="未读"' + (unread ? "" : ' hidden') + '></span><b>' + esc(r.title) + '</b><span class="notif-priority-tag ' + esc(r.priority) + '">' + priorityLabel(r.priority) + '</span>' + (r.test ? '<span class="notif-test-tag">测试</span>' : "") + '</div>' +
          '<div class="notif-item-msg">' + esc(r.message) + '</div>' +
          '<div class="notif-item-meta"><span>' + esc(r.component || r.source) + '</span><span>' + esc(fmtTime(r.updated_at)) + '</span>' + (Number(r.occurrence_count) > 1 ? '<span>同一事由已发生 ' + esc(String(r.occurrence_count)) + ' 次</span>' : "") + (r.read_at ? '<span>已查看</span>' : "") + '</div>' +
        '</div>' +
        '<div class="notif-item-actions">' + actionButton(r, "btn sm notif-go-btn") +
          (r.priority === "medium" && r.acknowledgeable ? '<button type="button" class="btn sm ghost notif-ack-btn" data-notif-ack="' + esc(r.id) + '">知道了</button>' : "") +
        '</div>' +
      '</div></article>';
  }

  function historyItemHtml(r) {
    return '<article class="notif-item history priority-' + esc(r.priority) + (r.test ? " is-test" : "") + '" data-notif-id="' + esc(r.id) + '">' +
      '<div class="notif-item-mark ok" aria-hidden="true">✓</div>' +
      '<div class="notif-item-content"><div class="notif-item-title"><b>' + esc(r.title) + '</b><span class="notif-priority-tag ' + esc(r.priority) + '">' + priorityLabel(r.priority) + '</span>' + (r.test ? '<span class="notif-test-tag">测试</span>' : "") + '</div>' +
      '<div class="notif-item-msg">' + esc(r.message) + '</div>' +
      '<div class="notif-item-meta"><span>' + esc(r.component || r.source) + '</span><span>' + esc(resolutionLabel(r.resolution)) + '</span><span>' + esc(fmtTime(r.resolved_at || r.updated_at)) + '</span>' + (Number(r.occurrence_count) > 1 ? '<span>共 ' + esc(String(r.occurrence_count)) + ' 次</span>' : "") + '</div></div></article>';
  }

  function renderDrawer() {
    const active = data.active || [];
    const history = data.history || [];
    const s = data.summary || {};
    root.querySelector("#notifHeadSummary").textContent = (Number(s.active) || 0) > 0 ? (s.active + " 项待关注 · " + (Number(s.unread) || 0) + " 项未读") : "当前没有待处理或提醒通知";
    root.querySelector("#notifTabActiveCount").textContent = String(active.length);
    root.querySelector("#notifTabHistoryCount").textContent = String(history.length);
    const sig = activeTab + "::" + JSON.stringify([active, history]);
    const tabsChanged = Array.from(root.querySelectorAll("[data-notif-tab]")).some(btn => btn.classList.contains("active") !== (btn.dataset.notifTab === activeTab));
    if (sig === lastDrawerSig && !tabsChanged) return;
    lastDrawerSig = sig;
    for (const btn of root.querySelectorAll("[data-notif-tab]")) {
      const on = btn.dataset.notifTab === activeTab;
      btn.classList.toggle("active", on);
      btn.setAttribute("aria-selected", on ? "true" : "false");
    }
    const list = activeTab === "active" ? active : history;
    if (!list.length) {
      drawerBody.innerHTML = '<div class="notif-empty"><div class="notif-empty-icon" aria-hidden="true">' + (activeTab === "active" ? "✓" : "◷") + '</div><b>' + (activeTab === "active" ? "没有待关注的通知" : "还没有已处理历史") + '</b><span>' + (activeTab === "active" ? "当前系统运行正常，或问题已自动恢复。" : "通知被确认或条件恢复后会出现在这里。") + '</span></div>';
    } else {
      drawerBody.innerHTML = list.map(activeTab === "active" ? activeItemHtml : historyItemHtml).join("");
    }
  }

  function renderAll(next) {
    if (next) data = { active: Array.isArray(next.active) ? next.active : [], history: Array.isArray(next.history) ? next.history : [], summary: next.summary || {}, low_seq: next.low_seq || 0 };
    renderBell();
    renderBanner();
    if (drawerOpen) renderDrawer();
  }

  function openDrawer(tab) {
    if (tab === "active" || tab === "history") activeTab = tab;
    drawerOpen = true;
    lastDrawerSig = "";
    root.hidden = false;
    bell.setAttribute("aria-expanded", "true");
    renderDrawer();
    try { drawer.focus({ preventScroll: true }); } catch (_) {}
  }

  function closeDrawer() {
    drawerOpen = false;
    root.hidden = true;
    lastDrawerSig = "";
    bell.setAttribute("aria-expanded", "false");
  }

  function removeToast(el) {
    if (el && el.parentNode) el.parentNode.removeChild(el);
  }

  function pushLow(opts) {
    opts = opts && typeof opts === "object" ? opts : { message: String(opts == null ? "" : opts) };
    const title = opts.title || "操作完成";
    const message = String(opts.message == null ? "" : opts.message);
    if (!message.trim()) return;
    const key = String(opts.key || (title + "\u0001" + message));
    const now = Date.now();
    if (localToastTimes.has(key) && now - localToastTimes.get(key) < 800) return;
    localToastTimes.set(key, now);
    while (stack.querySelectorAll(".notif-toast.low").length >= 3) removeToast(stack.querySelector(".notif-toast.low"));
    const el = document.createElement("div");
    el.className = "notif-toast low";
    el.setAttribute("role", "status");
    const source = opts.source ? '<span class="notif-toast-source">' + esc(opts.source) + '</span>' : "";
    const testTag = opts.test ? '<span class="notif-test-tag">测试</span>' : "";
    el.innerHTML = '<span class="notif-toast-icon" aria-hidden="true">✓</span><div class="notif-toast-copy"><div class="notif-toast-title"><b>' + esc(title) + '</b>' + testTag + source + '</div><div class="notif-toast-msg">' + esc(message) + '</div></div>';
    stack.appendChild(el);
    const timeout = opts.timeout != null ? Number(opts.timeout) : Math.max(3000, Math.min(5000, 3000 + Math.max(0, message.length - 36) * 8));
    setTimeout(() => removeToast(el), timeout);
  }

  function showActionError(message, isTest) {
    const text = String(message == null ? "" : message);
    if (!text.trim()) return;
    const existing = Array.from(stack.querySelectorAll(".notif-toast.action-error .notif-toast-msg")).find(el => el.textContent === text);
    if (existing) return;
    while (stack.querySelectorAll(".notif-toast.action-error").length >= 3) removeToast(stack.querySelector(".notif-toast.action-error"));
    const el = document.createElement("div");
    el.className = "notif-toast action-error";
    el.setAttribute("role", "alert");
    el.innerHTML = '<span class="notif-toast-icon" aria-hidden="true">!</span><div class="notif-toast-copy"><div class="notif-toast-title"><b>操作未完成</b>' + (isTest ? '<span class="notif-test-tag">测试</span>' : "") + '<span class="notif-toast-source">操作反馈 · 不进入通知中心</span></div><div class="notif-toast-msg">' + esc(text) + '</div></div><button type="button" class="notif-toast-close" data-notif-toast-close="1" aria-label="关闭操作反馈">&times;</button>';
    stack.appendChild(el);
  }

  function showMediumToast(rec) {
    if (!rec || rec.priority !== "medium") return;
    while (stack.querySelectorAll(".notif-toast.medium-alert").length >= 2) removeToast(stack.querySelector(".notif-toast.medium-alert"));
    const el = document.createElement("div");
    el.className = "notif-toast medium-alert";
    el.dataset.notifId = rec.id;
    el.dataset.notifUpdated = String(rec.updated_at || "");
    el.setAttribute("role", "status");
    const source = String(rec.component || rec.source || "");
    el.innerHTML = '<span class="notif-toast-icon" aria-hidden="true">i</span>' +
      '<div class="notif-toast-copy"><div class="notif-toast-title"><b>' + esc(rec.title) + '</b>' + (rec.test ? '<span class="notif-test-tag">测试</span>' : "") + '<span class="notif-toast-source">中优先级 · ' + esc(source) + ' · ' + esc(fmtTime(rec.updated_at)) + '</span></div>' +
      '<div class="notif-toast-msg">' + esc(rec.message) + '</div></div>' +
      '<button type="button" class="notif-toast-ack" data-notif-toast-ack="' + esc(rec.id) + '">知道了</button>';
    stack.appendChild(el);
    // 约 3 秒后只收起右上角提示；通知本身仍保留在抽屉待处理中，直到确认或自动恢复。
    setTimeout(() => removeToast(el), 3200);
  }

  async function markRead(id) {
    try { await api("POST", "api/notifications/" + encodeURIComponent(id) + "/read", {}); } catch (_) {}
  }

  async function handleAction(id) {
    const rec = (data.active || []).find(r => r.id === id);
    if (!rec) return;
    if (!rec.action || rec.action.route === "notifications") {
      await markRead(id);
      await poll();
      openDrawer("active");
      return;
    }
    let navigated = true;
    try {
      if (typeof navigate === "function") {
        const res = await navigate(rec.action);
        navigated = res !== false;
      }
    } catch (e) {
      showActionError("无法跳转到处理位置：" + ((e && e.message) || e));
      return;
    }
    if (!navigated) return;
    closeDrawer();
    await markRead(id);
    await poll();
  }

  async function acknowledge(id) {
    try {
      await api("POST", "api/notifications/" + encodeURIComponent(id) + "/acknowledge", {});
      pushLow({ title: "通知已归档", message: "已移入通知历史。", timeout: 3000 });
      await poll();
      return true;
    } catch (e) {
      showActionError("归档通知失败：" + ((e && e.message) || e));
      return false;
    }
  }

  async function poll() {
    if (document.hidden) return;
    if (polling) { pollAgain = true; return; }
    polling = true;
    try {
      // 首次请求只建立游标；即使游标仍为 0，后续也必须带 after_low=0 才能取到第一条低优先级事件。
      const qs = firstPoll ? "" : "?after_low=" + encodeURIComponent(String(lowCursor));
      const res = await api("GET", "api/notifications" + qs);
      if (!res || !res.ok) return;
      const seq = Number(res.low_seq) || 0;
      const epoch = String(res.low_epoch || "");
      // The low-priority queue lives in memory. If the App service restarted,
      // low_seq starts again from 0; discard the stale cursor and re-fetch
      // once with after_low=0 so new one-shot feedback is not silently missed.
      if (!firstPoll && epoch && lowEpoch && epoch !== lowEpoch) {
        lowCursor = 0;
        lowEpoch = epoch;
        pollAgain = true;
        return;
      }
      if (epoch) lowEpoch = epoch;
      const lows = Array.isArray(res.lows) ? res.lows : [];
      const active = Array.isArray(res.active) ? res.active : [];
      const mediums = active.filter(r => r.priority === "medium");
      if (!firstPoll) {
        for (const item of lows) {
          if (Number(item.seq) <= lowCursor) continue;
          pushLow({ title: item.title, message: item.message, source: item.component || item.source || "通知测试", test: item.test === true, timeout: 3000 });
        }
        for (const rec of mediums) {
          // State notifications refresh their text in place (updated_at changes).
          // Only a new record or a new explicit occurrence re-pops the medium toast.
          const occurrence = Number(rec.occurrence_count) || 1;
          const seenOccurrence = mediumSeen.get(rec.id);
          if (seenOccurrence === occurrence) continue;
          mediumSeen.set(rec.id, occurrence);
          showMediumToast(rec);
        }
      } else {
        // 首次加载把已存在的待处理中通知记为已见过，避免刷新页面时全部重新弹出；
        // 之后只有新通知 id 或 occurrence_count 增加（新一次显式发生）才弹右上角提示；
        // 同一活跃通知仅文案/统计更新（updated_at 改变）时只静默刷新抽屉内容。
        for (const rec of mediums) mediumSeen.set(rec.id, Number(rec.occurrence_count) || 1);
      }
      lowCursor = Math.max(lowCursor, seq);
      firstPoll = false;
      renderAll(res);
    } catch (_) {
      // 通知轮询失败不打断主业务，也不重复弹出错误提示；下次轮询自动重试。
    } finally {
      polling = false;
      if (pollAgain) { pollAgain = false; setTimeout(poll, 40); }
    }
  }

  bell.addEventListener("click", () => {
    if (drawerOpen) closeDrawer(); else { poll(); openDrawer("active"); }
  });
  root.addEventListener("click", async e => {
    const t = e.target;
    if (!t || !t.closest) return;
    if (t.closest("[data-notif-close]")) { closeDrawer(); return; }
    const tab = t.closest("[data-notif-tab]");
    if (tab) { activeTab = tab.dataset.notifTab === "history" ? "history" : "active"; renderDrawer(); return; }
    const ack = t.closest("[data-notif-ack]");
    if (ack) { e.stopPropagation(); await acknowledge(ack.dataset.notifAck); return; }
    const action = t.closest("[data-notif-action]");
    if (action) { e.stopPropagation(); await handleAction(action.dataset.notifAction); }
  });
  root.addEventListener("keydown", e => {
    if ((e.key === "Enter" || e.key === " ") && e.target && e.target.matches && e.target.matches("[data-notif-action]")) {
      e.preventDefault(); handleAction(e.target.dataset.notifAction);
    }
  });
  bannerHost.addEventListener("click", async e => {
    const t = e.target;
    if (!t || !t.closest) return;
    const collapse = t.closest("[data-notif-collapse]");
    if (collapse) {
      const rec = (data.active || []).find(r => r.id === collapse.dataset.notifCollapse);
      if (rec) { collapsedHigh.set(rec.id, rec.updated_at); renderBanner(); }
      return;
    }
    if (t.closest("[data-notif-open]")) { poll(); openDrawer("active"); return; }
    const action = t.closest("[data-notif-action]");
    if (action) await handleAction(action.dataset.notifAction);
  });
  stack.addEventListener("click", e => {
    const t = e.target;
    if (!t || !t.closest) return;
    const close = t.closest("[data-notif-toast-close]");
    if (close) { const card = close.closest(".notif-toast"); removeToast(card); return; }
    const ack = t.closest("[data-notif-toast-ack]");
    if (ack) {
      const card = ack.closest(".notif-toast");
      const id = ack.dataset.notifToastAck;
      ack.disabled = true;
      acknowledge(id).then(ok => { if (ok) removeToast(card); else ack.disabled = false; });
    }
  });
  document.addEventListener("keydown", e => { if (e.key === "Escape" && drawerOpen) closeDrawer(); });
  window.addEventListener("resize", updateBannerHeight);
  document.addEventListener("visibilitychange", () => { if (!document.hidden) poll(); });

  function start() {
    if (started) return;
    started = true;
    poll();
    timer = setInterval(poll, 2000);
  }

  return {
    start, poll, pushLow, showActionError, openDrawer, closeDrawer,
    getSnapshot: () => JSON.parse(JSON.stringify(data)),
    _bell: bell, _bannerHost: bannerHost, _stack: stack, _root: root,
  };
}
