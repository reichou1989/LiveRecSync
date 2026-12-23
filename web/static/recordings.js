/* 概览录制列表：历史聚合、状态标签与本地/远程来源徽标（原生 ES 模块） */
export function createRecordingsUi(env) {
  const {
    state, esc, fmtTime, fmtSize, fmtClock, platformLabel, findRoom, recordingName,
    safeImgUrl, recordingRelFile, recordingRelDir, REC_STATUS_TEXT, REC_STATUS_CLASS,
  } = env;

  function localDateKey(ts) {
    const n = Number(ts);
    if (!isFinite(n) || n <= 0) return "";
    const d = new Date(n * 1000);
    const p = v => String(v).padStart(2, "0");
    return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate());
  }

  function historyGroupKey(rec) {
    const room = findRoom(rec.room_id);
    const plat = String(rec.platform || (room && room.platform) || "");
    const anchor = String(rec.anchor_name || (room && room.anchor_name) || rec.display_name || recordingName(rec, room) || "").trim().toLowerCase();
    return plat + "\u0001" + anchor + "\u0001" + localDateKey(rec.started_at);
  }

  /* 历史录制展示聚合：同一平台 + 同一主播 + 同一自然日（浏览器本地日期）合并为一行。
     仅用于界面展示，底层每次录制记录与文件保持不变；播放取该组最新可播放的一次，删除会删除整组。 */
  function groupHistory(hist) {
    const map = new Map();
    (Array.isArray(hist) ? hist : []).forEach(rec => {
      const key = historyGroupKey(rec);
      let g = map.get(key);
      if (!g) {
        g = {
          key: key,
          latest: rec,
          playable: rec,
          records: [],
          ids: [],
          started_at: Number(rec.started_at) || 0,
          ended_at: Number(rec.ended_at) || 0,
          duration_sec: 0,
          size_bytes: 0,
          file_count: 0,
          date: localDateKey(rec.started_at),
          has_remote: false,
          remote_hosts: [],
          incomplete: false,
          missing_segments: [],
        };
        map.set(key, g);
      }
      g.records.push(rec);
      if (rec.source === "remote") g.has_remote = true;
      if (rec.incomplete === true) g.incomplete = true;
      if (Array.isArray(rec.missing_segments)) rec.missing_segments.forEach(s => { if (g.missing_segments.indexOf(s) < 0) g.missing_segments.push(s); });
      if (Array.isArray(rec.remote_hosts)) rec.remote_hosts.forEach(h => { if (h && g.remote_hosts.indexOf(h) < 0) g.remote_hosts.push(String(h)); });
      g.ids.push(String(rec.id));
      const st = Number(rec.started_at) || 0;
      if (st > 0 && (!g.started_at || st < g.started_at)) g.started_at = st;
      const en = Number(rec.ended_at) || 0;
      if (en > g.ended_at) g.ended_at = en;
      g.duration_sec += Number(rec.duration_sec) > 0 ? Number(rec.duration_sec) : 0;
      g.size_bytes += Number(rec.size_bytes) > 0 ? Number(rec.size_bytes) : 0;
      const filesN = Array.isArray(rec.files) && rec.files.length ? rec.files.length : (recordingRelFile(rec) ? 1 : 0);
      g.file_count += filesN;
      if (recordingRelFile(rec)) {
        if (!g.playable || String(g.playable.id) === String(g.latest.id)) g.playable = rec;
      }
    });
    return Array.from(map.values());
  }

  function historyGroupForRecording(id) {
    const hist = (state.health && Array.isArray(state.health.history)) ? state.health.history : [];
    const groups = groupHistory(hist);
    return groups.find(g => g.ids.indexOf(String(id)) >= 0) || null;
  }

  function recItemHtml(rec, active, group) {
    const id = String(rec.id == null ? "" : rec.id);
    const groupInfo = (!active && group) ? group : null;
    const startedAt = groupInfo ? groupInfo.started_at : rec.started_at;
    const durationSec = groupInfo ? groupInfo.duration_sec : rec.duration_sec;
    const sizeBytes = groupInfo ? groupInfo.size_bytes : rec.size_bytes;
    const fileCount = groupInfo ? groupInfo.file_count : 0;
    const room = findRoom(rec.room_id);
    const plat = String(rec.platform || (room && room.platform) || "");
    const platText = platformLabel(plat);
    const name = recordingName(rec, room);
    const anchor = String(rec.anchor_name || (room && room.anchor_name) || "").trim();
    const rawTitle = String(rec.title || (room && room.title) || "").trim();
    const roomDisplayTitle = room && room.title_display && (!rawTitle || String(room.title || "").trim() === rawTitle) ? String(room.title_display || "").trim() : "";
    const title = String(roomDisplayTitle || rec.title_translated || rawTitle).trim();
    const titleTranslated = !!(title && rawTitle && title !== rawTitle);
    const cover = safeImgUrl(room && (room.cover_display_url || room.cover_url));
    const status = String(rec.status || (active ? "recording" : ""));
    const badgeClass = REC_STATUS_CLASS[status] || "unknown";
    const badgeText = REC_STATUS_TEXT[status] || (status || "未知");
    const isRemote = rec.source === "remote" || !!(groupInfo && groupInfo.has_remote);
    const sourceBadge = isRemote
      ? '<span class="badge source-remote" title="' + esc(remoteHosts(rec, groupInfo).length ? "远程录制主机：" + remoteHosts(rec, groupInfo).join("、") : "远程录制") + '">远程</span>'
      : '<span class="badge source-local" title="本机录制">本地</span>';
    const incomplete = rec.incomplete === true || !!(groupInfo && groupInfo.incomplete);
    const missingSeqs = Array.isArray(rec.missing_segments) ? rec.missing_segments : (groupInfo && Array.isArray(groupInfo.missing_segments) ? groupInfo.missing_segments : []);
    const durNum = Number(durationSec);
    const durBase = isFinite(durNum) && durNum > 0 ? Math.floor(durNum) : 0;
    const durHtml = active
      ? '<span class="meta-dur" data-live-dur data-dur-base="' + durBase + '">' + esc(fmtClock(durBase)) + "</span>"
      : '<span class="meta-dur">' + esc(fmtClock(durBase)) + "</span>";
    const busy = !active && state.recBusy.has(id);
    let actions = "";
    if (!active) {
      const playableRec = groupInfo && groupInfo.playable ? groupInfo.playable : rec;
      const playId = String(playableRec.id);
      const canPlay = !!recordingRelFile(playableRec);
      const canDir = recordingRelDir(rec) !== null;
      actions = '<div class="hist-actions">' +
        (canPlay ? '<button class="btn sm ghost" type="button" data-rec-act="play" data-id="' + esc(playId) + '"' + (busy ? " disabled" : "") + ' title="在浏览器中播放该组最新一条 MP4">播放</button>' : "") +
        (canDir ? '<button class="btn sm ghost" type="button" data-rec-act="dir" data-id="' + esc(id) + '"' + (busy ? " disabled" : "") + ' title="在「视频」页打开所在目录">打开目录</button>' : "") +
        '<button class="btn sm ghost danger" type="button" data-rec-act="delete" data-id="' + esc(id) + '"' + (busy ? " disabled" : "") + ' title="' + (groupInfo && groupInfo.ids.length > 1 ? "删除当天该主播的全部录制记录及文件" : "删除录像记录及由应用管理的文件") + '">删除</button>' +
        "</div>";
    }
    const anchorLine = anchor && anchor !== name ? "<span>主播 " + esc(anchor) + "</span>" : "";
    return '<article class="hist-item rec-item" data-rec-id="' + esc(id) + '">' +
      '<div class="hist-thumb"><span class="hist-thumb-ph">' + esc(platText) + "</span>" +
      (cover ? '<img class="hist-thumb-img" src="' + esc(cover) + '" alt="" loading="lazy" referrerpolicy="no-referrer">' : "") +
      "</div>" +
      '<div class="hist-body">' +
        '<div class="hist-head">' +
          '<div class="hist-title">' +
            '<span class="hist-anchor" title="' + esc(name) + '">' + esc(name) + "</span>" +
            '<span class="hist-platform">' + esc(platText) + "</span>" +
            sourceBadge +
            (incomplete ? '<span class="badge failed" title="录像不完整' + (missingSeqs.length ? "，缺失片段：" + esc(missingSeqs.join("、")) : "") + '">不完整</span>' : "") +
            '<span class="badge ' + esc(badgeClass) + '">' + esc(badgeText) + "</span>" +
          "</div>" + actions +
        "</div>" +
        (title ? '<div class="hist-stream" title="' + esc(titleTranslated ? "原文：" + rawTitle : title) + '">' + esc(title) + (titleTranslated ? ' <span class="title-zh-tag" title="中文译文">译</span>' : "") + "</div>" : "") +
        '<div class="hist-meta">' +
          "<span>开始 " + esc(fmtTime(startedAt)) + "</span>" +
          "<span>时长 " + durHtml + "</span>" +
          "<span>大小 " + esc(fmtSize(sizeBytes)) + "</span>" +
          (groupInfo ? '<span class="hist-files" title="该主播当天共 ' + esc(String(groupInfo.ids.length)) + ' 次录制，合计 ' + esc(String(fileCount)) + ' 个文件">共 ' + esc(String(fileCount)) + " 个文件</span>" : "") +
          anchorLine +
        "</div>" +
        (rec.error ? '<div class="room-err">' + esc(rec.error) + "</div>" : "") +
      "</div>" +
    "</article>";
  }

  function remoteHosts(rec, groupInfo) {
    return Array.isArray(rec.remote_hosts) ? rec.remote_hosts : (groupInfo && groupInfo.remote_hosts ? groupInfo.remote_hosts : []);
  }

  return { groupHistory, historyGroupForRecording, recItemHtml };
}
