<script setup>
import { computed, inject } from 'vue'
import { state } from '../store'

const go = inject('go')
const rooms = computed(() => state.rooms)
const status = computed(() => state.status)
const ytdlp = computed(() => state.deps?.ytdlp || null)
const ytdlpMissing = computed(() => !(ytdlp.value && ytdlp.value.installed))

function platformName(id) {
  const p = state.platforms.find((x) => x.id === id)
  return p ? p.name : id
}

function fmtUptime(s) {
  s = s || 0
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (d) return `${d} 天 ${h} 小时`
  if (h) return `${h} 小时 ${m} 分`
  return `${m} 分 ${s % 60} 秒`
}
</script>

<template>
  <div class="banner" v-if="ytdlpMissing">
    <span class="warn">尚未安装 yt-dlp，无法解析直播地址。</span>
    <span class="grow"></span>
    <button class="btn small primary" @click="go('settings')">去安装</button>
  </div>

  <div class="cards">
    <div class="stat">
      <div class="label">服务</div>
      <div class="value">{{ status ? '运行中' : '连接中' }}</div>
      <div class="sub">v{{ status?.version }} · {{ status?.arch }}</div>
    </div>
    <div class="stat">
      <div class="label">回传端口</div>
      <div class="value" :class="status?.udp?.ok ? 'ok' : 'bad'">UDP {{ status?.udp?.port }}</div>
      <div class="sub">{{ status?.udp?.ok ? '监听正常' : (status?.udp?.err || '未监听') }}</div>
    </div>
    <div class="stat">
      <div class="label">直播间</div>
      <div class="value">{{ rooms.length }}</div>
      <div class="sub">启用 {{ rooms.filter((r) => r.enabled).length }}</div>
    </div>
    <div class="stat">
      <div class="label">录制中</div>
      <div class="value">{{ rooms.filter((r) => r.recording).length }}</div>
      <div class="sub">远程录制在 M2 接入</div>
    </div>
  </div>

  <div class="card">
    <div class="row" style="margin-bottom: 10px">
      <h2 style="margin: 0">直播间</h2>
      <span class="grow"></span>
      <button class="btn small" @click="go('rooms')">管理直播间</button>
    </div>
    <div class="table-wrap" v-if="rooms.length">
      <table class="grid">
        <thead>
          <tr><th>主播</th><th>平台</th><th>位置</th><th>优先级</th><th>状态</th></tr>
        </thead>
        <tbody>
          <tr v-for="r in rooms" :key="r.id">
            <td>{{ r.anchor_name }}</td>
            <td>{{ platformName(r.platform) }}</td>
            <td>{{ r.mode === 'remote' ? '远程 VPS' : 'NAS 本地' }}</td>
            <td>{{ r.priority }}</td>
            <td><span class="tag" :class="r.enabled ? 'ok' : ''">{{ r.enabled ? '已启用' : '已停用' }}</span></td>
          </tr>
        </tbody>
      </table>
    </div>
    <div v-else class="empty">还没有直播间，去“直播间”页面添加。</div>
  </div>

  <div class="card">
    <h2>环境</h2>
    <table class="kv">
      <tr><td class="k">运行用户</td><td>{{ status?.app_user || '—' }}</td></tr>
      <tr>
        <td class="k">进程用户</td>
        <td>
          {{ status?.proc_user || '—' }}
          <span class="hint" v-if="status">（UID {{ status.proc_uid }}）</span>
        </td>
      </tr>
      <tr><td class="k">存储目录</td><td class="mono">{{ state.storage.dir || '—' }}</td></tr>
      <tr>
        <td class="k">yt-dlp</td>
        <td>
          <span v-if="ytdlp?.installed" class="tag ok">已安装 {{ ytdlp.version }}</span>
          <span v-else class="tag bad">未安装</span>
        </td>
      </tr>
      <tr><td class="k">Hysteria 2 核心</td><td>{{ state.deps?.hysteria || '—' }}</td></tr>
      <tr><td class="k">运行时长</td><td>{{ fmtUptime(status?.uptime_sec) }}</td></tr>
    </table>
  </div>
</template>
