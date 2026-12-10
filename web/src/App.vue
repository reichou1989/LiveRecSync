<script setup>
import { ref, computed, onMounted, provide } from 'vue'
import { state, loadAll, loadStatus, loadSessions, loadVPS } from './store'
import logoUrl from './assets/logo.png'
import Overview from './pages/Overview.vue'
import Rooms from './pages/Rooms.vue'
import Sessions from './pages/Sessions.vue'
import Vps from './pages/Vps.vue'
import Settings from './pages/Settings.vue'

const tab = ref('overview')
const pages = { overview: Overview, rooms: Rooms, vps: Vps, sessions: Sessions, settings: Settings }
const current = computed(() => pages[tab.value])

const toast = ref('')
let toastTimer = 0
function notify(msg) {
  toast.value = String(msg || '')
  clearTimeout(toastTimer)
  toastTimer = setTimeout(() => (toast.value = ''), 3000)
}
provide('notify', notify)
provide('go', (t) => (tab.value = t))

onMounted(async () => {
  await loadAll()
  setInterval(loadStatus, 5000)
  setInterval(loadSessions, 10000)
  setInterval(loadVPS, 5000)
})
</script>

<template>
  <header class="top">
    <div class="top-inner">
      <div class="brand">
        <img class="logo-img" :src="logoUrl" alt="直播录传" />
        <h1>直播录传</h1>
        <span class="pill" v-if="state.status">v{{ state.status.version }}</span>
      </div>
      <nav class="tabs">
        <div class="tab" :class="{ active: tab === 'overview' }" @click="tab = 'overview'">概览</div>
        <div class="tab" :class="{ active: tab === 'rooms' }" @click="tab = 'rooms'">直播间</div>
        <div class="tab" :class="{ active: tab === 'vps' }" @click="tab = 'vps'">远程主机</div>
        <div class="tab" :class="{ active: tab === 'sessions' }" @click="state.sessions && (tab = 'sessions')">录像</div>
        <div class="tab" :class="{ active: tab === 'settings' }" @click="tab = 'settings'">设置</div>
      </nav>
      <span class="grow"></span>
      <span class="pill" :class="state.status ? 'ok' : 'bad'">{{ state.status ? '运行中' : '连接中' }}</span>
      <span class="hint" v-if="state.status">
        {{ state.status.username || '本机直连' }}<template v-if="state.status.is_admin === 'true'">（管理员）</template>
      </span>
    </div>
  </header>

  <div class="app">
    <KeepAlive>
      <component :is="current" />
    </KeepAlive>
    <div class="toast" v-if="toast">{{ toast }}</div>
  </div>
</template>
