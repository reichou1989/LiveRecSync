<script setup>
import { computed, onMounted } from 'vue'
import { state, loadSessions } from '../store'
import { url } from '../api'

const sessions = computed(() => state.sessions)

function fmtTime(ts) {
  return ts ? new Date(ts * 1000).toLocaleString() : '—'
}
function fmtSize(n) {
  if (!n) return '—'
  const u = ['B', 'KB', 'MB', 'GB']
  let i = 0
  while (n >= 1024 && i < u.length - 1) {
    n /= 1024
    i++
  }
  return n.toFixed(n < 10 ? 1 : 0) + ' ' + u[i]
}
function fmtDuration(s) {
  if (!s) return '—'
  const m = Math.floor(s / 60)
  return m + ' 分 ' + (s % 60) + ' 秒'
}
function statusText(s) {
  return s.state === 'recording' ? '录制中' : '已结束'
}
function platformName(id) {
  const p = state.platforms.find((x) => x.id === id)
  return p ? p.name : id
}
function fileName(p) {
  return String(p || '').replace(/\\/g, '/').split('/').pop()
}
function openFile(f) {
  window.open(url('api/files/' + f.id + '/download'), '_blank')
}

onMounted(loadSessions)
</script>

<template>
  <div class="card">
    <div class="row" style="margin-bottom: 12px">
      <h2 style="margin: 0">录像记录</h2>
      <span class="grow"></span>
      <button class="btn" @click="loadSessions">刷新</button>
    </div>

    <div v-if="!sessions.length" class="empty">还没有录制记录。</div>
    <div v-else>
      <div v-for="s in sessions" :key="s.id" class="card" style="margin-bottom: 10px">
        <div class="row">
          <strong>{{ s.anchor_name }}</strong>
          <span class="tag">{{ platformName(s.platform) }}</span>
          <span class="tag" :class="s.state === 'recording' ? 'ok' : ''">{{ statusText(s) }}</span>
          <span class="grow"></span>
          <span class="hint">{{ fmtTime(s.started_at) }} → {{ s.ended_at ? fmtTime(s.ended_at) : '进行中' }}</span>
          <span class="hint">{{ fmtSize(s.bytes) }}</span>
        </div>
        <div v-if="s.note" class="hint warn" style="margin-top: 4px">{{ s.note }}</div>

        <div class="table-wrap" v-if="s.files.length" style="margin-top: 8px">
          <table class="grid">
            <thead>
              <tr><th>文件</th><th>时间</th><th>时长</th><th>大小</th><th style="width: 80px"></th></tr>
            </thead>
            <tbody>
              <tr v-for="f in s.files" :key="f.id">
                <td class="mono">{{ fileName(f.path) }}</td>
                <td>{{ fmtTime(f.start_at) }} → {{ fmtTime(f.end_at) }}</td>
                <td>{{ fmtDuration(f.duration) }}</td>
                <td>{{ fmtSize(f.size) }}</td>
                <td><button class="btn small" @click="openFile(f)">下载</button></td>
              </tr>
            </tbody>
          </table>
        </div>
        <div v-else class="hint" style="margin-top: 6px">
          暂无完成的文件（分段录像每满一个分段时长才会生成一个 MP4）
        </div>
      </div>
    </div>
  </div>
</template>
