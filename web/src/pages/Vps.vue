<script setup>
import { computed, onMounted, ref, inject } from 'vue'
import { state, loadVPS, loadRemoteTasks } from '../store'
import { post, del } from '../api'

const notify = inject('notify')
const vps = computed(() => state.vps)
const tasks = computed(() => state.remoteTasks)

function vpsName(id) {
  const v = state.vps.find((x) => x.id === id)
  return v ? v.name : String(id)
}
function platformName(id) {
  const p = state.platforms.find((x) => x.id === id)
  return p ? p.name : id
}
function dur(ts) {
  const sec = Math.max(0, Math.floor(Date.now() / 1000 - ts))
  const h = Math.floor(sec / 3600)
  const m = Math.floor((sec % 3600) / 60)
  return (h ? h + ' 小时 ' : '') + m + ' 分'
}
async function stopTask(t) {
  try {
    await post('api/remote/stop', { task_id: t.task_id })
    notify('已停止该任务')
    await loadRemoteTasks()
    await loadVPS()
  } catch (e) {
    notify(e.message)
  }
}
const dialog = ref(false)
const form = ref({ name: '' })
const result = ref(null)
const busy = ref(false)

function fmtTime(ts) {
  return ts ? new Date(ts * 1000).toLocaleString() : '—'
}
function fmtSize(n) {
  if (!n) return '—'
  const u = ['B', 'KB', 'MB', 'GB', 'TB']
  let i = 0
  while (n >= 1024 && i < u.length - 1) {
    n /= 1024
    i++
  }
  return n.toFixed(n < 10 ? 1 : 0) + ' ' + u[i]
}
function fmtPct(n) {
  return n ? n.toFixed(0) + '%' : '—'
}
function vpsOnline(id) {
  const v = state.vps.find((x) => x.id === id)
  return !!(v && v.online)
}
function dataDown(v) {
  return !!(v.online && v.stats && v.stats.data_known && !v.stats.data_ok)
}
function downMin(ts) {
  if (!ts) return 0
  return Math.max(0, Math.floor((Date.now() / 1000 - ts) / 60))
}

async function create() {
  busy.value = true
  try {
    result.value = await post('api/vps', { name: form.value.name })
    await loadVPS()
  } catch (e) {
    notify(e.message)
  } finally {
    busy.value = false
  }
}

async function newToken(v) {
  try {
    result.value = await post('api/vps/' + v.id + '/token', {})
    dialog.value = true
    notify('已生成新的安装命令')
  } catch (e) {
    notify(e.message)
  }
}

async function copy(text) {
  try {
    await navigator.clipboard.writeText(text)
    notify('命令已复制')
  } catch (e) {
    notify('复制失败，请手动选中复制')
  }
}

async function remove(v) {
  if (!confirm(`删除远程主机「${v.name}」？删除后它的接入凭证立即失效。`)) return
  try {
    await del('api/vps/' + v.id)
    await loadVPS()
    notify('已删除')
  } catch (e) {
    notify(e.message)
  }
}

function openAdd() {
  form.value = { name: '' }
  result.value = null
  dialog.value = true
}

onMounted(() => {
  loadVPS()
  loadRemoteTasks()
  setInterval(() => {
    loadRemoteTasks()
    loadVPS()
  }, 5000)
})
</script>

