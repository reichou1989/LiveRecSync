<script setup>
import { ref, computed, inject, onMounted, onUnmounted } from 'vue'
import { post, put, del } from '../api'
import { state, loadRooms } from '../store'

const notify = inject('notify')
const rooms = computed(() => state.rooms)
const platforms = computed(() => state.platforms)

const dialog = ref(false)
const editing = ref(null)
const form = ref({ url: '', anchor_name: '', mode: 'local', priority: 3, note: '', enabled: true })
const parsed = ref(null)
const busy = ref(false)

function openAdd() {
  editing.value = null
  form.value = { url: '', anchor_name: '', mode: 'local', priority: 3, note: '', enabled: true }
  parsed.value = null
  dialog.value = true
}

function openEdit(r) {
  editing.value = r
  form.value = { url: r.url, anchor_name: r.anchor_name, mode: r.mode, priority: r.priority, note: r.note, enabled: r.enabled }
  parsed.value = null
  dialog.value = true
}

async function parseUrl() {
  busy.value = true
  try {
    parsed.value = await post('api/rooms/parse', { url: form.value.url })
    if (parsed.value.resolve?.anchor && !form.value.anchor_name) {
      form.value.anchor_name = parsed.value.resolve.anchor
    }
  } catch (e) {
    parsed.value = null
    notify(e.message)
  } finally {
    busy.value = false
  }
}

async function save() {
  busy.value = true
  try {
    if (editing.value) {
      await put('api/rooms/' + editing.value.id, {
        anchor_name: form.value.anchor_name,
        mode: form.value.mode,
        priority: form.value.priority,
        enabled: form.value.enabled,
        note: form.value.note
      })
      notify('已保存')
    } else {
      const res = await post('api/rooms', {
        url: form.value.url,
        mode: form.value.mode,
        priority: form.value.priority,
        note: form.value.note,
        anchor_name: form.value.anchor_name
      })
      notify('已添加：' + (res.room?.anchor_name || ''))
    }
    dialog.value = false
    await loadRooms()
  } catch (e) {
    notify(e.message)
  } finally {
    busy.value = false
  }
}

async function check(r) {
  try {
    const res = await post('api/rooms/' + r.id + '/check', {})
    const live = res.resolve?.live
    let msg = `${r.anchor_name}：${live ? '正在直播' : '未开播'}`
    if (res.resolve?.error) msg += `（${res.resolve.error}）`
    notify(msg)
    await loadRooms()
  } catch (e) {
    notify(e.message)
  }
}

async function start(r) {
  try {
    const res = await post('api/rooms/' + r.id + '/start', {})
    notify('开始录制（会话 ' + res.session_id + '）')
    await loadRooms()
  } catch (e) {
    notify(e.message)
  }
}

async function stop(r) {
  try {
    await post('api/rooms/' + r.id + '/stop', {})
    notify('已停止录制')
    await loadRooms()
  } catch (e) {
    notify(e.message)
  }
}

async function toggle(r) {
  try {
    await put('api/rooms/' + r.id, {
      anchor_name: r.anchor_name,
      mode: r.mode,
      priority: r.priority,
      enabled: !r.enabled,
      note: r.note
    })
    await loadRooms()
  } catch (e) {
    notify(e.message)
  }
}

async function remove(r) {
  if (!confirm(`删除直播间“${r.anchor_name}”？录像文件不会被删除。`)) return
  try {
    await del('api/rooms/' + r.id)
    notify('已删除')
    await loadRooms()
  } catch (e) {
    notify(e.message)
  }
}

function platformName(id) {
  const p = platforms.value.find((x) => x.id === id)
  return p ? p.name : id
}

let timer = 0
onMounted(() => {
  timer = setInterval(loadRooms, 3000)
})
onUnmounted(() => clearInterval(timer))
</script>

