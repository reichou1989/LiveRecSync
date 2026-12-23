/* 日志页：真实多来源日志与多区域对比（原生 ES 模块） */
export function createLogPage(env) {
  const { state, $, esc, api, toast, fmtDur, setHtml, roomName } = env;
  let logsSeq = 0;

  const LOG_SOURCE_DEFS = [
    { value: "app", label: "应用日志" },
    { value: "translation", label: "AI 翻译日志" },
    { value: "room", label: "直播间日志" },
    { value: "remote-agent", label: "远程 Agent 日志", needsHost: true, remote: "agent" },
    { value: "remote-hysteria", label: "远程 Hysteria 日志", needsHost: true, remote: "hysteria" },
    { value: "remote-task", label: "远程任务日志", needsHost: true, remote: "task" },
    { value: "remote-net", label: "远程网络/防火墙日志", needsHost: true, remote: "net" },
    { value: "remote-audit", label: "远程销毁审计日志", needsHost: true, remote: "audit" },
    { value: "remote-local_hysteria", label: "本机 Hysteria 客户端日志", needsHost: true, remote: "local_hysteria" },
    { value: "remote-local_scheduler", label: "本机远程调度日志", needsHost: true, remote: "local_scheduler" },
    { value: "components", label: "组件更新日志", needsHost: true, remote: "components" },
  ];

  function logSourceDef(value) {
    return LOG_SOURCE_DEFS.find(d => d.value === value) || LOG_SOURCE_DEFS[0];
  }

  function createLogPane(source) {
    return {
      id: ++state.logPaneSeq,
      source: source || "app",
      hostId: "",
      roomId: "",
      taskId: "",
      lines: [],
      age_s: null,
      truncated: false,
      stick: true,
      loading: false,
      error: "",
    };
  }

  function ensureLogPanes() {
    if (!Array.isArray(state.logPanes)) state.logPanes = [];
    if (!state.logPanes.length) state.logPanes.push(createLogPane("app"));
    state.logPanes.forEach(p => {
      const def = logSourceDef(p.source);
      if (def.needsHost && !p.hostId) {
        const host = (state.remoteHosts || [])[0];
        p.hostId = host ? String(host.id) : "";
      }
      if (p.source === "room" && !p.roomId) {
        const room = (state.rooms || [])[0];
        p.roomId = room ? String(room.id) : "";
      }
    });
  }

  function isLogNearBottom(box) {
    if (!box) return true;
    return box.scrollTop + box.clientHeight >= box.scrollHeight - 24;
  }

  function updateLogAutoHint() {
    const el = $("#logAuto");
    if (!el) return;
    const n = (state.logPanes || []).length;
    el.textContent = "每 5 秒自动刷新 · 最多 4 个区域 · 当前 " + n + " 个";
  }

  function logPaneShell(p) {
    const def = logSourceDef(p.source);
    let controls = '<select data-log-field="source" aria-label="日志类型">' +
      LOG_SOURCE_DEFS.map(d => '<option value="' + esc(d.value) + '"' + (d.value === p.source ? " selected" : "") + ">" + esc(d.label) + "</option>").join("") +
      "</select>";
    if (def.needsHost) {
      const hosts = state.remoteHosts || [];
      controls += '<select data-log-field="host" aria-label="远程主机"><option value="">选择远程主机</option>' +
        hosts.map(h => '<option value="' + esc(String(h.id)) + '"' + (String(h.id) === String(p.hostId) ? " selected" : "") + ">" + esc(String(h.name || h.public_host || h.id)) + "</option>").join("") +
        "</select>";
    } else if (p.source === "room") {
      const rooms = state.rooms || [];
      controls += '<select data-log-field="room" aria-label="直播间"><option value="">选择直播间</option>' +
        rooms.map(r => '<option value="' + esc(String(r.id)) + '"' + (String(r.id) === String(p.roomId) ? " selected" : "") + ">" + esc(roomName(r)) + "</option>").join("") +
        "</select>";
    }
    if (p.source === "remote-task") {
      controls += '<input data-log-field="task" type="text" maxlength="80" placeholder="任务 ID（可选）" aria-label="任务 ID" value="' + esc(p.taskId || "") + '">';
    }
    controls += '<span class="log-pane-status" data-log-pane-status></span>';
    if ((state.logPanes || []).length > 1) {
      controls += '<button class="btn sm ghost" type="button" data-log-pane-close="' + p.id + '" title="关闭这个日志区域" aria-label="关闭这个日志区域">&times;</button>';
    }
    return '<section class="log-pane" data-pane-id="' + p.id + '">' +
      '<div class="log-pane-head">' + controls + "</div>" +
      '<div class="logbox log-pane-box" data-log-pane-box="' + p.id + '"></div>' +
      "</section>";
  }

  function paintLogPane(p) {
    const box = document.querySelector('[data-log-pane-box="' + p.id + '"]');
    if (!box) return;
    const lines = Array.isArray(p.lines) ? p.lines.slice() : [];
    if (p.truncated && lines.length) lines.unshift("[日志较大，仅显示文件尾部最近内容]");
    const html = lines.length
      ? lines.map(l => {
          const s = String(l == null ? "" : l);
          let cls = "log-line";
          if (/error|错误|Traceback|失败|fatal|panic/i.test(s)) cls += " err";
          else if (/warn|警告/i.test(s)) cls += " warn";
          return '<div class="' + cls + '">' + (esc(s) || " ") + "</div>";
        }).join("")
      : (p.error
        ? '<div class="log-line err">' + esc(p.error) + "</div>"
        : '<div class="log-line muted">' + (p.loading ? "加载中…" : "（暂无日志）") + "</div>");
    const prevTop = box.scrollTop;
    const changed = setHtml(box, html);
    if (changed) {
      if (p.stick) box.scrollTop = box.scrollHeight;
      else box.scrollTop = prevTop;
    }
    p.stick = isLogNearBottom(box);
    const status = document.querySelector('.log-pane[data-pane-id="' + p.id + '"] [data-log-pane-status]');
    if (status) {
      let text = "";
      if (p.loading) text = "加载中…";
      else if (p.error) text = "读取失败：" + p.error;
      else if (p.age_s == null) text = "已加载";
      else text = p.age_s < 0 ? "暂无日志" : ("最后写入 " + fmtDur(p.age_s) + "前");
      status.textContent = text;
      status.className = "log-pane-status" + (p.error ? " err" : "");
      status.title = text;
    }
  }

  function renderLogPaneShells() {
    const wrap = $("#logPanes");
    if (!wrap) return;
    ensureLogPanes();
    wrap.innerHTML = state.logPanes.map(logPaneShell).join("");
    state.logPanes.forEach(paintLogPane);
    updateLogAutoHint();
  }

  function syncLogSelect() {
    const rooms = state.rooms || [];
    ensureLogPanes();
    let changed = false;
    const hosts = state.remoteHosts || [];
    state.logPanes.forEach(p => {
      const def = logSourceDef(p.source);
      if (def.needsHost && p.hostId && !hosts.some(h => String(h.id) === String(p.hostId))) {
        p.hostId = hosts[0] ? String(hosts[0].id) : "";
        p.lines = [];
        changed = true;
      }
      if (p.source === "room" && p.roomId && !rooms.some(r => String(r.id) === String(p.roomId))) {
        p.source = "app";
        p.roomId = "";
        p.lines = [];
        changed = true;
      }
    });
    const wrap = $("#logPanes");
    if (state.view === "logs" && wrap && wrap.children.length !== state.logPanes.length) changed = true;
    if (changed) renderLogPaneShells();
  }

  async function loadLogPane(p, opts) {
    if (!p || p.loading) return;
    ensureLogPanes();
    const def = logSourceDef(p.source);
    let query = "";
    if (p.source === "app") {
      query = "api/logs?file=app&lines=500";
    } else if (p.source === "translation") {
      query = "api/logs?file=translation&lines=500";
    } else if (p.source === "room") {
      if (!p.roomId) { p.error = "请选择直播间"; paintLogPane(p); return; }
      query = "api/logs?file=room&room_id=" + encodeURIComponent(p.roomId) + "&lines=500";
    } else {
      if (!p.hostId) { p.error = "请选择远程主机"; paintLogPane(p); return; }
      query = "api/remote-hosts/" + encodeURIComponent(p.hostId) + "/logs?lines=500&source=" + encodeURIComponent(def.remote || "agent");
      if (p.source === "remote-task" && String(p.taskId || "").trim()) {
        query += "&task_id=" + encodeURIComponent(String(p.taskId).trim());
      }
    }
    p.loading = true;
    p.error = "";
    paintLogPane(p);
    try {
      const data = await api("GET", query, undefined, { timeoutMs: 20000 });
      if (!state.logPanes.includes(p)) return;
      p.lines = Array.isArray(data.lines) ? data.lines : [];
      p.truncated = data.truncated === true;
      p.age_s = (typeof data.age_s === "number" && isFinite(data.age_s)) ? data.age_s : null;
    } catch (e) {
      if (!state.logPanes.includes(p)) return;
      p.error = (e && e.message) ? e.message : "请求失败";
      if (opts && opts.toastError && state.logLastError !== p.error) {
        toast("日志读取失败：" + p.error, true);
        state.logLastError = p.error;
      }
    } finally {
      p.loading = false;
      if (state.logPanes.includes(p)) paintLogPane(p);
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

  function initLogEvents() {
    const logPanesEl = $("#logPanes");
    if (logPanesEl) {
      const paneFromEvent = e => {
        const paneEl = e.target && e.target.closest ? e.target.closest(".log-pane[data-pane-id]") : null;
        if (!paneEl) return null;
        return state.logPanes.find(p => String(p.id) === String(paneEl.dataset.paneId)) || null;
      };
      logPanesEl.addEventListener("change", e => {
        const p = paneFromEvent(e);
        if (!p) return;
        const field = e.target && e.target.dataset ? e.target.dataset.logField : "";
        if (field === "source") {
          p.source = e.target.value || "app";
          p.lines = []; p.error = ""; p.stick = true; p.roomId = ""; p.taskId = "";
          ensureLogPanes();
          renderLogPaneShells();
          loadLogPane(p, { toastError: true });
        } else if (field === "host") {
          p.hostId = e.target.value || "";
          p.lines = []; p.error = ""; p.stick = true;
          paintLogPane(p);
          loadLogPane(p, { toastError: true });
        } else if (field === "room") {
          p.roomId = e.target.value || "";
          p.lines = []; p.error = ""; p.stick = true;
          paintLogPane(p);
          loadLogPane(p, { toastError: true });
        } else if (field === "task") {
          p.taskId = e.target.value || "";
          p.lines = []; p.error = ""; p.stick = true;
          loadLogPane(p, { toastError: true });
        }
      });
      logPanesEl.addEventListener("input", e => {
        if (!e.target || e.target.dataset.logField !== "task") return;
        const p = paneFromEvent(e);
        if (p) p.taskId = e.target.value || "";
      });
      logPanesEl.addEventListener("click", e => {
        const close = e.target && e.target.closest ? e.target.closest("[data-log-pane-close]") : null;
        if (!close) return;
        const id = close.dataset.logPaneClose;
        if (state.logPanes.length <= 1) { toast("至少保留一个日志区域", true); return; }
        state.logPanes = state.logPanes.filter(p => String(p.id) !== String(id));
        renderLogPaneShells();
      });
      logPanesEl.addEventListener("scroll", e => {
        const box = e.target;
        if (!box || !box.matches || !box.matches("[data-log-pane-box]")) return;
        const p = state.logPanes.find(x => String(x.id) === String(box.dataset.logPaneBox));
        if (p) p.stick = isLogNearBottom(box);
      }, true);
    }
    const btnLogAddPane = $("#btnLogAddPane");
    if (btnLogAddPane) btnLogAddPane.addEventListener("click", async () => {
      ensureLogPanes();
      if (state.logPanes.length >= 4) { toast("最多同时显示 4 个日志区域", true); return; }
      const hasRemote = (state.remoteHosts || []).length > 0;
      const p = createLogPane(hasRemote ? "remote-agent" : "app");
      ensureLogPanes();
      state.logPanes.push(p);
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

  return { ensureLogPanes, syncLogSelect, loadLogs, updateLogAutoHint, initLogEvents };
}
