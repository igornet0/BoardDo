const API_BASE = import.meta.env.VITE_API_BASE ?? ''
const TOKEN_STORAGE_KEY = 'boarddo_api_token'

/**
 * API token sent as `Authorization: Bearer <token>`.
 *
 * Resolution order:
 * 1. `?token=…` in the page URL (stored in localStorage and removed from the
 *    address bar so it does not leak into history/referrers);
 * 2. `VITE_BOARDDO_API_TOKEN` (build-time, for local dev);
 * 3. localStorage value saved earlier.
 */
export function getApiToken(): string | null {
  try {
    const params = new URLSearchParams(window.location.search)
    const fromQuery = params.get('token')
    if (fromQuery) {
      window.localStorage.setItem(TOKEN_STORAGE_KEY, fromQuery)
      params.delete('token')
      const query = params.toString()
      const next = `${window.location.pathname}${query ? `?${query}` : ''}${window.location.hash}`
      window.history.replaceState(null, '', next)
      return fromQuery
    }
    const stored = window.localStorage.getItem(TOKEN_STORAGE_KEY)
    if (stored) return stored
  } catch {
    /* storage unavailable (private mode) */
  }
  const env = import.meta.env.VITE_BOARDDO_API_TOKEN
  return typeof env === 'string' && env.trim() ? env.trim() : null
}

/** Persist (or clear) the API token at runtime. */
export function setApiToken(token: string | null): void {
  try {
    if (token && token.trim()) {
      window.localStorage.setItem(TOKEN_STORAGE_KEY, token.trim())
    } else {
      window.localStorage.removeItem(TOKEN_STORAGE_KEY)
    }
  } catch {
    /* ignore */
  }
}

export class ApiError extends Error {
  status: number
  /** Parsed JSON error body (`{ error, kind, details }`) when the server sent one. */
  body?: Record<string, unknown>

  constructor(message: string, status: number, body?: Record<string, unknown>) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.body = body
  }
}

export async function request<T>(
  path: string,
  init?: RequestInit,
): Promise<T> {
  const token = getApiToken()
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    ...((init?.headers as Record<string, string> | undefined) ?? {}),
  }
  if (token) {
    headers.Authorization = `Bearer ${token}`
  }
  const res = await fetch(`${API_BASE}${path}`, {
    ...init,
    headers,
  })

  if (!res.ok) {
    const text = await res.text()
    let body: Record<string, unknown> | undefined
    if (text.trim().startsWith('{')) {
      try {
        body = JSON.parse(text) as Record<string, unknown>
      } catch {
        body = undefined
      }
    }
    const message = typeof body?.error === 'string' ? body.error : text || res.statusText
    throw new ApiError(message, res.status, body)
  }

  if (res.status === 204) {
    return undefined as T
  }

  return res.json() as Promise<T>
}

/** Append the API token to a WebSocket URL as `?token=…` when present. */
export function withWsToken(url: string): string {
  const token = getApiToken()
  if (!token) return url
  const sep = url.includes('?') ? '&' : '?'
  return `${url}${sep}token=${encodeURIComponent(token)}`
}

export function wsUrl(): string {
  const base = import.meta.env.VITE_WS_URL
  if (base) return withWsToken(base)
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  return withWsToken(`${proto}//${window.location.host}/ws`)
}

export function telegramWsUrl(): string {
  const base = import.meta.env.VITE_TELEGRAM_WS_URL
  if (base) return withWsToken(base)
  const root = wsUrl()
  if (root.endsWith('/ws')) return `${root}/telegram`
  return `${root.replace(/\/$/, '')}/ws/telegram`
}