<template>
  <div class="card">
    <div class="row" style="margin-bottom: 12px">
      <h2 style="margin: 0">直播间</h2>
      <span class="grow"></span>
      <button class="btn" @click="loadRooms">刷新</button>
      <button class="btn primary" @click="openAdd">添加直播间</button>
    </div>

    <div class="table-wrap" v-if="rooms.length">
      <table class="grid">
        <thead>
          <tr>
            <th>主播</th><th>平台</th><th>房间 ID</th><th>位置</th><th>优先级</th><th>状态</th><th style="width: 260px">操作</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="r in rooms" :key="r.id">
            <td>{{ r.anchor_name }}</td>
            <td>{{ platformName(r.platform) }}</td>
            <td class="mono">{{ r.room_id }}</td>
            <td>{{ r.mode === 'remote' ? '远程主机' : 'NAS 本地' }}</td>
            <td>{{ r.priority }}</td>
            <td>
              <span class="tag" :class="r.recording ? 'ok' : (r.live ? 'warn' : '')">
                {{ r.starting ? '启动中' : (r.recording ? '录制中' : (r.remote ? '远程录制中' : (r.enabled ? (r.live ? '开播' : '未开播') : '已停用'))) }}
              </span>
              <span v-if="r.start_error" class="tag bad" :title="r.start_error">（{{ r.start_error }}）</span>
            </td>
            <td>
              <button v-if="r.recording || r.remote" class="btn small" @click="stop(r)">停止录制</button>
              <button v-else class="btn small" :disabled="r.starting" @click="start(r)">{{ r.starting ? '启动中…' : '开始录制' }}</button>
              <button class="btn small" @click="check(r)">检查</button>
              <button class="btn small" @click="openEdit(r)">编辑</button>
              <button class="btn small" @click="toggle(r)">{{ r.enabled ? '停用' : '启用' }}</button>
              <button class="btn small danger" @click="remove(r)">删除</button>
            </td>
          </tr>
        </tbody>
      </table>
    </div>
    <div v-else class="empty">还没有直播间。点右上角“添加直播间”，粘贴直播链接即可。</div>
  </div>

  <div class="dialog-backdrop" v-if="dialog" @click.self="dialog = false">
    <div class="dialog">
      <h3>{{ editing ? '编辑直播间' : '添加直播间' }}</h3>

      <template v-if="!editing">
        <div class="field">
          <label>直播间链接</label>
          <div class="row">
            <input type="text" v-model="form.url" placeholder="例如 https://play.sooplive.com/xxx 或 https://www.pandalive.co.kr/play/xxx" @keyup.enter="parseUrl" />
            <button class="btn" :disabled="busy || !form.url" @click="parseUrl">解析</button>
          </div>
          <div class="hint">支持 B站、抖音、虎牙、斗鱼、YouTube、Twitch、SOOP、PandaTV</div>
        </div>
        <div v-if="parsed" class="field">
          <label>解析结果</label>
          <div class="hint">
            {{ parsed.platform_name }} · 房间 {{ parsed.room_id }} ·
            <span v-if="parsed.resolve?.error" class="warn">{{ parsed.resolve.error }}</span>
            <span v-else>{{ parsed.resolve?.live ? '正在直播' : '未开播' }}</span>
          </div>
        </div>
      </template>

      <div class="field" v-if="editing">
        <label>链接</label>
        <div class="mono">{{ form.url }}</div>
      </div>

      <div class="field">
        <label>主播名称</label>
        <input type="text" v-model="form.anchor_name" placeholder="留空则使用解析到的名称" />
        <div class="hint">这个名称用于文件夹命名，之后可以在列表里修改</div>
      </div>

      <div class="grid2">
        <div class="field">
          <label>录制位置</label>
          <select v-model="form.mode">
            <option value="local">NAS 本地</option>
            <option value="remote">远程主机</option>
          </select>
        </div>
        <div class="field">
          <label>优先级</label>
          <select v-model.number="form.priority">
            <option :value="1">1（最高）</option>
            <option :value="2">2</option>
            <option :value="3">3</option>
            <option :value="4">4</option>
            <option :value="5">5（最低）</option>
          </select>
        </div>
      </div>

      <div class="field">
        <label>备注</label>
        <input type="text" v-model="form.note" placeholder="可选" />
      </div>

      <div class="field" v-if="editing">
        <label>启用</label>
        <label class="switch">
          <input type="checkbox" v-model="form.enabled" />
          <span class="track"></span>
          <span class="hint">{{ form.enabled ? '启用中' : '已停用' }}</span>
        </label>
      </div>

      <div class="actions">
        <button class="btn" @click="dialog = false">取消</button>
        <button class="btn primary" :disabled="busy || (!editing && !form.url)" @click="save">保存</button>
      </div>
    </div>
  </div>
</template>
