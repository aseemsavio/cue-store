import { useEffect, useMemo, useRef, useState } from 'react'
import type { CSSProperties, FormEvent, ReactNode } from 'react'
import { useLocation, useSearchParams } from 'react-router-dom'
import {
  ArrowRight,
  CalendarClock,
  ChevronLeft,
  ChevronRight,
  CircleAlert,
  Heart,
  Lightbulb,
  Loader2,
  RotateCcw,
  Search as SearchIcon,
  StickyNote,
  Wrench,
  X,
} from 'lucide-react'
import type { LucideIcon } from 'lucide-react'
import {
  ApiError,
  api,
  type GraphEntity,
  type GraphRelation,
  type MemoryKind,
  type QueryChunk,
  type QueryMemory,
  type QueryRequest,
  type QueryResponse,
  type Whoami,
} from './api'
import { useSpaces } from './space'

const PAGE_SIZE = 10

const KIND_MAP: Record<MemoryKind, { label: string; Icon: LucideIcon }> = {
  fact: { label: 'Fact', Icon: Lightbulb },
  preference: { label: 'Preference', Icon: Heart },
  event: { label: 'Event', Icon: CalendarClock },
  skill: { label: 'Skill', Icon: Wrench },
  note: { label: 'Note', Icon: StickyNote },
}

function errMessage(e: unknown, fallback: string): string {
  if (e instanceof ApiError) return e.message
  if (e instanceof Error && e.message) return e.message
  return fallback
}

