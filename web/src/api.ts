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

export type Space = {
  id: string
  name: string
  description: string | null
  is_default: boolean
  created_at: string
  updated_at: string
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

export type MemoryKind = 'fact' | 'preference' | 'event' | 'skill' | 'note'

export type ValidityWindow = {
  from: string
  to: string | null
  as_of: string
  is_valid: boolean
}

export type QueryMemory = {
  id: string
  kind: MemoryKind
  text: string
  valid: ValidityWindow
  superseded_by: string | null
  source: string | null
  created_at: string
  valid_from: string
  valid_to: string | null
  supersedes_id: string | null
  score: number
}

export type QueryChunk = {
  id: string
  chunk_id: string
  document_id: string
  doc_id: string
  version_id: string
  version: number
  chunk_no: number
  section: string | null
  title: string
  text: string
  valid_from: string
  valid_to: string | null
  score: number
}

export type QueryResponse = {
  query: string | null
  as_of: string
  limit: number
  token_budget: number
  estimated_tokens: number
  degraded: boolean
  truncated: boolean
  next_cursor: string | null
  memories?: QueryMemory[]
  chunks?: QueryChunk[]
}

export type DocumentSummary = {
  id: string
  title: string
  mime: string
  current_version: number
  created_at: string
  valid_from: string
  valid_to: string | null
  updated_at: string
}

export type DocumentDetail = {
  id: string
  title: string
  mime: string
  current_version: number
  version: number
  status: 'current' | 'historical'
  valid: ValidityWindow
  chunks: Array<{
    id: string
    chunk_no: number
    section: string | null
    text: string
    sha256: string
  }>
}

export type QueryRequest = {
  q?: string
  filters?: {
    kinds?: MemoryKind[]
    ids?: string[]
    source?: string
  }
  temporal?: { as_of?: string }
  include?: Array<'memories' | 'chunks'>
  limit?: number
  token_budget?: number
  cursor?: string
  space_id?: string
}

export type GraphEndpoint = {
  id: string | null
  name: string | null
}

export type GraphRelation = {
  id: string
  subject: GraphEndpoint
  predicate: string
  object: GraphEndpoint
  valid_from: string
  valid_to: string | null
  valid: ValidityWindow
  supersedes_id: string | null
  superseded_by: string | null
  source: string | null
  created_at: string
}

export type GraphEntity = {
  id: string
  type: string
  canonical_name: string
  display_name: string
  aliases: string[]
  created_at: string
}

export type GraphEntityDetail = GraphEntity & {
  as_of: string
  relations: GraphRelation[]
}

export type GraphTraversePath = {
  from: GraphEndpoint
  predicate: string
  to: GraphEndpoint
  memory_id: string
  kind: string | null
  source: string | null
  hops: number
  direction: string
  valid_from: string
  valid_to: string | null
}

export type GraphTraverseResponse = {
  entity: GraphEndpoint
  depth: number
  direction: string
  as_of: string
  paths: GraphTraversePath[]
}

export type GraphTraverseRequest = {
  entity: string | { id: string }
  depth?: 1 | 2
  direction?: 'in' | 'out' | 'both'
  predicate?: string
  as_of?: string
  limit?: number
  space_id?: string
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
  // Query params are encoded in insertion order; empty values are omitted.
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
  stats: (spaceId?: string) =>
    req<StorageStats>(`/v1/stats${qs({ space_id: spaceId })}`),
  spaces: () => req<{ spaces: Space[] }>('/v1/spaces'),
  createSpace: (body: { name: string; description?: string }) =>
    req<{ space: Space }>('/v1/spaces', { method: 'POST', body: JSON.stringify(body) }),
  updateSpace: (id: string, body: { name?: string; description?: string }) =>
    req<{ space: Space }>(`/v1/spaces/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(body),
    }),
  deleteSpace: (id: string) =>
    req<void>(`/v1/spaces/${encodeURIComponent(id)}`, { method: 'DELETE' }),
  adminUsers: (q: string) => req<{ users: AdminUser[] }>(`/v1/admin/users${qs({ q })}`),
  query: (body: QueryRequest) =>
    req<QueryResponse>('/v1/query', { method: 'POST', body: JSON.stringify(body) }),
  documents: (params: Record<string, string | number | undefined | null>) =>
    req<{ documents: DocumentSummary[]; next_cursor: string | null }>(
      `/v1/documents${qs(params)}`,
    ),
  document: (id: string, params: Record<string, string | number | undefined | null>) =>
    req<DocumentDetail>(`/v1/documents/${encodeURIComponent(id)}${qs(params)}`),
  graphRelations: (params: Record<string, string | number | undefined | null>) =>
    req<{ relations: GraphRelation[]; next_cursor: string | null }>(
      `/v1/graph/relations${qs(params)}`,
    ),
  graphEntities: (params: Record<string, string | number | undefined | null>) =>
    req<{ entities: GraphEntity[]; next_cursor: string | null }>(
      `/v1/graph/entities${qs(params)}`,
    ),
  graphEntity: (id: string, params: Record<string, string | number | undefined | null>) =>
    req<GraphEntityDetail>(`/v1/graph/entities/${encodeURIComponent(id)}${qs(params)}`),
  graphTraverse: (body: GraphTraverseRequest) =>
    req<GraphTraverseResponse>('/v1/graph/traverse', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
}

export function initials(email: string, displayName?: string | null): string {
  const src = (displayName || email || '?').trim()
  const parts = src.split(/[\s@._-]+/).filter(Boolean)
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase()
  return src.slice(0, 2).toUpperCase()
}