<template>
  <div class="card">
    <div class="row" style="margin-bottom: 12px">
      <h2 style="margin: 0">远程主机</h2>
      <span class="grow"></span>
      <button class="btn" @click="loadVPS">刷新</button>
      <button class="btn primary" @click="openAdd">添加远程主机</button>
    </div>

    <div class="table-wrap" v-if="vps.length">
      <table class="grid">
        <thead>
          <tr>
            <th>名称</th><th>状态</th><th>版本</th><th>主机</th><th>负载</th><th>磁盘</th><th>任务</th><th>最后心跳</th><th style="width: 170px">操作</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="v in vps" :key="v.id">
            <td>{{ v.name }}</td>
            <td>
              <span class="tag" :class="v.online ? 'ok' : 'bad'">{{ v.online ? '在线' : '离线' }}</span>
              <span v-if="dataDown(v)" class="tag bad" style="margin-left: 4px">回传异常 {{ downMin(v.stats.data_ok_at) }} 分</span>
            </td>
            <td>{{ v.version || '—' }}<span class="hint" v-if="v.arch"> / {{ v.arch }}</span></td>
            <td class="mono">{{ v.hostname || '—' }}</td>
            <td>
              <span v-if="v.stats">CPU {{ fmtPct(v.stats.cpu) }} · 内存 {{ fmtPct(v.stats.mem) }}</span>
              <span v-else class="hint">—</span>
            </td>
            <td>
              <span v-if="v.stats" class="mono">{{ fmtSize(v.stats.disk_free) }} / {{ fmtSize(v.stats.disk_total) }}</span>
              <span v-else class="hint">—</span>
            </td>
            <td>{{ v.stats ? v.stats.tasks : '—' }}</td>
            <td class="hint">{{ fmtTime(v.last_seen) }}</td>
            <td>
              <button class="btn small" @click="newToken(v)">重装命令</button>
              <button class="btn small danger" @click="remove(v)">删除</button>
            </td>
          </tr>
        </tbody>
      </table>
    </div>
    <div v-else class="empty">
      还没有接入 VPS。点"添加远程主机"生成安装命令，在 VPS 上执行即可接入。
    </div>

    <div class="hint" style="margin-top: 8px">
      安装命令 30 分钟内有效、只能使用一次。远程主机程序会自动下载、注册为系统服务并连回 NAS。
    </div>
  </div>

  <div class="card">
    <h2>录制任务</h2>
    <div class="table-wrap" v-if="tasks.length">
      <table class="grid">
        <thead>
          <tr><th>远程主机</th><th>主播</th><th>平台</th><th>已录时长</th><th style="width: 90px">操作</th></tr>
        </thead>
        <tbody>
          <tr v-for="t in tasks" :key="t.task_id">
            <td>
              {{ vpsName(t.vps_id) }}
              <span v-if="!vpsOnline(t.vps_id)" class="tag bad" style="margin-left: 6px">断联中</span>
            </td>
            <td>{{ t.anchor }}</td>
            <td>{{ platformName(t.platform) }}</td>
            <td>{{ dur(t.started_at) }}</td>
            <td><button class="btn small" @click="stopTask(t)">停止</button></td>
          </tr>
        </tbody>
      </table>
    </div>
    <div v-else class="empty">当前没有远程录制任务。</div>
  </div>

  <div class="dialog-backdrop" v-if="dialog" @click.self="dialog = false">
    <div class="dialog" style="max-width: 720px">
      <h3>添加远程主机</h3>

      <template v-if="!result">
        <div class="field">
          <label>名称</label>
          <input type="text" v-model="form.name" placeholder="例如 韩国-1" @keyup.enter="create" />
          <div class="hint">名称只用于在界面上区分，可以随时改</div>
        </div>
        <div class="actions">
          <button class="btn" @click="dialog = false">取消</button>
          <button class="btn primary" :disabled="busy" @click="create">生成安装命令</button>
        </div>
      </template>

      <template v-else>
        <p class="hint" style="margin-top: 0">在远程主机上用 root 执行下面这条命令（30 分钟内有效，仅可使用一次）：</p>
        <textarea readonly :value="result.command" style="min-height: 120px"></textarea>
        <div class="row" style="margin-top: 8px">
          <button class="btn small" @click="copy(result.command)">复制命令</button>
        </div>
        <p class="hint">
          安装脚本会从 GitHub 下载程序、校验签名、注册 systemd 服务，然后用这条命令里的令牌连回 NAS。
          接入成功后这里会显示"在线"。NAS 侧的路由器/防火墙需要同时放行 <b>TCP</b> 与 <b>UDP</b> 的同一端口（默认 50506）。
        </p>
        <div class="actions">
          <button class="btn" @click="dialog = false">关闭</button>
          <button class="btn primary" @click="loadVPS">刷新状态</button>
        </div>
      </template>
    </div>
  </div>
</template>
