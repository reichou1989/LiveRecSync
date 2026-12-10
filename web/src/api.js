const API_ROOT = new URL('./', document.baseURI)

async function request(path, options = {}) {
  const url = new URL(path.replace(/^\//, ''), API_ROOT)
  const res = await fetch(url, {
    headers: { 'Content-Type': 'application/json' },
    ...options
  })
  let data = null
  try {
    data = await res.json()
  } catch (e) {
    data = null
  }
  if (!res.ok) {
    throw new Error((data && data.error) || `HTTP ${res.status}`)
  }
  return data
}

export const get = (path) => request(path)
export const url = (path) => new URL(path.replace(/^\//, ''), API_ROOT).href
export const post = (path, body) => request(path, { method: 'POST', body: JSON.stringify(body) })
export const put = (path, body) => request(path, { method: 'PUT', body: JSON.stringify(body) })
export const del = (path) => request(path, { method: 'DELETE' })
