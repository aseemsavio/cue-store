export const IMPERSONATE_KEY = 'cue_store_impersonate_user_id'

export type Impersonating = {
  actor_id: string
  actor_email: string
  target_user_id: string
  target_email: string
}

export type Whoami = {
  user_id: string
  actor_id: string
  oidc_sub: string
  email: string
  display_name: string | null
  tenant_id: string
  is_admin: boolean
  can_impersonate: boolean
  permissions: string[]
  via: string
  impersonating: Impersonating | null
  impersonating_email: string | null
}

export type AdminUser = {
  id: string
  email: string
  display_name: string | null
  oidc_sub: string
  tenant_id: string
  is_admin: boolean
  created_at: string
}

export type StorageStats = {
  memories: number
  kinds: {
    fact: number
    preference: number
    event: number
    skill: number
    note: number
  }
  relations: number
  entities: number
  documents: number
  versions: number
  chunks: number
  vectors: number
}

export class ApiError extends Error {
  status: number
  body: Record<string, unknown> | null

  constructor(message: string, status: number, body: Record<string, unknown> | null) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.body = body
  }
}

let refreshing: Promise<boolean> | null = null

async function tryRefresh(): Promise<boolean> {
  if (!refreshing) {
    refreshing = fetch('/auth/refresh', { method: 'POST', credentials: 'include' })
      .then((r) => r.ok)
      .catch(() => false)
      .finally(() => {
        refreshing = null
      })
  }
  return refreshing
}

type ReqInit = RequestInit & { skipRefresh?: boolean }

async function req<T>(path: string, init?: ReqInit, retried = false): Promise<T> {
  const headers: Record<string, string> = { Accept: 'application/json' }
  if (init?.body !== undefined) headers['Content-Type'] = 'application/json'
  const imp = sessionStorage.getItem(IMPERSONATE_KEY)
  if (imp) headers['X-Impersonate-User-Id'] = imp
  const { skipRefresh, ...fetchInit } = init || {}
  const response = await fetch(path, {
    credentials: 'include',
    ...fetchInit,
    headers: { ...headers, ...((fetchInit.headers as Record<string, string>) || {}) },
  })

  if (response.status === 401 && !retried && !skipRefresh && !path.startsWith('/auth/')) {
    const ok = await tryRefresh()
    if (ok) return req<T>(path, init, true)
  }

  const text = await response.text()
  let parsed: unknown = null
  if (text) {
    try {
      parsed = JSON.parse(text)
    } catch {
      parsed = { error: text }
    }
  }
  if (!response.ok) {
    const body = (parsed && typeof parsed === 'object' ? parsed : null) as Record<string, unknown> | null
    const message =
      (typeof body?.error_description === 'string' && body.error_description) ||
      (typeof body?.error === 'string' && body.error) ||
      `Request failed (${response.status})`
    if (response.status === 401) {
      window.dispatchEvent(new CustomEvent('cue-store:unauthorized'))
    }
    throw new ApiError(message, response.status, body)
  }
  return parsed as T
}

function qs(params: Record<string, string | number | undefined | null>): string {
  const sp = new URLSearchParams()
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null && v !== '') sp.set(k, String(v))
  }
  const s = sp.toString()
  return s ? `?${s}` : ''
}

export const api = {
  whoami: () => req<Whoami>('/v1/whoami'),
  version: () => req<{ version: string; repo?: string; git_sha?: string }>('/version'),
  logout: () => req<void>('/auth/logout', { method: 'POST', skipRefresh: true }),
  stats: () => req<StorageStats>('/v1/stats'),
  adminUsers: (q: string) => req<{ users: AdminUser[] }>(`/v1/admin/users${qs({ q })}`),
}

export function initials(email: string, displayName?: string | null): string {
  const src = (displayName || email || '?').trim()
  const parts = src.split(/[\s@._-]+/).filter(Boolean)
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase()
  return src.slice(0, 2).toUpperCase()
}