function escapeRegExp(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function queryTerms(q: string): string[] {
  const seen = new Set<string>()
  for (const raw of q.trim().split(/\s+/)) {
    const t = raw.trim()
    if (t) seen.add(t)
  }
  return [...seen].sort((a, b) => b.length - a.length)
}

function Highlight({ text, terms }: { text: string; terms: string[] }) {
  if (terms.length === 0 || !text) return <>{text}</>
  let re: RegExp
  try {
    re = new RegExp(`(${terms.map(escapeRegExp).join('|')})`, 'gi')
  } catch {
    return <>{text}</>
  }
  const parts = text.split(re)
  return (
    <>
      {parts.map((part, i) =>
        i % 2 === 1 ? <mark key={i}>{part}</mark> : <span key={i}>{part}</span>,
      )}
    </>
  )
}

function centeredSnippet(text: string, terms: string[], maxLen = 360): string {
  const clean = text.replace(/\s+/g, ' ').trim()
  if (clean.length <= maxLen) return clean
  let index = -1
  if (terms.length > 0) {
    const lower = clean.toLowerCase()
    for (const term of terms) {
      const at = lower.indexOf(term.toLowerCase())
      if (at !== -1 && (index === -1 || at < index)) index = at
    }
  }
  if (index === -1) return clean.slice(0, maxLen)
  const half = Math.floor(maxLen / 2)
  let start = Math.max(0, index - half)
  let end = Math.min(clean.length, start + maxLen)
  if (end - start < maxLen) start = Math.max(0, end - maxLen)
  if (start > 0) {
    const space = clean.indexOf(' ', start)
    if (space !== -1 && space < index) start = space + 1
  }
  if (end < clean.length) {
    const space = clean.lastIndexOf(' ', end)
    if (space > index) end = space
  }
  return clean.slice(start, end)
}

function prettyPredicate(predicate: string): string {
  return predicate.replace(/_/g, ' ').toLowerCase()
}

type GraphBundle = {
  relations: GraphRelation[]
  entities: GraphEntity[]
}

async function loadGraph(q: string, spaceId?: string): Promise<GraphBundle> {
  const tokens = q.trim().toLowerCase().split(/\s+/).filter(Boolean)
  const matches = (r: GraphRelation): boolean => {
    if (tokens.length === 0) return true
    const hay = `${r.subject.name ?? ''} ${r.predicate} ${r.object.name ?? ''}`.toLowerCase()
    return tokens.every((t) => hay.includes(t))
  }

  const [relRes, lexRes, semRes] = await Promise.allSettled([
    api.graphRelations({ limit: 60, space_id: spaceId }),
    api.graphEntities({ limit: 6, q, space_id: spaceId }),
    api.graphEntities({ limit: 6, q, space_id: spaceId, semantic: 'true' }),
  ])
  if (lexRes.status === 'rejected' && semRes.status === 'rejected') {
    throw lexRes.reason
  }

  const byId = new Map<string, GraphRelation>()
  if (relRes.status === 'fulfilled') {
    for (const r of relRes.value.relations) {
      if (matches(r)) byId.set(r.id, r)
    }
  }

  const lexicalIds = new Set<string>()
  if (lexRes.status === 'fulfilled') {
    for (const e of lexRes.value.entities) lexicalIds.add(e.id)
  }
  const semanticIds = new Set<string>()
  if (semRes.status === 'fulfilled') {
    for (const e of semRes.value.entities) semanticIds.add(e.id)
  }
  const entities: GraphEntity[] = []
  const seen = new Set<string>()
  for (const result of [lexRes, semRes]) {
    if (result.status !== 'fulfilled') continue
    for (const entity of result.value.entities) {
      if (seen.has(entity.id)) continue
      seen.add(entity.id)
      entities.push(entity)
    }
  }
  entities.splice(6)
  if (entities.length > 0) {
    const details = await Promise.allSettled(
      entities
        .slice(0, 4)
        .map((e) => api.graphEntity(e.id, { limit: 20, space_id: spaceId })),
    )
    for (const d of details) {
      if (d.status === 'fulfilled') {
        const semanticOnly = semanticIds.has(d.value.id) && !lexicalIds.has(d.value.id)
        for (const r of d.value.relations) {
          if (semanticOnly || matches(r)) byId.set(r.id, r)
        }
      }
    }
  }

  const relations = [...byId.values()]
    .sort((a, b) => new Date(b.created_at).getTime() - new Date(a.created_at).getTime())
    .slice(0, 12)
  return { relations, entities }
}

const MAX_PAGE = 50

function pageFromParam(raw: string | null): number {
  const parsed = Number(raw)
  if (!Number.isInteger(parsed) || parsed < 1) return 1
  return Math.min(parsed, MAX_PAGE)
}

export function Search({ user }: { user: Whoami }) {
  const { spaceParam, selectedSpace } = useSpaces()
  const [searchParams, setSearchParams] = useSearchParams()
  const location = useLocation()
  const qParam = (searchParams.get('q') || '').trim()
  const pageIndex = pageFromParam(searchParams.get('page')) - 1
  const [draft, setDraft] = useState(qParam)
  const [query, setQuery] = useState<QueryResponse | null>(null)
  const [relations, setRelations] = useState<GraphRelation[]>([])
  const [entities, setEntities] = useState<GraphEntity[]>([])
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState('')
  const [graphError, setGraphError] = useState('')
  const [reloadKey, setReloadKey] = useState(0)
  const searchRef = useRef<HTMLInputElement>(null)
  const cursorsRef = useRef<{
    q: string
    space: string | undefined
    pageCursors: Map<number, string | undefined>
  }>({
    q: '',
    space: undefined,
    pageCursors: new Map([[0, undefined]]),
  })

  const canReadMemories = user.is_admin || user.permissions.includes('memories:read')
  const canReadDocs = user.is_admin || user.permissions.includes('documents:read')

  const terms = useMemo(() => queryTerms(qParam), [qParam])

  const locate = (q: string, page: number, replace = false) => {
    const next = new URLSearchParams()
    if (q) next.set('q', q)
    if (q && page > 1) next.set('page', String(page))
    setSearchParams(next, { replace })
  }

  // Keep the input in sync with browser back/forward and deep links.
  useEffect(() => {
    setDraft(qParam)
  }, [qParam])

  // Focus the search input when arriving from a shortcut or the Storage CTA.
  useEffect(() => {
    const state = location.state as { focusSearch?: boolean } | null
    if (state?.focusSearch) {
      searchRef.current?.focus()
      searchRef.current?.select()
    }
  }, [location.key, location.state])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null
      const typing =
        target?.tagName === 'INPUT' ||
        target?.tagName === 'TEXTAREA' ||
        target?.tagName === 'SELECT' ||
        target?.isContentEditable === true
      const isShortcut = e.key === '/' && !typing
      const isCommandK = (e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k'
      if (isShortcut || isCommandK) {
        e.preventDefault()
        searchRef.current?.focus()
        searchRef.current?.select()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  useEffect(() => {
    if (!canReadMemories || !qParam) {
      cursorsRef.current = {
        q: '',
        space: spaceParam,
        pageCursors: new Map([[0, undefined]]),
      }
      setLoading(false)
      setQuery(null)
      setRelations([])
      setEntities([])
      setError('')
      setGraphError('')
      return
    }
    let live = true
    setLoading(true)
    setError('')

    if (cursorsRef.current.q !== qParam || cursorsRef.current.space !== spaceParam) {
      cursorsRef.current = {
        q: qParam,
        space: spaceParam,
        pageCursors: new Map([[0, undefined]]),
      }
      setQuery(null)
      setRelations([])
      setEntities([])
      setGraphError('')
    }

    const include: Array<'memories' | 'chunks'> = []
    if (canReadMemories) include.push('memories')
    if (canReadDocs) include.push('chunks')

    const queryBody = (cursor: string | undefined): QueryRequest => ({
      q: qParam,
      include,
      limit: PAGE_SIZE,
      token_budget: 100000,
      cursor,
      space_id: spaceParam,
    })
    const graphPromise =
      pageIndex === 0
        ? loadGraph(qParam, spaceParam).then(
            (value) => ({ ok: true as const, value }),
            (reason: unknown) => ({ ok: false as const, reason }),
          )
        : Promise.resolve(null)

    const run = async () => {
      // Walk the opaque cursor chain for fresh deep links. Normal paging reuses
      // cached cursors, so only the target page is fetched.
      for (let i = 0; i < pageIndex; i++) {
        if (cursorsRef.current.pageCursors.has(i + 1)) continue
        const step = await api.query(queryBody(cursorsRef.current.pageCursors.get(i)))
        if (!live) return
        if (!step.next_cursor) {
          setLoading(false)
          locate(qParam, 1, true)
          return
        }
        cursorsRef.current.pageCursors.set(i + 1, step.next_cursor)
      }
      try {
        const qRes = await api.query(queryBody(cursorsRef.current.pageCursors.get(pageIndex)))
        if (!live) return
        if (qRes.next_cursor) {
          cursorsRef.current.pageCursors.set(pageIndex + 1, qRes.next_cursor)
        } else {
          cursorsRef.current.pageCursors.delete(pageIndex + 1)
        }
        setQuery(qRes)
      } catch (e) {
        if (!live) return
        setQuery(null)
        setError(errMessage(e, 'Could not search your memory store'))
      }
      const gRes = await graphPromise
      if (!live) return
      if (pageIndex === 0) {
        if (gRes?.ok) {
          setRelations(gRes.value.relations)
          setEntities(gRes.value.entities)
          setGraphError('')
        } else if (gRes && !gRes.ok) {
          setRelations([])
          setEntities([])
          setGraphError(errMessage(gRes.reason, 'Graph results are unavailable'))
        }
      } else {
        setRelations([])
        setEntities([])
        setGraphError('')
      }
      setLoading(false)
    }
    run()
    return () => {
      live = false
    }
    // locate and queryBody are recreated each render; effect keys track inputs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    qParam,
    pageIndex,
    canReadMemories,
    canReadDocs,
    reloadKey,
    setSearchParams,
    spaceParam,
  ])

  const submitSearch = (e: FormEvent) => {
    e.preventDefault()
    locate(draft.trim(), 1)
  }

  const clearSearch = () => {
    setDraft('')
    if (qParam || searchParams.toString()) locate('', 1)
    searchRef.current?.focus()
  }

  const nextPage = () => {
    if (!query?.next_cursor || loading) return
    locate(qParam, pageIndex + 2)
  }

  const prevPage = () => {
    if (pageIndex === 0 || loading) return
    locate(qParam, pageIndex)
  }

  const active = qParam !== ''
  const result = query && query.query === qParam ? query : null
  const memories = result?.memories ?? []
  const chunks = result?.chunks ?? []
  const showGraph = pageIndex === 0
  const graphCount = showGraph ? relations.length + entities.length : 0
  const hasResults = memories.length + chunks.length + graphCount > 0
  const showSkeleton = active && !result && !error
  const pagerVisible = Boolean(result) && (pageIndex > 0 || Boolean(result?.next_cursor))

  if (!canReadMemories) {
    return (
      <div className="search-view active">
        <div className="search-empty">
          <span className="search-empty-icon" aria-hidden="true">
            <CircleAlert size={20} />
          </span>
          <h2>Search unavailable</h2>
          <p>This session does not include memories:read.</p>
        </div>
      </div>
    )
  }

  return (
    <div className={`search-view ${active ? 'active' : 'idle'}`}>
      <div className="search-shell">
        <form className="searchbar" role="search" onSubmit={submitSearch}>
          <SearchIcon size={18} aria-hidden="true" />
          <input
            ref={searchRef}
            type="search"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            placeholder={
              active
                ? 'Search'
                : selectedSpace
                  ? `Search in ${selectedSpace.name}`
                  : 'Search all spaces'
            }
            aria-label="Search memories, relations and documents"
            autoComplete="off"
            spellCheck={false}
          />
          {draft && (
            <button
              type="button"
              className="search-clear"
              aria-label="Clear search"
              onClick={clearSearch}
            >
              <X size={15} />
            </button>
          )}
          <button
            type="submit"
            className="search-submit"
            aria-label="Search"
            title="Search"
            disabled={!draft.trim()}
          >
            <ArrowRight size={16} strokeWidth={2.2} aria-hidden="true" />
          </button>
        </form>
      </div>

      {active && (
        <div className="search-body">
          {error && (
            <div className="search-alert" role="alert">
              <CircleAlert size={15} aria-hidden="true" />
              <span>{error}</span>
              <button
                type="button"
                className="btn"
                onClick={() => setReloadKey((k) => k + 1)}
              >
                <RotateCcw size={12} aria-hidden="true" /> Retry
              </button>
            </div>
          )}

          {showSkeleton && (
            <div className="search-skeleton" aria-hidden="true">
              {[0, 1, 2].map((i) => (
                <div className="skeleton-card" key={i} />
              ))}
            </div>
          )}

          {!showSkeleton && !error && result && !hasResults && (
            <div className="search-empty" role="status">
              <span className="search-empty-icon" aria-hidden="true">
                <SearchIcon size={20} />
              </span>
              <h2>No results for “{qParam}”</h2>
              <p>Try a different term.</p>
            </div>
          )}

          {!error && result && hasResults && (
            <div className={`search-results ${loading ? 'refreshing' : ''}`}>
              {graphError && showGraph && (
                <div className="search-warning" role="status">
                  <CircleAlert size={13} aria-hidden="true" /> {graphError}
                </div>
              )}

              {memories.length > 0 && (
                <ResultSection title="Memories" count={memories.length}>
                  {memories.map((m, i) => (
                    <MemoryCard key={m.id} memory={m} terms={terms} index={i} />
                  ))}
                </ResultSection>
              )}

              {showGraph && (entities.length > 0 || relations.length > 0) && (
                <ResultSection
                  title="Knowledge graph"
                  count={relations.length + entities.length}
                >
                  {entities.length > 0 && (
                    <div className="entity-row">
                      {entities.map((e) => (
                        <span
                          className="entity-pill"
                          key={e.id}
                          title={
                            e.aliases.length > 0
                              ? `${e.canonical_name} · aliases: ${e.aliases.join(', ')}`
                              : e.canonical_name
                          }
                        >
                          <b>
                            <Highlight
                              text={e.display_name || e.canonical_name}
                              terms={terms}
                            />
                          </b>
                        </span>
                      ))}
                    </div>
                  )}
                  {relations.length > 0 && (
                    <KnowledgeGraph relations={relations} terms={terms} />
                  )}
                </ResultSection>
              )}

              {chunks.length > 0 && (
                <ResultSection title="Documents" count={chunks.length}>
                  {chunks.map((c, i) => (
                    <ChunkCard key={c.id} chunk={c} terms={terms} index={i} />
                  ))}
                </ResultSection>
              )}

              {pagerVisible && (
                <nav className="pager" aria-label="Pagination">
                  <button
                    type="button"
                    className="pager-btn"
                    onClick={prevPage}
                    disabled={pageIndex === 0 || loading}
                  >
                    <ChevronLeft size={14} aria-hidden="true" /> Previous
                  </button>
                  <span className="pager-page">Page {pageIndex + 1}</span>
                  <button
                    type="button"
                    className="pager-btn"
                    onClick={nextPage}
                    disabled={!result?.next_cursor || loading}
                  >
                    Next <ChevronRight size={14} aria-hidden="true" />
                  </button>
                </nav>
              )}
            </div>
          )}

          {loading && result && hasResults && (
            <span className="search-spinner" aria-hidden="true">
              <Loader2 className="spin" size={14} />
            </span>
          )}
        </div>
      )}
    </div>
  )
}

function ResultSection({
  title,
  count,
  children,
}: {
  title: string
  count: number
  children: ReactNode
}) {
  return (
    <section className="result-section" aria-label={title}>
      <header className="result-head">
        <h2 className="result-label">{title}</h2>
        <span className="result-count">{count}</span>
        <span className="result-line" aria-hidden="true" />
      </header>
      <div className="result-list">{children}</div>
    </section>
  )
}

function MemoryCard({
  memory,
  terms,
  index,
}: {
  memory: QueryMemory
  terms: string[]
  index: number
}) {
  const meta = KIND_MAP[memory.kind] ?? { label: memory.kind, Icon: StickyNote }
  const Icon = meta.Icon
  return (
    <article
      className={`result-card memory-card tint-${memory.kind}`}
      style={{ '--i': Math.min(index, 6) } as CSSProperties}
    >
      <div className="card-body">
        <div className="card-top">
          <span className={`kind-badge tint-${memory.kind}`}>
            <Icon size={13} aria-hidden="true" /> {meta.label}
          </span>
        </div>
        <p className="memory-text">
          <Highlight text={memory.text} terms={terms} />
        </p>
      </div>
    </article>
  )
}

type GraphValue = {
  key: string
  name: string
}

type GraphPredicate = {
  key: string
  label: string
  values: GraphValue[]
}

type GraphSubject = {
  key: string
  name: string
  predicates: GraphPredicate[]
}

function buildGraph(relations: GraphRelation[]): GraphSubject[] {
  const subjects = new Map<string, GraphSubject>()
  for (const relation of relations) {
    const subjectName = relation.subject.name || 'Unknown entity'
    const subjectKey = relation.subject.id || subjectName
    let subject = subjects.get(subjectKey)
    if (!subject) {
      subject = { key: subjectKey, name: subjectName, predicates: [] }
      subjects.set(subjectKey, subject)
    }
    let predicate = subject.predicates.find((p) => p.key === relation.predicate)
    if (!predicate) {
      predicate = {
        key: relation.predicate,
        label: prettyPredicate(relation.predicate),
        values: [],
      }
      subject.predicates.push(predicate)
    }
    const objectName = relation.object.name || 'Unknown entity'
    const objectKey = relation.object.id || objectName
    if (!predicate.values.some((v) => v.key === objectKey)) {
      predicate.values.push({ key: objectKey, name: objectName })
    }
  }
  return [...subjects.values()]
}

function KnowledgeGraph({
  relations,
  terms,
}: {
  relations: GraphRelation[]
  terms: string[]
}) {
  const subjects = buildGraph(relations)
  return (
    <div className="graph-view" role="list" aria-label="Knowledge graph">
      {subjects.map((subject, index) => (
        <div
          className="graph-cluster"
          role="listitem"
          key={subject.key}
          style={{ '--i': Math.min(index, 6) } as CSSProperties}
        >
          <div className="graph-root" title={subject.name}>
            <span className="graph-root-dot" aria-hidden="true" />
            <span>
              <Highlight text={subject.name} terms={terms} />
            </span>
          </div>
          <div className="graph-branches">
            {subject.predicates.map((predicate) => (
              <div
                className="graph-branch"
                key={predicate.key}
                aria-label={`${subject.name} ${predicate.label} ${predicate.values
                  .map((v) => v.name)
                  .join(', ')}`}
              >
                <div className="graph-edge">
                  <span className="predicate">
                    <Highlight text={predicate.label} terms={terms} />
                  </span>
                  <ArrowRight size={14} aria-hidden="true" />
                </div>
                <div className="graph-values">
                  {predicate.values.map((value) => (
                    <div className="graph-value" key={value.key}>
                      <span className="graph-leaf">
                        <Highlight text={value.name} terms={terms} />
                      </span>
                    </div>
                  ))}
                </div>
              </div>
            ))}
          </div>
        </div>
      ))}
    </div>
  )
}

function ChunkCard({
  chunk,
  terms,
  index,
}: {
  chunk: QueryChunk
  terms: string[]
  index: number
}) {
  const snippet = centeredSnippet(chunk.text, terms)
  return (
    <article
      className="result-card chunk-card tint-document"
      style={{ '--i': Math.min(index, 6) } as CSSProperties}
    >
      <div className="card-body">
        <div className="chunk-head">
          <h3>
            <Highlight text={chunk.title} terms={terms} />
          </h3>
          {chunk.section && <span className="chunk-section">{chunk.section}</span>}
        </div>
        <div className="chunk-snippet">
          <p>
            <Highlight text={snippet} terms={terms} />
          </p>
        </div>
      </div>
    </article>
  )
}
