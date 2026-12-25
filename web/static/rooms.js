/* 直播间卡片：状态归一、提示浮层与渲染（原生 ES 模块） */
export function createRoomsUi(env) {
  const {
    state, $, esc, setHtml, platformLabel, roomName, safeImgUrl, qualityOptionsHtml,
    STATUS_TEXT, STATUS_CLASS, LIVE_STATUSES, ALERT_STATUSES, QUALITY_CODES, PLATFORMS,
  } = env;

  function rawRoomStatus(r) {
    if (r.enabled === true && (r.remote_phase === "recording" || r.remote_recording === true)) return "recording";
    // `status` / `remote_phase` are authoritative. The legacy `stopping` boolean
    // alone must not mask a newer terminal state (for example an already finalized
    // natural end followed by an `offline` platform result).
    if (r.status === "stopping" || r.remote_phase === "stopping" || r.remote_phase === "draining") {
      return "stopping";
    }
    if (r.enabled === false) {
      const st = String(r.status || "pending");
      if (st === "resolving") return "resolving";
      if (LIVE_STATUSES.has(st) || st === "offline" || st === "error") {
        const until = Number(r.disabled_badge_until) > 0
          ? Number(r.disabled_badge_until)
          : (Number(r.last_checked_at) > 0 ? Number(r.last_checked_at) + 1800 : 0);
        if (until > Date.now() / 1000) return st;
      }
      return "disabled";
    }
    // Remote tasks are authoritative: if an active remote recording exists, the room is
    // recording even while the worker performs a light platform refresh.
    if (r.remote_recording === true || r.remote_phase === "recording") return "recording";
    const st = String(r.status || "pending");
    return st || "pending";
  }

  function roomStatus(r) {
    if (!state.roomStableStatus) state.roomStableStatus = {};
    const raw = rawRoomStatus(r);
    const key = String(r && r.id);
    if (raw === "resolving") {
      // Background platform resolution is an internal transient state. Keep showing the last
      // stable badge instead of flashing "解析中" on the card.
      const prev = key && state.roomStableStatus[key];
      if (r.enabled === false) {
        return prev && !["recording", "stopping", "resolving", "pending"].includes(prev) ? prev : "disabled";
      }
      return prev && prev !== "resolving" ? prev : "pending";
    }
    if (raw !== "resolving") state.roomStableStatus[key] = raw;
    return raw;
  }

  function filteredRooms() {
    const f = state.roomFilter, p = state.roomPlatform, m = state.roomMode;
    const list = (state.rooms || []).filter(r => {
      if (p && String(r.platform || "") !== p) return false;
      if (m && String(r.record_mode || "local") !== m) return false;
      if (!f) return true;
      const st = roomStatus(r);
      if (f === "recording") return st === "recording" || st === "reconnecting";
      if (f === "error") return ALERT_STATUSES.has(st);
      if (f === "live") return LIVE_STATUSES.has(st);
      return st === f;
    });
    // Default card order: recording -> not live/waiting -> abnormal -> paused.
    const tier = r => {
      const st = roomStatus(r);
      if (st === "recording" || st === "reconnecting") return 0;
      if (st === "disabled") return 3;
      if (ALERT_STATUSES.has(st)) return 2;
      return 1;
    };
    return list.slice().sort((a, b) => {
      const d = tier(a) - tier(b);
      if (d !== 0) return d;
      return (Number(a.id) || 0) - (Number(b.id) || 0);
    });
  }

  function syncPlatformFilter() {
    const sel = $("#roomPlatform");
    if (!sel) return;
    let plats = (state.platforms && state.platforms.length ? state.platforms.slice() : PLATFORMS.map(p => ({ id: p.id, label: p.label })));
    (state.rooms || []).forEach(r => {
      const pid = String(r.platform || "");
      if (pid && !plats.some(p => p.id === pid)) plats.push({ id: pid, label: platformLabel(pid) });
    });
    const sig = plats.map(p => p.id + "=" + p.label).join("\u0001");
    if (sig !== state.platSig) {
      state.platSig = sig;
      setHtml(sel, '<option value="">全部平台</option>' + plats.map(p => (
        '<option value="' + esc(p.id) + '">' + esc(p.label) + "</option>"
      )).join(""));
    }
    if (state.roomPlatform && !plats.some(p => p.id === state.roomPlatform)) state.roomPlatform = "";
    if (sel.value !== state.roomPlatform) sel.value = state.roomPlatform || "";
  }

  function roomCardHtml(r) {
    const id = String(r.id);
    const st = roomStatus(r);
    const enabled = r.enabled !== false;
    const busy = state.roomBusy.has(id);
    const plat = platformLabel(r.platform);
    const alias = String(r.alias || "").trim();
    const anchor = String(r.anchor_name || "").trim();
    const name = roomName(r);
    const subParts = [plat];
    if (alias && anchor && anchor !== alias) subParts.push(anchor);
    const rawTitle = String(r.title || "").trim();
    const title = String(r.title_display || rawTitle || "").trim();
    const titleTranslated = !!(title && rawTitle && title !== rawTitle);
    const titlePending = !titleTranslated && !!r.title_translating;
    const coverSrc = String(r.cover_display_url || r.cover_url || "").trim();
    const cover = safeImgUrl(coverSrc);
    const coverExtracted = r.cover_source === "extracted" && !!cover;
    const url = String(r.input_url || "").trim();
    const notice = String(r.notice || "").trim();
    const err = String(r.last_error || "").trim();
    const errorCode = r.error_code != null && r.error_code !== "" ? String(r.error_code) : "";
    const quality = QUALITY_CODES.indexOf(r.quality) >= 0 ? r.quality : "origin";
    const recordMode = r.record_mode === "remote" ? "remote" : "local";
    const modeLabel = recordMode === "remote" ? "远程录制" : "本地录制";
    const remoteRight = recordMode !== "remote" ? "" :
      (r.local_fallback_active ? "本机兜底" :
        (r.remote_host_name && r.remote_phase === "recording" ? String(r.remote_host_name) : ""));
    const dis = busy ? " disabled" : "";
    const badgeClass = STATUS_CLASS[st] || "unknown";
    const badgeText = STATUS_TEXT[st] || "未知";
    const detailParts = [];
    const seenKeys = new Set();
    const addPart = (text, prefix) => {
      const value = String(text == null ? "" : text).trim();
      if (!value) return;
      const key = value.replace(/^提示：/, "");
      if (seenKeys.has(key)) return;
      seenKeys.add(key);
      detailParts.push(prefix && !value.startsWith("提示：") ? "提示：" + value : value);
    };
    if (st === "stopping" && !enabled) {
      addPart("正在停止远程录制并拉回剩余切片", true);
    }
    if (notice) addPart(notice, true);
    if (err) addPart(err, false);
    if (errorCode) addPart("错误代码：" + errorCode, false);
    const detailText = detailParts.join("\n");
    const statusPopover = detailText ? '<div class="room-status-popover" role="tooltip">' + esc(detailText) + "</div>" : "";

    const checkBtn = '<button class="btn sm room-action-check" type="button" data-act="check"' + dis +
      ' title="' + (enabled ? "立即检测开播状态" : "启用已关闭：执行一次性检测，不录制；结果角标保留 30 分钟") + '">立即检测</button>';
    const delBtn = '<button class="btn sm ghost danger room-action-delete" type="button" data-act="delete"' + dis + ' title="删除直播间配置（不删除已录文件）">删除</button>';

    return '<article class="room-card' + (enabled ? "" : " off") + (st === "recording" ? " recording" : (st === "stopping" ? " stopping" : "")) + (busy ? " busy" : "") + '" data-room-id="' + esc(id) + '">' +
      '<div class="room-cover">' +
        '<span class="room-cover-ph">' + esc(plat || "直播") + "</span>" +
        (cover ? '<img class="room-img' + (coverExtracted ? " extracted" : "") + '" src="' + esc(cover) + '" alt="" loading="lazy" referrerpolicy="no-referrer">' : "") +
        '<span class="badge ' + esc(badgeClass) + '"' + (detailText ? ' data-room-status-tip tabindex="0" aria-describedby="roomStatusTip" aria-expanded="false" aria-label="' + esc(badgeText + "：" + detailText) + '"' : ' aria-label="' + esc(badgeText) + '"') + '>' + esc(badgeText) + "</span>" +
        statusPopover +
        (plat ? '<span class="room-plat">' + esc(plat) + "</span>" : "") +
        '<span class="room-mode-tag ' + recordMode + '">' + esc(modeLabel) + "</span>" +
        (remoteRight ? '<span class="room-remote-tag' + (r.local_fallback_active ? " fallback" : "") + '" title="' + esc(remoteRight) + '">' + esc(remoteRight) + "</span>" : "") +
      "</div>" +
      '<div class="room-body">' +
        '<div class="room-title" title="' + esc(name) + '">' + esc(name) + "</div>" +
        '<div class="room-sub muted">' + esc(subParts.filter(Boolean).join(" · ") || "—") + "</div>" +
        '<div class="room-stream' + (title ? "" : " empty") + '"' + (title ? ' title="' + esc(titleTranslated ? "中文译文：" + title + "\n原文：" + rawTitle : title) + '"' : "") + ">" +
          esc(title || "暂无直播标题") +
          (titleTranslated ? ' <span class="title-zh-tag" title="中文译文；鼠标悬停查看原文">译</span>' : "") +
          (titlePending ? ' <span class="title-translating">翻译中…</span>' : "") +
        "</div>" +
        '<div class="room-url" title="' + esc(url) + '">' + esc(url || "—") + "</div>" +
        '<div class="room-controls">' +
          '<select class="roomQuality" data-role="quality" aria-label="录制画质" title="录制画质"' + dis + ">" + qualityOptionsHtml(quality) + "</select>" +
          '<label class="switch" title="' + (enabled ? "关闭后立即停止当前录制，并停止检测与自动录制" : "开启自动检测与开播自动录制") + '"><input type="checkbox" class="roomEnabled" data-role="enabled" aria-label="启用值守"' + (enabled ? " checked" : "") + dis + '><span class="track"></span><span class="switch-label">' + (enabled ? "启用" : "暂停") + "</span></label>" +
          '<span class="fill"></span>' +
          checkBtn + delBtn +
        "</div>" +
      "</div>" +
    "</article>";
  }

  function renderRooms(force) {
    const grid = $("#roomGrid");
    if (!grid) return;
    const total = (state.rooms || []).length;
    const list = filteredRooms();
    const empty = $("#roomEmpty");
    if (empty) {
      empty.textContent = total && !list.length ? "没有符合筛选条件的直播间" : "还没有直播间，点击右上角“添加直播间”开始";
      empty.style.display = list.length ? "none" : "block";
    }
    const count = $("#roomCount");
    if (count) count.textContent = total ? (list.length === total ? "共 " + total + " 个" : "共 " + total + " 个 · 显示 " + list.length + " 个") : "";
    const html = list.map(roomCardHtml).join("");
    /* 焦点还在卡片里时先不重建（避免打断画质下拉 / 开关）；失焦后自动补渲染 */
    if (!force && grid.contains(document.activeElement)) { state.roomsPending = true; return; }
    state.roomsPending = false;
    setHtml(grid, html);
  }

  return { roomStatus, filteredRooms, syncPlatformFilter, roomCardHtml, renderRooms };
}
