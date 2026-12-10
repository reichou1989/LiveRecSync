import { reactive } from 'vue'
import { get } from './api'

export const state = reactive({
  status: null,
  settings: null,
  platforms: [],
  storage: {},
  hasProxy: false,
  deps: null,
  media: null,
  vps: [],
  remoteTasks: [],
  sessions: [],
  rooms: [],
  ready: { settings: false, rooms: false },
  error: ''
})

export async function loadStatus() {
  try {
    state.status = await get('api/status')
  } catch (e) {
    state.status = null
  }
}

export async function loadSettings() {
  try {
    const d = await get('api/settings')
    state.settings = d.settings
    state.platforms = d.platforms || []
    state.storage = d.storage || {}
    state.hasProxy = !!d.has_proxy
    state.ready.settings = true
  } catch (e) {
    state.error = e.message
  }
}

export async function loadRooms() {
  try {
    state.rooms = await get('api/rooms')
    state.ready.rooms = true
  } catch (e) {
    state.error = e.message
  }
}

export async function loadDeps() {
  try {
    state.deps = await get('api/deps')
  } catch (e) {
    /* keep the previous state */
  }
}

export async function loadSessions() {
  try {
    state.sessions = await get('api/sessions?limit=60')
  } catch (e) {
    state.error = e.message
  }
}

export async function loadVPS() {
  try {
    state.vps = await get('api/vps')
  } catch (e) {
    state.vps = []
  }
}

export async function loadRemoteTasks() {
  try {
    state.remoteTasks = await get('api/remote')
  } catch (e) {
    state.remoteTasks = []
  }
}

export async function loadMedia() {
  try {
    state.media = await get('api/media')
  } catch (e) {
    state.media = null
  }
}

export async function loadAll() {
  await Promise.all([loadStatus(), loadSettings(), loadRooms(), loadDeps(), loadSessions(), loadMedia(), loadVPS(), loadRemoteTasks()])
}
