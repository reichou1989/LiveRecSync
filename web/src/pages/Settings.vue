<script setup>
import { ref, computed, watch, onMounted, inject } from 'vue'
import { TrimApp } from '../vendor/trim-web-app.esm.js'
import { put, post, get } from '../api'
import { state, loadSettings, loadDeps } from '../store'

const notify = inject('notify')
const section = ref('recording')
const groups = [
  { id: 'recording', name: '录制' },
  { id: 'network', name: '网络' },
  { id: 'platforms', name: '账号' },
  { id: 'system', name: '系统' }
]

const form = ref(null)
const proxyInput = ref('')
const saving = ref(false)

const ytdlp = computed(() => state.deps?.ytdlp || null)
const hysteria = computed(() => state.deps?.hysteria || '')
const hysteriaUpdate = computed(() => {
  const norm = (v) => (v || '').replace(/^app\//, '')
  const cur = norm(state.deps?.hysteria)
  const latest = norm(state.deps?.hysteria_latest)
  return !!(cur && latest && cur !== latest)
})

watch(
  () => state.settings,
  (v) => {
    if (v) form.value = JSON.parse(JSON.stringify(v))
  },
  { immediate: true }
)

let sdk = null
try {
  sdk = new TrimApp()
} catch (e) {
  sdk = null
}

function resetForm() {
  if (state.settings) form.value = JSON.parse(JSON.stringify(state.settings))
  proxyInput.value = ''
}

async function save() {
  if (!form.value) return
  saving.value = true
  try {
    if (form.value.multiline_enabled) {
      if (!Array.isArray(form.value.lines) || form.value.lines.length < 2) {
        form.value.lines = [{ host: '', ip: '' }, { host: '', ip: '' }]
      }
      form.value.lines = form.value.lines.map((l) => ({ host: (l.host || '').trim(), ip: (l.ip || '').trim() }))
    }
    const body = { settings: form.value }
    if (proxyInput.value.trim() !== '') body.proxy_url = proxyInput.value.trim()
    await put('api/settings', body)
    await loadSettings()
    proxyInput.value = ''
    notify('设置已保存')
  } catch (e) {
    notify(e.message)
  } finally {
    saving.value = false
  }
}

function pickPaths(result) {
  if (!result) return []
  const data = result.data !== undefined ? result.data : result.path
  if (typeof data === 'string') return data ? [data] : []
  if (Array.isArray(data)) return data.filter((x) => typeof x === 'string' && x)
  if (data && typeof data === 'object') {
    if (typeof data.path === 'string' && data.path) return [data.path]
    if (Array.isArray(data.paths)) return data.paths.filter((x) => typeof x === 'string' && x)
  }
  return []
}

async function pickStorage() {
  if (!sdk || sdk.isStandaloneWeb) {
    notify('目录选择需要在飞牛应用窗口中使用')
    return
  }
  const sidebarGroup = ['myFiles', 'otherShare', 'external', 'favorites']
  let res = null
  try {
    res = await sdk.pickSharedFile({
      title: '选择录像存储目录',
      okText: '确认授权',
      sidebarGroup,
      creatable: true
    })
  } catch (e) {
    res = null
  }
  let picked = pickPaths(res)
  if (!picked.length) {
    try {
      const r2 = await sdk.pickUserFile({ directory: true, title: '选择录像存储目录' })
      picked = pickPaths(r2)
      if (picked.length) res = r2
      else if (r2 && r2.code !== 0) res = r2
    } catch (e) {
      /* keep the shared result */
    }
  }
  if (picked.length) {
    form.value.storage_dir = picked[0]
    await save()
    notify('已授权并保存：' + picked[0])
  } else if (res && res.code !== 0) {
    notify((res.msg || '未完成授权') + '（错误码 ' + res.code + '）')
  }
}

async function resetStorage() {
  form.value.storage_dir = ''
  await save()
}

function sourceLabel(s) {
  if (s === 'share') return '应用共享目录（默认）'
  if (s === 'home') return '应用用户目录'
  if (s === 'settings') return '设置中指定（已授权）'
  if (s === 'dev') return '开发目录'
  return s || '—'
}

const proxyTest = ref(null)
const proxyTesting = ref(false)

const lineCount = ref(2)

watch(
  form,
  (f) => {
    if (!f) return
    if (!Array.isArray(f.lines)) f.lines = []
    if (f.multiline_enabled && f.lines.length < 2) {
      f.lines = [{ host: '', ip: '' }, { host: '', ip: '' }]
    }
    lineCount.value = Math.max(2, f.lines.length)
  },
  { deep: false }
)

watch(
  () => (form.value ? form.value.multiline_enabled : false),
  (v) => {
    if (!v || !form.value) return
    if (!Array.isArray(form.value.lines)) form.value.lines = []
    while (form.value.lines.length < 2) form.value.lines.push({ host: '', ip: '' })
    lineCount.value = Math.max(2, form.value.lines.length)
  }
)

watch(lineCount, (n) => {
  if (!form.value) return
  const lines = form.value.lines
  while (lines.length < n) lines.push({ host: '', ip: '' })
  if (lines.length > n) lines.length = n
})

async function clearProxy() {
  try {
    await put('api/settings', { settings: form.value, proxy_url: '' })
    notify('代理已清除')
    await loadSettings()
  } catch (e) {
    notify(e.message)
  }
}

async function testProxy() {
  proxyTesting.value = true
  proxyTest.value = null
  try {
    proxyTest.value = await post('api/proxy/test', { url: proxyInput.value.trim() })
  } catch (e) {
    proxyTest.value = { ok: false, error: e.message }
  } finally {
    proxyTesting.value = false
  }
}

const platDialog = ref(false)
const diagDialog = ref(false)
const diagText = ref('')
const diagBusy = ref(false)

async function diagnoseAuth() {
  diagBusy.value = true
  try {
    const d = await get('api/diagnose/auth')
    diagText.value = JSON.stringify(d, null, 2)
    diagDialog.value = true
  } catch (e) {
    notify(e.message)
  } finally {
    diagBusy.value = false
  }
}
const platEdit = ref(null)
const platForm = ref({ use_proxy: false, cookie: '', username: '', password: '' })

function openPlatform(p) {
  platEdit.value = p
  platForm.value = { use_proxy: p.use_proxy, cookie: '', username: '', password: '' }
  platDialog.value = true
}

async function savePlatform() {
  const p = platEdit.value
  const body = { use_proxy: platForm.value.use_proxy }
  if (platForm.value.cookie !== '') body.cookie = platForm.value.cookie
  if (platForm.value.username !== '') body.username = platForm.value.username
  if (platForm.value.password !== '') body.password = platForm.value.password
  try {
    await put('api/platforms/' + p.id, body)
    notify('已保存')
    platDialog.value = false
    await loadSettings()
  } catch (e) {
    notify(e.message)
  }
}

async function clearField(field) {
  const p = platEdit.value
  const body = { use_proxy: platForm.value.use_proxy }
  body[field] = ''
  try {
    await put('api/platforms/' + p.id, body)
    notify('已清除')
    platDialog.value = false
    await loadSettings()
  } catch (e) {
    notify(e.message)
  }
}

async function installYtdlp(version) {
  try {
    await post('api/deps/ytdlp/install', { version: version || '' })
    notify('开始下载 yt-dlp')
    await loadDeps()
  } catch (e) {
    notify(e.message)
  }
}

async function checkYtdlp() {
  try {
    const r = await post('api/deps/ytdlp/check', {})
    notify('最新版本：' + r.latest)
    await loadDeps()
  } catch (e) {
    notify(e.message)
  }
}

async function checkHysteria() {
  try {
    const r = await post('api/deps/hysteria/check', {})
    notify('Hysteria 最新版本：' + r.latest)
    await loadDeps()
  } catch (e) {
    notify(e.message)
  }
}

onMounted(() => {
  setInterval(() => {
    if (state.deps?.ytdlp?.busy) loadDeps()
  }, 1500)
})
</script>

<template>
  <div class="settings">
    <div class="settings-nav">
      <div
        v-for="g in groups"
        :key="g.id"
        class="item"
        :class="{ active: section === g.id }"
        @click="section = g.id"
      >
        {{ g.name }}
      </div>
    </div>

    <div class="settings-body">
      <div v-if="!form" class="card">
        <div class="skeleton" style="width: 40%"></div>
        <div class="skeleton" style="width: 70%"></div>
        <div class="skeleton" style="width: 55%"></div>
      </div>

      <template v-else>
        <div class="card" v-show="section === 'recording'">
          <h2>存储</h2>
          <table class="kv">
            <tr>
              <td class="k">录像目录</td>
              <td class="mono">{{ form.storage_dir || state.storage.dir || '—' }}</td>
            </tr>
            <tr>
              <td class="k">来源</td>
              <td>{{ form.storage_dir ? '设置中指定（已授权）' : sourceLabel(state.storage.source) }}</td>
            </tr>
          </table>
          <div class="row" style="margin-top: 14px">
            <button class="btn primary" @click="pickStorage">选择目录并授权</button>
            <button class="btn" v-if="form.storage_dir" @click="resetStorage">恢复默认目录</button>
            <button class="btn small" :disabled="diagBusy" @click="diagnoseAuth">诊断授权</button>
          </div>
          <div v-if="state.storage.authorized && state.storage.authorized.length" class="field" style="margin-top: 16px">
            <label>已授权目录（飞牛应用设置里授权的）</label>
            <div class="row">
              <button
                v-for="p in state.storage.authorized"
                :key="p"
                class="btn small"
                :class="{ primary: form.storage_dir === p }"
                @click="form.storage_dir = p"
              >
                {{ p }}
              </button>
            </div>
            <div class="hint">选中后点“保存设置”生效；默认使用应用共享目录。</div>
          </div>
          <div class="hint" style="margin-top: 8px">
            选择后飞牛会把该目录授权给应用；应用会在其中创建 <span class="mono">LiveVod</span>（成品）和
            <span class="mono">LiveTemp</span>（临时文件）。
          </div>
        </div>

        <div class="card" v-show="section === 'recording'">
          <h2>录制</h2>
          <div class="grid3">
            <div class="field">
              <label>大文件分段（分钟）</label>
              <input type="number" v-model.number="form.segment_minutes" min="10" max="360" />
            </div>
            <div class="field">
              <label>断流判定（分钟）</label>
              <input type="number" v-model.number="form.gap_minutes" min="1" max="60" />
              <div class="hint">超过这个时长才算下播</div>
            </div>
            <div class="field">
              <label>开播检查间隔（秒）</label>
              <input type="number" v-model.number="form.check_seconds" min="30" max="600" />
            </div>
            <div class="field">
              <label>连续失败暂停（次）</label>
              <input type="number" v-model.number="form.pause_failures" min="3" max="50" />
            </div>
            <div class="field">
              <label>日志保留（天）</label>
              <input type="number" v-model.number="form.log_retention_days" min="1" max="365" />
            </div>
          </div>
          <div class="hint" style="margin-top: 10px">
            ffmpeg：
            <span v-if="state.media?.ok" class="ok">{{ state.media.version }}</span>
            <span v-else class="bad">未找到，无法录制</span>
          </div>
        </div>

        <div class="card" v-show="section === 'network'">
          <h2>网络 · SOCKS5 代理</h2>
          <div class="field">
            <label>代理地址（只用于获取直播流地址）</label>
            <div class="input-row">
              <input
                type="password"
                v-model="proxyInput"
                :placeholder="state.hasProxy ? '已设置，留空表示不修改' : 'socks5h://用户:密码@主机:端口'"
              />
              <button class="btn small" :disabled="proxyTesting" @click="testProxy">{{ proxyTesting ? '测试中…' : '测试' }}</button>
              <button v-if="state.hasProxy" class="btn small" @click="clearProxy">清除</button>
            </div>
            <div v-if="proxyTest" class="hint" :class="proxyTest.ok ? 'ok' : 'bad'" style="margin-top: 6px">
              <template v-if="proxyTest.ok">可用 · 出口 IP {{ proxyTest.exit_ip }} · {{ proxyTest.http_ms }} ms</template>
              <template v-else>{{ proxyTest.error }}</template>
            </div>
            <div class="hint">哪些平台走代理，在“账号”里按平台设置</div>
          </div>
        </div>

        <div class="card" v-show="section === 'network'">
          <h2>网络 · 回传</h2>
          <label class="switch">
            <input type="checkbox" v-model="form.return_enabled" />
            <span class="track"></span>
            <span class="hint">{{ form.return_enabled ? '已开启' : '未开启' }}</span>
          </label>

          <template v-if="form.return_enabled">
            <div class="grid2" style="margin-top: 14px">
              <div class="field">
                <label>回传限速（Mbps，0 = 不限）</label>
                <input type="number" v-model.number="form.bandwidth_mbps" min="0" max="200" />
                <div class="hint">Brutal 拥塞控制按这个速率从 VPS 发送</div>
              </div>
              <div class="field">
                <label>回传端口（UDP）</label>
                <input type="number" v-model.number="form.udp_port" min="1024" max="65535" />
                <div class="hint">修改后需重启应用，路由器映射要同步修改</div>
              </div>
            </div>

            <label class="switch" style="margin-top: 4px">
              <input type="checkbox" v-model="form.multiline_enabled" />
              <span class="track"></span>
              <span class="hint">{{ form.multiline_enabled ? '多线路回传已开启' : '单线路回传' }}</span>
            </label>

            <template v-if="form.multiline_enabled">
              <div class="field" style="max-width: 240px; margin-top: 14px">
                <label>线路数量</label>
                <select v-model.number="lineCount">
                  <option :value="2">2 条</option>
                  <option :value="3">3 条</option>
                  <option :value="4">4 条</option>
                </select>
              </div>
              <div v-for="(line, i) in form.lines" :key="i" class="grid2">
                <div class="field">
                  <label>线路 {{ i + 1 }} 域名</label>
                  <input type="text" v-model="line.host" :placeholder="'ddns' + (i + 1) + '.example.com'" />
                </div>
                <div class="field">
                  <label>线路 {{ i + 1 }} IP（可选）</label>
                  <input type="text" v-model="line.ip" placeholder="公网 IP" />
                </div>
              </div>
            </template>

            <div class="hint" style="margin-top: 6px">VPS 接入时使用（M2）</div>
          </template>
        </div>

        <div class="card" v-show="section === 'platforms'">
          <h2>账号</h2>
          <div class="table-wrap">
            <table class="grid">
              <thead>
                <tr><th>平台</th><th>走代理</th><th>Cookie</th><th>账号密码</th><th style="width: 90px">操作</th></tr>
              </thead>
              <tbody>
                <tr v-for="p in state.platforms" :key="p.id">
                  <td>{{ p.name }}</td>
                  <td><span class="tag" :class="p.use_proxy ? 'ok' : ''">{{ p.use_proxy ? '是' : '否' }}</span></td>
                  <td><span class="tag" :class="p.has_cookie ? 'ok' : ''">{{ p.has_cookie ? '已设置' : '未设置' }}</span></td>
                  <td>
                    <span v-if="!p.supports_login" class="tag">—</span>
                    <span v-else class="tag" :class="p.has_login ? 'ok' : ''">{{ p.has_login ? '已设置' : '未设置' }}</span>
                  </td>
                  <td><button class="btn small" @click="openPlatform(p)">设置</button></td>
                </tr>
              </tbody>
            </table>
          </div>
          <div class="hint" style="margin-top: 8px">
            Cookie 与账号密码加密保存在 NAS 上，不会发送给 VPS。SOOP 可以只填账号密码，程序自动登录取 Cookie。
          </div>
        </div>

        <div class="card" v-show="section === 'system'">
          <h2>依赖与更新</h2>
          <h3>yt-dlp</h3>
          <table class="kv">
            <tr>
              <td class="k">状态</td>
              <td>
                <span v-if="ytdlp?.installed" class="tag ok">已安装 {{ ytdlp.version }}</span>
                <span v-else class="tag bad">未安装</span>
              </td>
            </tr>
            <tr>
              <td class="k">最新版本</td>
              <td>
                {{ ytdlp?.latest || '未检查' }}
                <span v-if="ytdlp?.update_available" class="tag warn">（有新版本）</span>
              </td>
            </tr>
            <tr><td class="k">路径</td><td class="mono">{{ ytdlp?.path || '—' }}</td></tr>
          </table>
          <div v-if="ytdlp?.busy" style="margin-top: 12px">
            <div class="progress"><div class="bar" :style="{ width: (ytdlp.progress || 0) + '%' }"></div></div>
            <div class="hint" style="margin-top: 6px">下载中 {{ ytdlp.progress || 0 }}%</div>
          </div>
          <div v-if="ytdlp?.error" class="hint bad" style="margin-top: 8px">{{ ytdlp.error }}</div>
          <div class="row" style="margin-top: 14px">
            <button class="btn primary" :disabled="ytdlp?.busy" @click="installYtdlp('')">
              {{ ytdlp?.installed ? '更新到最新版' : '下载安装' }}
            </button>
            <button class="btn" :disabled="ytdlp?.busy" @click="checkYtdlp">检查更新</button>
          </div>
          <div class="hint" style="margin-top: 8px">
            从 GitHub 官方发布下载，校验 SHA-256 后启用，不随应用包分发。
          </div>

          <h3 style="margin-top: 24px">Hysteria 2 核心</h3>
          <table class="kv">
            <tr><td class="k">内置版本</td><td>{{ hysteria || '—' }}</td></tr>
            <tr>
              <td class="k">最新版本</td>
              <td>
                {{ state.deps?.hysteria_latest || '未检查' }}
                <span v-if="hysteriaUpdate" class="tag warn">（有新版本）</span>
              </td>
            </tr>
            <tr>
              <td class="k">说明</td>
              <td class="hint">
                核心库编译在程序内，不能像 yt-dlp 那样运行时替换；有新版本时随应用更新提供，NAS 与 VPS 会自动保持一致。
              </td>
            </tr>
          </table>
          <div class="row" style="margin-top: 12px">
            <button class="btn" @click="checkHysteria">检查 Hysteria 更新</button>
          </div>
        </div>

        <div class="section-actions" v-if="['recording', 'network'].includes(section)">
          <button class="btn" @click="resetForm">重置</button>
          <button class="btn primary" :disabled="saving" @click="save">保存设置</button>
        </div>
      </template>
    </div>
  </div>

  <div class="dialog-backdrop" v-if="diagDialog" @click.self="diagDialog = false">
    <div class="dialog" style="max-width: 720px">
      <h3>授权诊断</h3>
      <pre class="mono" style="max-height: 60vh; overflow: auto; background: var(--bg); padding: 12px; border-radius: 10px">{{ diagText }}</pre>
      <div class="actions">
        <button class="btn" @click="diagDialog = false">关闭</button>
      </div>
    </div>
  </div>

  <div class="dialog-backdrop" v-if="platDialog" @click.self="platDialog = false">
    <div class="dialog">
      <h3>{{ platEdit?.name }}</h3>

      <div class="field">
        <label>取流地址时走代理</label>
        <label class="switch">
          <input type="checkbox" v-model="platForm.use_proxy" />
          <span class="track"></span>
          <span class="hint">{{ platForm.use_proxy ? '走代理' : '直连' }}</span>
        </label>
      </div>

      <div class="field">
        <label>Cookie</label>
        <textarea
          v-model="platForm.cookie"
          :placeholder="platEdit?.has_cookie ? '已设置，留空表示不修改' : '粘贴浏览器里的 Cookie'"
        ></textarea>
        <div class="hint" v-if="platEdit?.has_cookie">
          <a href="#" @click.prevent="clearField('cookie')">清除已保存的 Cookie</a>
        </div>
      </div>

      <template v-if="platEdit?.supports_login">
        <div class="grid2">
          <div class="field">
            <label>账号</label>
            <input type="text" v-model="platForm.username" :placeholder="platEdit?.has_login ? '已设置，留空不修改' : ''" autocomplete="off" />
          </div>
          <div class="field">
            <label>密码</label>
            <input type="password" v-model="platForm.password" :placeholder="platEdit?.has_login ? '已设置，留空不修改' : ''" autocomplete="new-password" />
          </div>
        </div>
        <div class="hint" v-if="platEdit?.has_login" style="margin-top: -6px">
          <a href="#" @click.prevent="clearField('username')">清除已保存的账号密码</a>
        </div>
      </template>

      <div class="actions">
        <button class="btn" @click="platDialog = false">取消</button>
        <button class="btn primary" @click="savePlatform">保存</button>
      </div>
    </div>
  </div>
</template>
