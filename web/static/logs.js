/* 日志页：真实多来源日志与多区域对比（原生 ES 模块）
 *
 * 本机日志增强：
 * - 稳定增量跟随：按“旧尾部 = 新头部”的最大重叠计算增量，仅追加/滑窗时只更新变化的行；
 *   检测到轮转、截断或内容不连续时整区安全重载并提示。不读取合并归档（App 本机无此接口）。
 * - 刷新间隔可选 2/5/10 秒或暂停（默认 2 秒），单一定时器，离开日志页/页面隐藏时停表。
 * - 每区域独立的级别筛选、异常导航、关键词高亮与匹配定位；自动换行、刷新间隔、上次来源/区域持久化。
 * - 复制当前筛选后显示的行（保留真实换行；服务端已脱敏）；失败给出提示。
 */
export function createLogPage(env) {
  const { state, $, esc, api, toast, fmtDur, roomName } = env;

  const LOG_SOURCE_DEFS = [
    { value: "app", label: "应用日志" },
    { value: "translation", label: "AI 翻译日志" },
    { value: "room", label: "直播间日志" },
  ];
  const LOG_FILTERS = ["all", "error", "warn", "issue"];
  const LOG_REFRESH_CHOICES = [2, 5, 10, 0]; // 0 = 暂停
  const LOG_READ_LINES = 500;
  const LOG_MAX_PANES = 4;
  const LOG_STORAGE_REFRESH = "lr-logs-refresh-v1";
  const LOG_STORAGE_WRAP = "lr-logs-wrap-v1";
  const LOG_STORAGE_PANES = "lr-logs-panes-v1";
  const LOG_NOTICE_MS = 12000;
  const LOG_KW_JUMP_DELAY = 180;
  const LOG_NEAR_BOTTOM_PX = 24;

  /* 级别推断沿用原有规则：原始行没有结构化级别字段，仅按内容着色/计数/筛选。 */
  const LOG_ERR_RE = /error|错误|Traceback|失败|fatal|panic/i;
  const LOG_WARN_RE = /warn|警告/i;

  let logsSeq = 0;
  let logTimer = null;
  let lastRoomsSig = null;

  /* ------------------------------ 本地偏好（localStorage 失败时回退内存默认值） ------------------------------ */

  function storageGet(key) {
    try { return (typeof localStorage !== "undefined") ? localStorage.getItem(key) : null; } catch (e) { return null; }
  }
  function storageSet(key, value) {
    try { if (typeof localStorage !== "undefined") localStorage.setItem(key, value); } catch (e) {}
  }
  function readRefreshSecs() {
    const raw = storageGet(LOG_STORAGE_REFRESH);
    if (raw === null || raw === "") return 2;
    const n = Number(raw);
    return LOG_REFRESH_CHOICES.indexOf(n) >= 0 ? n : 2;
  }
  function readWrap() {
    const raw = storageGet(LOG_STORAGE_WRAP);
    if (raw === null || raw === "") return true; // 默认换行，保持原有观感
    return raw !== "0" && raw !== "false";
  }
  function readStoredPanes() {
    const raw = storageGet(LOG_STORAGE_PANES);
    if (!raw) return null;
    try {
      const arr = JSON.parse(raw);
      if (!Array.isArray(arr)) return null;
      const out = [];
      arr.slice(0, LOG_MAX_PANES).forEach(item => {
        if (!item || typeof item !== "object") return;
        const source = LOG_SOURCE_DEFS.some(d => d.value === item.source) ? item.source : "app";
        out.push({ source: source, roomId: source === "room" && item.roomId != null ? String(item.roomId) : "" });
      });
      return out.length ? out : null;
    } catch (e) { return null; }
  }

  let refreshSecs = readRefreshSecs();
  let wrapLines = readWrap();
  state.logRefreshSecs = refreshSecs;
  state.logWrap = wrapLines;

  /* ------------------------------ 小工具 ------------------------------ */

  function escapeRegExp(s) {
    return String(s).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  }
  function compileKeyword(keyword) {
    const kw = String(keyword == null ? "" : keyword).trim();
    return kw ? new RegExp(escapeRegExp(kw), "gi") : null;
  }
  function regexTest(re, raw) {
    if (!re) return false;
    re.lastIndex = 0;
    const ok = re.test(raw);
    re.lastIndex = 0;
    return ok;
  }
  /* 先按原始文本切分关键词，每一段都先 esc，再仅用受控 <mark> 包裹命中片段；不把任何原始内容直接拼进 HTML。 */
  function highlightLineHtml(raw, kwRe) {
    const s = String(raw == null ? "" : raw);
    if (!kwRe) return esc(s) || " ";
    kwRe.lastIndex = 0;
    let out = "", last = 0, m;
    while ((m = kwRe.exec(s)) !== null) {
      const hit = m[0];
      if (!hit.length) { kwRe.lastIndex++; continue; }
      out += esc(s.slice(last, m.index)) + '<mark class="log-hl">' + esc(hit) + "</mark>";
      last = m.index + hit.length;
    }
    kwRe.lastIndex = 0;
    out += esc(s.slice(last));
    return out || " ";
  }
  function levelOf(line) {
    const s = String(line == null ? "" : line);
    if (LOG_ERR_RE.test(s)) return "error";
    if (LOG_WARN_RE.test(s)) return "warn";
    return "info";
  }
  function linePassesFilter(level, filter) {
    if (filter === "error") return level === "error";
    if (filter === "warn") return level === "warn";
    if (filter === "issue") return level === "error" || level === "warn";
    return true;
  }
  function emptyCounts() { return { all: 0, error: 0, warn: 0, issue: 0 }; }
  function computeCounts(p) {
    const lines = Array.isArray(p.lines) ? p.lines : [];
    let error = 0, warn = 0;
    for (let i = 0; i < lines.length; i++) {
      const lv = levelOf(lines[i]);
      if (lv === "error") error++;
      else if (lv === "warn") warn++;
    }
    return { all: lines.length, error: error, warn: warn, issue: error + warn };
  }
  function isLogNearBottom(box) {
    if (!box) return true;
    return box.scrollTop + box.clientHeight >= box.scrollHeight - LOG_NEAR_BOTTOM_PX;
  }
  function roomsSig() {
    return (state.rooms || []).map(r => String(r.id)).join(",");
  }
  function paneElOf(p) {
    return p ? document.querySelector('.log-pane[data-pane-id="' + p.id + '"]') : null;
  }
  function boxOf(p) {
    const paneEl = paneElOf(p);
    return paneEl ? paneEl.querySelector("[data-log-pane-box]") : null;
  }

  /* ------------------------------ 区域状态 ------------------------------ */

  function createLogPane(source, roomId) {
    return {
      id: ++state.logPaneSeq,
      source: source || "app",
      hostId: "",
      roomId: source === "room" ? String(roomId || "") : "",
      taskId: "",
      lines: [],
      age_s: null,
      truncated: false,
      stick: true,
      loading: false,
      error: "",
      /* 本机日志查看增强状态（每区域独立） */
      filter: "all",
      keyword: "",
      matches: [],
      matchIdx: -1,
      anomalies: [],
      anomalyIdx: -1,
      pendingNew: 0,
      noticeText: "",
      noticeKind: "",
      counts: emptyCounts(),
      reqSeq: 0,
      noticeTimer: null,
      kwTimer: null,
    };
  }

  function ensurePaneState(p) {
    if (!p || typeof p !== "object") return p;
    if (!Array.isArray(p.lines)) p.lines = [];
    if (typeof p.truncated !== "boolean") p.truncated = false;
    if (typeof p.stick !== "boolean") p.stick = true;
    if (typeof p.loading !== "boolean") p.loading = false;
    if (typeof p.error !== "string") p.error = "";
    if (LOG_FILTERS.indexOf(p.filter) < 0) p.filter = "all";
    if (typeof p.keyword !== "string") p.keyword = "";
    if (!Array.isArray(p.matches)) p.matches = [];
    if (!Array.isArray(p.anomalies)) p.anomalies = [];
    if (typeof p.matchIdx !== "number" || !isFinite(p.matchIdx)) p.matchIdx = -1;
    if (typeof p.anomalyIdx !== "number" || !isFinite(p.anomalyIdx)) p.anomalyIdx = -1;
    if (typeof p.pendingNew !== "number" || !isFinite(p.pendingNew)) p.pendingNew = 0;
    if (typeof p.noticeText !== "string") p.noticeText = "";
    if (typeof p.noticeKind !== "string") p.noticeKind = "";
    if (typeof p.reqSeq !== "number") p.reqSeq = 0;
    if (!p.counts || typeof p.counts !== "object") p.counts = emptyCounts();
    if (p.noticeTimer === undefined) p.noticeTimer = null;
    if (p.kwTimer === undefined) p.kwTimer = null;
    return p;
  }

  function ensureLogPanes() {
    if (!Array.isArray(state.logPanes)) state.logPanes = [];
    if (!state.logPanes.length) {
      const stored = readStoredPanes();
      if (stored && stored.length) stored.forEach(it => state.logPanes.push(createLogPane(it.source, it.roomId)));
      else state.logPanes.push(createLogPane("app"));
    }
    let assignedRoom = false;
    state.logPanes.forEach(p => {
      ensurePaneState(p);
      if (p.source === "room" && !p.roomId) {
        const room = (state.rooms || [])[0];
        if (room) { p.roomId = String(room.id); assignedRoom = true; }
      }
    });
    return assignedRoom;
  }

  function persistLogPanes() {
    const panes = (state.logPanes || []).slice(0, LOG_MAX_PANES).map(p => ({
      source: p.source,
      roomId: p.source === "room" ? String(p.roomId || "") : "",
    }));
    storageSet(LOG_STORAGE_PANES, JSON.stringify(panes));
  }

  function clearPaneTimers(p) {
    if (!p) return;
    if (p.noticeTimer) { clearTimeout(p.noticeTimer); p.noticeTimer = null; }
    if (p.kwTimer) { clearTimeout(p.kwTimer); p.kwTimer = null; }
  }

  function invalidatePaneRequest(p) {
    if (!p) return;
    p.reqSeq = (p.reqSeq || 0) + 1;
    p.loading = false;
  }

  function resetPaneForSource(p, source, roomId) {
    invalidatePaneRequest(p);
    clearPaneTimers(p);
    p.source = source || "app";
    p.roomId = source === "room" ? String(roomId == null ? "" : roomId) : "";
    p.taskId = "";
    p.lines = [];
    p.age_s = null;
    p.truncated = false;
    p.error = "";
    p.loading = false;
    p.stick = true;
    p.filter = "all";
    p.keyword = "";
    p.matches = [];
    p.matchIdx = -1;
    p.anomalies = [];
    p.anomalyIdx = -1;
    p.pendingNew = 0;
    p.noticeText = "";
    p.noticeKind = "";
    p.counts = emptyCounts();
  }

  /* ------------------------------ 刷新间隔 / 自动换行 / 轮询定时器 ------------------------------ */

  function syncEnhanceControls() {
    const sel = $("#logRefreshSecs");
    if (sel) sel.value = String(refreshSecs);
    const chk = $("#logWrapToggle");
    if (chk) chk.checked = !!wrapLines;
  }

  function updateLogAutoHint() {
    const el = $("#logAuto");
    if (!el) return;
    const n = (state.logPanes || []).length;
    el.textContent = (refreshSecs > 0 ? "每 " + refreshSecs + " 秒自动刷新" : "自动刷新已暂停") +
      " · 最多 " + LOG_MAX_PANES + " 个区域 · 当前 " + n + " 个";
  }

  function ensureEnhanceBar() {
    if ($("#logEnhanceBar")) return;
    const panes = $("#logPanes");
    if (!panes) return;
    const options = [[2, "每 2 秒"], [5, "每 5 秒"], [10, "每 10 秒"], [0, "暂停"]].map(it =>
      '<option value="' + it[0] + '"' + (it[0] === refreshSecs ? " selected" : "") + ">" + it[1] + "</option>"
    ).join("");
    const html = '<div class="log-enhance-bar" id="logEnhanceBar">' +
      '<div class="log-enhance-group">' +
        '<label class="log-enhance-field" for="logRefreshSecs"><span>自动刷新</span>' +
          '<select id="logRefreshSecs" data-log-refresh aria-label="日志自动刷新间隔">' + options + "</select>" +
        "</label>" +
        '<label class="log-enhance-check"><input type="checkbox" id="logWrapToggle" data-log-wrap' + (wrapLines ? " checked" : "") + "><span>自动换行</span></label>" +
      "</div>" +
      '<span class="log-enhance-hint">级别按内容推断（错误 / 警告），不是服务端结构化字段；筛选、异常与关键词计数均基于当前读取范围（每区最近 ' + LOG_READ_LINES + " 行）。</span>" +
      "</div>";
    panes.insertAdjacentHTML("beforebegin", html);
    syncEnhanceControls();
  }

  function clearLogTimer() {
    if (logTimer !== null) {
      clearInterval(logTimer);
      logTimer = null;
    }
  }

  function pollingWanted() {
    return refreshSecs > 0 && state.view === "logs" && typeof document !== "undefined" && !document.hidden;
  }

  /* 单一定时器：每次只保留一个 interval；暂停/隐藏/离开日志页时清除，重新进入时重建，避免叠加。 */
  function syncLogTimer() {
    clearLogTimer();
    if (!pollingWanted()) return;
    logTimer = setInterval(() => {
      if (!pollingWanted()) return;
      loadLogs({ toastError: false });
    }, refreshSecs * 1000);
  }

  function setLogRefreshSecs(value) {
    const n = Number(value);
    const next = LOG_REFRESH_CHOICES.indexOf(n) >= 0 ? n : 2;
    const wasPaused = refreshSecs === 0;
    refreshSecs = next;
    state.logRefreshSecs = next;
    storageSet(LOG_STORAGE_REFRESH, String(next));
    syncEnhanceControls();
    syncLogTimer();
    updateLogAutoHint();
    if (wasPaused && next > 0 && state.view === "logs" && !document.hidden) loadLogs({ toastError: false });
  }

  function setLogWrap(on) {
    wrapLines = !!on;
    state.logWrap = wrapLines;
    storageSet(LOG_STORAGE_WRAP, wrapLines ? "1" : "0");
    syncEnhanceControls();
    document.querySelectorAll("[data-log-pane-box]").forEach(box => {
      box.classList.toggle("log-nowrap", !wrapLines);
      const p = paneByBox(box);
      if (!p) return;
      if (p.stick) box.scrollTop = box.scrollHeight;
      else box.scrollTop = Math.min(box.scrollTop, Math.max(0, box.scrollHeight - box.clientHeight));
      p.stick = isLogNearBottom(box);
      if (p.stick && p.pendingNew) clearPendingNew(p);
    });
  }

  function paneByBox(box) {
    if (!box || !box.dataset) return null;
    return (state.logPanes || []).find(x => String(x.id) === String(box.dataset.logPaneBox)) || null;
  }

  /* ------------------------------ 区域壳 / 工具条 ------------------------------ */

  function filterButtonHtml(p, value, label) {
    const on = p.filter === value;
    const counts = p.counts || emptyCounts();
    return '<button type="button" class="log-filter-chip' + (on ? " active" : "") + '" data-log-filter="' + value +
      '" aria-pressed="' + (on ? "true" : "false") + '" title="' + esc(label) + "（计数基于当前读取范围）" + '">' +
      esc(label) + ' <b data-log-count="' + value + '">' + esc(String(counts[value] == null ? 0 : counts[value])) + "</b></button>";
  }

  function logPaneShell(p) {
    ensurePaneState(p);
    let controls = '<select data-log-field="source" aria-label="日志类型">' +
      LOG_SOURCE_DEFS.map(d => '<option value="' + esc(d.value) + '"' + (d.value === p.source ? " selected" : "") + ">" + esc(d.label) + "</option>").join("") +
      "</select>";
    if (p.source === "room") {
      const rooms = state.rooms || [];
      controls += '<select data-log-field="room" aria-label="直播间"><option value="">选择直播间</option>' +
        rooms.map(r => '<option value="' + esc(String(r.id)) + '"' + (String(r.id) === String(p.roomId) ? " selected" : "") + ">" + esc(roomName(r)) + "</option>").join("") +
        "</select>";
    }
    controls += '<span class="log-pane-status" data-log-pane-status></span>';
    if ((state.logPanes || []).length > 1) {
      controls += '<button class="btn sm ghost" type="button" data-log-pane-close="' + p.id + '" title="关闭这个日志区域" aria-label="关闭这个日志区域">&times;</button>';
    }
    const tools = '<div class="log-pane-tools">' +
      '<div class="log-filter-group" role="group" aria-label="按级别筛选（级别按内容推断）">' +
        filterButtonHtml(p, "all", "全部") +
        filterButtonHtml(p, "error", "仅错误") +
        filterButtonHtml(p, "warn", "仅警告") +
        filterButtonHtml(p, "issue", "错误+警告") +
      "</div>" +
      '<div class="log-nav-group" role="group" aria-label="异常导航（错误或警告）">' +
        '<span class="log-nav-label">异常</span>' +
        '<button type="button" class="log-mini-btn" data-log-anomaly="first" title="跳到当前筛选范围内的首个异常（错误或警告）" aria-label="首个异常">首个</button>' +
        '<button type="button" class="log-mini-btn" data-log-anomaly="prev" title="上一个异常" aria-label="上一个异常">上一个</button>' +
        '<button type="button" class="log-mini-btn" data-log-anomaly="next" title="下一个异常" aria-label="下一个异常">下一个</button>' +
        '<span class="log-nav-pos" data-log-anomaly-pos title="当前筛选范围内错误或警告的行数">—</span>' +
      "</div>" +
      '<div class="log-kw-group">' +
        '<input type="search" class="log-kw-input" data-log-keyword value="' + esc(p.keyword || "") + '" placeholder="关键词高亮（回车下一个）" aria-label="关键词高亮与匹配定位" autocomplete="off" spellcheck="false">' +
        '<span class="log-match-count" data-log-match-count aria-live="polite">0/0</span>' +
        '<button type="button" class="log-mini-btn" data-log-match="prev" title="上一个关键词匹配（Shift+Enter）" aria-label="上一个关键词匹配">↑</button>' +
        '<button type="button" class="log-mini-btn" data-log-match="next" title="下一个关键词匹配（Enter）" aria-label="下一个关键词匹配">↓</button>' +
      "</div>" +
      '<button type="button" class="btn sm ghost log-copy-btn" data-log-copy title="复制当前筛选后显示的内容（保留真实换行；关键词仅高亮，不改变复制范围；服务端已脱敏）">复制显示</button>' +
      "</div>";
    return '<section class="log-pane" data-pane-id="' + p.id + '">' +
      '<div class="log-pane-head">' + controls + "</div>" +
      tools +
      '<div class="log-pane-notice" data-log-pane-notice role="status" aria-live="polite" hidden></div>' +
      '<div class="logbox log-pane-box' + (wrapLines ? "" : " log-nowrap") + '" data-log-pane-box="' + p.id + '" tabindex="0" role="log" aria-label="日志内容" aria-live="off">' +
        '<div class="log-notice log-trunc" data-log-trunc hidden>日志较大，仅显示文件尾部最近内容</div>' +
        '<div class="log-rows" data-log-rows></div>' +
        '<div class="log-empty" data-log-empty hidden></div>' +
      "</div>" +
      '<button type="button" class="log-new-pill" data-log-new-jump hidden title="回到最新日志并继续跟随">新增 <span data-log-new-count>0</span> 条 ↓</button>' +
      "</section>";
  }

  /* ------------------------------ 区域 UI 更新 ------------------------------ */

  function updatePaneEmpty(p, paneEl) {
    const ph = paneEl.querySelector("[data-log-empty]");
    if (!ph) return;
    let text = "", cls = "log-empty";
    const lines = p.lines || [];
    if (!lines.length) {
      if (p.error) { text = p.error; cls = "log-empty err"; }
      else if (p.loading) text = "加载中…";
      else text = "（暂无日志）";
    } else {
      const counts = p.counts || computeCounts(p);
      const visible = p.filter === "error" ? counts.error : p.filter === "warn" ? counts.warn : p.filter === "issue" ? counts.issue : counts.all;
      if (!visible) text = "当前筛选条件下没有日志（读取范围 " + lines.length + " 行）";
    }
    ph.hidden = !text;
    ph.textContent = text;
    ph.className = cls;
  }

  function updatePaneNotice(p, paneEl) {
    const el = paneEl.querySelector("[data-log-pane-notice]");
    if (!el) return;
    let text = "", kind = "";
    if (p.error && (p.lines || []).length) { text = "刷新失败：" + p.error + "（当前保留上次成功读取的内容）"; kind = "err"; }
    else if (p.noticeText) { text = p.noticeText; kind = p.noticeKind || "warn"; }
    el.hidden = !text;
    el.textContent = text || "";
    el.className = "log-pane-notice" + (kind === "warn" ? " warn" : kind === "err" ? " err" : "");
  }

  function updateNewPill(p, paneEl) {
    const host = paneEl || paneElOf(p);
    if (!host) return;
    const pill = host.querySelector("[data-log-new-jump]");
    if (!pill) return;
    const n = p.pendingNew || 0;
    pill.hidden = !(n > 0);
    const cnt = pill.querySelector("[data-log-new-count]");
    if (cnt) cnt.textContent = String(n);
  }

  function updatePaneChrome(p) {
    ensurePaneState(p);
    const paneEl = paneElOf(p);
    if (!paneEl) return;
    const counts = p.counts || computeCounts(p);
    paneEl.querySelectorAll("[data-log-count]").forEach(el => {
      const k = el.dataset.logCount;
      if (k && Object.prototype.hasOwnProperty.call(counts, k)) el.textContent = String(counts[k]);
    });
    paneEl.querySelectorAll("[data-log-filter]").forEach(el => {
      const on = el.dataset.logFilter === p.filter;
      el.classList.toggle("active", on);
      el.setAttribute("aria-pressed", on ? "true" : "false");
    });

    const nAnom = (p.anomalies || []).length;
    const pos = paneEl.querySelector("[data-log-anomaly-pos]");
    if (pos) {
      pos.textContent = nAnom ? ((p.anomalyIdx >= 0 ? (p.anomalyIdx + 1) : "—") + "/" + nAnom) : "0/0";
      pos.title = nAnom ? ("当前筛选范围内共 " + nAnom + " 行错误或警告") : "当前筛选范围内没有错误或警告";
    }
    paneEl.querySelectorAll("[data-log-anomaly]").forEach(el => { el.disabled = nAnom === 0; });

    const mc = paneEl.querySelector("[data-log-match-count]");
    const nMatch = p.keyword ? (p.matches || []).length : 0;
    if (mc) {
      mc.classList.toggle("has-match", !!p.keyword && nMatch > 0);
      mc.classList.toggle("no-match", !!p.keyword && nMatch === 0);
      if (!p.keyword) {
        mc.textContent = "0/0";
        mc.title = "输入关键词后高亮并统计匹配行（仅统计当前筛选后显示的日志行）";
      } else if (!nMatch) {
        mc.textContent = "无匹配";
        mc.title = "关键词“" + p.keyword + "”在当前筛选范围内没有匹配";
      } else {
        const cur = p.matchIdx >= 0 && p.matchIdx < nMatch ? p.matchIdx + 1 : 1;
        mc.textContent = "匹配 " + nMatch + " 行 · " + cur + "/" + nMatch;
        mc.title = "关键词“" + p.keyword + "”在当前筛选范围内匹配 " + nMatch + " 行，当前第 " + cur + " 行";
      }
    }
    paneEl.querySelectorAll("[data-log-match]").forEach(el => { el.disabled = nMatch === 0; });

    const status = paneEl.querySelector("[data-log-pane-status]");
    if (status) {
      let text = "";
      if (p.loading && !(p.lines || []).length) text = "加载中…";
      else if (p.error) text = "读取失败：" + p.error;
      else if (p.age_s == null) text = "已加载";
      else if (p.age_s < 0) text = "暂无日志";
      else if (!(p.lines || []).length && p.age_s === 0) text = "暂无日志";
      else text = "最后写入 " + fmtDur(p.age_s) + "前";
      status.textContent = text;
      status.className = "log-pane-status" + (p.error ? " err" : "");
      status.title = text;
    }

    const trunc = paneEl.querySelector("[data-log-trunc]");
    if (trunc) trunc.hidden = !(p.truncated && (p.lines || []).length > 0);

    updatePaneEmpty(p, paneEl);
    updatePaneNotice(p, paneEl);
    updateNewPill(p, paneEl);
  }

  function applyRowHighlights(p) {
    const paneEl = paneElOf(p);
    if (!paneEl) return;
    const rowsEl = paneEl.querySelector("[data-log-rows]");
    if (!rowsEl) return;
    rowsEl.querySelectorAll(".log-hit-current").forEach(el => el.classList.remove("log-hit-current"));
    rowsEl.querySelectorAll(".log-anomaly-current").forEach(el => el.classList.remove("log-anomaly-current"));
    if (p.matchIdx >= 0 && p.matches[p.matchIdx] != null) {
      const el = rowsEl.querySelector('.log-line[data-line-idx="' + p.matches[p.matchIdx] + '"]');
      if (el) el.classList.add("log-hit-current");
    }
    if (p.anomalyIdx >= 0 && p.anomalies[p.anomalyIdx] != null) {
      const el = rowsEl.querySelector('.log-line[data-line-idx="' + p.anomalies[p.anomalyIdx] + '"]');
      if (el) el.classList.add("log-anomaly-current");
    }
  }

  function clearPendingNew(p) {
    p.pendingNew = 0;
    const paneEl = paneElOf(p);
    if (paneEl) {
      paneEl.querySelectorAll("[data-log-new]").forEach(el => { delete el.dataset.logNew; });
      updateNewPill(p, paneEl);
    }
  }

  function countVisibleNewRows(rowsEl) {
    let n = 0;
    if (!rowsEl) return 0;
    const children = rowsEl.children;
    for (let i = 0; i < children.length; i++) {
      const el = children[i];
      if (el.dataset && el.dataset.logNew === "1" && !el.hidden) n++;
    }
    return n;
  }

  /* ------------------------------ 行重建 / 整区绘制 ------------------------------ */

  /* 全量重建行（用户改筛选/关键词、首次加载、轮转重载时使用）；轮询仅追加时不走这里。 */
  function rebuildPaneRows(p, opts) {
    opts = opts || {};
    ensurePaneState(p);
    const paneEl = paneElOf(p);
    if (!paneEl) return;
    const box = paneEl.querySelector("[data-log-pane-box]");
    const rowsEl = paneEl.querySelector("[data-log-rows]");
    if (!box || !rowsEl) return;
    const prevTop = box.scrollTop;
    const wasStick = p.stick && isLogNearBottom(box);
    const kwRe = compileKeyword(p.keyword);
    const lines = p.lines || [];
    const matches = [], anomalies = [];
    let html = "";
    for (let i = 0; i < lines.length; i++) {
      const raw = lines[i];
      const lv = levelOf(raw);
      const visible = linePassesFilter(lv, p.filter);
      html += '<div class="log-line' + (lv === "error" ? " err" : lv === "warn" ? " warn" : "") +
        '" data-line-idx="' + i + '" data-level="' + lv + '"' + (visible ? "" : " hidden") + ">" +
        highlightLineHtml(raw, kwRe) + "</div>";
      if (visible) {
        if (lv === "error" || lv === "warn") anomalies.push(i);
        if (kwRe && regexTest(kwRe, raw)) matches.push(i);
      }
    }
    rowsEl.innerHTML = html;
    p.counts = computeCounts(p);
    p.matches = matches;
    p.anomalies = anomalies;
    p.pendingNew = 0;
    if (opts.firstMatch) p.matchIdx = matches.length ? 0 : -1;
    else if (p.matchIdx >= matches.length) p.matchIdx = matches.length ? 0 : -1;
    if (opts.resetAnomaly) p.anomalyIdx = -1;
    else if (p.anomalyIdx >= anomalies.length) p.anomalyIdx = -1;
    if (wasStick || opts.forceBottom) {
      box.scrollTop = box.scrollHeight;
    } else if (typeof opts.initialTop === "number") {
      box.scrollTop = Math.min(opts.initialTop, Math.max(0, box.scrollHeight - box.clientHeight));
    } else {
      box.scrollTop = Math.min(prevTop, Math.max(0, box.scrollHeight - box.clientHeight));
    }
    p.stick = isLogNearBottom(box);
    updatePaneChrome(p);
    applyRowHighlights(p);
  }

  function paintLogPane(p, initialTop) {
    ensurePaneState(p);
    rebuildPaneRows(p, {
      firstMatch: true,
      resetAnomaly: true,
      forceBottom: p.stick,
      initialTop: initialTop,
    });
  }

  function renderLogPaneShells() {
    const wrap = $("#logPanes");
    if (!wrap) return;
    ensureLogPanes();
    ensureEnhanceBar();
    const prev = {};
    wrap.querySelectorAll("[data-log-pane-box]").forEach(b => {
      prev[b.dataset.logPaneBox] = { top: b.scrollTop, stick: isLogNearBottom(b) };
    });
    wrap.innerHTML = state.logPanes.map(logPaneShell).join("");
    state.logPanes.forEach(p => {
      const saved = prev[String(p.id)];
      if (saved) p.stick = saved.stick;
      paintLogPane(p, saved ? saved.top : undefined);
      if (saved) {
        const box = boxOf(p);
        if (box) {
          if (p.stick) box.scrollTop = box.scrollHeight;
          else box.scrollTop = Math.min(saved.top, Math.max(0, box.scrollHeight - box.clientHeight));
          p.stick = isLogNearBottom(box);
        }
      }
    });
    lastRoomsSig = roomsSig();
    syncEnhanceControls();
    updateLogAutoHint();
    const age = $("#logAge");
    if (age) age.textContent = state.logPanes.length + " 个查看区域";
  }

  /* ------------------------------ 提示条 / 新日志胶囊 ------------------------------ */

  function showPaneNotice(p, text, kind, ms) {
    if (p.noticeTimer) { clearTimeout(p.noticeTimer); p.noticeTimer = null; }
    p.noticeText = String(text || "");
    p.noticeKind = kind || "warn";
    updatePaneChrome(p);
    const ttl = typeof ms === "number" ? ms : LOG_NOTICE_MS;
    if (ttl > 0) {
      p.noticeTimer = setTimeout(() => {
        p.noticeTimer = null;
        if (!state.logPanes.includes(p)) return;
        p.noticeText = "";
        p.noticeKind = "";
        updatePaneChrome(p);
      }, ttl);
    }
  }

  /* ------------------------------ 增量快照 ------------------------------ */

  /* 旧行尾部与新行头部的最大重叠长度；0 表示内容不连续（轮转/截断/清空）。 */
  function findOverlap(oldLines, newLines) {
    const max = Math.min(oldLines.length, newLines.length);
    for (let k = max; k >= 1; k--) {
      let ok = true;
      const base = oldLines.length - k;
      for (let i = 0; i < k; i++) {
        if (oldLines[base + i] !== newLines[i]) { ok = false; break; }
      }
      if (ok) return k;
    }
    return 0;
  }

  function applyLogSnapshot(p, data) {
    ensurePaneState(p);
    const paneEl = paneElOf(p);
    const box = paneEl ? paneEl.querySelector("[data-log-pane-box]") : null;
    const rowsEl = box ? box.querySelector("[data-log-rows]") : null;
    const newLines = Array.isArray(data.lines) ? data.lines.map(l => String(l == null ? "" : l)) : [];
    const newTrunc = data.truncated === true;
    const newAge = (typeof data.age_s === "number" && isFinite(data.age_s)) ? data.age_s : null;
    p.age_s = newAge;
    p.truncated = newTrunc;
    p.error = "";

    if (!rowsEl || !box) {
      p.lines = newLines;
      paintLogPane(p);
      return;
    }
    const oldLines = p.lines || [];

    const reloadAll = noticeText => {
      p.lines = newLines;
      p.pendingNew = 0;
      p.stick = true;
      rebuildPaneRows(p, { firstMatch: !!p.keyword, resetAnomaly: true, forceBottom: true });
      if (noticeText) showPaneNotice(p, noticeText, "warn", LOG_NOTICE_MS);
    };

    if (!oldLines.length) {
      p.lines = newLines;
      if (newLines.length) {
        p.pendingNew = 0;
        p.stick = true;
        rebuildPaneRows(p, { firstMatch: !!p.keyword, resetAnomaly: true, forceBottom: true });
      } else {
        rebuildPaneRows(p, { firstMatch: false, resetAnomaly: true, forceBottom: p.stick });
      }
      return;
    }
    if (!newLines.length) {
      reloadAll("检测到日志已轮转、截断或清空，已重新加载最新内容");
      return;
    }

    const k = findOverlap(oldLines, newLines);
    if (k === 0) {
      reloadAll("检测到日志轮转、截断或内容不连续，已重新加载最新内容");
      return;
    }

    /* —— 以下为增量路径：k > 0，新快照 = 旧快照末尾 k 行 + 追加行；drop = 旧快照头部滑出的行数 —— */
    const follow = isLogNearBottom(box);
    p.stick = follow;
    const drop = oldLines.length - k;
    const appended = newLines.slice(k);
    const kwRe = compileKeyword(p.keyword);
    const oldMatchLine = (p.matchIdx >= 0 && p.matches[p.matchIdx] != null) ? p.matches[p.matchIdx] : -1;
    const oldAnomalyLine = (p.anomalyIdx >= 0 && p.anomalies[p.anomalyIdx] != null) ? p.anomalies[p.anomalyIdx] : -1;

    if (drop > 0) {
      const rowEls = Array.from(rowsEl.children);
      let removedHeight = 0;
      const removeCount = Math.min(drop, rowEls.length);
      for (let i = 0; i < removeCount; i++) {
        if (!follow) removedHeight += rowEls[i].offsetHeight || 0;
        rowsEl.removeChild(rowEls[i]);
      }
      /* 剩余行就是新快照的前 k 行（下标 0..k-1）；同时把已滑出窗口的匹配/异常下标重映射。 */
      const remain = rowsEl.children;
      for (let i = 0; i < remain.length; i++) remain[i].dataset.lineIdx = String(i);
      p.matches = p.matches.filter(i => i >= drop).map(i => i - drop);
      p.anomalies = p.anomalies.filter(i => i >= drop).map(i => i - drop);
      if (oldMatchLine >= drop) {
        const ni = p.matches.indexOf(oldMatchLine - drop);
        p.matchIdx = ni >= 0 ? ni : (p.matches.length ? 0 : -1);
      } else {
        p.matchIdx = p.matches.length ? 0 : -1;
      }
      if (oldAnomalyLine >= drop) {
        const ni = p.anomalies.indexOf(oldAnomalyLine - drop);
        p.anomalyIdx = ni >= 0 ? ni : -1;
      } else {
        p.anomalyIdx = -1;
      }
      if (!follow && removedHeight > 0) box.scrollTop = Math.max(0, box.scrollTop - removedHeight);
    }

    p.lines = newLines;
    if (appended.length) {
      const frag = document.createDocumentFragment();
      for (let j = 0; j < appended.length; j++) {
        const idx = k + j;
        const raw = newLines[idx];
        const lv = levelOf(raw);
        const visible = linePassesFilter(lv, p.filter);
        const el = document.createElement("div");
        el.className = "log-line" + (lv === "error" ? " err" : lv === "warn" ? " warn" : "");
        el.dataset.lineIdx = String(idx);
        el.dataset.level = lv;
        el.hidden = !visible;
        el.innerHTML = highlightLineHtml(raw, kwRe);
        if (visible && !follow) el.dataset.logNew = "1";
        frag.appendChild(el);
        if (visible) {
          if (lv === "error" || lv === "warn") p.anomalies.push(idx);
          if (kwRe && regexTest(kwRe, raw)) p.matches.push(idx);
        }
      }
      rowsEl.appendChild(frag);
    }
    p.counts = computeCounts(p);
    if (p.matchIdx < 0 && p.matches.length) p.matchIdx = 0;
    if (p.matchIdx >= p.matches.length) p.matchIdx = p.matches.length ? 0 : -1;
    if (p.anomalyIdx >= p.anomalies.length) p.anomalyIdx = -1;

    if (follow) {
      box.scrollTop = box.scrollHeight;
      if (p.pendingNew) clearPendingNew(p);
    } else if (appended.length || drop > 0) {
      p.pendingNew = countVisibleNewRows(rowsEl);
    }
    p.stick = isLogNearBottom(box);
    updatePaneChrome(p);
    applyRowHighlights(p);
  }

  /* ------------------------------ 加载 ------------------------------ */

  function logQueryFor(p) {
    if (p.source === "app") return "api/logs?file=app&lines=" + LOG_READ_LINES;
    if (p.source === "translation") return "api/logs?file=translation&lines=" + LOG_READ_LINES;
    if (p.source === "room") return "api/logs?file=room&room_id=" + encodeURIComponent(p.roomId) + "&lines=" + LOG_READ_LINES;
    return "";
  }

  async function loadLogPane(p, opts) {
    if (!p || p.loading) return;
    ensureLogPanes();
    ensurePaneState(p);
    let query = "";
    if (p.source === "room") {
      if (!p.roomId) { p.error = "请选择直播间"; updatePaneChrome(p); return; }
      query = logQueryFor(p);
    } else if (p.source === "app" || p.source === "translation") {
      query = logQueryFor(p);
    } else {
      p.error = "该日志类型已迁移到 Agent 面板";
      updatePaneChrome(p);
      return;
    }
    const reqSeq = (p.reqSeq || 0) + 1;
    p.reqSeq = reqSeq;
    p.loading = true;
    p.error = "";
    updatePaneChrome(p);
    try {
      const data = await api("GET", query, undefined, { timeoutMs: 20000 });
      if (!state.logPanes.includes(p) || p.reqSeq !== reqSeq) return;
      p.loading = false;
      applyLogSnapshot(p, data || {});
    } catch (e) {
      if (!state.logPanes.includes(p) || p.reqSeq !== reqSeq) return;
      p.loading = false;
      p.error = (e && e.message) ? e.message : "请求失败";
      if (opts && opts.toastError && state.logLastError !== p.error) {
        toast("日志读取失败：" + p.error, true);
        state.logLastError = p.error;
      }
    } finally {
      if (p.reqSeq === reqSeq) p.loading = false;
      if (state.logPanes.includes(p)) updatePaneChrome(p);
    }
  }

  async function loadLogs(opts) {
    opts = opts || {};
    if (state.loading.logs) {
      if (opts.manual || opts.toastError) state.refreshPending.logs = true;
      return;
    }
    const wrap = $("#logPanes");
    if (!wrap) return;
    ensureLogPanes();
    state.loading.logs = true;
    const seq = ++logsSeq;
    if (!wrap.children.length) renderLogPaneShells();
    try {
      for (const p of state.logPanes.slice()) {
        if (seq !== logsSeq) break;
        if (!state.logPanes.includes(p)) continue;
        await loadLogPane(p, { toastError: false });
      }
      const firstErr = state.logPanes.find(p => p && p.error);
      if (opts.toastError && firstErr) toast("部分日志读取失败：" + firstErr.error, true);
      const age = $("#logAge");
      if (age) age.textContent = state.logPanes.length + " 个查看区域";
    } finally {
      state.loading.logs = false;
      if (state.refreshPending.logs) {
        state.refreshPending.logs = false;
        setTimeout(() => { loadLogs({ toastError: false }); }, 0);
      }
    }
  }

  /* ------------------------------ 筛选 / 异常 / 关键词 / 复制 ------------------------------ */

  function focusKeywordInput(p) {
    const paneEl = paneElOf(p);
    const input = paneEl ? paneEl.querySelector("[data-log-keyword]") : null;
    if (input) { try { input.focus(); } catch (e) {} }
  }

  function scrollToLine(p, lineIdx, center) {
    const paneEl = paneElOf(p);
    if (!paneEl) return;
    const box = paneEl.querySelector("[data-log-pane-box]");
    const row = paneEl.querySelector('.log-line[data-line-idx="' + lineIdx + '"]');
    if (!box || !row) return;
    const br = box.getBoundingClientRect();
    const rr = row.getBoundingClientRect();
    let top;
    if (br.height > 0 && rr.height > 0) top = rr.top - br.top + box.scrollTop;
    else top = row.offsetTop || 0;
    let target;
    if (center) {
      target = top - Math.max(0, (box.clientHeight - row.offsetHeight) / 2);
    } else if (top < box.scrollTop) {
      target = top;
    } else if (top + row.offsetHeight > box.scrollTop + box.clientHeight) {
      target = top + row.offsetHeight - box.clientHeight;
    } else {
      target = box.scrollTop;
    }
    box.scrollTop = Math.max(0, target);
    p.stick = isLogNearBottom(box);
    if (p.stick && p.pendingNew) clearPendingNew(p);
  }

  function setLogFilter(p, filter) {
    ensurePaneState(p);
    const next = LOG_FILTERS.indexOf(filter) >= 0 ? filter : "all";
    if (p.filter === next) return;
    if (p.kwTimer) { clearTimeout(p.kwTimer); p.kwTimer = null; }
    p.filter = next;
    p.anomalyIdx = -1;
    rebuildPaneRows(p, { firstMatch: true, resetAnomaly: true });
  }

  function stepLogAnomaly(p, dir) {
    ensurePaneState(p);
    const n = (p.anomalies || []).length;
    if (!n) return;
    let idx;
    if (dir === "first") idx = 0;
    else if (p.anomalyIdx < 0 || p.anomalyIdx >= n) idx = dir === "prev" ? n - 1 : 0;
    else idx = (p.anomalyIdx + (dir === "prev" ? -1 : 1) + n) % n;
    p.anomalyIdx = idx;
    applyRowHighlights(p);
    updatePaneChrome(p);
    scrollToLine(p, p.anomalies[idx], true);
  }

  function stepLogMatch(p, delta) {
    ensurePaneState(p);
    if (!p.keyword) { focusKeywordInput(p); return; }
    const n = (p.matches || []).length;
    if (!n) { toast("当前筛选范围内没有关键词匹配", true); return; }
    if (p.kwTimer) { clearTimeout(p.kwTimer); p.kwTimer = null; }
    let idx;
    if (p.matchIdx < 0 || p.matchIdx >= n) idx = delta > 0 ? 0 : n - 1;
    else idx = (p.matchIdx + delta + n) % n;
    p.matchIdx = idx;
    applyRowHighlights(p);
    updatePaneChrome(p);
    scrollToLine(p, p.matches[idx], true);
  }

  function onKeywordInput(p, input) {
    ensurePaneState(p);
    const kw = String(input && input.value != null ? input.value : "").trim();
    if (p.kwTimer) { clearTimeout(p.kwTimer); p.kwTimer = null; }
    if (kw === p.keyword) return;
    p.keyword = kw;
    rebuildPaneRows(p, { firstMatch: true, resetAnomaly: false });
    if (kw && p.matches.length) {
      p.kwTimer = setTimeout(() => {
        p.kwTimer = null;
        if (!state.logPanes.includes(p) || p.keyword !== kw || p.matchIdx < 0) return;
        const lineIdx = p.matches[p.matchIdx];
        if (lineIdx != null) scrollToLine(p, lineIdx, true);
      }, LOG_KW_JUMP_DELAY);
    }
  }

  function clearKeyword(p, input) {
    ensurePaneState(p);
    if (p.kwTimer) { clearTimeout(p.kwTimer); p.kwTimer = null; }
    p.keyword = "";
    if (input) input.value = "";
    rebuildPaneRows(p, { firstMatch: false, resetAnomaly: false });
  }

  function jumpToLatest(p) {
    ensurePaneState(p);
    const box = boxOf(p);
    if (!box) return;
    p.stick = true;
    clearPendingNew(p);
    box.scrollTop = box.scrollHeight;
    p.stick = isLogNearBottom(box);
  }

  function fallbackCopyText(text) {
    try {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.setAttribute("readonly", "");
      ta.style.position = "fixed";
      ta.style.left = "-9999px";
      ta.style.top = "0";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      const sel = typeof document.getSelection === "function" ? document.getSelection() : null;
      const prev = sel && sel.rangeCount > 0 ? sel.getRangeAt(0) : null;
      ta.select();
      try { ta.setSelectionRange(0, ta.value.length); } catch (e) {}
      const ok = typeof document.execCommand === "function" ? document.execCommand("copy") : false;
      if (ta.parentNode) ta.parentNode.removeChild(ta);
      if (prev && sel) { try { sel.removeAllRanges(); sel.addRange(prev); } catch (e) {} }
      return !!ok;
    } catch (e) { return false; }
  }

  async function copyLogPane(p) {
    ensurePaneState(p);
    const lines = (p.lines || []).filter(l => linePassesFilter(levelOf(l), p.filter));
    if (!lines.length) { toast("当前没有可复制的日志内容", true); return; }
    const text = lines.join("\n");
    let ok = false;
    try {
      if (typeof navigator !== "undefined" && navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
        await navigator.clipboard.writeText(text);
        ok = true;
      }
    } catch (e) { ok = false; }
    if (!ok) ok = fallbackCopyText(text);
    if (ok) {
      toast("已复制 " + lines.length + " 行日志" + (p.filter !== "all" ? "（当前筛选结果）" : ""));
    } else {
      toast("复制失败：浏览器未允许访问剪贴板，请手动选择日志文本复制", true);
    }
  }

  /* ------------------------------ 区域增删 / 来源同步 ------------------------------ */

  function closeLogPane(id) {
    if ((state.logPanes || []).length <= 1) { toast("至少保留一个日志区域", true); return; }
    const p = state.logPanes.find(x => String(x.id) === String(id));
    if (!p) return;
    invalidatePaneRequest(p);
    clearPaneTimers(p);
    state.logPanes = state.logPanes.filter(x => String(x.id) !== String(id));
    persistLogPanes();
    renderLogPaneShells();
  }

  function syncLogSelect() {
    const rooms = state.rooms || [];
    const assignedRoom = ensureLogPanes();
    let changed = !!assignedRoom;
    let needLoad = !!assignedRoom;
    state.logPanes.forEach(p => {
      if (p.source === "room" && !p.roomId) {
        const room = rooms[0];
        if (room) { p.roomId = String(room.id); changed = true; needLoad = true; }
      }
      if (p.source === "room" && p.roomId && state.roomsLoaded && !rooms.some(r => String(r.id) === String(p.roomId))) {
        invalidatePaneRequest(p);
        clearPaneTimers(p);
        p.source = "app";
        p.roomId = "";
        p.lines = [];
        p.truncated = false;
        p.age_s = null;
        p.error = "";
        p.stick = true;
        p.filter = "all";
        p.keyword = "";
        p.matches = [];
        p.matchIdx = -1;
        p.anomalies = [];
        p.anomalyIdx = -1;
        p.pendingNew = 0;
        p.noticeText = "";
        p.noticeKind = "";
        p.counts = emptyCounts();
        changed = true;
        needLoad = true;
      }
    });
    if (roomsSig() !== lastRoomsSig) changed = true;
    const wrap = $("#logPanes");
    if (state.view === "logs" && wrap && wrap.children.length !== state.logPanes.length) changed = true;
    if (!changed) return;
    persistLogPanes();
    renderLogPaneShells();
    if (needLoad && state.view === "logs") {
      state.logPanes.forEach(p => {
        if (p.loading) return;
        if (p.source === "room" && !p.roomId) return;
        loadLogPane(p, { toastError: false });
      });
    }
  }

  /* ------------------------------ 事件绑定 ------------------------------ */

  function initLogEvents() {
    ensureEnhanceBar();
    ensureLogPanes();
    syncEnhanceControls();
    updateLogAutoHint();
    const logPanesEl = $("#logPanes");
    if (logPanesEl) {
      const paneFromEvent = e => {
        const paneEl = e.target && e.target.closest ? e.target.closest(".log-pane[data-pane-id]") : null;
        if (!paneEl) return null;
        return (state.logPanes || []).find(p => String(p.id) === String(paneEl.dataset.paneId)) || null;
      };

      logPanesEl.addEventListener("change", e => {
        const t = e.target;
        const p = paneFromEvent(e);
        if (!p || !t || !t.dataset) return;
        const field = t.dataset.logField || "";
        if (field === "source") {
          const src = t.value || "app";
          resetPaneForSource(p, src, "");
          if (src === "room") {
            const room = (state.rooms || [])[0];
            p.roomId = room ? String(room.id) : "";
          }
          persistLogPanes();
          renderLogPaneShells();
          loadLogPane(p, { toastError: true });
        } else if (field === "room") {
          resetPaneForSource(p, "room", t.value || "");
          persistLogPanes();
          paintLogPane(p);
          loadLogPane(p, { toastError: true });
        }
      });

      logPanesEl.addEventListener("input", e => {
        const t = e.target;
        if (!t || !t.matches || !t.matches("[data-log-keyword]")) return;
        const p = paneFromEvent(e);
        if (p) onKeywordInput(p, t);
      });

      logPanesEl.addEventListener("keydown", e => {
        const t = e.target;
        if (!t || !t.matches || !t.matches("[data-log-keyword]")) return;
        if (e.isComposing) return;
        const p = paneFromEvent(e);
        if (!p) return;
        if (e.key === "Enter") {
          e.preventDefault();
          stepLogMatch(p, e.shiftKey ? -1 : 1);
        } else if (e.key === "Escape") {
          e.preventDefault();
          clearKeyword(p, t);
        }
      });

      logPanesEl.addEventListener("click", e => {
        const t = e.target;
        if (!t || !t.closest) return;
        const p = paneFromEvent(e);
        if (!p) return;
        const close = t.closest("[data-log-pane-close]");
        if (close) { closeLogPane(close.dataset.logPaneClose); return; }
        const filterBtn = t.closest("[data-log-filter]");
        if (filterBtn) { setLogFilter(p, filterBtn.dataset.logFilter); return; }
        const anomalyBtn = t.closest("[data-log-anomaly]");
        if (anomalyBtn) { stepLogAnomaly(p, anomalyBtn.dataset.logAnomaly); return; }
        const matchBtn = t.closest("[data-log-match]");
        if (matchBtn) { stepLogMatch(p, matchBtn.dataset.logMatch === "prev" ? -1 : 1); return; }
        const copyBtn = t.closest("[data-log-copy]");
        if (copyBtn) { copyLogPane(p); return; }
        const jumpBtn = t.closest("[data-log-new-jump]");
        if (jumpBtn) { jumpToLatest(p); return; }
      });

      logPanesEl.addEventListener("scroll", e => {
        const box = e.target;
        if (!box || !box.matches || !box.matches("[data-log-pane-box]")) return;
        const p = paneByBox(box);
        if (!p) return;
        const near = isLogNearBottom(box);
        p.stick = near;
        if (near && p.pendingNew) clearPendingNew(p);
      }, true);
    }

    const bar = $("#logEnhanceBar");
    if (bar) {
      bar.addEventListener("change", e => {
        const t = e.target;
        if (!t) return;
        if (t.matches && t.matches("[data-log-refresh]")) setLogRefreshSecs(t.value);
        else if (t.matches && t.matches("[data-log-wrap]")) setLogWrap(t.checked);
      });
    }

    const btnLogAddPane = $("#btnLogAddPane");
    if (btnLogAddPane) btnLogAddPane.addEventListener("click", async () => {
      ensureLogPanes();
      if (state.logPanes.length >= LOG_MAX_PANES) { toast("最多同时显示 " + LOG_MAX_PANES + " 个日志区域", true); return; }
      const p = createLogPane("app");
      ensureLogPanes();
      state.logPanes.push(p);
      persistLogPanes();
      renderLogPaneShells();
      await loadLogPane(p, { toastError: true });
    });
    const btnLogRefreshAll = $("#btnLogRefreshAll");
    if (btnLogRefreshAll) btnLogRefreshAll.addEventListener("click", async function () {
      if (this.disabled) return;
      this.disabled = true;
      const old = this.textContent;
      this.textContent = "刷新中…";
      try { await loadLogs({ manual: true, toastError: true }); }
      finally { if (this.isConnected) { this.disabled = false; this.textContent = old; } }
    });
  }

  /* ------------------------------ 轮询生命周期（供 app.js 调用） ------------------------------ */

  function startPolling() {
    syncEnhanceControls();
    updateLogAutoHint();
    syncLogTimer();
  }
  function tick() {
    if (!pollingWanted()) return;
    loadLogs({ toastError: false });
  }
  function onEnterLogs() {
    ensureEnhanceBar();
    syncEnhanceControls();
    /* 进入日志页时回到最新位置并恢复跟随（与原有进入即看最新一致）。 */
    (state.logPanes || []).forEach(p => {
      const box = boxOf(p);
      if (!box) return;
      p.stick = true;
      box.scrollTop = box.scrollHeight;
      if (p.pendingNew) clearPendingNew(p);
    });
    syncLogTimer();
  }
  function onLeaveLogs() {
    clearLogTimer();
  }
  function onVisibilityChange() {
    syncLogTimer();
    if (pollingWanted()) loadLogs({ toastError: false });
  }

  return {
    ensureLogPanes,
    syncLogSelect,
    loadLogs,
    updateLogAutoHint,
    initLogEvents,
    startPolling,
    tick,
    onEnterLogs,
    onLeaveLogs,
    onVisibilityChange,
  };
}
